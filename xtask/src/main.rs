//! `cargo xtask <task>`: project automation.
//!
//! - `bench [--quick] [--repo name=path]...`: builds a release app with the
//!   `bench` feature and runs `gh-rustop-bench run` (§3.2).
//! - `fixtures`: generates the synthetic benchmark repos.
//! - `bench-table`: regenerates the table in `bench/README.md`.

use std::process::{Command, ExitCode};

fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

fn run(mut c: Command) -> bool {
    eprintln!("$ {c:?}");
    c.status().map(|s| s.success()).unwrap_or(false)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    let ok = match args.first().map(String::as_str) {
        Some("bench") => {
            let mut build = cargo();
            build.args(["build", "--release", "-p", "gh-rustop", "--features", "bench"]);
            let app = format!("target/release/gh-rustop{}", std::env::consts::EXE_SUFFIX);
            let mut bench = cargo();
            bench.args(["run", "--release", "-p", "gh-rustop-bench", "--", "run", "--app", &app]).args(&rest);
            run(build) && run(bench)
        }
        Some("fixtures") => {
            let mut c = cargo();
            c.args(["run", "--release", "-p", "gh-rustop-bench", "--", "fixtures"]).args(&rest);
            run(c)
        }
        Some("bench-table") => {
            let mut c = cargo();
            c.args(["run", "--release", "-p", "gh-rustop-bench", "--", "table"]).args(&rest);
            run(c)
        }
        _ => {
            eprintln!("usage: cargo xtask <bench [--quick] [--repo name=path]... | fixtures | bench-table>");
            return ExitCode::from(2);
        }
    };
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
