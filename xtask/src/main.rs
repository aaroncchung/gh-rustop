//! `cargo xtask <task>`: project automation.
//!
//! - `eval [--tier micro|gui|full] [--profile bench-fast|release] [--runs N]
//!         [--repo name=path]... [--out <path.json>] [--save-baseline] [--json]
//!         [--strict] [--no-build]`: builds (unless `--no-build`) and runs the
//!   cross-OS performance & resource eval.
//! - `eval-compare <base.json> <cand.json> [--min-pct 3.0] [--max-regression-pct 5.0] [--json]`:
//!   statistical baseline-vs-candidate comparison with regression veto.
//! - `eval-merge <a.json> <b.json>... [--json]`: side-by-side cross-OS scorecard.
//! - `eval-gate <report.json>`: checks SPEC §3 budgets & invariants.
//! - `bench [--quick] [--repo name=path]...`: legacy alias for `eval --save-baseline`.
//! - `fixtures`: generates all synthetic benchmark repos.
//! - `bench-table`: regenerates the table in `bench/README.md`.

use std::process::{Command, ExitCode};

fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

fn run_code(mut c: Command) -> i32 {
    eprintln!("$ {c:?}");
    match c.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let code = match args.first().map(String::as_str) {
        Some("eval") => run_eval(&rest, false),
        Some("bench") => run_eval(&rest, true),
        Some("eval-compare") => {
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "compare"]).args(&rest);
            run_code(c)
        }
        Some("eval-merge") => {
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "merge"]).args(&rest);
            run_code(c)
        }
        Some("eval-gate") => {
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "gate"]).args(&rest);
            run_code(c)
        }
        Some("fixtures") => {
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "fixtures"]).args(&rest);
            run_code(c)
        }
        Some("bench-table") => {
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "table"]).args(&rest);
            run_code(c)
        }
        _ => {
            eprintln!("usage: cargo xtask <eval|eval-compare|eval-merge|eval-gate|bench|fixtures|bench-table> [options]");
            2
        }
    };
    ExitCode::from(code as u8)
}

fn run_eval(rest: &[String], legacy_bench: bool) -> i32 {
    let quick = rest.iter().any(|a| a == "--quick");
    let no_build = rest.iter().any(|a| a == "--no-build");
    let tier = arg_value(rest, "--tier").unwrap_or_else(|| {
        if quick {
            "gui".into()
        } else if legacy_bench {
            "full".into()
        } else {
            "gui".into()
        }
    });
    let profile = arg_value(rest, "--profile").unwrap_or_else(|| if tier == "full" { "release".into() } else { "bench-fast".into() });

    let forwarded: Vec<String> = rest.iter().filter(|a| a.as_str() != "--no-build").cloned().collect();

    if tier != "micro" && !no_build {
        let mut build = cargo();
        build.args(["build", "--profile", &profile, "-p", "gh-rustop", "--features", "bench"]);
        let rc = run_code(build);
        if rc != 0 {
            return rc;
        }
    }

    let app = format!("target/{profile}/gh-rustop{}", std::env::consts::EXE_SUFFIX);
    let mut bench = cargo();
    bench.args(["run", "--profile", &profile, "-p", "gh-rustop-bench", "--", "run"]);
    if !rest.iter().any(|a| a == "--tier") {
        bench.args(["--tier", &tier]);
    }
    if !rest.iter().any(|a| a == "--profile") {
        bench.args(["--profile", &profile]);
    }
    if tier != "micro" && !rest.iter().any(|a| a == "--app") {
        bench.args(["--app", &app]);
    }
    if legacy_bench && !rest.iter().any(|a| a == "--save-baseline") {
        bench.arg("--save-baseline");
    }
    bench.args(&forwarded);
    run_code(bench)
}
