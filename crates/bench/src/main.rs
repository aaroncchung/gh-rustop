//! `gh-rustop-bench`: Cross-OS (Ubuntu + Windows) performance & resource eval (§3).
//!
//! Usually invoked via `cargo xtask eval`, `cargo xtask eval-compare`,
//! `cargo xtask eval-merge`, `cargo xtask eval-gate`, or `cargo xtask bench`.
//!
//! ```text
//! gh-rustop-bench fixtures [--dir bench/fixtures/repos]
//! gh-rustop-bench run [--tier micro|gui|full] [--quick] [--runs N]
//!                     [--profile bench-fast|release] [--app <path>]
//!                     [--repo <name>=<path>]... [--dir bench] [--only <scenario,...>]
//!                     [--out <report.json>] [--save-baseline] [--json] [--strict]
//! gh-rustop-bench compare <base.json> <cand.json> [--min-pct 3.0] [--max-regression-pct 5.0] [--memory-only] [--json]
//! gh-rustop-bench ab --base-app <exe> --cand-app <exe> [--base-harness <exe>] [--rounds 3]
//!                    [--tier micro|gui|full] [--only ...] [--runs N] [--repo n=p]... [--out-dir <dir>]
//!                    [--min-pct 3.0] [--max-regression-pct 5.0] [--json]
//! gh-rustop-bench merge <a.json> <b.json>... [--json]
//! gh-rustop-bench gate <report.json>
//! gh-rustop-bench table [--dir bench]
//! ```

mod alloc;
mod compare;
mod fixtures;
mod gui;
mod micro;
mod report;
mod scenarios;
mod stats;
mod sys;

#[global_allocator]
static ALLOC: alloc::CountingAlloc = alloc::CountingAlloc;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use report::{EvalReport, load_report};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn arg_values(args: &[String], flag: &str) -> Vec<String> {
    args.iter().enumerate().filter(|(_, a)| *a == flag).filter_map(|(i, _)| args.get(i + 1).cloned()).collect()
}

/// Points every `git` this process tree runs (fixture generation, the
/// micro tier, and the spawned app) at a throwaway global config and
/// ignores the system one, so a user's `core.fsmonitor`, `untrackedCache`,
/// hooks or `autocrlf` can't change the numbers. `safe.directory = *`
/// replaces per-machine ownership workarounds for fixtures and `--repo`
/// checkouts. On Windows it keeps Git for Windows' stock `core.fscache = true`
/// (normally set in the system config); without it `status` on the 12k-file
/// fixture is ~15x slower than on a default install. The returned directory
/// must outlive the run.
fn isolate_git_config() -> Result<tempfile::TempDir, String> {
    let dir = tempfile::Builder::new().prefix("ghrb-gitconfig").tempdir().map_err(|e| e.to_string())?;
    let cfg = dir.path().join("gitconfig");
    let mut text = String::from("[safe]\n\tdirectory = *\n[core]\n\tautocrlf = false\n");
    if cfg!(windows) {
        text.push_str("\tfscache = true\n");
    }
    std::fs::write(&cfg, text).map_err(|e| e.to_string())?;
    // SAFETY: called from `main` before any other thread is spawned, so no
    // concurrent reader of the environment exists.
    unsafe {
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_CONFIG_GLOBAL", &cfg);
    }
    Ok(dir)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = PathBuf::from(arg_value(&args, "--dir").unwrap_or_else(|| "bench".into()));
    let _git_config = if matches!(args.first().map(String::as_str), Some("fixtures" | "run")) {
        match isolate_git_config() {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("error: couldn't isolate git config: {e}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let code = match args.first().map(String::as_str) {
        Some("fixtures") => {
            let fdir = arg_value(&args, "--dir").map(PathBuf::from).unwrap_or_else(|| dir.join("fixtures").join("repos"));
            match fixtures::generate_all(&fdir) {
                Ok(v) => {
                    for (n, p) in v {
                        println!("{n}: {}", p.display());
                    }
                    0
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    1
                }
            }
        }
        Some("run") => cmd_run(&args[1..], &dir),
        Some("compare") => cmd_compare(&args[1..]),
        Some("ab") => cmd_ab(&args[1..]),
        Some("merge") => cmd_merge(&args[1..]),
        Some("gate") => cmd_gate(&args[1..]),
        Some("table") => match write_table(&dir) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                1
            }
        },
        _ => {
            eprintln!("usage: gh-rustop-bench <fixtures|run|ab|compare|merge|gate|table> [options]");
            2
        }
    };
    std::process::exit(code);
}

fn git_version() -> String {
    Command::new("git").arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

fn git_commit_and_dirty() -> (String, bool) {
    let commit =
        Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let dirty = Command::new("git").args(["status", "--porcelain"]).output().map(|o| !o.stdout.is_empty()).unwrap_or(false);
    (commit, dirty)
}

/// Resolves Cargo's active target directory via `cargo metadata` (honoring
/// `CARGO_TARGET_DIR` and `.cargo/config.toml`), falling back to the env var
/// and finally `target` (R-129).
fn target_dir() -> PathBuf {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    if let Ok(out) = Command::new(cargo).args(["metadata", "--no-deps", "--format-version", "1"]).output() {
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                if let Some(dir) = v.get("target_directory").and_then(|d| d.as_str()) {
                    return PathBuf::from(dir);
                }
            }
        }
    }
    std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("target"))
}

/// Baseline filename including UTC timestamp and tier so same-day quick runs
/// never overwrite a full run (R-138).
fn baseline_filename(now: &chrono::DateTime<chrono::Utc>, os: &str, tier: &str) -> String {
    format!("{}-{os}-{tier}.json", now.format("%Y-%m-%d-%H%M%S"))
}

fn cmd_run(args: &[String], dir: &Path) -> i32 {
    let quick = has_flag(args, "--quick");
    let tier = arg_value(args, "--tier").unwrap_or_else(|| if quick { "gui".into() } else { "full".into() });
    let profile = arg_value(args, "--profile").unwrap_or_else(|| if tier == "full" { "release".into() } else { "bench-fast".into() });
    // Numbers from unoptimized builds are meaningless, so never produce them.
    if cfg!(debug_assertions) || !matches!(profile.as_str(), "release" | "bench-fast") {
        eprintln!("error: refusing to measure an unoptimized build; run `cargo xtask eval` with --profile bench-fast or release");
        return 2;
    }
    let json_out = has_flag(args, "--json");
    let quiet = has_flag(args, "--quiet");
    let strict = has_flag(args, "--strict");
    let save_baseline = has_flag(args, "--save-baseline");
    let out_path = arg_value(args, "--out").map(PathBuf::from);
    let sel = match scenarios::Selection::parse(&arg_values(args, "--only")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if !sel.wants_any(&scenarios::tier_scenarios(&tier)) {
        eprintln!("error: --only selects no scenario that the '{tier}' tier runs");
        return 2;
    }
    if save_baseline && sel.is_filtered() {
        eprintln!("error: --save-baseline needs an unfiltered run (drop --only); a partial baseline would leave the CI gate blind");
        return 2;
    }

    let default_runs = match tier.as_str() {
        "micro" => 7,
        "gui" => 3,
        _ => 5,
    };
    let runs = arg_value(args, "--runs").and_then(|v| v.parse::<usize>().ok()).unwrap_or(default_runs).max(1);

    // Ensure synthetic fixtures exist.
    let fixture_root = dir.join("fixtures").join("repos");
    let mut repos: BTreeMap<String, PathBuf> = BTreeMap::new();
    for name in fixtures::NAMES {
        match fixtures::ensure_synthetic(&fixture_root, name) {
            Ok(p) => {
                repos.insert(name.into(), p);
            }
            Err(e) => {
                eprintln!("error generating fixture {name}: {e}");
                return 1;
            }
        }
    }
    for (i, a) in args.iter().enumerate() {
        if a == "--repo" {
            if let Some((n, p)) = args.get(i + 1).and_then(|v| v.split_once('=')) {
                repos.insert(n.into(), PathBuf::from(p));
            }
        }
    }

    let git_ver = git_version();
    let (commit, dirty_tree) = git_commit_and_dirty();
    let host = sys::collect_host_info(git_ver.clone());
    let now = chrono::Utc::now();

    let mut report = EvalReport::new(std::env::consts::OS.into(), profile.clone(), tier.clone(), git_ver, host);
    report.commit = commit;
    report.dirty_tree = dirty_tree;
    report.repos = repos.keys().cloned().collect();
    report.only = sel.names();
    if sel.is_filtered() {
        report.notes.push("--only filter: compare only against runs with the same filter (scenario order affects memory and caches).".into());
    }

    if !repos.contains_key("medium") || !repos.contains_key("large") {
        report.notes.push("medium/large checkouts not passed (--repo medium=<cargo> --repo large=<linux>); synthetic proxies ran instead.".into());
    }

    // Tier 1 microbenchmarks (fast, deterministic, allocation-tracked).
    micro::run_all(&mut report, &repos, runs, &sel);

    // Tier 2 / Tier 3 live GUI + Resource eval.
    if tier != "micro" {
        let app = arg_value(args, "--app").map(PathBuf::from).or_else(|| {
            let exe = format!("gh-rustop{}", std::env::consts::EXE_SUFFIX);
            let mut td = target_dir();
            if let Some(triple) = std::env::var_os("CARGO_BUILD_TARGET").filter(|v| !v.is_empty()) {
                td = td.join(triple);
            }
            let p1 = td.join(&profile).join(&exe);
            if p1.exists() {
                return Some(p1);
            }
            let p2 = td.join("release").join(&exe);
            p2.exists().then_some(p2)
        });
        match app {
            Some(app_path) => {
                // `full`: SPEC P3 is measured 60 s after start; recovery stops
                // early once memory is stable and within budget (max 30 s).
                let opts = if tier == "full" {
                    gui::GuiEvalOptions { app: app_path, runs, idle_secs: 60, unfocused_secs: 10, recovery_max_secs: 30, settle_max_secs: 10, leak_cycles: 10 }
                } else {
                    gui::GuiEvalOptions { app: app_path, runs, idle_secs: 10, unfocused_secs: 5, recovery_max_secs: 15, settle_max_secs: 5, leak_cycles: 5 }
                };
                gui::run_all(&mut report, &repos, &opts, &sel);
            }
            None => {
                let msg = format!("app binary not found; build with `cargo build --profile {profile} -p gh-rustop --features bench` or pass --app");
                if sel.wants_any(scenarios::GUI) {
                    report.record_invariant("invariant.gui.app_found", false, msg.clone());
                }
                report.notes.push(msg);
            }
        }
    }

    if report.metrics.is_empty() {
        report.record_invariant("invariant.run.has_metrics", false, "the run produced no measurements");
    }
    report.finalize_score();

    // Write JSON output if `--out` or `--save-baseline` was requested.
    if let Some(p) = &out_path {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_string_pretty(&report).map_err(|e| e.to_string()).and_then(|s| std::fs::write(p, s).map_err(|e| e.to_string())) {
            Ok(()) => eprintln!("wrote {}", p.display()),
            Err(e) => {
                eprintln!("error writing {}: {e}", p.display());
                return 1;
            }
        }
    }
    if save_baseline {
        let out_dir = dir.join("results");
        let _ = std::fs::create_dir_all(&out_dir);
        let out = out_dir.join(baseline_filename(&now, &report.os, &report.tier));
        match serde_json::to_string_pretty(&report).map_err(|e| e.to_string()).and_then(|s| std::fs::write(&out, s).map_err(|e| e.to_string())) {
            Ok(()) => eprintln!("saved baseline {}", out.display()),
            Err(e) => {
                eprintln!("error writing baseline: {e}");
                return 1;
            }
        }
        if let Err(e) = write_table(dir) {
            eprintln!("error updating bench/README.md table: {e}");
            return 1;
        }
    }

    if json_out {
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    } else if !quiet {
        compare::print_agent_report(&report);
        for n in &report.notes {
            println!("note: {n}");
        }
    }

    if !report.score.valid {
        return 3;
    }
    if strict && report.score.budget_passed < report.score.budget_total {
        return 1;
    }
    0
}

fn cmd_compare(args: &[String]) -> i32 {
    let positionals: Vec<&String> = args
        .iter()
        .enumerate()
        .filter(|(i, a)| !a.starts_with('-') && (*i == 0 || !matches!(args[i - 1].as_str(), "--min-pct" | "--max-regression-pct")))
        .map(|(_, a)| a)
        .collect();
    if positionals.len() < 2 {
        eprintln!("usage: gh-rustop-bench compare <baseline.json> <candidate.json> [--min-pct 3.0] [--max-regression-pct 5.0] [--memory-only] [--json]");
        return 2;
    }
    let min_pct = arg_value(args, "--min-pct").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0);
    let max_reg = arg_value(args, "--max-regression-pct").and_then(|v| v.parse::<f64>().ok()).unwrap_or(5.0);
    let memory_only = has_flag(args, "--memory-only");
    let json_out = has_flag(args, "--json");

    let base = match load_report(Path::new(positionals[0])) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let cand = match load_report(Path::new(positionals[1])) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let cmp = compare::compare(&base, &cand, min_pct, max_reg, memory_only);
    compare::print_compare(&cmp, json_out);
    if cmp.accepted { 0 } else { 1 }
}

/// Interleaved A/B comparison. Each round runs the base build then the
/// candidate (order swapped every round so drift from heat or background load
/// hits both equally), each as a separate `run` child, and pools their
/// samples. GUI scenarios use `--base-app` / `--cand-app`; micro scenarios run
/// inside the harness, so they need `--base-harness` (a harness binary built
/// from the base code; this binary is the candidate's).
fn cmd_ab(args: &[String]) -> i32 {
    let (Some(base_app), Some(cand_app)) = (arg_value(args, "--base-app"), arg_value(args, "--cand-app")) else {
        eprintln!("usage: gh-rustop-bench ab --base-app <exe> --cand-app <exe> [--base-harness <exe>] [--rounds 3] [--tier gui] [--only ...]");
        return 2;
    };
    let tier = arg_value(args, "--tier").unwrap_or_else(|| "gui".into());
    let rounds = arg_value(args, "--rounds").and_then(|v| v.parse::<usize>().ok()).unwrap_or(3).max(1);
    let min_pct = arg_value(args, "--min-pct").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0);
    let max_reg = arg_value(args, "--max-regression-pct").and_then(|v| v.parse::<f64>().ok()).unwrap_or(5.0);
    let json_out = has_flag(args, "--json");
    let sel = match scenarios::Selection::parse(&arg_values(args, "--only")) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if !sel.wants_any(&scenarios::tier_scenarios(&tier)) {
        eprintln!("error: --only selects no scenario that the '{tier}' tier runs");
        return 2;
    }
    let Ok(self_exe) = std::env::current_exe() else {
        eprintln!("error: can't locate this harness binary");
        return 1;
    };
    let base_harness = arg_value(args, "--base-harness").map(PathBuf::from);
    if base_harness.is_none() && sel.wants_any(scenarios::MICRO) {
        eprintln!(
            "note: micro scenarios run inside the harness; without --base-harness both sides use this harness, so their deltas are noise. Use --only to pick GUI scenarios, or pass --base-harness."
        );
    }
    let out_dir = match arg_value(args, "--out-dir").map(PathBuf::from) {
        Some(d) => d,
        None => match tempfile::tempdir() {
            Ok(t) => t.keep(),
            Err(e) => {
                eprintln!("error: {e}");
                return 1;
            }
        },
    };
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        eprintln!("error: {e}");
        return 1;
    }
    // Flags forwarded unchanged to each `run` child.
    let mut forwarded: Vec<String> = vec!["--tier".into(), tier.clone()];
    for flag in ["--only", "--repo", "--runs", "--dir", "--profile"] {
        for v in arg_values(args, flag) {
            forwarded.push(flag.into());
            forwarded.push(v);
        }
    }

    let mut base: Option<EvalReport> = None;
    let mut cand: Option<EvalReport> = None;
    for round in 0..rounds {
        let order = if round % 2 == 0 { [false, true] } else { [true, false] };
        for is_cand in order {
            let (side, harness, app) =
                if is_cand { ("cand", self_exe.clone(), &cand_app) } else { ("base", base_harness.clone().unwrap_or_else(|| self_exe.clone()), &base_app) };
            let out = out_dir.join(format!("{side}-{round}.json"));
            eprintln!("ab round {}/{rounds}: {side}", round + 1);
            // Never read a report left over from an earlier `ab` in the same --out-dir.
            let _ = std::fs::remove_file(&out);
            let status = Command::new(&harness)
                .arg("run")
                .args(&forwarded)
                .arg("--app")
                .arg(app)
                .arg("--out")
                .arg(&out)
                .arg("--quiet")
                .stdout(std::process::Stdio::null())
                .status();
            // Exit 3 (failed invariants) still wrote a report, which compare
            // vetoes; any other non-zero exit is a failed run.
            if !matches!(status.as_ref().map(|s| s.code()), Ok(Some(0 | 3))) {
                eprintln!("error: {side} run {round} failed: {status:?}");
                return 1;
            }
            let rep = match load_report(&out) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: {e}");
                    return 1;
                }
            };
            if rep.only != sel.names() {
                eprintln!("error: the {side} harness ignored --only (its report has {:?}); use a harness that supports --only", rep.only);
                return 1;
            }
            let acc = if is_cand { &mut cand } else { &mut base };
            match acc {
                Some(a) => a.absorb(rep),
                None => *acc = Some(rep),
            }
        }
    }
    let (Some(mut base), Some(mut cand)) = (base, cand) else { return 1 };
    if !base.metrics.keys().any(|k| cand.metrics.contains_key(k)) {
        eprintln!("error: base and candidate share no measurements; nothing to compare");
        return 1;
    }
    for rep in [&mut base, &mut cand] {
        // Each side is a binary built elsewhere; this checkout's commit says nothing about it.
        rep.commit.clear();
        rep.dirty_tree = false;
        rep.notes.push(format!("ab: pooled over {rounds} rounds; build commit unknown"));
        rep.finalize_score();
    }
    for (side, rep) in [("base", &base), ("cand", &cand)] {
        let p = out_dir.join(format!("{side}-pooled.json"));
        if let Err(e) = serde_json::to_string_pretty(rep).map_err(|e| e.to_string()).and_then(|s| std::fs::write(&p, s).map_err(|e| e.to_string())) {
            eprintln!("error writing {}: {e}", p.display());
        }
    }
    eprintln!("pooled reports in {}", out_dir.display());
    let mut cmp = compare::compare(&base, &cand, min_pct, max_reg, false);
    if !base.score.valid {
        cmp.accepted = false;
        cmp.reason = format!(
            "REJECT: a base round failed correctness invariants ({}/{}); see the base-*.json reports",
            base.score.invariants_passed, base.score.invariants_total
        );
    }
    compare::print_compare(&cmp, json_out);
    if cmp.accepted { 0 } else { 1 }
}

fn cmd_merge(args: &[String]) -> i32 {
    let json_out = has_flag(args, "--json");
    let strict = has_flag(args, "--strict");
    let files: Vec<String> = args.iter().filter(|a| !a.starts_with('-')).cloned().collect();
    match compare::merge_reports(&files, json_out, strict) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn cmd_gate(args: &[String]) -> i32 {
    let Some(path) = args.iter().find(|a| !a.starts_with('-')) else {
        eprintln!("usage: gh-rustop-bench gate <report.json>");
        return 2;
    };
    let rep = match load_report(Path::new(path)) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    compare::print_agent_report(&rep);
    if !rep.score.valid {
        eprintln!("GATE FAILED: correctness invariants failed");
        return 3;
    }
    if rep.score.budget_passed < rep.score.budget_total {
        eprintln!("GATE FAILED: {}/{} SPEC budgets passed", rep.score.budget_passed, rep.score.budget_total);
        return 1;
    }
    println!("GATE PASSED: {}/{} SPEC budgets and all invariants passed", rep.score.budget_passed, rep.score.budget_total);
    0
}

const TABLE_START: &str = "<!-- results:start -->";
const TABLE_END: &str = "<!-- results:end -->";

/// Regenerates the results table in `bench/README.md` from both v1 and v2 JSON files.
fn write_table(dir: &Path) -> Result<(), String> {
    let mut all: Vec<EvalReport> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("results")) {
        for e in rd.flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                if let Ok(r) = load_report(&e.path()) {
                    all.push(r);
                }
            }
        }
    }
    all.sort_by(|a, b| (&b.date, &b.timestamp_utc, &b.os).cmp(&(&a.date, &a.timestamp_utc, &a.os)));
    let flats: Vec<BTreeMap<String, f64>> = all.iter().take(6).map(EvalReport::flat_medians).collect();
    let mut keys: Vec<String> = flats.iter().flat_map(|m| m.keys().cloned()).collect();
    keys.sort();
    keys.dedup();
    let mut t = String::from(TABLE_START);
    t.push_str("\n\n| Metric |");
    for r in all.iter().take(6) {
        t.push_str(&format!(" {} {}{} |", r.date, r.os, if r.quick { " (quick)" } else { "" }));
    }
    t.push_str("\n|---|");
    for _ in all.iter().take(6) {
        t.push_str("---:|");
    }
    t.push('\n');
    for k in &keys {
        t.push_str(&format!("| `{k}` |"));
        for m in &flats {
            t.push_str(&m.get(k).map(|v| format!(" {v:.1} |")).unwrap_or_else(|| " – |".into()));
        }
        t.push('\n');
    }
    t.push('\n');
    t.push_str(TABLE_END);
    let readme = dir.join("README.md");
    let text = std::fs::read_to_string(&readme).unwrap_or_default();
    let new = match (text.find(TABLE_START), text.find(TABLE_END)) {
        (Some(a), Some(b)) if b > a => format!("{}{}{}", &text[..a], t, &text[b + TABLE_END.len()..]),
        _ => format!("{text}\n## Results\n\n{t}\n"),
    };
    std::fs::write(readme, new).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::baseline_filename;
    use chrono::TimeZone;

    #[test]
    fn baseline_filename_separates_same_day_and_tier_runs() {
        let t1 = chrono::Utc.with_ymd_and_hms(2026, 12, 5, 9, 30, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2026, 12, 5, 14, 15, 22).unwrap();
        let full = baseline_filename(&t1, "linux", "full");
        let quick = baseline_filename(&t2, "linux", "gui");
        assert_eq!(full, "2026-12-05-093000-linux-full.json");
        assert_eq!(quick, "2026-12-05-141522-linux-gui.json");
        assert_ne!(full, quick);
    }
}
