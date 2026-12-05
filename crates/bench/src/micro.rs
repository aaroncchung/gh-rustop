//! Tier 1: Fast, deterministic headless microbenchmarks (`git` + `state` + `store`)
//! with exact allocation tracking (`CountingAlloc`) and correctness invariants.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_git::diff::{DiffOptions, LineKind, word_diff, working_tree_diff};
use gh_rustop_git::history::HistoryWalk;
use gh_rustop_git::{GitRunner, repo};
use gh_rustop_platform::dirs::AppDirs;
use gh_rustop_state::{Action, Controller, ControllerConfig};
use gh_rustop_store::Settings;

use crate::alloc::measure_alloc;
use crate::report::EvalReport;
use crate::stats::{MetricCategory, MetricSummary, MetricUnit, spec_budget};

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000_000.0
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime")
}

pub fn run_all(report: &mut EvalReport, repos: &BTreeMap<String, PathBuf>, runs: usize) {
    let rt = runtime();
    let Some(runner) = GitRunner::find(None) else {
        report.record_invariant("git_available", false, "git binary not found");
        return;
    };

    // 1. P7 (git layer): status across every fixture repo.
    for (name, path) in repos {
        match bench_status(&rt, &runner, path, runs) {
            Ok((summary, file_count)) => {
                let key = format!("P7.status_ms.{name}");
                report.record_metric(key, summary);
                match name.as_str() {
                    "dirty" => report.record_invariant("invariant.status.dirty_files", file_count == 12_000, format!("expected 12000, got {file_count}")),
                    "conflict" => report.record_invariant("invariant.status.conflict_files", file_count == 200, format!("expected 200, got {file_count}")),
                    "small" => report.record_invariant("invariant.status.small_files", file_count == 1, format!("expected 1, got {file_count}")),
                    _ => {}
                }
            }
            Err(e) => report.notes.push(format!("status {name}: {e}")),
        }
    }

    // 2. P8 (git layer): history first page (500 commits) & multi-page walk.
    for (name, path) in repos {
        if name == "conflict" {
            continue;
        }
        match bench_history_first_page(path, runs) {
            Ok((summary, rows)) => {
                let key = format!("P8.history_first_page_ms.{name}");
                report.record_metric(key, summary);
                if matches!(name.as_str(), "small" | "medium_synth" | "medium" | "large") {
                    report.record_invariant(format!("invariant.history_page0.{name}"), rows == 500, format!("expected 500 rows, got {rows}"));
                }
            }
            Err(e) => report.notes.push(format!("history {name}: {e}")),
        }
        if matches!(name.as_str(), "medium_synth" | "medium" | "large") {
            match bench_history_walk_pages(path, 10, runs.min(5)) {
                Ok((summary, total_rows)) => {
                    report.record_metric(format!("micro.history_10pages_ms.{name}"), summary);
                    report.record_invariant(format!("invariant.history_10pages.{name}"), total_rows == 5_000, format!("expected 5000 rows, got {total_rows}"));
                }
                Err(e) => report.notes.push(format!("history 10p {name}: {e}")),
            }
        }
    }

    // 3. P10 (git layer): 5k plain diff, 20k plain diff, and word_diff hotspot.
    if let Some(small) = repos.get("small") {
        match bench_diff(&rt, &runner, small, "diff5k.rs", false, runs) {
            Ok((summary, lines)) => {
                report.record_metric("P10.diff_plain_ms.5k", summary);
                report.record_metric("P10.diff_lines.5k", MetricSummary::single(lines as f64, MetricUnit::Count, MetricCategory::Resource, None));
                report.record_invariant("invariant.diff5k.lines", lines == 5_001, format!("expected 5001 lines, got {lines}"));
            }
            Err(e) => report.notes.push(format!("diff 5k: {e}")),
        }
        match bench_word_diff(&rt, &runner, small, "diff5k.rs", runs) {
            Ok((summary, pairs)) => {
                report.record_metric("micro.word_diff_500pairs_ms", summary);
                report.record_invariant("invariant.word_diff.pairs", pairs >= 500, format!("expected >=500 pairs, got {pairs}"));
            }
            Err(e) => report.notes.push(format!("word_diff: {e}")),
        }
    }
    if let Some(busy) = repos.get("busy") {
        match bench_diff(&rt, &runner, busy, "diff20k.rs", true, runs.min(5)) {
            Ok((summary, lines)) => {
                report.record_metric("micro.diff_plain_ms.20k", summary);
                report.record_invariant("invariant.diff20k.lines", lines == 20_001, format!("expected 20001 lines, got {lines}"));
            }
            Err(e) => report.notes.push(format!("diff 20k: {e}")),
        }
    }

    // 4. Refs & labels read speed (`gix`).
    for name in ["small", "medium_synth", "medium", "large"] {
        if let Some(path) = repos.get(name) {
            match bench_refs(path, runs) {
                Ok(summary) => report.record_metric(format!("micro.refs_read_ms.{name}"), summary),
                Err(e) => report.notes.push(format!("refs {name}: {e}")),
            }
        }
    }

    // 5. Headless `Controller` + SQLite `Store` end-to-end state pipeline & snapshot clone cost.
    if let (Some(small), Some(dirty)) = (repos.get("small"), repos.get("dirty")) {
        match bench_controller_headless(&rt, small, dirty, runs.min(5)) {
            Ok((open_small, open_dirty, snap_clone_us)) => {
                report.record_metric("micro.state_open_ready_ms.small", open_small);
                report.record_metric("micro.state_open_ready_ms.dirty", open_dirty);
                report.record_metric("micro.state_snapshot_clone_us.dirty", snap_clone_us);
            }
            Err(e) => report.notes.push(format!("controller headless: {e}")),
        }
    }
}

fn bench_status(rt: &tokio::runtime::Runtime, runner: &GitRunner, path: &Path, runs: usize) -> Result<(MetricSummary, usize), String> {
    // 1 warmup run (OS dentry/stat cache).
    let warm = rt.block_on(gh_rustop_git::status::status(runner, path)).map_err(|e| e.to_string())?;
    let expected = warm.files.len();
    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    for i in 0..runs {
        if i == runs - 1 {
            let (res, a) = measure_alloc(|| {
                let t = Instant::now();
                let st = rt.block_on(gh_rustop_git::status::status(runner, path));
                (st, ms(t.elapsed()))
            });
            let _ = res.0.map_err(|e| e.to_string())?;
            samples.push(res.1);
            alloc = Some(a);
        } else {
            let t = Instant::now();
            rt.block_on(gh_rustop_git::status::status(runner, path)).map_err(|e| e.to_string())?;
            samples.push(ms(t.elapsed()));
        }
    }
    let key_budget = path.file_name().and_then(|n| n.to_str()).and_then(|n| spec_budget(&format!("P7.status_ms.{n}")));
    Ok((MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, key_budget, alloc), expected))
}

fn bench_history_first_page(path: &Path, runs: usize) -> Result<(MetricSummary, usize), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?;
    let oid = head.oid().ok_or("no commits")?.to_string();
    let oid = gh_rustop_git::ObjectId::from_hex(oid.as_bytes()).map_err(|e| e.to_string())?;

    // Warmup.
    let w = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
    let wp = w.page(0).map_err(|e| e.to_string())?;
    let rows = wp.rows.len();

    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    for i in 0..runs {
        if i == runs - 1 {
            let (res, a) = measure_alloc(|| {
                let t = Instant::now();
                let walk = HistoryWalk::start(&paths, vec![oid])?;
                let page = walk.page(0)?;
                Ok::<_, gh_rustop_git::errors::GitError>((ms(t.elapsed()), page.rows.len()))
            });
            let (dt, _) = res.map_err(|e| e.to_string())?;
            samples.push(dt);
            alloc = Some(a);
        } else {
            let t = Instant::now();
            let walk = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
            let _ = walk.page(0).map_err(|e| e.to_string())?;
            samples.push(ms(t.elapsed()));
        }
    }
    let budget = path.file_name().and_then(|n| n.to_str()).and_then(|n| spec_budget(&format!("P8.history_first_page_ms.{n}")));
    Ok((MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, budget, alloc), rows))
}

fn bench_history_walk_pages(path: &Path, pages: usize, runs: usize) -> Result<(MetricSummary, usize), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?;
    let oid = head.oid().ok_or("no commits")?.to_string();
    let oid = gh_rustop_git::ObjectId::from_hex(oid.as_bytes()).map_err(|e| e.to_string())?;

    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    let mut total_rows = 0usize;
    for i in 0..=runs {
        let run_once = || -> Result<(f64, usize), String> {
            let t = Instant::now();
            let walk = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
            let mut count = 0usize;
            for p in 0..pages {
                let page = walk.page(p).map_err(|e| e.to_string())?;
                count += page.rows.len();
                if page.rows.is_empty() {
                    break;
                }
            }
            Ok((ms(t.elapsed()), count))
        };
        if i == 0 {
            let (_, c) = run_once()?;
            total_rows = c;
        } else if i == runs {
            let (res, a) = measure_alloc(run_once);
            let (dt, c) = res?;
            total_rows = c;
            samples.push(dt);
            alloc = Some(a);
        } else {
            let (dt, _) = run_once()?;
            samples.push(dt);
        }
    }
    Ok((MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, None, alloc), total_rows))
}

fn bench_diff(
    rt: &tokio::runtime::Runtime,
    runner: &GitRunner,
    path: &Path,
    file: &str,
    force_large: bool,
    runs: usize,
) -> Result<(MetricSummary, usize), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?.oid().map(String::from);
    let opts = DiffOptions { force_large, ..Default::default() };

    let warm = rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, opts)).map_err(|e| e.to_string())?;
    let lines = warm.text().map(|t| t.lines.len()).unwrap_or(0);

    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    for i in 0..runs {
        if i == runs - 1 {
            let (res, a) = measure_alloc(|| {
                let t = Instant::now();
                let d = rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, opts));
                (d, ms(t.elapsed()))
            });
            let _ = res.0.map_err(|e| e.to_string())?;
            samples.push(res.1);
            alloc = Some(a);
        } else {
            let t = Instant::now();
            rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, opts)).map_err(|e| e.to_string())?;
            samples.push(ms(t.elapsed()));
        }
    }
    let budget = if file == "diff5k.rs" { spec_budget("P10.diff_plain_ms.5k") } else { None };
    Ok((MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, budget, alloc), lines))
}

fn bench_word_diff(rt: &tokio::runtime::Runtime, runner: &GitRunner, path: &Path, file: &str, runs: usize) -> Result<(MetricSummary, usize), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?.oid().map(String::from);
    let diff = rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, DiffOptions::default())).map_err(|e| e.to_string())?;
    let text = diff.text().ok_or("no text diff")?;
    let dels: Vec<String> = (0..text.lines.len()).filter(|&i| text.lines[i].kind == LineKind::Delete).map(|i| text.line_str(i).into_owned()).collect();
    let adds: Vec<String> = (0..text.lines.len()).filter(|&i| text.lines[i].kind == LineKind::Add).map(|i| text.line_str(i).into_owned()).collect();
    let pairs: Vec<(&str, &str)> = dels.iter().zip(adds.iter()).take(500).map(|(a, b)| (a.as_str(), b.as_str())).collect();

    // Warmup.
    let mut checksum = 0usize;
    for &(a, b) in &pairs {
        let (l, r) = word_diff(a, b);
        checksum += l.len() + r.len();
    }
    std::hint::black_box(checksum);

    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    for i in 0..runs {
        if i == runs - 1 {
            let (dt, a) = measure_alloc(|| {
                let t = Instant::now();
                let mut acc = 0usize;
                for &(a, b) in &pairs {
                    let (l, r) = word_diff(a, b);
                    acc += l.len() + r.len();
                }
                std::hint::black_box(acc);
                ms(t.elapsed())
            });
            samples.push(dt);
            alloc = Some(a);
        } else {
            let t = Instant::now();
            let mut acc = 0usize;
            for &(a, b) in &pairs {
                let (l, r) = word_diff(a, b);
                acc += l.len() + r.len();
            }
            std::hint::black_box(acc);
            samples.push(ms(t.elapsed()));
        }
    }
    Ok((MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, None, alloc), pairs.len()))
}

fn bench_refs(path: &Path, runs: usize) -> Result<MetricSummary, String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let _ = gh_rustop_git::refs::branches(&paths);
    let mut samples = Vec::with_capacity(runs);
    let mut alloc = None;
    for i in 0..runs {
        let once = || {
            let t = Instant::now();
            let _ = std::hint::black_box(gh_rustop_git::refs::head(&paths));
            let _ = std::hint::black_box(gh_rustop_git::refs::branches(&paths));
            let _ = std::hint::black_box(gh_rustop_git::refs::remotes(&paths));
            let _ = std::hint::black_box(gh_rustop_git::refs::ref_labels(&paths));
            ms(t.elapsed())
        };
        if i == runs - 1 {
            let (dt, a) = measure_alloc(once);
            samples.push(dt);
            alloc = Some(a);
        } else {
            samples.push(once());
        }
    }
    Ok(MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, None, alloc))
}

fn bench_controller_headless(
    rt: &tokio::runtime::Runtime,
    small: &Path,
    dirty: &Path,
    runs: usize,
) -> Result<(MetricSummary, MetricSummary, MetricSummary), String> {
    let mut open_small_ms = Vec::with_capacity(runs);
    let mut open_dirty_ms = Vec::with_capacity(runs);
    let mut snap_clone_us = Vec::with_capacity(runs);

    for i in 0..=runs {
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dirs = AppDirs { config: tmp.path().join("config"), data: tmp.path().join("data"), cache: tmp.path().join("cache") };
        let cfg = ControllerConfig {
            dirs,
            exe: PathBuf::from("gh-rustop"),
            settings: Settings::default(),
            settings_error: None,
            in_memory_db: false,
            git_env: Vec::new(),
            helpers: false,
            os_integration: false,
        };
        let ctrl = Controller::start_on(rt.handle().clone(), cfg, Arc::new(|| {}));
        ctrl.send(Action::Startup);
        let ready = rt.block_on(ctrl.wait_for(Duration::from_secs(10), |s| s.ready));
        if !ready {
            return Err("controller did not become ready".into());
        }

        let t_small = Instant::now();
        ctrl.send(Action::AddLocalRepo(small.to_path_buf()));
        let ok_s = rt.block_on(ctrl.wait_for(Duration::from_secs(30), |s| s.repo.as_ref().is_some_and(|r| r.status_loaded)));
        if !ok_s {
            return Err("controller timed out opening small".into());
        }
        let dt_small = ms(t_small.elapsed());

        let t_dirty = Instant::now();
        ctrl.send(Action::AddLocalRepo(dirty.to_path_buf()));
        let ok_d = rt.block_on(ctrl.wait_for(Duration::from_secs(60), |s| s.repo.as_ref().is_some_and(|r| r.status_loaded && r.status.files.len() == 12_000)));
        if !ok_d {
            return Err("controller timed out opening dirty".into());
        }
        let dt_dirty = ms(t_dirty.elapsed());

        // Measure `AppState` clone cost under 12,000 changed files (100 iterations).
        let snap = ctrl.snapshot();
        let t_clone = Instant::now();
        for _ in 0..100 {
            let cloned = (*snap).clone();
            std::hint::black_box(cloned);
        }
        let dt_clone = us(t_clone.elapsed()) / 100.0;

        if i > 0 {
            open_small_ms.push(dt_small);
            open_dirty_ms.push(dt_dirty);
            snap_clone_us.push(dt_clone);
        }
    }

    Ok((
        MetricSummary::from_samples(open_small_ms, MetricUnit::Ms, MetricCategory::Latency, None, None),
        MetricSummary::from_samples(open_dirty_ms, MetricUnit::Ms, MetricCategory::Latency, None, None),
        MetricSummary::from_samples(snap_clone_us, MetricUnit::Us, MetricCategory::Latency, None, None),
    ))
}
