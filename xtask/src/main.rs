//! `cargo xtask <task>`: project automation.
//!
//! - `eval [--tier micro|gui|full] [--profile bench-fast|release] [--runs N]
//!         [--repo name=path]... [--out <path.json>] [--save-baseline] [--json]
//!         [--strict] [--no-build]`: builds (unless `--no-build`) and runs the
//!   cross-OS performance & resource eval.
//! - `eval-compare <base.json> <cand.json> [--min-pct 3.0] [--max-regression-pct 5.0] [--memory-only] [--json]`:
//!   statistical baseline-vs-candidate comparison with regression veto.
//! - `eval-ab --base-app <exe> --cand-app <exe> [--rounds 3] [--only ...]`: interleaved A/B comparison.
//! - `eval-merge <a.json> <b.json>... [--json]`: side-by-side cross-OS scorecard.
//! - `eval-gate <report.json>`: checks SPEC §3 budgets & invariants.
//! - `bench [--quick] [--repo name=path]...`: legacy alias for `eval --save-baseline`.
//! - `fixtures`: generates all synthetic benchmark repos.
//! - `bench-table`: regenerates the table in `bench/README.md`.
//! - `check-version [<base-ref>]`: fails if code changed since `base-ref`
//!   (default `origin/main`) without raising `[workspace.package].version`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

/// Resolves Cargo's active target directory via `cargo metadata` (honoring
/// `CARGO_TARGET_DIR` and `.cargo/config.toml`), falling back to the env var
/// and finally `target` (R-129).
fn target_dir() -> PathBuf {
    if let Ok(out) = cargo().args(["metadata", "--no-deps", "--format-version", "1"]).output() {
        if out.status.success() {
            if let Ok(s) = std::str::from_utf8(&out.stdout) {
                if let Some(dir) = parse_json_string_field(s, "target_directory") {
                    return PathBuf::from(dir);
                }
            }
        }
    }
    std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("target"))
}

fn parse_json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut rest = json;
    while let Some(pos) = rest.find(&needle) {
        let after = rest[pos + needle.len()..].trim_start();
        let Some(after) = after.strip_prefix(':') else {
            rest = &rest[pos + needle.len()..];
            continue;
        };
        let after = after.trim_start();
        let Some(after) = after.strip_prefix('"') else {
            rest = after;
            continue;
        };
        let mut out = String::new();
        let mut chars = after.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(out),
                '\\' => match chars.next()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000C}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex: String = (0..4).map(|_| chars.next()).collect::<Option<_>>()?;
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    other => out.push(other),
                },
                other => out.push(other),
            }
        }
        return None;
    }
    None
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
        Some("eval-ab") => {
            if arg_value(&rest, "--tier").as_deref() == Some("micro") && arg_value(&rest, "--profile").is_some_and(|p| p != "bench-fast") {
                eprintln!("error: the micro tier measures the bench-fast harness itself; --profile only applies to the app (gui/full tiers)");
                std::process::exit(2);
            }
            let mut c = cargo();
            c.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "ab"]).args(&rest);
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
        Some("check-version") => check_version(rest.first().map(String::as_str).unwrap_or("origin/main")),
        _ => {
            eprintln!("usage: cargo xtask <eval|eval-ab|eval-compare|eval-merge|eval-gate|bench|fixtures|bench-table|check-version> [options]");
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

    if tier == "micro" && profile != "bench-fast" {
        eprintln!("error: the micro tier measures the bench-fast harness itself; --profile {profile} only applies to the app (gui/full tiers)");
        return 2;
    }

    let forwarded: Vec<String> = rest.iter().filter(|a| a.as_str() != "--no-build").cloned().collect();

    if tier != "micro" && !no_build {
        let mut build = cargo();
        build.args(["build", "--profile", &profile, "-p", "gh-rustop", "--features", "bench"]);
        let rc = run_code(build);
        if rc != 0 {
            return rc;
        }
    }

    let mut app_dir = target_dir();
    if let Some(triple) = std::env::var_os("CARGO_BUILD_TARGET").filter(|v| !v.is_empty()) {
        app_dir = app_dir.join(triple);
    }
    let app = app_dir.join(&profile).join(format!("gh-rustop{}", std::env::consts::EXE_SUFFIX));
    // The harness is always `bench-fast`: only the app needs the requested
    // profile, and a fat-LTO harness build would add minutes to every
    // `full` run. Micro-tier timings therefore always come from `bench-fast`.
    let mut bench = cargo();
    bench.args(["run", "--profile", "bench-fast", "-p", "gh-rustop-bench", "--", "run"]);
    if !rest.iter().any(|a| a == "--tier") {
        bench.args(["--tier", &tier]);
    }
    if !rest.iter().any(|a| a == "--profile") {
        bench.args(["--profile", &profile]);
    }
    if tier != "micro" && !rest.iter().any(|a| a == "--app") {
        bench.arg("--app").arg(&app);
    }
    if legacy_bench && !rest.iter().any(|a| a == "--save-baseline") {
        bench.arg("--save-baseline");
    }
    bench.args(&forwarded);
    run_code(bench)
}

/// `[workspace.package].version` from a root `Cargo.toml`, as `(major, minor, patch)`.
fn workspace_version(manifest: &str) -> Option<(u64, u64, u64)> {
    let section = manifest.split("[workspace.package]").nth(1)?.split("\n[").next()?;
    let v = section.lines().find_map(|l| l.trim().strip_prefix("version"))?.trim_start().strip_prefix('=')?.trim().trim_matches('"');
    let mut n = v.split(['.', '-']).map(|p| p.parse::<u64>().ok());
    Some((n.next()??, n.next()??, n.next()??))
}

/// Changes that don't ship: docs, review notes and recorded bench results.
fn ships(path: &str) -> bool {
    !(path.ends_with(".md") || ["bench/results/", "docs/", "review/"].iter().any(|p| path.starts_with(p)))
}

fn check_version(base: &str) -> i32 {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let git = |args: &[&str]| {
        Command::new("git").current_dir(root).args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let Some(diff) = git(&["diff", "--name-only", "--merge-base", base]) else {
        eprintln!("error: can't diff against {base} (fetch it first)");
        return 2;
    };
    let shipped: Vec<&str> = diff.lines().filter(|p| ships(p)).collect();
    if shipped.is_empty() {
        return 0;
    }
    let old = git(&["show", &format!("{base}:Cargo.toml")]).as_deref().and_then(workspace_version);
    let new = std::fs::read_to_string(root.join("Cargo.toml")).ok().as_deref().and_then(workspace_version);
    match (old, new) {
        (Some(o), Some(n)) if n > o => 0,
        (Some(o), Some(n)) => {
            eprintln!("error: these files changed since {base} but the workspace version is still {}.{}.{} (was {}.{}.{}):", n.0, n.1, n.2, o.0, o.1, o.2);
            for p in shipped {
                eprintln!("  {p}");
            }
            eprintln!("Bump [workspace.package].version in Cargo.toml.");
            1
        }
        _ => {
            eprintln!("error: couldn't read [workspace.package].version");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_json_string_field, ships, workspace_version};

    #[test]
    fn reads_workspace_version_and_shipped_paths() {
        let m = "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.2.12\"\nedition = \"2024\"\n\n[package]\nversion = \"9.9.9\"\n";
        assert_eq!(workspace_version(m), Some((0, 2, 12)));
        assert!(ships("crates/git/src/ops.rs") && ships("Cargo.toml") && ships(".github/workflows/ci.yml"));
        assert!(!ships("AGENTS.md") && !ships("docs/x.png") && !ships("bench/results/a.json"));
    }

    #[test]
    fn parses_target_directory_including_windows_escapes() {
        let j = r#"{"packages":[],"target_directory":"C:\\Users\\ci\\target","version":1}"#;
        assert_eq!(parse_json_string_field(j, "target_directory").as_deref(), Some(r"C:\Users\ci\target"));
    }
}
