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

use crate::alloc::{AllocStats, measure_alloc};
use crate::report::EvalReport;
use crate::scenarios::Selection;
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

/// In-process `git` counters (this harness links `gh-rustop-git` with `bench`).
fn git_counters() -> Option<(u64, f64)> {
    Some(gh_rustop_git::runner::bench_counters::snapshot())
}

/// One warmup, `runs` timed samples, then one extra run under the counting
/// allocator. The allocation run isn't a timing sample, so counter overhead
/// never biases the timings. `once` returns `(elapsed_ms, value)`.
fn sample<T>(runs: usize, mut once: impl FnMut() -> Result<(f64, T), String>) -> Result<(Vec<f64>, T, AllocStats), String> {
    once()?;
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        samples.push(once()?.0);
    }
    let (res, alloc) = measure_alloc(&mut once);
    let (_, value) = res?;
    Ok((samples, value, alloc))
}

fn latency(samples: Vec<f64>, budget: Option<f64>, alloc: Option<AllocStats>) -> MetricSummary {
    MetricSummary::from_samples(samples, MetricUnit::Ms, MetricCategory::Latency, budget, alloc)
}

pub fn run_all(report: &mut EvalReport, repos: &BTreeMap<String, PathBuf>, runs: usize, sel: &Selection) {
    if !sel.wants_any(crate::scenarios::MICRO) {
        return;
    }
    let rt = runtime();
    let Some(runner) = GitRunner::find(None) else {
        report.record_invariant("git_available", false, "git binary not found");
        return;
    };

    // P7 (git layer): status across every repo, plus the bare `git status`
    // floor so the parse/pipeline overhead above Git is visible.
    if sel.wants("status") {
        report.run_scenario("status", &git_counters, |report| {
            for (name, path) in repos {
                let (samples, files, alloc) = sample(runs, || {
                    let t = Instant::now();
                    let st = rt.block_on(gh_rustop_git::status::status(&runner, path)).map_err(|e| format!("status {name}: {e}"))?;
                    Ok((ms(t.elapsed()), st.files.len()))
                })?;
                report.record_metric(format!("P7.status_ms.{name}"), latency(samples, spec_budget(&format!("P7.status_ms.{name}")), Some(alloc)));
                match name.as_str() {
                    "dirty" => report.record_invariant("invariant.status.dirty_files", files == 12_000, format!("expected 12000, got {files}")),
                    "conflict" => report.record_invariant("invariant.status.conflict_files", files == 200, format!("expected 200, got {files}")),
                    "small" => report.record_invariant("invariant.status.small_files", files == 1, format!("expected 1, got {files}")),
                    _ => {}
                }
                let (floor, _, _) = sample(runs, || {
                    let t = Instant::now();
                    rt.block_on(
                        runner
                            .cmd(path)
                            .env("GIT_OPTIONAL_LOCKS", "0")
                            .args(["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all", "--ignore-submodules=none"])
                            .run(),
                    )
                    .map_err(|e| format!("git status {name}: {e}"))?;
                    Ok((ms(t.elapsed()), ()))
                })?;
                report.record_metric(format!("micro.status_git_only_ms.{name}"), latency(floor, None, None));
            }
            Ok(())
        });
    }

    // P8 (git layer): history first page (500 commits) & multi-page walk.
    if sel.wants("history") {
        report.run_scenario("history", &git_counters, |report| {
            for (name, path) in repos {
                if name == "conflict" {
                    continue;
                }
                let (paths, oid) = head_oid(path).map_err(|e| format!("history {name}: {e}"))?;
                let (samples, rows, alloc) = sample(runs, || {
                    let t = Instant::now();
                    let walk = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
                    let page = walk.page(0).map_err(|e| e.to_string())?;
                    Ok((ms(t.elapsed()), page.rows.len()))
                })?;
                report.record_metric(
                    format!("P8.history_first_page_ms.{name}"),
                    latency(samples, spec_budget(&format!("P8.history_first_page_ms.{name}")), Some(alloc)),
                );
                if matches!(name.as_str(), "small" | "medium_synth" | "medium" | "large") {
                    report.record_invariant(format!("invariant.history_page0.{name}"), rows == 500, format!("expected 500 rows, got {rows}"));
                }
                if matches!(name.as_str(), "medium_synth" | "medium" | "large") {
                    let (samples, total, alloc) = sample(runs.min(5), || {
                        let t = Instant::now();
                        let walk = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
                        let mut count = 0usize;
                        for p in 0..10 {
                            let page = walk.page(p).map_err(|e| e.to_string())?;
                            count += page.rows.len();
                            if page.rows.is_empty() {
                                break;
                            }
                        }
                        Ok((ms(t.elapsed()), count))
                    })?;
                    report.record_metric(format!("micro.history_10pages_ms.{name}"), latency(samples, None, Some(alloc)));
                    report.record_invariant(format!("invariant.history_10pages.{name}"), total == 5_000, format!("expected 5000 rows, got {total}"));
                }
            }
            Ok(())
        });
    }

    // P10 (git layer): 5k plain diff, 20k plain diff, and word_diff hotspot.
    if sel.wants("diff") {
        report.run_scenario("diff", &git_counters, |report| {
            if let Some(small) = repos.get("small") {
                let (samples, lines, alloc) = bench_diff(&rt, &runner, small, "diff5k.rs", false, runs)?;
                report.record_metric("P10.diff_plain_ms.5k", latency(samples, spec_budget("P10.diff_plain_ms.5k"), Some(alloc)));
                report.record_metric("P10.diff_lines.5k", MetricSummary::single(lines as f64, MetricUnit::Count, MetricCategory::Resource, None));
                report.record_invariant("invariant.diff5k.lines", lines == 5_001, format!("expected 5001 lines, got {lines}"));
                let (samples, pairs, alloc) = bench_word_diff(&rt, &runner, small, "diff5k.rs", runs)?;
                report.record_metric("micro.word_diff_500pairs_ms", latency(samples, None, Some(alloc)));
                report.record_invariant("invariant.word_diff.pairs", pairs >= 500, format!("expected >=500 pairs, got {pairs}"));
            }
            if let Some(busy) = repos.get("busy") {
                let (samples, lines, alloc) = bench_diff(&rt, &runner, busy, "diff20k.rs", true, runs.min(5))?;
                report.record_metric("micro.diff_plain_ms.20k", latency(samples, None, Some(alloc)));
                report.record_invariant("invariant.diff20k.lines", lines == 20_001, format!("expected 20001 lines, got {lines}"));
            }
            Ok(())
        });
    }

    // Refs & labels read speed (`gix`).
    if sel.wants("refs") {
        report.run_scenario("refs", &git_counters, |report| {
            for name in ["small", "medium_synth", "medium", "large"] {
                let Some(path) = repos.get(name) else { continue };
                let paths = repo::open(path).map_err(|e| format!("refs {name}: {e}"))?;
                let (samples, (), alloc) = sample(runs, || {
                    let t = Instant::now();
                    let _ = std::hint::black_box(gh_rustop_git::refs::head(&paths));
                    let _ = std::hint::black_box(gh_rustop_git::refs::branches(&paths));
                    let _ = std::hint::black_box(gh_rustop_git::refs::remotes(&paths));
                    let _ = std::hint::black_box(gh_rustop_git::refs::ref_labels(&paths));
                    Ok((ms(t.elapsed()), ()))
                })?;
                report.record_metric(format!("micro.refs_read_ms.{name}"), latency(samples, None, Some(alloc)));
            }
            Ok(())
        });
    }

    // Headless `Controller` + SQLite `Store` end-to-end state pipeline & snapshot clone cost.
    if sel.wants("state") {
        if let (Some(small), Some(dirty)) = (repos.get("small"), repos.get("dirty")) {
            report.run_scenario("state", &git_counters, |report| {
                let (open_small, open_dirty, snap_clone_us) = bench_controller_headless(&rt, small, dirty, runs.min(5))?;
                report.record_metric("micro.state_open_ready_ms.small", open_small);
                report.record_metric("micro.state_open_ready_ms.dirty", open_dirty);
                report.record_metric("micro.state_snapshot_clone_us.dirty", snap_clone_us);
                Ok(())
            });
        }
    }
}

fn head_oid(path: &Path) -> Result<(gh_rustop_git::repo::RepoPaths, gh_rustop_git::ObjectId), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?;
    let oid = head.oid().ok_or("no commits")?.to_string();
    let oid = gh_rustop_git::ObjectId::from_hex(oid.as_bytes()).map_err(|e| e.to_string())?;
    Ok((paths, oid))
}

fn bench_diff(
    rt: &tokio::runtime::Runtime,
    runner: &GitRunner,
    path: &Path,
    file: &str,
    force_large: bool,
    runs: usize,
) -> Result<(Vec<f64>, usize, AllocStats), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?.oid().map(String::from);
    let opts = DiffOptions { force_large, ..Default::default() };
    sample(runs, || {
        let t = Instant::now();
        let d = rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, opts)).map_err(|e| format!("diff {file}: {e}"))?;
        let dt = ms(t.elapsed());
        Ok((dt, d.text().map(|t| t.lines.len()).unwrap_or(0)))
    })
}

fn bench_word_diff(rt: &tokio::runtime::Runtime, runner: &GitRunner, path: &Path, file: &str, runs: usize) -> Result<(Vec<f64>, usize, AllocStats), String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?.oid().map(String::from);
    let diff = rt.block_on(working_tree_diff(runner, path, head.as_deref(), file, None, false, DiffOptions::default())).map_err(|e| e.to_string())?;
    let text = diff.text().ok_or("no text diff")?;
    let dels: Vec<String> = (0..text.lines.len()).filter(|&i| text.lines[i].kind == LineKind::Delete).map(|i| text.line_str(i).into_owned()).collect();
    let adds: Vec<String> = (0..text.lines.len()).filter(|&i| text.lines[i].kind == LineKind::Add).map(|i| text.line_str(i).into_owned()).collect();
    let pairs: Vec<(&str, &str)> = dels.iter().zip(adds.iter()).take(500).map(|(a, b)| (a.as_str(), b.as_str())).collect();
    sample(runs, || {
        let t = Instant::now();
        let mut acc = 0usize;
        for &(a, b) in &pairs {
            let (l, r) = word_diff(a, b);
            acc += l.len() + r.len();
        }
        std::hint::black_box(acc);
        Ok((ms(t.elapsed()), pairs.len()))
    })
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
        latency(open_small_ms, None, None),
        latency(open_dirty_ms, None, None),
        MetricSummary::from_samples(snap_clone_us, MetricUnit::Us, MetricCategory::Latency, None, None),
    ))
}
