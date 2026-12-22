//! Tier 2 & Tier 3 live GUI + Resource evaluation runner.
//!
//! Spawns `gh-rustop` built with `--features bench`, drives every SPEC §3
//! interactive scenario deterministically via `bench_ipc`, and tracks full
//! process-tree resources across Ubuntu and Windows via `sys::ProcessTracker`.
//!
//! Each scenario runs through `EvalReport::run_scenario`: a failed IPC step
//! fails the scenario (and the run's invariants) instead of silently
//! leaving its metrics out.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_platform::bench_ipc::{BENCH_ENDPOINT_ENV, BenchRequest, BenchResponse, bench_call, make_endpoint};

use crate::report::EvalReport;
use crate::scenarios::{SESSION, Selection};
use crate::stats::{MetricCategory, MetricSummary, MetricUnit, median, spec_budget};
use crate::sys::{self, BackgroundSampler, ProcessTracker};

/// A frame that took longer than 1.5 refresh periods at 60 Hz missed a vsync.
const DROPPED_FRAME_MS: f64 = 25.0;

pub struct GuiEvalOptions {
    pub app: PathBuf,
    pub runs: usize,
    pub idle_secs: u64,
    pub unfocused_secs: u64,
    /// Recovery stops early once memory is stable and within the P4 budget.
    pub recovery_max_secs: u64,
    /// Longest wait for memory to settle after each warm start.
    pub settle_max_secs: u64,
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

    /// Waits for `GH_RUSTOP_READY`, returning the ready time and startup phases.
    fn wait_ready(&self) -> Result<(f64, BTreeMap<String, f64>), String> {
        match self.ready_rx.recv_timeout(Duration::from_secs(45)) {
            Ok((Some(ms), phases)) => Ok((ms, phases)),
            _ => Err("no GH_RUSTOP_READY received (is the binary built with --features bench?)".into()),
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
            Ok(BenchResponse::Err { message }) => return Err(format!("bench IPC {req:?}: {message}")),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!("bench IPC {req:?}: {e}"));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn f64s(data: &serde_json::Value, key: &str) -> Vec<f64> {
    data[key].as_array().map(|a| a.iter().filter_map(|v| v.as_f64()).collect()).unwrap_or_default()
}

/// Drops the first (warmup) sample when there are enough to spare.
fn drop_first(mut v: Vec<f64>) -> Vec<f64> {
    if v.len() > 2 {
        v.remove(0);
    }
    v
}

fn no_git() -> Option<(u64, f64)> {
    None
}

/// The app's `git` counters, read over bench IPC.
fn ipc_git(endpoint: &str) -> Option<(u64, f64)> {
    let d = call_ok(endpoint, &BenchRequest::GetTelemetry).ok()?;
    Some((d["git_spawns"].as_u64()?, d["git_wall_ms"].as_f64()?))
}

/// Samples memory every 250 ms until four readings in a row sit within
/// 0.5 MB of each other, or `max` passes; returns the last reading.
fn settled_mem_mb(tracker: &ProcessTracker, max: Duration) -> Option<f64> {
    let t0 = Instant::now();
    let mut readings: Vec<f64> = Vec::new();
    loop {
        if let Some(s) = tracker.sample(t0) {
            readings.push(s.primary_mem_kb as f64 / 1024.0);
        }
        if readings.len() >= 4 {
            let last = &readings[readings.len() - 4..];
            let (lo, hi) = last.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
            if hi - lo <= 0.5 {
                return last.last().copied();
            }
        }
        if t0.elapsed() >= max {
            return readings.last().copied();
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn run_all(report: &mut EvalReport, repos: &BTreeMap<String, PathBuf>, opts: &GuiEvalOptions, sel: &Selection) {
    // P13 binary/package size works without a display.
    if sel.wants("size") {
        report.run_scenario("size", &no_git, |r| measure_binary_sizes(r, &opts.app));
    }
    if !sel.wants("startup") && !sel.wants_any(SESSION) {
        return;
    }
    if !sys::has_display() {
        report.record_invariant(
            "invariant.gui.display",
            false,
            "no GUI display detected (WAYLAND_DISPLAY/DISPLAY unset); live GUI scenarios (P1-P4, P6, P9-P12) were skipped",
        );
        return;
    }

    let primary_repo = repos.get("medium").or_else(|| repos.get("medium_synth")).or_else(|| repos.get("small")).cloned().unwrap_or_default();

    if sel.wants("startup") {
        report.run_scenario("startup", &no_git, |r| startup(r, opts, &primary_repo));
    }
    if sel.wants_any(SESSION) {
        session(report, repos, opts, sel, &primary_repo);
    }
}

/// P1 (fresh profile) and P2 (warm) starts, startup phases, and the settled
/// idle memory of every warm start (`P3.idle_settled_mb`, one sample per
/// launch, so P3's launch-to-launch variation shows up as spread).
fn startup(report: &mut EvalReport, opts: &GuiEvalOptions, primary_repo: &Path) -> Result<(), String> {
    let fresh_n = opts.runs.clamp(1, 3);
    let mut fresh = Vec::with_capacity(fresh_n);
    let mut home = None;
    for i in 0..fresh_n {
        let h = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
        let app = spawn_bench_app(&opts.app, h.path(), primary_repo, 100 + i as u64)?;
        let ready = app.wait_ready();
        app.shutdown();
        fresh.push(ready.map_err(|e| format!("fresh launch {i}: {e}"))?.0);
        home = Some(h);
    }
    let home = home.ok_or("no fresh launch")?;
    // The first fresh launch is the coldest one (the P1 cold-start target);
    // the rest give a noise-tested fresh-profile signal.
    report.record_metric("P1.first_start_ms", MetricSummary::single(fresh[0], MetricUnit::Ms, MetricCategory::Latency, spec_budget("P1.first_start_ms")));
    report.record_metric("P1.fresh_profile_start_ms", MetricSummary::from_samples(fresh, MetricUnit::Ms, MetricCategory::Latency, None, None));

    // Launch 0 is a discarded warmup; 1..=runs are P2 warm starts.
    let mut warm = Vec::with_capacity(opts.runs);
    let mut settled = Vec::with_capacity(opts.runs);
    let mut cpu = Vec::with_capacity(opts.runs);
    let mut phase_samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for i in 0..=opts.runs {
        let app = spawn_bench_app(&opts.app, home.path(), primary_repo, 200 + i as u64)?;
        let ready = match app.wait_ready() {
            Ok(r) => r,
            Err(e) => {
                app.shutdown();
                return Err(format!("warm launch {i}: {e}"));
            }
        };
        if i > 0 {
            warm.push(ready.0);
            for (k, v) in ready.1 {
                phase_samples.entry(k).or_default().push(v);
            }
            if let Some(mb) = settled_mem_mb(&app.tracker, Duration::from_secs(opts.settle_max_secs)) {
                settled.push(mb);
            }
            cpu.extend(app.tracker.tree_cpu_ms());
        }
        app.shutdown();
    }
    report.record_metric("P2.warm_start_ms", MetricSummary::from_samples(warm, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P2.warm_start_ms"), None));
    if !cpu.is_empty() {
        report.record_metric("cpu.warm_start_ms", MetricSummary::from_samples(cpu, MetricUnit::Ms, MetricCategory::Cpu, None, None));
    }
    if !settled.is_empty() {
        report.record_metric("P3.idle_settled_mb", MetricSummary::from_samples(settled, MetricUnit::Mb, MetricCategory::Memory, None, None));
    }
    for (k, vals) in phase_samples {
        if let Some(m) = median(vals) {
            report.startup_phases_ms.insert(k, (m * 100.0).round() / 100.0);
        }
    }
    Ok(())
}

/// The long-lived interactive + resource session (P3, P4, P6–P12).
fn session(report: &mut EvalReport, repos: &BTreeMap<String, PathBuf>, opts: &GuiEvalOptions, sel: &Selection, primary_repo: &Path) {
    let home = match tempfile::tempdir() {
        Ok(h) => h,
        Err(e) => {
            report.record_invariant("invariant.gui.session", false, format!("session tempdir: {e}"));
            return;
        }
    };
    let app = match spawn_bench_app(&opts.app, home.path(), primary_repo, 999) {
        Ok(a) => a,
        Err(e) => {
            report.record_invariant("invariant.gui.session", false, format!("session spawn: {e}"));
            return;
        }
    };
    if let Err(e) = app.wait_ready() {
        report.record_invariant("invariant.gui.ready", false, e);
        app.shutdown();
        return;
    }
    if let Err(e) = call_ok(&app.endpoint, &BenchRequest::WaitReady { timeout_ms: 15_000 }) {
        report.record_invariant("invariant.gui.ipc", false, format!("bench IPC WaitReady failed: {e}"));
        app.shutdown();
        return;
    }
    report.record_invariant("invariant.gui.ipc", true, "bench IPC connected and ready");

    let ep = app.endpoint.clone();
    let git = || ipc_git(&ep);

    let mut p3_mem_mb = None;
    if sel.wants("idle") {
        report.run_scenario("idle", &git, |r| {
            p3_mem_mb = Some(idle(r, &app, opts)?);
            Ok(())
        });
    }

    // Every interactive scenario opens all repos, whatever `--only` says, so
    // memory and caches look the same as in an unfiltered run.
    let mut ids: BTreeMap<String, i64> = BTreeMap::new();
    if sel.wants_any(&SESSION[1..]) {
        for name in ["small", "dirty", "busy", "medium_synth", "medium", "large"] {
            let Some(p) = repos.get(name) else { continue };
            let res = call_ok(&ep, &BenchRequest::AddAndOpenRepo { path: p.to_string_lossy().into_owned() })
                .and_then(|d| d["repo_id"].as_i64().ok_or_else(|| "no repo_id in response".to_string()));
            report.record_invariant(format!("invariant.gui.open.{name}"), res.is_ok(), res.as_ref().err().cloned().unwrap_or_default());
            if let Ok(id) = res {
                ids.insert(name.to_string(), id);
            }
        }
    }

    if sel.wants("switch") {
        report.run_scenario("switch", &git, |r| switch(r, &ep, &ids));
    }
    if sel.wants("focus") {
        report.run_scenario("focus", &git, |r| focus(r, &ep, &ids));
    }
    if sel.wants("diff_ui") {
        report.run_scenario("diff_ui", &git, |r| diff_ui(r, &ep, &ids, opts));
    }
    if sel.wants("changes_ui") {
        report.run_scenario("changes_ui", &git, |r| changes_ui(r, &ep, &ids));
    }
    if sel.wants("cpu") {
        app.tracker.pin_to_fast_cores(true);
        report.run_scenario("cpu", &git, |r| cpu(r, &app, &ids));
        app.tracker.pin_to_fast_cores(false);
    }
    if sel.wants("busy") {
        report.run_scenario("busy", &git, |r| busy(r, &app, &ids));
    }
    if sel.wants("recovery") {
        report.run_scenario("recovery", &git, |r| recovery(r, &app, &ids, opts, p3_mem_mb));
    }
    if sel.wants("leak") {
        report.run_scenario("leak", &git, |r| leak(r, &app, &ids, opts));
    }

    app.shutdown();
    check_session_hygiene(report, home.path());
}

/// P3 + P12: focused idle memory/CPU/renders, then unfocused CPU. Returns P3 (MB).
fn idle(report: &mut EvalReport, app: &SpawnedApp, opts: &GuiEvalOptions) -> Result<f64, String> {
    let ep = &app.endpoint;
    call_ok(ep, &BenchRequest::ResetFrameStats)?;
    let sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    std::thread::sleep(Duration::from_secs(opts.idle_secs));
    let breakdown = app.tracker.memory_breakdown();
    let (summary, _) = sampler.finish(breakdown.clone());
    let idle_renders = call_ok(ep, &BenchRequest::GetTelemetry)?["render_count"].as_u64().unwrap_or(0);

    let p3 = summary.primary_mem_median_mb;
    report.record_metric("P3.idle_mem_mb", MetricSummary::single(p3, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P3.idle_mem_mb")));
    if cfg!(target_os = "linux") {
        report.record_metric("P3.idle_pss_mb", MetricSummary::single(p3, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P3.idle_pss_mb")));
    }
    report.record_metric("P3.idle_rss_mb", MetricSummary::single(summary.rss_median_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P3.idle_commit_mb", MetricSummary::single(summary.private_commit_median_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P12.idle_cpu_pct", MetricSummary::single(summary.cpu_pct, MetricUnit::Pct, MetricCategory::Cpu, spec_budget("P12.idle_cpu_pct")));
    report.record_metric("P12.idle_renders", MetricSummary::single(idle_renders as f64, MetricUnit::Count, MetricCategory::Cpu, None));
    report.record_metric("resource.idle_threads", MetricSummary::single(summary.peak_threads as f64, MetricUnit::Count, MetricCategory::Resource, None));
    report.record_metric(
        "resource.idle_handles_or_fds",
        MetricSummary::single(summary.peak_handles_or_fds as f64, MetricUnit::Count, MetricCategory::Resource, None),
    );
    if let Some(ref b) = breakdown {
        report.set_idle_breakdown(b);
    }
    report.resources.idle_focused = Some(summary);

    call_ok(ep, &BenchRequest::SetWindowFocus { focused: false })?;
    std::thread::sleep(Duration::from_millis(500));
    let sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    std::thread::sleep(Duration::from_secs(opts.unfocused_secs));
    let (unfocused, _) = sampler.finish(None);
    report.record_metric(
        "P12.unfocused_cpu_pct",
        MetricSummary::single(unfocused.cpu_pct, MetricUnit::Pct, MetricCategory::Cpu, spec_budget("P12.unfocused_cpu_pct")),
    );
    report.resources.idle_unfocused = Some(unfocused);
    call_ok(ep, &BenchRequest::SetWindowFocus { focused: true })?;
    Ok(p3)
}

fn id(ids: &BTreeMap<String, i64>, names: &[&str]) -> Result<i64, String> {
    names.iter().find_map(|n| ids.get(*n).copied()).ok_or_else(|| format!("none of the repos {names:?} is open"))
}

fn select(ep: &str, repo_id: i64) -> Result<serde_json::Value, String> {
    call_ok(ep, &BenchRequest::SelectRepo { repo_id, wait_status: true })
}

/// P6: repo switching latency (header + saved summary painted).
fn switch(report: &mut EvalReport, ep: &str, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    let a = id(ids, &["small"])?;
    let b = id(ids, &["busy", "medium_synth"])?;
    let mut samples = Vec::new();
    for i in 0..6usize {
        let d = select(ep, if i % 2 == 0 { a } else { b })?;
        let ms = d["header_paint_ms"].as_f64().ok_or("SelectRepo returned no header_paint_ms")?;
        if i > 0 {
            samples.push(ms);
        }
    }
    report.record_metric(
        "P6.repo_switch_header_ms",
        MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P6.repo_switch_header_ms"), None),
    );
    Ok(())
}

/// P7: end-to-end focus regain → status refresh → paint.
fn focus(report: &mut EvalReport, ep: &str, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    select(ep, id(ids, &["medium", "medium_synth", "small"])?)?;
    let mut samples = Vec::new();
    for i in 0..4usize {
        let d = call_ok(ep, &BenchRequest::FocusRefresh)?;
        let ms = d["focus_refresh_ms"].as_f64().ok_or("FocusRefresh returned no focus_refresh_ms")?;
        if i > 0 {
            samples.push(ms);
        }
    }
    report.record_metric(
        "P7.focus_refresh_ui_ms",
        MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P7.focus_refresh_ui_ms"), None),
    );
    Ok(())
}

/// P10 (UI plain + syntax diff on `small/diff5k.rs`) + P9 (unified & split diff scroll).
fn diff_ui(report: &mut EvalReport, ep: &str, ids: &BTreeMap<String, i64>, opts: &GuiEvalOptions) -> Result<(), String> {
    select(ep, id(ids, &["small"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;
    let mut plain_ms = Vec::new();
    let mut syntax_ms = Vec::new();
    let (mut lines, mut styled) = (0, 0);
    for i in 0..=opts.runs.clamp(2, 5) {
        let d = call_ok(ep, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: false, force_large: false, wait_syntax: true })?;
        lines = d["diff_lines"].as_u64().unwrap_or(0);
        styled = d["syntax_styled_lines"].as_u64().unwrap_or(0);
        if i > 0 {
            plain_ms.push(d["plain_ms"].as_f64().ok_or("OpenDiff returned no plain_ms")?);
            syntax_ms.push(d["syntax_ms"].as_f64().ok_or("OpenDiff returned no syntax_ms")?);
        }
    }
    report.record_invariant("invariant.gui.diff5k", lines == 5_001 && styled > 0, format!("lines={lines} (exp 5001), syntax_styled_lines={styled} (exp >0)"));
    report.record_metric(
        "P10.diff_plain_ui_ms.5k",
        MetricSummary::from_samples(plain_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P10.diff_plain_ui_ms.5k"), None),
    );
    report.record_metric(
        "P10.diff_syntax_ui_ms.5k",
        MetricSummary::from_samples(syntax_ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P10.diff_syntax_ui_ms.5k"), None),
    );

    let d = call_ok(ep, &BenchRequest::ScrollList { target: "diff".into(), steps: 40, step_items: 50 })?;
    record_frame_metric(report, "P9.scroll_diff_unified_p95_ms", &d)?;
    call_ok(ep, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: true, force_large: false, wait_syntax: false })?;
    let d = call_ok(ep, &BenchRequest::ScrollList { target: "diff".into(), steps: 40, step_items: 50 })?;
    record_frame_metric(report, "P9.scroll_diff_split_p95_ms", &d)
}

/// P9 (changes list scroll on the 12k-file `dirty` repo) + P11 (commit-box typing there).
fn changes_ui(report: &mut EvalReport, ep: &str, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    select(ep, id(ids, &["dirty"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;
    let d = call_ok(ep, &BenchRequest::ScrollList { target: "changes".into(), steps: 40, step_items: 100 })?;
    record_frame_metric(report, "P9.scroll_changes_dirty_p95_ms", &d)?;

    let expected = "Optimize diff painting and memory footprint";
    let d = call_ok(ep, &BenchRequest::TypeCommitBox { text: expected.into() })?;
    let final_text = d["final_text"].as_str().unwrap_or("");
    report.record_invariant("invariant.gui.typing_text", final_text == expected, format!("got len {}", final_text.len()));
    let samples = f64s(&d, "samples_ms");
    if samples.is_empty() {
        return Err("TypeCommitBox returned no samples_ms".into());
    }
    report.record_metric(
        "P11.typing_p95_ms",
        MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P11.typing_p95_ms"), None).gated_p95(),
    );
    let render = f64s(&d, "render_times_ms");
    if !render.is_empty() {
        report.record_metric("P11.typing.render_ms", MetricSummary::from_samples(render, MetricUnit::Ms, MetricCategory::Latency, None, None).gated_p95());
    }
    let allocs = f64s(&d, "allocs_per_key");
    if !allocs.is_empty() {
        report.record_metric("P11.typing.ui_allocs_per_key", MetricSummary::from_samples(allocs, MetricUnit::Count, MetricCategory::Resource, None, None));
    }
    Ok(())
}

/// What the app costs while in use, which latencies capped by the display
/// refresh hide: the work per redraw, and the CPU time of a focus regain.
fn cpu(report: &mut EvalReport, app: &SpawnedApp, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    const ROUNDS: usize = 5;
    let ep = &app.endpoint;
    let mut redraw = |key: &str, change: &str| -> Result<(), String> {
        let mut samples = Vec::with_capacity(ROUNDS);
        for _ in 0..ROUNDS {
            let r = call_ok(ep, &BenchRequest::Redraw { change: change.into(), frames: 100, paced: false })?;
            samples.extend(r["frame_ms"].as_f64());
        }
        report.record_metric(key, MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Cpu, None, None));
        Ok(())
    };

    select(ep, id(ids, &["small"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;
    call_ok(ep, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: false, force_large: false, wait_syntax: true })?;
    redraw("cpu.redraw_blink_ms", "blink")?;
    redraw("cpu.redraw_type_ms", "type")?;
    redraw("cpu.redraw_scroll_diff_ms", "diff")?;
    select(ep, id(ids, &["medium_synth", "busy"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "history".into() })?;
    redraw("cpu.redraw_scroll_history_ms", "history")?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;

    // Children (git) included, so read from the whole tree.
    let tree = || app.tracker.sample(Instant::now()).ok_or("no CPU reading for the app tree");
    select(ep, id(ids, &["small"])?)?;
    let (mut cpu_ms, mut procs) = (Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        const REFRESHES: usize = 5;
        let s0 = tree()?;
        for _ in 0..REFRESHES {
            call_ok(ep, &BenchRequest::FocusRefresh)?;
            // The open diff is reloaded after the status.
            std::thread::sleep(Duration::from_millis(400));
        }
        let s1 = tree()?;
        cpu_ms.push((s1.cpu_time_secs - s0.cpu_time_secs) * 1000.0 / REFRESHES as f64);
        procs.push((s1.total_processes_spawned - s0.total_processes_spawned) as f64 / REFRESHES as f64);
    }
    report.record_metric("cpu.focus_refresh_ms", MetricSummary::from_samples(cpu_ms, MetricUnit::Ms, MetricCategory::Cpu, None, None));
    if cfg!(windows) {
        report.record_metric("cpu.focus_refresh_processes", MetricSummary::from_samples(procs, MetricUnit::Count, MetricCategory::Cpu, None, None));
    }
    Ok(())
}

/// P4 busy session + P8 history UI + P9 history scroll.
fn busy(report: &mut EvalReport, app: &SpawnedApp, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    let sampler = BackgroundSampler::start(app.tracker.clone(), Duration::from_millis(250));
    let res = busy_steps(report, &app.endpoint, ids);
    let breakdown = app.tracker.memory_breakdown();
    let (summary, _) = sampler.finish(breakdown.clone());
    report.record_metric(
        "P4.busy_peak_mem_mb",
        MetricSummary::single(summary.primary_mem_peak_mb, MetricUnit::Mb, MetricCategory::Memory, spec_budget("P4.busy_peak_mem_mb")),
    );
    report.record_metric("P4.busy_commit_peak_mb", MetricSummary::single(summary.private_commit_peak_mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P4.busy_cpu_secs", MetricSummary::single(summary.cpu_secs, MetricUnit::Count, MetricCategory::Cpu, None));
    report.record_metric("resource.busy_threads", MetricSummary::single(summary.peak_threads as f64, MetricUnit::Count, MetricCategory::Resource, None));
    report.record_metric(
        "resource.busy_handles_or_fds",
        MetricSummary::single(summary.peak_handles_or_fds as f64, MetricUnit::Count, MetricCategory::Resource, None),
    );
    if let Some(ref b) = breakdown {
        report.set_busy_breakdown(b);
    }
    report.resources.busy_session = Some(summary);
    res
}

fn busy_steps(report: &mut EvalReport, ep: &str, ids: &BTreeMap<String, i64>) -> Result<(), String> {
    select(ep, id(ids, &["large", "medium_synth", "busy"])?)?;
    let d = call_ok(ep, &BenchRequest::SelectTab { tab: "history".into() })?;
    let ms = d["tab_ms"].as_f64().ok_or("SelectTab returned no tab_ms")?;
    report.record_metric(
        "P8.history_ui_first_page_ms",
        MetricSummary::single(ms, MetricUnit::Ms, MetricCategory::Latency, spec_budget("P8.history_ui_first_page_ms")),
    );
    let deep_page = if ids.contains_key("large") { 100 } else { 9 };
    call_ok(ep, &BenchRequest::LoadHistoryPage { page: deep_page })?;
    let d = call_ok(ep, &BenchRequest::ScrollList { target: "history".into(), steps: 40, step_items: 40 })?;
    record_frame_metric(report, "P9.scroll_history_p95_ms", &d)?;
    call_ok(ep, &BenchRequest::SearchHistory { query: "commit".into() })?;

    select(ep, id(ids, &["busy"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;
    let d = call_ok(ep, &BenchRequest::OpenDiff { path: "diff20k.rs".into(), split: false, force_large: true, wait_syntax: false })?;
    let lines = d["diff_lines"].as_u64().unwrap_or(0);
    report.record_invariant("invariant.gui.diff20k", lines == 20_001, format!("expected 20001 lines, got {lines}"));
    call_ok(ep, &BenchRequest::ScrollList { target: "diff".into(), steps: 30, step_items: 200 })?;
    for i in 0..20usize {
        let tab = ["changes", "history", "prs"][i % 3];
        call_ok(ep, &BenchRequest::SelectTab { tab: tab.into() })?;
    }
    Ok(())
}

/// P4 recovery after closing the heavy diff. Samples every 500 ms and stops
/// once memory is stable (four readings within 0.5 MB) and within the P4
/// budget of idle P3, or after `recovery_max_secs`.
fn recovery(report: &mut EvalReport, app: &SpawnedApp, ids: &BTreeMap<String, i64>, opts: &GuiEvalOptions, p3: Option<f64>) -> Result<(), String> {
    let p3 = p3.ok_or("recovery needs the idle scenario's P3 reading")?;
    let ep = &app.endpoint;
    call_ok(ep, &BenchRequest::CloseDiff)?;
    select(ep, id(ids, &["small"])?)?;
    call_ok(ep, &BenchRequest::SelectTab { tab: "changes".into() })?;
    call_ok(ep, &BenchRequest::CloseDiff)?;

    let budget = spec_budget("P4.recovery_delta_over_p3_mb").unwrap_or(20.0);
    let max = Duration::from_secs(opts.recovery_max_secs);
    let t0 = Instant::now();
    let mut points: Vec<(f64, f64)> = Vec::new();
    let mut settled = false;
    loop {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(s) = app.tracker.sample(t0) {
            points.push((t0.elapsed().as_secs_f64(), s.primary_mem_kb as f64 / 1024.0));
        }
        if points.len() >= 4 && t0.elapsed() >= Duration::from_secs(2) {
            let last = &points[points.len() - 4..];
            let (lo, hi) = last.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, v)| (lo.min(v), hi.max(v)));
            if hi - lo <= 0.5 && last[3].1 - p3 <= budget {
                settled = true;
                break;
            }
        }
        if t0.elapsed() >= max {
            break;
        }
    }
    let &(secs, mb) = points.last().ok_or("no memory samples during recovery")?;
    report.record_metric("P4.recovery_mem_mb", MetricSummary::single(mb, MetricUnit::Mb, MetricCategory::Memory, None));
    report.record_metric("P4.recovery_delta_over_p3_mb", MetricSummary::single((mb - p3).max(0.0), MetricUnit::Mb, MetricCategory::Memory, Some(budget)));
    // A settle time only means something if memory actually settled.
    if settled {
        report.record_metric("P4.recovery_settle_ms", MetricSummary::single(secs * 1000.0, MetricUnit::Ms, MetricCategory::Latency, None));
    } else {
        report.notes.push(format!("recovery: memory not stable within budget after {:.0} s; P4 values are the last reading", secs));
    }
    report.resources.recovery_after_close_mb = Some(points);
    Ok(())
}

/// Multi-cycle leak slope (`small` <-> `dirty` + open/close diff).
fn leak(report: &mut EvalReport, app: &SpawnedApp, ids: &BTreeMap<String, i64>, opts: &GuiEvalOptions) -> Result<(), String> {
    if opts.leak_cycles < 3 {
        return Ok(());
    }
    let ep = &app.endpoint;
    let (small, dirty) = (id(ids, &["small"])?, id(ids, &["dirty"])?);
    let mut mems = Vec::with_capacity(opts.leak_cycles);
    let t0 = Instant::now();
    for _ in 0..opts.leak_cycles {
        select(ep, dirty)?;
        select(ep, small)?;
        call_ok(ep, &BenchRequest::OpenDiff { path: "diff5k.rs".into(), split: false, force_large: false, wait_syntax: false })?;
        call_ok(ep, &BenchRequest::CloseDiff)?;
        std::thread::sleep(Duration::from_millis(200));
        if let Some(s) = app.tracker.sample(t0) {
            mems.push(s.primary_mem_kb as f64 / 1024.0);
        }
    }
    if mems.len() < 3 {
        return Err("too few memory samples for the leak slope".into());
    }
    let slope = sys::linear_slope(&mems);
    report.record_metric(
        "P4.leak_slope_mb_per_cycle",
        MetricSummary::single(slope.max(0.0), MetricUnit::MbPerCycle, MetricCategory::Memory, spec_budget("P4.leak_slope_mb_per_cycle")),
    );
    report.resources.leak_cycle_mem_mb = Some(mems);
    report.resources.leak_slope_mb_per_cycle = Some(slope);
    Ok(())
}

/// Records a scroll run: frame time to the next presented frame (vsync-bound,
/// gated on p95), dropped frames, `AppView::render` CPU time (what code
/// changes move), and UI-thread allocations per frame.
fn record_frame_metric(report: &mut EvalReport, key: &str, data: &serde_json::Value) -> Result<(), String> {
    let frames = drop_first(f64s(data, "frame_times_ms"));
    if frames.is_empty() {
        return Err(format!("{key}: ScrollList returned no frame_times_ms"));
    }
    let base = key.trim_end_matches("_p95_ms");
    let dropped_pct = frames.iter().filter(|&&f| f > DROPPED_FRAME_MS).count() as f64 / frames.len() as f64 * 100.0;
    report.record_metric(key, MetricSummary::from_samples(frames, MetricUnit::Ms, MetricCategory::Latency, spec_budget(key), None).gated_p95());
    report.record_metric(format!("{base}.dropped_pct"), MetricSummary::single(dropped_pct, MetricUnit::Pct, MetricCategory::Latency, None));
    let render = drop_first(f64s(data, "render_times_ms"));
    if !render.is_empty() {
        report.record_metric(format!("{base}.render_ms"), MetricSummary::from_samples(render, MetricUnit::Ms, MetricCategory::Latency, None, None).gated_p95());
    }
    let allocs = drop_first(f64s(data, "allocs_per_frame"));
    if !allocs.is_empty() {
        report
            .record_metric(format!("{base}.ui_allocs_per_frame"), MetricSummary::from_samples(allocs, MetricUnit::Count, MetricCategory::Resource, None, None));
    }
    Ok(())
}

fn measure_binary_sizes(report: &mut EvalReport, app: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(app).map_err(|e| format!("{}: {e}", app.display()))?;
    let mb = meta.len() as f64 / (1024.0 * 1024.0);
    report.record_metric("P13.binary_mb", MetricSummary::single(mb, MetricUnit::Mb, MetricCategory::Size, spec_budget("P13.binary_mb")));
    if let Ok(rd) = std::fs::read_dir("target/debian") {
        if let Some(deb) = rd.flatten().find(|e| e.path().extension().is_some_and(|x| x == "deb")) {
            if let Ok(meta) = deb.metadata() {
                let mb = meta.len() as f64 / (1024.0 * 1024.0);
                report.record_metric("P13.deb_mb", MetricSummary::single(mb, MetricUnit::Mb, MetricCategory::Size, spec_budget("P13.deb_mb")));
            }
        }
    }
    Ok(())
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
