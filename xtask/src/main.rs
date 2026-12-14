//! `cargo xtask <task>`: project automation.
//!
//! - `eval [--tier micro|gui|full] [--profile bench-fast|release] [--runs N]
//!         [--repo name=path]... [--out <path.json>] [--save-baseline] [--json]
//!         [--strict] [--no-build] [--keep-build-cache]`: builds (unless
//!   `--no-build`), prunes intermediate eval build artifacts (unless
//!   `--keep-build-cache`), and runs the cross-OS performance & resource eval.
//! - `eval-compare <base.json> <cand.json> [--min-pct 3.0] [--max-regression-pct 5.0] [--memory-only] [--json]`:
//!   statistical baseline-vs-candidate comparison with regression veto.
//! - `eval-ab --base-app <exe> --cand-app <exe> [--rounds 3] [--only ...]`: interleaved A/B comparison.
//! - `eval-merge <a.json> <b.json>... [--json]`: side-by-side cross-OS scorecard.
//! - `eval-gate <report.json>`: checks SPEC §3 budgets & invariants.
//! - `bench [--quick] [--repo name=path]...`: legacy alias for `eval --save-baseline`.
//! - `fixtures`: generates all synthetic benchmark repos.
//! - `bench-table`: regenerates the table in `bench/README.md`.
//! - `prune [--all] [--dry-run]` (alias `clean-artifacts`): removes unneeded
//!   build artifacts (`.pdb`, C `.o`/`.obj`, `incremental/`, stale duplicate
//!   hashes, and eval intermediate dirs) while keeping final binaries.
//! - `check-version [<base-ref>]`: fails if code changed since `base-ref`
//!   (default `origin/main`) without raising `[workspace.package].version`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, SystemTime};

fn cargo() -> Command {
    Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

struct CargoDirs {
    target: PathBuf,
    build: PathBuf,
}

/// Resolves Cargo's active target and build directories via `cargo metadata`
/// (honoring `CARGO_TARGET_DIR`, `build.build-dir`, and `.cargo/config.toml`),
/// falling back to env vars and finally `target` (R-129).
fn cargo_dirs() -> CargoDirs {
    if let Ok(out) = cargo().args(["metadata", "--no-deps", "--format-version", "1"]).output() {
        if out.status.success() {
            if let Ok(s) = std::str::from_utf8(&out.stdout) {
                if let Some(target) = parse_json_string_field(s, "target_directory") {
                    let target = PathBuf::from(target);
                    let build = parse_json_string_field(s, "build_directory").map(PathBuf::from).unwrap_or_else(|| target.clone());
                    return CargoDirs { target, build };
                }
            }
        }
    }
    let target = std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("target"));
    let build = std::env::var_os("CARGO_BUILD_BUILD_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| target.clone());
    CargoDirs { target, build }
}

fn profile_dir(base: &Path, profile: &str) -> PathBuf {
    let mut dir = base.to_path_buf();
    if let Some(triple) = std::env::var_os("CARGO_BUILD_TARGET").filter(|v| !v.is_empty()) {
        dir = dir.join(triple);
    }
    dir.join(profile)
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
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
        Some("eval-compare") => run_bench_subcmd("compare", &rest),
        Some("eval-ab") => {
            if arg_value(&rest, "--tier").as_deref() == Some("micro") && arg_value(&rest, "--profile").is_some_and(|p| p != "bench-fast") {
                eprintln!("error: the micro tier measures the bench-fast harness itself; --profile only applies to the app (gui/full tiers)");
                std::process::exit(2);
            }
            run_bench_subcmd("ab", &rest)
        }
        Some("eval-merge") => run_bench_subcmd("merge", &rest),
        Some("eval-gate") => run_bench_subcmd("gate", &rest),
        Some("fixtures") => run_bench_subcmd("fixtures", &rest),
        Some("bench-table") => run_bench_subcmd("table", &rest),
        Some("prune" | "clean-artifacts") => run_prune(&rest),
        Some("check-version") => check_version(rest.first().map(String::as_str).unwrap_or("origin/main")),
        _ => {
            eprintln!("usage: cargo xtask <eval|eval-ab|eval-compare|eval-merge|eval-gate|bench|fixtures|bench-table|prune|check-version> [options]");
            2
        }
    };
    ExitCode::from(code as u8)
}

fn newest_mtime(path: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.is_file() {
        return meta.modified().ok();
    }
    if !meta.is_dir() {
        return None;
    }
    let mut newest: Option<SystemTime> = None;
    let Ok(rd) = fs::read_dir(path) else { return None };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.file_name().is_some_and(|n| n == "target" || n == ".git") {
            continue;
        }
        if let Some(t) = newest_mtime(&p) {
            newest = Some(newest.map_or(t, |cur| cur.max(t)));
        }
    }
    newest
}

/// Returns true when the compiled `gh-rustop-bench` binary exists and is at
/// least as new as every manifest and source file it depends on.
fn bench_binary_is_fresh(bin: &Path, root: &Path) -> bool {
    let Ok(bin_mtime) = fs::metadata(bin).and_then(|m| m.modified()) else {
        return false;
    };
    let inputs = [
        root.join("Cargo.toml"),
        root.join("Cargo.lock"),
        root.join(".cargo").join("config.toml"),
        root.join("crates").join("bench"),
        root.join("crates").join("git"),
        root.join("crates").join("state"),
        root.join("crates").join("store"),
        root.join("crates").join("platform"),
    ];
    for p in inputs {
        if let Some(t) = newest_mtime(&p) {
            if t > bin_mtime {
                return false;
            }
        }
    }
    true
}

fn ensure_bench_binary(dirs: &CargoDirs, root: &Path, no_build: bool, keep_cache: bool) -> Result<PathBuf, i32> {
    let bench_bin = profile_dir(&dirs.target, "bench-fast").join(exe_name("gh-rustop-bench"));
    if no_build {
        if bench_bin.is_file() {
            return Ok(bench_bin);
        }
        eprintln!("error: --no-build passed but {} does not exist", bench_bin.display());
        return Err(1);
    }
    if bench_binary_is_fresh(&bench_bin, root) {
        return Ok(bench_bin);
    }
    let mut build = cargo();
    build.args(["build", "--profile", "bench-fast", "-p", "gh-rustop-bench"]);
    let rc = run_code(build);
    if rc != 0 {
        return Err(rc);
    }
    if !keep_cache {
        let freed = prune_profile_intermediates(dirs, "bench-fast", true, false);
        if freed > 0 {
            eprintln!("pruned {:.1} MB of intermediate bench-fast build artifacts", freed as f64 / (1024.0 * 1024.0));
        }
    }
    Ok(bench_bin)
}

fn run_bench_subcmd(subcmd: &str, rest: &[String]) -> i32 {
    let keep_cache = rest.iter().any(|a| a == "--keep-build-cache");
    let no_build = rest.iter().any(|a| a == "--no-build");
    let forwarded: Vec<String> = rest.iter().filter(|a| !matches!(a.as_str(), "--keep-build-cache" | "--no-build")).cloned().collect();
    let dirs = cargo_dirs();
    let root = workspace_root();
    let bench_bin = match ensure_bench_binary(&dirs, &root, no_build, keep_cache) {
        Ok(b) => b,
        Err(rc) => return rc,
    };
    let mut c = Command::new(bench_bin);
    c.arg(subcmd).args(&forwarded);
    run_code(c)
}

fn run_eval(rest: &[String], legacy_bench: bool) -> i32 {
    let quick = rest.iter().any(|a| a == "--quick");
    let no_build = rest.iter().any(|a| a == "--no-build");
    let keep_cache = rest.iter().any(|a| a == "--keep-build-cache");
    let explicit_app = rest.iter().any(|a| a == "--app");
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

    let forwarded: Vec<String> = rest.iter().filter(|a| !matches!(a.as_str(), "--no-build" | "--keep-build-cache")).cloned().collect();
    let dirs = cargo_dirs();
    let root = workspace_root();

    let built_app = tier != "micro" && !no_build && !explicit_app;
    if built_app {
        let mut build = cargo();
        build.args(["build", "--profile", &profile, "-p", "gh-rustop", "--features", "bench"]);
        let rc = run_code(build);
        if rc != 0 {
            return rc;
        }
    }

    let bench_bin = match ensure_bench_binary(&dirs, &root, no_build, keep_cache) {
        Ok(b) => b,
        Err(rc) => return rc,
    };

    if built_app && !keep_cache {
        let mut freed = prune_profile_intermediates(&dirs, &profile, true, false);
        if profile != "bench-fast" {
            freed += prune_profile_intermediates(&dirs, "bench-fast", true, false);
        }
        if freed > 0 {
            eprintln!("pruned {:.1} MB of intermediate eval build artifacts", freed as f64 / (1024.0 * 1024.0));
        }
    }

    let app = profile_dir(&dirs.target, &profile).join(exe_name("gh-rustop"));
    let mut bench = Command::new(bench_bin);
    bench.arg("run");
    if !rest.iter().any(|a| a == "--tier") {
        bench.args(["--tier", &tier]);
    }
    if !rest.iter().any(|a| a == "--profile") {
        bench.args(["--profile", &profile]);
    }
    if tier != "micro" && !explicit_app {
        bench.arg("--app").arg(&app);
    }
    if legacy_bench && !rest.iter().any(|a| a == "--save-baseline") {
        bench.arg("--save-baseline");
    }
    bench.args(&forwarded);
    run_code(bench)
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    rd.flatten().map(|e| dir_size(&e.path())).sum()
}

fn remove_file_bytes(path: &Path, dry_run: bool) -> u64 {
    let size = fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0);
    if size == 0 && !path.exists() {
        return 0;
    }
    if dry_run || fs::remove_file(path).is_ok() { size } else { 0 }
}

/// Removes a directory tree best-effort (skipping locked files on Windows) and
/// returns the exact number of bytes freed (or that would be freed on dry-run).
fn remove_dir_bytes(path: &Path, dry_run: bool) -> u64 {
    if !path.exists() {
        return 0;
    }
    if dry_run {
        return dir_size(path);
    }
    let before = dir_size(path);
    if fs::remove_dir_all(path).is_ok() {
        return before;
    }
    // Fall back to removing unlocked entries one by one so a single in-use
    // binary (such as xtask itself on Windows) doesn't block cleaning the rest.
    let mut freed = 0u64;
    if let Ok(rd) = fs::read_dir(path) {
        for entry in rd.flatten() {
            let p = entry.path();
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
                freed += remove_dir_bytes(&p, false);
            } else {
                freed += remove_file_bytes(&p, false);
            }
        }
    }
    let _ = fs::remove_dir(path);
    freed
}

/// Removes intermediate build directories (`build/`, `deps/`, `.fingerprint/`,
/// `incremental/`, `examples/`, `native/`) and `.d` (plus `.pdb` when
/// `drop_pdb` is true) for a Cargo profile while leaving top-level executables
/// intact.
fn prune_profile_intermediates(dirs: &CargoDirs, profile: &str, drop_pdb: bool, dry_run: bool) -> u64 {
    let mut freed = 0u64;
    let mut roots = vec![profile_dir(&dirs.build, profile)];
    let target_prof = profile_dir(&dirs.target, profile);
    if target_prof != roots[0] {
        roots.push(target_prof.clone());
    }
    for root in &roots {
        for sub in ["build", "deps", ".fingerprint", "incremental", "examples", "native"] {
            freed += remove_dir_bytes(&root.join(sub), dry_run);
        }
    }
    if let Ok(rd) = fs::read_dir(&target_prof) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "d" || (drop_pdb && ext == "pdb") {
                freed += remove_file_bytes(&p, dry_run);
            }
        }
    }
    freed
}

fn is_16_hex(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Removes `*.pdb`, `*.o`, `*.obj` recursively under `dir`.
fn prune_unneeded_files_recursive(dir: &Path, drop_objects: bool, dry_run: bool) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let mut freed = 0u64;
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            freed += prune_unneeded_files_recursive(&p, drop_objects, dry_run);
        } else if meta.is_file() {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "pdb" || (drop_objects && matches!(ext, "o" | "obj")) {
                freed += remove_file_bytes(&p, dry_run);
            }
        }
    }
    freed
}

/// Identifies a Cargo 1.100+ unit directory (`build/<pkg>/<16hex>/`) by its
/// target kind inside `fingerprint/` (e.g. `lib-foo`, `test-lib-foo`,
/// `run-build-script`) so stale older hashes of the same unit can be dropped.
fn unit_kind_key(unit_dir: &Path) -> Option<(String, SystemTime)> {
    let fp = unit_dir.join("fingerprint");
    let rd = fs::read_dir(&fp).ok()?;
    let mut names: Vec<String> = Vec::new();
    let mut mtime = fs::metadata(unit_dir).and_then(|m| m.modified()).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "invoked.timestamp" {
            if let Ok(t) = entry.metadata().and_then(|m| m.modified()) {
                mtime = t;
            }
            continue;
        }
        if name.starts_with("dep-") || name.starts_with("output-") || name.ends_with(".json") {
            continue;
        }
        names.push(name);
    }
    if names.is_empty() {
        return None;
    }
    names.sort();
    Some((names.join("+"), mtime))
}

/// Duplicate hashes newer than this gap relative to the newest hash of the
/// same `(pkg, kind)` are assumed to be co-active (e.g. multiple semver
/// versions like `windows-sys` 0.52 + 0.61, or host + target builds) and kept.
const STALE_HASH_GAP: Duration = Duration::from_secs(24 * 3600);

/// Prunes stale duplicate hash units in Cargo 1.100+ `build/<pkg>/<16hex>/`
/// and classic `deps/<stem>-<16hex>.<ext>` that are older than the newest
/// hash for the same unit by at least `stale_gap`, keeping all co-active
/// versions/feature variants warm.
fn prune_stale_hashes(profile_root: &Path, stale_gap: Duration, dry_run: bool) -> u64 {
    let mut freed = 0u64;
    // Cargo 1.100+ build-dir layout: build/<pkg>/<16hex>/
    if let Ok(pkgs) = fs::read_dir(profile_root.join("build")) {
        for pkg in pkgs.flatten() {
            let pkg_path = pkg.path();
            if !pkg_path.is_dir() {
                continue;
            }
            let Ok(units) = fs::read_dir(&pkg_path) else {
                continue;
            };
            let mut by_kind: BTreeMap<String, Vec<(SystemTime, PathBuf)>> = BTreeMap::new();
            for unit in units.flatten() {
                let name = unit.file_name().to_string_lossy().into_owned();
                if !is_16_hex(&name) || !unit.path().is_dir() {
                    continue;
                }
                if let Some((kind, mtime)) = unit_kind_key(&unit.path()) {
                    by_kind.entry(kind).or_default().push((mtime, unit.path()));
                }
            }
            for (_, mut entries) in by_kind {
                if entries.len() <= 1 {
                    continue;
                }
                entries.sort_by_key(|(t, _)| *t);
                let newest = entries.last().unwrap().0;
                for (mtime, stale) in &entries[..entries.len() - 1] {
                    if newest.duration_since(*mtime).unwrap_or_default() >= stale_gap {
                        freed += remove_dir_bytes(stale, dry_run);
                    }
                }
            }
        }
    }
    // Classic Cargo deps layout: deps/<stem>-<16hex>.<ext>
    if let Ok(deps) = fs::read_dir(profile_root.join("deps")) {
        let mut by_key: BTreeMap<(String, String), Vec<(SystemTime, PathBuf)>> = BTreeMap::new();
        for entry in deps.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            let (base, ext) = match fname.rsplit_once('.') {
                Some((b, e)) => (b, e.to_string()),
                None => (fname.as_str(), String::new()),
            };
            let Some((stem, hash)) = base.rsplit_once('-') else {
                continue;
            };
            if !is_16_hex(hash) {
                continue;
            }
            let mtime = entry.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
            by_key.entry((stem.to_string(), ext)).or_default().push((mtime, p));
        }
        for (_, mut entries) in by_key {
            if entries.len() <= 1 {
                continue;
            }
            entries.sort_by_key(|(t, _)| *t);
            let newest = entries.last().unwrap().0;
            for (mtime, stale) in &entries[..entries.len() - 1] {
                if newest.duration_since(*mtime).unwrap_or_default() >= stale_gap {
                    freed += remove_file_bytes(stale, dry_run);
                }
            }
        }
    }
    freed
}

fn prune_debug_profile(dirs: &CargoDirs, all: bool, stale_gap: Duration, dry_run: bool) -> u64 {
    if all {
        return prune_profile_intermediates(dirs, "debug", true, dry_run);
    }
    let mut freed = 0u64;
    let mut roots = vec![profile_dir(&dirs.build, "debug")];
    let target_debug = profile_dir(&dirs.target, "debug");
    if target_debug != roots[0] {
        roots.push(target_debug.clone());
    }
    for root in &roots {
        freed += remove_dir_bytes(&root.join("incremental"), dry_run);
        freed += prune_stale_hashes(root, stale_gap, dry_run);
        freed += prune_unneeded_files_recursive(&root.join("build"), true, dry_run);
        freed += prune_unneeded_files_recursive(&root.join("deps"), false, dry_run);
    }
    if let Ok(rd) = fs::read_dir(&target_debug) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "pdb") {
                freed += remove_file_bytes(&p, dry_run);
            }
        }
    }
    freed
}

fn run_prune(rest: &[String]) -> i32 {
    let all = rest.iter().any(|a| a == "--all");
    let dry_run = rest.iter().any(|a| a == "--dry-run");
    let dirs = cargo_dirs();
    let root = workspace_root();

    let before = dir_size(&dirs.target) + if dirs.build != dirs.target { dir_size(&dirs.build) } else { 0 };
    let freed_debug = prune_debug_profile(&dirs, all, STALE_HASH_GAP, dry_run);
    let freed_bench = prune_profile_intermediates(&dirs, "bench-fast", true, dry_run);
    let freed_release = prune_profile_intermediates(&dirs, "release", all, dry_run);
    let mut freed_tmp = 0u64;
    if let Ok(rd) = fs::read_dir(root.join("bench").join("results")) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "tmp") {
                freed_tmp += remove_file_bytes(&p, dry_run);
            }
        }
    }
    let total_freed = freed_debug + freed_bench + freed_release + freed_tmp;
    let after =
        if dry_run { before.saturating_sub(total_freed) } else { dir_size(&dirs.target) + if dirs.build != dirs.target { dir_size(&dirs.build) } else { 0 } };
    let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
    let verb = if dry_run { "would free" } else { "freed" };
    println!(
        "{verb} {:.1} MB (debug: {:.1} MB, bench-fast: {:.1} MB, release: {:.1} MB, temp: {:.1} MB); target size {:.1} MB -> {:.1} MB",
        mb(total_freed),
        mb(freed_debug),
        mb(freed_bench),
        mb(freed_release),
        mb(freed_tmp),
        mb(before),
        mb(after),
    );
    0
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
    use super::{CargoDirs, bench_binary_is_fresh, parse_json_string_field, prune_debug_profile, prune_profile_intermediates, ships, workspace_version};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let dir = std::env::temp_dir().join(format!("gh-rustop-xtask-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_workspace_version_and_shipped_paths() {
        let m = "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.2.12\"\nedition = \"2024\"\n\n[package]\nversion = \"9.9.9\"\n";
        assert_eq!(workspace_version(m), Some((0, 2, 12)));
        assert!(ships("crates/git/src/ops.rs") && ships("Cargo.toml") && ships(".github/workflows/ci.yml"));
        assert!(!ships("AGENTS.md") && !ships("docs/x.png") && !ships("bench/results/a.json"));
    }

    #[test]
    fn parses_target_directory_including_windows_escapes() {
        let j = r#"{"packages":[],"target_directory":"C:\\Users\\ci\\target","build_directory":"C:\\Users\\ci\\build","version":1}"#;
        assert_eq!(parse_json_string_field(j, "target_directory").as_deref(), Some(r"C:\Users\ci\target"));
        assert_eq!(parse_json_string_field(j, "build_directory").as_deref(), Some(r"C:\Users\ci\build"));
    }

    #[test]
    fn prune_profile_intermediates_keeps_final_binaries() {
        let root = unique_temp_dir("eval-prune");
        let dirs = CargoDirs { target: root.clone(), build: root.clone() };
        let prof = root.join("bench-fast");
        fs::create_dir_all(prof.join("build").join("gpui").join("0123456789abcdef").join("out")).unwrap();
        fs::create_dir_all(prof.join("deps")).unwrap();
        fs::create_dir_all(prof.join("incremental")).unwrap();
        fs::write(prof.join("gh-rustop-bench.exe"), vec![1u8; 4096]).unwrap();
        fs::write(prof.join("gh-rustop-bench.d"), b"dep: info").unwrap();
        fs::write(prof.join("gh_rustop_bench.pdb"), vec![2u8; 2048]).unwrap();
        fs::write(prof.join("build").join("gpui").join("0123456789abcdef").join("out").join("libgpui.rlib"), vec![3u8; 8192]).unwrap();
        fs::write(prof.join("deps").join("libfoo.rlib"), vec![4u8; 4096]).unwrap();

        let dry = prune_profile_intermediates(&dirs, "bench-fast", true, true);
        assert!(dry >= 8192 + 4096 + 2048);
        assert!(prof.join("deps").exists());

        let freed = prune_profile_intermediates(&dirs, "bench-fast", true, false);
        assert_eq!(freed, dry);
        assert!(prof.join("gh-rustop-bench.exe").is_file());
        assert!(!prof.join("gh-rustop-bench.d").exists());
        assert!(!prof.join("gh_rustop_bench.pdb").exists());
        assert!(!prof.join("build").exists());
        assert!(!prof.join("deps").exists());
        assert!(!prof.join("incremental").exists());

        // Release keep-pdb mode preserves release PDBs while dropping intermediates.
        let rel = root.join("release");
        fs::create_dir_all(rel.join("deps")).unwrap();
        fs::write(rel.join("gh-rustop.exe"), b"bin").unwrap();
        fs::write(rel.join("gh_rustop.pdb"), b"pdb").unwrap();
        fs::write(rel.join("deps").join("big.rlib"), vec![5u8; 1024]).unwrap();
        let freed_rel = prune_profile_intermediates(&dirs, "release", false, false);
        assert_eq!(freed_rel, 1024);
        assert!(rel.join("gh-rustop.exe").is_file());
        assert!(rel.join("gh_rustop.pdb").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_debug_drops_pdbs_objects_and_stale_hashes_only() {
        let root = unique_temp_dir("debug-prune");
        let dirs = CargoDirs { target: root.clone(), build: root.clone() };
        let dbg = root.join("debug");
        let old_unit = dbg.join("build").join("gh-rustop-state").join("0000000000000001");
        let new_unit = dbg.join("build").join("gh-rustop-state").join("0000000000000002");
        fs::create_dir_all(old_unit.join("fingerprint")).unwrap();
        fs::create_dir_all(old_unit.join("out")).unwrap();
        fs::write(old_unit.join("fingerprint").join("lib-gh_rustop_state"), b"1").unwrap();
        fs::write(old_unit.join("fingerprint").join("invoked.timestamp"), b"old").unwrap();
        fs::write(old_unit.join("out").join("libgh_rustop_state.rlib"), vec![1u8; 4096]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::create_dir_all(new_unit.join("fingerprint")).unwrap();
        fs::create_dir_all(new_unit.join("out")).unwrap();
        fs::write(new_unit.join("fingerprint").join("lib-gh_rustop_state"), b"2").unwrap();
        fs::write(new_unit.join("fingerprint").join("invoked.timestamp"), b"new").unwrap();
        fs::write(new_unit.join("out").join("libgh_rustop_state.rlib"), vec![2u8; 4096]).unwrap();
        fs::write(new_unit.join("out").join("temp.o"), vec![3u8; 1024]).unwrap();
        fs::write(new_unit.join("out").join("temp.pdb"), vec![4u8; 2048]).unwrap();
        fs::create_dir_all(dbg.join("incremental")).unwrap();
        fs::write(dbg.join("incremental").join("cache"), vec![5u8; 1024]).unwrap();

        // Co-active hashes (gap smaller than STALE_HASH_GAP) are both kept.
        let freed_keep = prune_debug_profile(&dirs, false, Duration::from_secs(3600), false);
        assert!(freed_keep >= 1024 + 2048 + 1024);
        assert!(old_unit.exists());
        assert!(new_unit.join("out").join("libgh_rustop_state.rlib").is_file());
        assert!(!new_unit.join("out").join("temp.o").exists());
        assert!(!new_unit.join("out").join("temp.pdb").exists());
        assert!(!dbg.join("incremental").exists());

        // Older duplicate beyond stale_gap is pruned.
        let freed_stale = prune_debug_profile(&dirs, false, Duration::from_millis(5), false);
        assert!(freed_stale >= 4096);
        assert!(!old_unit.exists());
        assert!(new_unit.join("out").join("libgh_rustop_state.rlib").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bench_freshness_tracks_source_mtimes() {
        let root = unique_temp_dir("freshness");
        fs::create_dir_all(root.join("crates").join("bench").join("src")).unwrap();
        let src = root.join("crates").join("bench").join("src").join("main.rs");
        fs::write(&src, "fn main() {}").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let bin = root.join("gh-rustop-bench.exe");
        fs::write(&bin, b"exe").unwrap();
        assert!(bench_binary_is_fresh(&bin, &root));
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&src, "fn main() { println!(\"changed\"); }").unwrap();
        assert!(!bench_binary_is_fresh(&bin, &root));
        let _ = fs::remove_dir_all(&root);
    }
}
