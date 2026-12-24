//! Repo rules that used to be prose in AGENTS.md, checked mechanically.
//!
//! Each test scans production code (`crates/*/src`, cut at the first
//! `#[cfg(test)] mod`, also a `pub(crate)` one) or a manifest. To break a rule on purpose, add the file
//! to that test's allowlist with a reason in the same commit.

use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

fn read(rel: &str) -> String {
    fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}")).replace("\r\n", "\n")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// `(repo-relative path, 1-based line, line)` for every non-comment line of
/// production code.
fn prod_lines() -> Vec<(String, usize, String)> {
    let mut files = Vec::new();
    for krate in fs::read_dir(root().join("crates")).unwrap().flatten() {
        rust_files(&krate.path().join("src"), &mut files);
    }
    let mut out = Vec::new();
    for f in files {
        let rel = f.strip_prefix(root()).unwrap().to_string_lossy().replace('\\', "/");
        let text = fs::read_to_string(&f).unwrap().replace("\r\n", "\n");
        let lines: Vec<&str> = text.lines().collect();
        let end = (0..lines.len())
            .find(|&i| {
                lines[i].trim() == "#[cfg(test)]" && lines.get(i + 1).is_some_and(|n| n.trim_start().trim_start_matches("pub(crate) ").starts_with("mod "))
            })
            .unwrap_or(lines.len());
        for (i, l) in lines[..end].iter().enumerate() {
            if !l.trim_start().starts_with("//") {
                out.push((rel.clone(), i + 1, l.to_string()));
            }
        }
    }
    out
}

/// Fails with every `path:line` where `bad` matches, skipping allowlisted
/// path prefixes.
fn forbid(rule: &str, allow: &[(&str, &str)], bad: impl Fn(&str, &str) -> bool) {
    let hits: Vec<String> = prod_lines()
        .into_iter()
        .filter(|(p, _, l)| !allow.iter().any(|(a, _)| p.starts_with(a)) && bad(p, l))
        .map(|(p, n, l)| format!("  {p}:{n}: {}", l.trim()))
        .collect();
    assert!(hits.is_empty(), "{rule}\n{}", hits.join("\n"));
}

fn manifest_deps(krate: &str) -> Vec<String> {
    let text = read(&format!("crates/{krate}/Cargo.toml"));
    let mut in_deps = false;
    let mut deps = Vec::new();
    for l in text.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            in_deps = t.ends_with("dependencies]");
            continue;
        }
        if in_deps && let Some(name) = t.split(['=', '.', ' ']).next().filter(|n| !n.is_empty() && !n.starts_with('#')) {
            deps.push(name.to_string());
        }
    }
    deps
}

#[test]
fn no_gpui_below_ui() {
    for krate in ["state", "git", "github", "store", "platform", "bench"] {
        let bad: Vec<_> = manifest_deps(krate).into_iter().filter(|d| d.starts_with("gpui") || d == "gh-rustop-ui").collect();
        assert!(bad.is_empty(), "crates/{krate} must stay headless (no gpui / gh-rustop-ui), found {bad:?}");
    }
}

#[test]
fn ui_only_talks_to_state() {
    let forbidden = ["gh-rustop-git", "gh-rustop-store", "gh-rustop-github", "gh-rustop-platform", "rusqlite", "reqwest", "tokio", "gix", "notify", "keyring"];
    let bad: Vec<_> = manifest_deps("ui").into_iter().filter(|d| forbidden.contains(&d.as_str())).collect();
    assert!(bad.is_empty(), "crates/ui reads AppState snapshots and dispatches Actions; Git/SQLite/HTTP belong in crates/state. Found {bad:?}");
    forbid(
        "crates/ui must not do process, network or file I/O (it runs on the UI thread); move it to crates/state:",
        &[("crates/ui/src/keymap.rs", "one small read at startup, before the first frame"), ("crates/ui/src/bench.rs", "bench feature only")],
        |p, l| p.starts_with("crates/ui/") && ["std::process", "std::net", "std::fs", "tokio::"].iter().any(|s| l.contains(s)),
    );
}

#[test]
fn ui_toolkit_pins_are_exact() {
    // Bump only when explicitly asked (SPEC §5.2); update this list in the same commit.
    let manifest = read("Cargo.toml");
    for pin in [r#"gpui = "=0.2.2""#, r#"gpui-component = { version = "=0.5.1""#, r#"gpui-component-assets = "=0.5.1""#] {
        assert!(manifest.contains(pin), "Cargo.toml must keep `{pin}`; change UI toolkit pins only when explicitly asked");
    }
}

/// FNV-1a over the file with CRLF normalized, so checkouts on Windows hash the same.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

#[test]
fn applied_migrations_are_immutable() {
    // Append a line when you add a migration; never change an existing one.
    const APPLIED: &[(&str, u64)] = &[("0001_initial.sql", 0x9bc8_9dde_563d_de5c), ("0002_repo_id_sequence.sql", 0xe30b_ee2c_bd17_cf1e)];
    let dir = root().join("crates/store/migrations");
    let mut names: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut problems = Vec::new();
    for name in &names {
        let got = fnv1a(&read(&format!("crates/store/migrations/{name}")));
        match APPLIED.iter().find(|(n, _)| n == name) {
            Some((_, want)) if *want == got => {}
            Some(_) => problems.push(format!("{name} changed (hash {got:#x}); add a new numbered migration instead")),
            None => problems.push(format!("new migration {name}: add (\"{name}\", {got:#x}) to APPLIED")),
        }
    }
    for (n, _) in APPLIED {
        if !names.iter().any(|x| x == n) {
            problems.push(format!("applied migration {n} was deleted"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[test]
fn git_runs_only_through_git_runner() {
    forbid(
        "Run git through GitRunner (crates/git/src/runner.rs), not a raw Command:",
        &[
            ("crates/git/src/runner.rs", "GitRunner itself"),
            ("crates/app/src/helpers.rs", "credential helper mode runs before any runtime exists"),
            ("crates/bench/", "fixture generation and harness metadata"),
        ],
        |_, l| l.split("Command::new(").skip(1).any(|arg| arg.split(')').next().unwrap_or("").to_lowercase().contains("git")),
    );
}

#[test]
fn literal_pathspecs_are_per_path() {
    forbid("Use `literal_pathspec()` / `pathspecs_stdin()`; a global literal-pathspecs setting breaks hooks:", &[], |_, l| {
        l.contains("--literal-pathspecs") || l.contains("GIT_LITERAL_PATHSPECS")
    });
}

#[test]
fn rebases_pass_no_update_refs() {
    let followups = ["--continue", "--abort", "--skip", "--quit", "--edit-todo", "--show-current-patch"];
    forbid("Start every rebase with `--no-update-refs`:", &[], |_, l| {
        l.contains("\"rebase\"") && (l.contains(".args(") || l.contains(".arg(")) && !followups.iter().any(|f| l.contains(f)) && !l.contains("--no-update-refs")
    });
}

#[test]
fn force_pushes_use_explicit_lease() {
    forbid(
        "Force pushes must use `--force-with-lease=<remote-ref>:<expected-oid>`, never bare --force:",
        &[("crates/git/src/stash.rs", "`git add --force` of ignored files into a temporary index; nothing here pushes")],
        |_, l| l.contains("\"--force\"") || l.contains("\"--force-with-lease\"") || l.contains("\"--force-if-includes\""),
    );
}

#[test]
fn working_trees_are_never_watched_recursively() {
    forbid("Only `refs/` may be watched recursively; never watch a working tree recursively:", &[], |_, l| {
        l.contains("RecursiveMode::Recursive") && !l.contains("refs")
    });
}

#[test]
fn dot_git_is_not_assumed_to_be_a_directory() {
    forbid(
        "`.git` can be a file (worktrees, submodules); use RepoPaths.git_dir / common_dir:",
        &[("crates/bench/", "creates its own fixture repos")],
        |_, l| l.contains("join(\".git/") || l.contains("join(\".git\").join(") || l.contains("join(\".git\").is_dir()"),
    );
}

#[test]
fn external_programs_are_spawned_without_a_shell() {
    forbid(
        "Spawn editors/terminals directly, not through a shell:",
        &[
            ("crates/platform/src/updater.rs", "pkexec runs a fixed root install script"),
            ("crates/bench/src/sys/windows.rs", "fixed `cmd /C ver` for host info"),
        ],
        |_, l| {
            ["\"sh\"", "\"bash\"", "\"cmd\"", "\"cmd.exe\"", "\"powershell\"", "\"pwsh\"", "\"/bin/sh\""]
                .iter()
                .any(|s| l.contains(&format!("Command::new({s}")) || (l.contains(".args([") && l.contains(s)))
        },
    );
}

#[test]
fn github_desktop_attribution_is_kept() {
    let t = read("THIRD_PARTY_LICENSES");
    assert!(t.contains("GitHub Desktop") && t.contains("MIT"), "THIRD_PARTY_LICENSES must keep the MIT notice for logic ported from GitHub Desktop");
}
