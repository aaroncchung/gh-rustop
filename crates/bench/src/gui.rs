//! Tier 2 & Tier 3 live GUI + Resource evaluation runner.
//!
//! Spawns `gh-rustop` built with `--features bench`, drives every SPEC §3
//! interactive scenario deterministically via `bench_ipc`, and tracks full
//! process-tree resources across Ubuntu and Windows via `sys::ProcessTracker`.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_platform::bench_ipc::{BENCH_ENDPOINT_ENV, BenchRequest, BenchResponse, bench_call, make_endpoint};

use crate::report::EvalReport;
use crate::stats::{MetricCategory, MetricSummary, MetricUnit, median, percentile_sorted, spec_budget};
use crate::sys::{self, BackgroundSampler, ProcessTracker};

pub struct GuiEvalOptions {
    pub app: PathBuf,
    pub runs: usize,
    pub idle_secs: u64,
    pub unfocused_secs: u64,
    pub recovery_checkpoints_secs: Vec<u64>,
    pub leak_cycles: usize,
}

struct SpawnedApp {
    child: Child,
    tracker: Arc<ProcessTracker>,
    endpoint: String,
    ready_rx: std::sync::mpsc::Receiver<(Option<f64>, BTreeMap<String, f64>)>,
    _runtime_dir: tempfile::TempDir,
}

impl SpawnedApp {
    fn shutdown(mut self) {
        let _ = bench_call(&self.endpoint, &BenchRequest::Quit);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    self.tracker.terminate_tree();
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
    }
}

fn short_runtime_dir() -> Result<tempfile::TempDir, String> {
    let base = if cfg!(unix) { PathBuf::from("/tmp") } else { std::env::temp_dir() };
    let d = tempfile::Builder::new().prefix("ghrb").tempdir_in(base).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700));
    }
    Ok(d)
}

fn spawn_bench_app(app: &Path, home: &Path, repo: &Path, nonce: u64) -> Result<SpawnedApp, String> {
    let rt_dir = short_runtime_dir()?;
    let endpoint = make_endpoint(rt_dir.path(), nonce);
    let mut cmd = Command::new(app);
    cmd.arg("open")
        .arg(repo)
        .env("GH_RUSTOP_HOME", home)
        .env("GH_RUSTOP_NO_OS_INTEGRATION", "1")
        .env(BENCH_ENDPOINT_ENV, &endpoint)
        .env_remove("GH_RUSTOP_LOG")
        .env_remove("GH_RUSTOP_LOG_STDERR")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Use GH_RUSTOP_RUNTIME_DIR directly instead of mutating XDG_RUNTIME_DIR
        // so Wayland, D-Bus, and portal sockets stay untouched.
        cmd.env("GH_RUSTOP_RUNTIME_DIR", rt_dir.path());
    }
    let mut child = cmd.spawn().map_err(|e| format!("couldn't start {}: {e}", app.display()))?;
    let tracker = Arc::new(ProcessTracker::attach(&child));
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut ready_ms: Option<f64> = None;
        let mut phases: BTreeMap<String, f64> = BTreeMap::new();
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(j) = line.strip_prefix("GH_RUSTOP_PHASES ") {
                if let Ok(m) = serde_json::from_str::<BTreeMap<String, f64>>(j.trim()) {
                    phases = m;
                }
            } else if let Some(v) = line.strip_prefix("GH_RUSTOP_READY ") {
                ready_ms = v.trim().parse::<f64>().ok();
                let _ = tx.send((ready_ms, phases.clone()));
                break;
            }
        }
        if ready_ms.is_none() {
            let _ = tx.send((None, phases));
        }
    });
    Ok(SpawnedApp { child, tracker, endpoint, ready_rx: rx, _runtime_dir: rt_dir })
}

fn call_ok(endpoint: &str, req: &BenchRequest) -> Result<serde_json::Value, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match bench_call(endpoint, req) {
            Ok(BenchResponse::Ok { data }) => return Ok(data),
            Ok(BenchResponse::Err { message }) => return Err(message),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!("bench IPC {req:?}: {e}"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

pub fn run_all(report: &mut EvalReport, repos: &BTreeMap<String, PathBuf>, opts: &GuiEvalOptions) {
    // Always record P13 binary/package size even if display is unavailable.
    measure_binary_sizes(report, &opts.app);

    if !sys::has_display() {
        report.notes.push("No GUI display detected (WAYLAND_DISPLAY/DISPLAY unset); skipped live GUI scenarios (P1-P4, P6, P9-P12).".into());
        return;
    }

    let primary_repo = repos.get("medium").or_else(|| repos.get("medium_synth")).or_else(|| repos.get("small")).cloned().unwrap_or_default();

    // ------------------------------------------------------------------
    // 1. Startup benchmarks: P1 (first profile start) + P2 (warm starts) + phase attribution.
    // ------------------------------------------------------------------
    let home = match tempfile::tempdir() {
        Ok(h) => h,
        Err(e) => {
            report.notes.push(format!("tempdir: {e}"));
            return;
        }
    };

    let mut warm_samples = Vec::new();
    let mut phase_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    // Trial 0 = fresh profile (P1), Trial 1 = warmup discard, Trials 2..=runs+1 = P2 warm starts.
    let total_launches = opts.runs + 2;
    for i in 0..total_launches {
        match spawn_bench_app(&opts.app, home.path(), &primary_repo, 100 + i as u64) {
            Ok(app) => {
                let waited = app.ready_rx.recv_timeout(Duration::from_secs(45)).ok();
                if let Some((Some(ms), phases)) = waited {
                    if i == 0 {
                        report.record_metric(
                            "P1.first_start_ms",
                            MetricSummary::single(ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P1.first_start_ms")),
                        );
                    } else if i >= 2 {
                        warm_samples.push(ms);
                        for (k, v) in phases {
                            phase_samples.entry(k).or_default().push(v);
                        }
                    }
                } else {
                    report.notes.push(format!("launch {i}: no GH_RUSTOP_READY received (is binary built with --features bench?)"));
                }
                app.shutdown();
            }
            Err(e) => {
                report.notes.push(format!("launch {i}: {e}"));
                break;
            }
        }
    }
    if !warm_samples.is_empty() {
        report.record_metric(
            "P2.warm_start_ms",
            MetricSummary::from_samples(warm_samples, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P2.warm_start_ms"), None),
        );
    }
    for (k, vals) in phase_samples {
        if let Some(m) = median(vals) {
            report.startup_phases_ms.insert(k, (m * 100.0).round() / 100.0);
        }
    }

    // ------------------------------------------------------------------
    // 2. Long-lived interactive + resource session (P3, P4, P6, P7, P8, P9, P10, P11, P12).
    // ------------------------------------------------------------------
    let session_home = match tempfile::tempdir() {
        Ok(h) => h,
        Err(e) => {
            report.notes.push(format!("session tempdir: {e}"));
            return;
        }
    };
    let app = match spawn_bench_app(&opts.app, session_home.path(), &primary_repo, 999) {
        Ok(a) => a,
        Err(e) => {
            report.notes.push(format!("session spawn: {e}"));
            return;
        }
    };
    if app.ready_rx.recv_timeout(Duration::from_secs(45)).is_err() {
        report.record_invariant("invariant.gui.ready", false, "timed out waiting for GH_RUSTOP_READY");
        app.shutdown();
        return;
    }
    if let Err(e) = call_ok(&app.endpoint, &BenchRequest::WaitReady { timeout_ms: 15_000 }) {
        report.record_invariant("invariant.gui.ipc", false, format!("bench IPC WaitReady failed: {e}"));
        app.shutdown();
        return;
    }
    report.record_invariant("invariant.gui.ipc", true, "bench IPC connected and ready");

    // 2a. P3 + P12 (Idle focused).
    let _ = call_ok(&app.endpoint, &BenchRequest::ResetFrameStats);
    let idle_sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    std::thread::sleep(Duration::from_secs(opts.idle_secs));
    let idle_breakdown = app.tracker.memory_breakdown();
    let (idle_summary, _) = idle_sampler.finish(idle_breakdown.clone());
    let idle_renders = call_ok(&app.endpoint, &BenchRequest::GetTelemetry).ok().and_then(|d| d["render_count"].as_u64()).unwrap_or(0);

    let p3_mem_mb = idle_summary.primary_mem_median_mb;
    report.record_metric("P3.idle_mem_mb", MetricSummary::single(p3_mem_mb, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P3.idle_mem_mb")));
    if cfg!(target_os = "linux") {
        report.record_metric("P3.idle_pss_mb", MetricSummary::single(p3_mem_mb, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P3.idle_pss_mb")));
    }
    report.record_metric("P3.idle_rss_mb", MetricSummary::single(idle_summary.rss_median_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P3.idle_commit_mb", MetricSummary::single(idle_summary.private_commit_median_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report
        .record_metric("P12.idle_cpu_pct", MetricSummary::single(idle_summary.cpu_pct, MetricUnit::Pct, MetricCategory::Cpu, spec_budget("P12.idle_cpu_pct")));
    report.record_metric("P12.idle_renders", MetricSummary::single(idle_renders as f64, MetricUnit::Count, MetricCategory::Cpu, None));
    report.record_metric("resource.idle_threads", MetricSummary::single(idle_summary.peak_threads as f64, MetricUnit::Count, MetricCategory::Resource, None));
    report.record_metric(
        "resource.idle_handles_or_fds",
        MetricSummary::single(idle_summary.peak_handles_or_fds as f64, MetricUnit::Count, MetricCategory::Resource, None),
    );
    if let Some(ref b) = idle_breakdown {
        report.set_idle_breakdown(b);
    }
    report.resources.idle_focused = Some(idle_summary);

    // 2b. P12 (Idle unfocused).
    let _ = call_ok(&app.endpoint, &BenchRequest::SetWindowFocus { focused: false });
    std::thread::sleep(Duration::from_millis(500));
    let unfocus_sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    std::thread::sleep(Duration::from_secs(opts.unfocused_secs));
    let (unfocus_summary, _) = unfocus_sampler.finish(None);
    report.record_metric(
        "P12.unfocused_cpu_pct",
        MetricSummary::single(unfocus_summary.cpu_pct, MetricUnit::Pct, MetricCategory::Cpu, spec_budget("P12.unfocused_cpu_pct")),
    );
    report.resources.idle_unfocused = Some(unfocus_summary);
    let _ = call_ok(&app.endpoint, &BenchRequest::SetWindowFocus { focused: true });

    // 2c. Open fixture repos and record their IDs.
    let mut repo_ids: BTreeMap<String, i64> = BTreeMap::new();
    for name in ["small", "dirty", "busy", "medium_synth", "medium", "large"] {
        if let Some(p) = repos.get(name) {
            match call_ok(&app.endpoint, &BenchRequest::AddAndOpenRepo { path: p.to_string_lossy().into_owned() }) {
                Ok(data) => {
                    if let Some(id) = data["repo_id"].as_i64() {
                        repo_ids.insert(name.to_string(), id);
                    }
                }
                Err(e) => report.notes.push(format!("open {name} in GUI: {e}")),
            }
        }
    }

    // 2d. P6: Repo switching latency (header + saved summary painted).
    if let (Some(&id_a), Some(&id_b)) = (repo_ids.get("small"), repo_ids.get("busy").or_else(|| repo_ids.get("medium_synth"))) {
        let mut switch_ms = Vec::new();
        for i in 0..6usize {
            let target = if i % 2 == 0 { id_a } else { id_b };
            if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: target, wait_status: true }) {
                if let Some(ms) = d["header_paint_ms"].as_f64() {
                    if i > 0 {
                        switch_ms.push(ms);
                    }
                }
            }
        }
        if !switch_ms.is_empty() {
            report.record_metric(
                "P6.repo_switch_header_ms",
                MetricSummary::from_samples(switch_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P6.repo_switch_header_ms"), None),
            );
        }
    }

    // 2e. P7 (end-to-end focus regain → UI paint) on medium / medium_synth / small.
    if let Some(&id_p7) = repo_ids.get("medium").or_else(|| repo_ids.get("medium_synth")).or_else(|| repo_ids.get("small")) {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_p7, wait_status: true });
        let mut focus_ms = Vec::new();
        for i in 0..4usize {
            if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::FocusRefresh) {
                if let Some(ms) = d["focus_refresh_ms"].as_f64() {
                    if i > 0 {
                        focus_ms.push(ms);
                    }
                }
            }
        }
        if !focus_ms.is_empty() {
            report.record_metric(
                "P7.focus_refresh_ui_ms",
                MetricSummary::from_samples(focus_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P7.focus_refresh_ui_ms"), None),
            );
        }
    }

    // 2f. P10 (UI plain + syntax diff on `small/diff5k.rs`) + P9 (unified & split diff scroll).
    if let Some(&id_small) = repo_ids.get("small") {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_small, wait_status: true });
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: "changes".into() });
        let mut plain_ms = Vec::new();
        let mut syntax_ms = Vec::new();
        let mut last_lines = 0u64;
        let mut last_styled = 0u64;
        let trials = opts.runs.clamp(2, 5);
        for i in 0..=trials {
            if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: false, force_large: false, wait_syntax: true }) {
                last_lines = d["diff_lines"].as_u64().unwrap_or(0);
                last_styled = d["syntax_styled_lines"].as_u64().unwrap_or(0);
                if i > 0 {
                    if let Some(p) = d["plain_ms"].as_f64() {
                        plain_ms.push(p);
                    }
                    if let Some(s) = d["syntax_ms"].as_f64() {
                        syntax_ms.push(s);
                    }
                }
            }
        }
        report.record_invariant(
            "invariant.gui.diff5k",
            last_lines == 5_001 && last_styled > 0,
            format!("lines={last_lines} (exp 5001), syntax_styled_lines={last_styled} (exp >0)"),
        );
        if !plain_ms.is_empty() {
            report.record_metric(
                "P10.diff_plain_ui_ms.5k",
                MetricSummary::from_samples(plain_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P10.diff_plain_ui_ms.5k"), None),
            );
        }
        if !syntax_ms.is_empty() {
            report.record_metric(
                "P10.diff_syntax_ui_ms.5k",
                MetricSummary::from_samples(syntax_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P10.diff_syntax_ui_ms.5k"), None),
            );
        }

        // Scroll diff (Unified).
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::ScrollList { target: "diff".into(), steps: 40, step_items: 50 }) {
            record_frame_metric(report, "P9.scroll_diff_unified_p95_ms", &d);
        }
        // Scroll diff (Split).
        let _ = call_ok(&app.endpoint, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: true, force_large: false, wait_syntax: false });
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::ScrollList { target: "diff".into(), steps: 40, step_items: 50 }) {
            record_frame_metric(report, "P9.scroll_diff_split_p95_ms", &d);
        }
    }

    // 2g. P9 (Changes list scroll on 12k-file `dirty`) + P11 (Commit-box typing latency on worst-case `dirty`).
    if let Some(&id_dirty) = repo_ids.get("dirty") {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_dirty, wait_status: true });
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: "changes".into() });
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::ScrollList { target: "changes".into(), steps: 40, step_items: 100 }) {
            record_frame_metric(report, "P9.scroll_changes_dirty_p95_ms", &d);
        }
        let expected_msg = "Optimize diff painting and memory footprint";
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::TypeCommitBox { text: expected_msg.into() }) {
            let final_text = d["final_text"].as_str().unwrap_or("");
            report.record_invariant("invariant.gui.typing_text", final_text == expected_msg, format!("got len {}", final_text.len()));
            let mut samples: Vec<f64> = d["samples_ms"].as_array().map(|a| a.iter().filter_map(|v| v.as_f64()).collect()).unwrap_or_default();
            if !samples.is_empty() {
                samples.sort_by(f64::total_cmp);
                let p95 = percentile_sorted(&samples, 0.95);
                report
                    .record_metric("P11.typing_p95_ms", MetricSummary::single(p95, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P11.typing_p95_ms")));
                report.record_metric("P11.typing_median_ms", MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, None, None));
            }
        }
    }

    // 2h. P4 Busy Session + P8 History UI + P9 History Scroll + Recovery + Leak Slope.
    let busy_sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    if let Some(&id_hist) = repo_ids.get("large").or_else(|| repo_ids.get("medium_synth")).or_else(|| repo_ids.get("busy")) {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_hist, wait_status: true });
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: "history".into() }) {
            if let Some(ms) = d["tab_ms"].as_f64() {
                report.record_metric(
                    "P8.history_ui_first_page_ms",
                    MetricSummary::single(ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P8.history_ui_first_page_ms")),
                );
            }
        }
        let deep_page = if repo_ids.contains_key("large") { 100 } else { 9 };
        let _ = call_ok(&app.endpoint, &BenchRequest::LoadHistoryPage { page: deep_page });
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::ScrollList { target: "history".into(), steps: 40, step_items: 40 }) {
            record_frame_metric(report, "P9.scroll_history_p95_ms", &d);
        }
        let _ = call_ok(&app.endpoint, &BenchRequest::SearchHistory { query: "commit".into() });
    }
    if let Some(&id_busy) = repo_ids.get("busy") {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_busy, wait_status: true });
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: "changes".into() });
        if let Ok(d) = call_ok(&app.endpoint, &BenchRequest::OpenDiff { path: "diff20k.rs".into(), split: false, force_large: true, wait_syntax: false }) {
            let lines = d["diff_lines"].as_u64().unwrap_or(0);
            report.record_invariant("invariant.gui.diff20k", lines == 20_001, format!("expected 20001 lines, got {lines}"));
        }
        let _ = call_ok(&app.endpoint, &BenchRequest::ScrollList { target: "diff".into(), steps: 30, step_items: 200 });
        for i in 0..20usize {
            let tab = match i % 3 {
                0 => "changes",
                1 => "history",
                _ => "prs",
            };
            let _ = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: tab.into() });
        }
    }
    let busy_breakdown = app.tracker.memory_breakdown();
    let (busy_summary, _) = busy_sampler.finish(busy_breakdown.clone());
    report.record_metric(
        "P4.busy_peak_mem_mb",
        MetricSummary::single(busy_summary.primary_mem_peak_mb, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P4.busy_peak_mem_mb")),
    );
    report.record_metric("P4.busy_commit_peak_mb", MetricSummary::single(busy_summary.private_commit_peak_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P4.busy_cpu_secs", MetricSummary::single(busy_summary.cpu_secs, MetricUnit::Count, MetricCategory::Cpu, None));
    report.record_metric("resource.busy_threads", MetricSummary::single(busy_summary.peak_threads as f64, MetricUnit::Count, MetricCategory::Resource, None));
    report.record_metric(
        "resource.busy_handles_or_fds",
        MetricSummary::single(busy_summary.peak_handles_or_fds as f64, MetricUnit::Count, MetricCategory::Resource, None),
    );
    report.record_metric(
        "resource.busy_processes_spawned",
        MetricSummary::single(busy_summary.total_processes_spawned as f64, MetricUnit::Count, MetricCategory::Resource, None),
    );
    if let Some(ref b) = busy_breakdown {
        report.set_busy_breakdown(b);
    }
    report.resources.busy_session = Some(busy_summary);

    // 2i. P4 Recovery after closing heavy diff.
    let _ = call_ok(&app.endpoint, &BenchRequest::CloseDiff);
    if let Some(&id_small) = repo_ids.get("small") {
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_small, wait_status: true });
        let _ = call_ok(&app.endpoint, &BenchRequest::SelectTab { tab: "changes".into() });
        let _ = call_ok(&app.endpoint, &BenchRequest::CloseDiff);
    }
    let rec_start = Instant::now();
    let mut rec_points = Vec::new();
    let mut prev_sec = 0u64;
    for &sec in &opts.recovery_checkpoints_secs {
        if sec > prev_sec {
            std::thread::sleep(Duration::from_secs(sec - prev_sec));
            prev_sec = sec;
        }
        if let Some(s) = app.tracker.sample(rec_start) {
            rec_points.push((sec, s.primary_mem_kb as f64 / 1024.0));
        }
    }
    if let Some(&(_, final_rec_mb)) = rec_points.last() {
        let delta_over_p3 = (final_rec_mb - p3_mem_mb).max(0.0);
        report.record_metric("P4.recovery_mem_mb", MetricSummary::single(final_rec_mb, MetricUnit::Mb, MetricCategory::Memory, None));
        report.record_metric(
            "P4.recovery_delta_over_p3_mb",
            MetricSummary::single(delta_over_p3, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P4.recovery_delta_over_p3_mb")),
        );
    }
    report.resources.recovery_after_close_mb = Some(rec_points);

    // 2j. Multi-cycle leak-slope check (`small` <-> `dirty` + open/close diff).
    if opts.leak_cycles >= 3 {
        if let (Some(&id_small), Some(&id_dirty)) = (repo_ids.get("small"), repo_ids.get("dirty")) {
            let mut cycle_mems = Vec::with_capacity(opts.leak_cycles);
            let t0 = Instant::now();
            for _ in 0..opts.leak_cycles {
                let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_dirty, wait_status: true });
                let _ = call_ok(&app.endpoint, &BenchRequest::SelectRepo { repo_id: id_small, wait_status: true });
                let _ = call_ok(&app.endpoint, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: false, force_large: false, wait_syntax: false });
                let _ = call_ok(&app.endpoint, &BenchRequest::CloseDiff);
                std::thread::sleep(Duration::from_millis(200));
                if let Some(s) = app.tracker.sample(t0) {
                    cycle_mems.push(s.primary_mem_kb as f64 / 1024.0);
                }
            }
            if cycle_mems.len() >= 3 {
                let slope = sys::linear_slope(&cycle_mems);
                report.record_metric(
                    "P4.leak_slope_mb_per_cycle",
                    MetricSummary::single(slope.max(0.0), MetricUnit::MbPerCycle, MetricCategory::Memory, spec_budget("P4.leak_slope_mb_per_cycle")),
                );
                report.resources.leak_cycle_mem_mb = Some(cycle_mems);
                report.resources.leak_slope_mb_per_cycle = Some(slope);
            }
        }
    }

    // 2k. Clean teardown + crash/error log hygiene invariants.
    app.shutdown();
    check_session_hygiene(report, session_home.path());
}

fn record_frame_metric(report: &mut EvalReport, key: &str, data: &serde_json::Value) {
    let mut frames: Vec<f64> = data["frame_times_ms"].as_array().map(|a| a.iter().filter_map(|v| v.as_f64()).collect()).unwrap_or_default();
    if frames.is_empty() {
        return;
    }
    // Drop first frame (scroll warmup).
    if frames.len() > 2 {
        frames.remove(0);
    }
    let dropped = frames.iter().filter(|&&f| f > 16.67).count();
    let dropped_pct = (dropped as f64 / frames.len() as f64) * 100.0;
    frames.sort_by(f64::total_cmp);
    let p95 = percentile_sorted(&frames, 0.95);
    report.record_metric(key, MetricSummary::single(p95, MetricUnit::Ms, MetricCategory::Latency, spec_budget(key)));
    report.record_metric(format!("{key}.dropped_pct"), MetricSummary::single(dropped_pct, MetricUnit::Pct, MetricCategory::Latency, None));
}

fn measure_binary_sizes(report: &mut EvalReport, app: &Path) {
    if let Ok(meta) = std::fs::metadata(app) {
        let mb = meta.len() as f64 / (1024.0 * 1024.0);
        report.record_metric("P13.binary_mb", MetricSummary::single(mb, MetricUnit::Mb, MetricCategory::Size, spec_budget("P13.binary_mb")));
    }
    if let Ok(rd) = std::fs::read_dir("target/debian") {
        if let Some(deb) = rd.flatten().find(|e| e.path().extension().is_some_and(|x| x == "deb")) {
            if let Ok(meta) = deb.metadata() {
                let mb = meta.len() as f64 / (1024.0 * 1024.0);
                report.record_metric("P13.deb_mb", MetricSummary::single(mb, MetricUnit::Mb, MetricCategory::Size, spec_budget("P13.deb_mb")));
            }
        }
    }
}

fn check_session_hygiene(report: &mut EvalReport, home: &Path) {
    let crash_dir = home.join("data").join("crashes");
    let crashes: Vec<String> =
        std::fs::read_dir(&crash_dir).ok().map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    report.record_invariant("invariant.hygiene.no_crashes", crashes.is_empty(), format!("crash files: {crashes:?}"));

    let log_file = home.join("data").join("logs").join("gh-rustop.log");
    let error_lines = std::fs::read_to_string(&log_file).ok().map(|s| s.lines().filter(|l| l.contains(" ERROR ")).count()).unwrap_or(0);
    report.record_invariant("invariant.hygiene.no_error_logs", error_lines == 0, format!("ERROR log lines: {error_lines}"));
}
