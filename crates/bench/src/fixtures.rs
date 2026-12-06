//! Synthetic benchmark repos (§3.3). The real-world ones (`medium` =
//! rust-lang/cargo, `large` = torvalds/linux) are never cloned by the bench;
//! pass their paths with `--repo medium=<path>`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type Result<T> = std::result::Result<T, String>;

/// Bump when a generator changes so existing fixtures are rebuilt.
const FIXTURE_VERSION: &str = "1";

/// Written next to (not inside) each fixture once it is fully generated, so
/// an interrupted or outdated fixture is rebuilt instead of skewing results.
fn stamp_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!("{name}.stamp"))
}

/// Generating replaces the fixture directory, so only replace one that is
/// provably ours: a HEAD commit by one of the generators' `@example.invalid`
/// committers. Generation happens in `<name>.tmp`, so a half-built fixture
/// never sits at the final path.
fn ensure_replaceable(p: &Path) -> Result<()> {
    if !p.exists() || std::fs::read_dir(p).is_ok_and(|mut rd| rd.next().is_none()) {
        return Ok(());
    }
    let ours = Command::new("git")
        .current_dir(p)
        .args(["log", "-1", "--format=%ce"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim().ends_with("@example.invalid"));
    if ours { Ok(()) } else { Err(format!("refusing to replace {}: it doesn't look like a generated bench fixture; move or delete it first", p.display())) }
}

fn generate(root: &Path, name: &str) -> Result<PathBuf> {
    let p = root.join(name);
    ensure_replaceable(&p)?;
    let stamp = stamp_path(root, name);
    let _ = std::fs::remove_file(&stamp);
    let tmp = root.join(format!("{name}.tmp"));
    let _ = std::fs::remove_dir_all(&tmp);
    match name {
        "small" => small(&tmp)?,
        "dirty" => dirty(&tmp)?,
        "conflict" => conflict(&tmp)?,
        "busy" => busy(&tmp)?,
        "medium_synth" => medium_synth(&tmp)?,
        other => return Err(format!("unknown synthetic fixture '{other}'")),
    }
    if p.exists() {
        std::fs::remove_dir_all(&p).map_err(|e| format!("removing old {}: {e}", p.display()))?;
    }
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    std::fs::write(&stamp, FIXTURE_VERSION).map_err(|e| e.to_string())?;
    Ok(p)
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=bench", "-c", "user.email=bench@example.invalid", "-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .map_err(|e| format!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() && !(args.first() == Some(&"merge") && out.status.code() == Some(1)) {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn init(dir: &Path) -> Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    git(dir, &["init", "-q", "-b", "main"])?;
    Ok(())
}

/// Streams commits through `git fast-import` (much faster than `commit`).
fn fast_import(dir: &Path, stream: &[u8]) -> Result<()> {
    let mut child = Command::new("git").current_dir(dir).args(["fast-import", "--quiet"]).stdin(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    child.stdin.as_mut().ok_or("no stdin")?.write_all(stream).map_err(|e| e.to_string())?;
    let st = child.wait().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err("git fast-import failed".into());
    }
    git(dir, &["reset", "-q", "--hard", "main"])?;
    Ok(())
}

fn blob(stream: &mut Vec<u8>, path: &str, content: &str) {
    stream.extend_from_slice(format!("M 100644 inline {path}\ndata {}\n", content.len()).as_bytes());
    stream.extend_from_slice(content.as_bytes());
    stream.push(b'\n');
}

fn source_file(i: usize, variant: usize, lines: usize) -> String {
    let mut s = String::with_capacity(lines * 42);
    for l in 0..lines {
        s.push_str(&format!("fn f_{i}_{l}() -> u32 {{ {} }}\n", (l * 7 + variant) % 1000));
    }
    s
}

/// `small`: ~500 commits over 60 files, plus `diff5k.rs`, a 2,500-line
/// file whose every line is changed in the working tree (a 5,000-line
/// diff, for P10).
pub fn small(dir: &Path) -> Result<()> {
    init(dir)?;
    let mut s = Vec::new();
    let t0 = 1_700_000_000i64;
    for c in 0..500usize {
        let msg = format!("Commit {c}: update module {}", c % 60);
        s.extend_from_slice(b"commit refs/heads/main\n");
        s.extend_from_slice(format!("committer Bench <bench@example.invalid> {} +0000\n", t0 + c as i64 * 3600).as_bytes());
        s.extend_from_slice(format!("data {}\n{msg}\n", msg.len()).as_bytes());
        if c == 0 {
            for i in 0..60 {
                blob(&mut s, &format!("src/mod_{i}.rs"), &source_file(i, 0, 200));
            }
            blob(&mut s, "README.md", "# small\n\nBenchmark fixture.\n");
        } else {
            blob(&mut s, &format!("src/mod_{}.rs", c % 60), &source_file(c % 60, c, 200));
        }
        if c == 499 {
            blob(&mut s, "diff5k.rs", &source_file(9999, 0, 2500));
        }
    }
    fast_import(dir, &s)?;
    let _ = git(dir, &["commit-graph", "write", "--reachable", "--split"]);
    std::fs::write(dir.join("diff5k.rs"), source_file(9999, 1, 2500)).map_err(|e| e.to_string())?;
    Ok(())
}

/// `dirty`: 12,000 tracked files, 10,000 of them modified, plus 2,000
/// untracked files (changes-list stress test).
pub fn dirty(dir: &Path) -> Result<()> {
    init(dir)?;
    let mut s = Vec::new();
    s.extend_from_slice(b"commit refs/heads/main\ncommitter Bench <bench@example.invalid> 1700000000 +0000\ndata 4\nbase\n");
    for i in 0..12_000 {
        blob(&mut s, &format!("d{}/f{i}.txt", i / 500), &format!("line {i}\n"));
    }
    fast_import(dir, &s)?;
    for i in 0..10_000 {
        std::fs::write(dir.join(format!("d{}/f{i}.txt", i / 500)), format!("line {i} changed\n")).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(dir.join("new")).map_err(|e| e.to_string())?;
    for i in 0..2_000 {
        std::fs::write(dir.join(format!("new/u{i}.txt")), "untracked\n").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `conflict`: a merge that leaves 200 conflicted files.
pub fn conflict(dir: &Path) -> Result<()> {
    init(dir)?;
    let mut s = Vec::new();
    s.extend_from_slice(b"commit refs/heads/main\nmark :1\ncommitter Bench <bench@example.invalid> 1700000000 +0000\ndata 4\nbase\n");
    for i in 0..200 {
        blob(&mut s, &format!("c/file{i}.txt"), "a\nb\nc\n");
    }
    s.extend_from_slice(b"commit refs/heads/other\ncommitter Bench <bench@example.invalid> 1700000100 +0000\ndata 5\nother\nfrom :1\n");
    for i in 0..200 {
        blob(&mut s, &format!("c/file{i}.txt"), "a\nTHEIRS\nc\n");
    }
    s.extend_from_slice(b"commit refs/heads/main\ncommitter Bench <bench@example.invalid> 1700000200 +0000\ndata 5\nours!\nfrom :1\n");
    for i in 0..200 {
        blob(&mut s, &format!("c/file{i}.txt"), "a\nOURS\nc\n");
    }
    fast_import(dir, &s)?;
    git(dir, &["merge", "--no-edit", "other"])?;
    Ok(())
}

/// `busy`: deterministic fixture for P4 busy-session eval — 2,000 commits,
/// commit-graph, plus `diff20k.rs` (10,000-line file fully modified → 20,001-line diff).
pub fn busy(dir: &Path) -> Result<()> {
    init(dir)?;
    let mut s = Vec::new();
    let t0 = 1_700_000_000i64;
    for c in 0..2_000usize {
        let msg = format!("Busy commit {c}: touch crate {}", c % 40);
        s.extend_from_slice(b"commit refs/heads/main\n");
        s.extend_from_slice(format!("committer Bench{} <bench{}@example.invalid> {} +0000\n", c % 12, c % 12, t0 + c as i64 * 1800).as_bytes());
        s.extend_from_slice(format!("data {}\n{msg}\n", msg.len()).as_bytes());
        if c == 0 {
            for i in 0..40 {
                blob(&mut s, &format!("pkg/m_{i}.rs"), &source_file(i, 0, 80));
            }
            blob(&mut s, "README.md", "# busy\n\nP4 busy-session fixture.\n");
        } else {
            blob(&mut s, &format!("pkg/m_{}.rs", c % 40), &source_file(c % 40, c, 80));
        }
        if c == 1_999 {
            blob(&mut s, "diff20k.rs", &source_file(20000, 0, 10_000));
        }
    }
    fast_import(dir, &s)?;
    let _ = git(dir, &["commit-graph", "write", "--reachable", "--split"]);
    std::fs::write(dir.join("diff20k.rs"), source_file(20000, 1, 10_000)).map_err(|e| e.to_string())?;
    Ok(())
}

/// `medium_synth`: offline deterministic mid-size repo (5,000 commits, 1,200 tracked files,
/// 10 branches, commit-graph) used when real `rust-lang/cargo` isn't passed via `--repo`.
pub fn medium_synth(dir: &Path) -> Result<()> {
    init(dir)?;
    let mut s = Vec::new();
    let t0 = 1_680_000_000i64;
    for c in 0..5_000usize {
        let msg = format!("Synth commit {c}: update component {}", c % 120);
        s.extend_from_slice(b"commit refs/heads/main\n");
        if c % 500 == 0 && c > 0 {
            s.extend_from_slice(format!("mark :{}\n", c / 500).as_bytes());
        }
        s.extend_from_slice(format!("committer Dev{} <dev{}@example.invalid> {} +0000\n", c % 25, c % 25, t0 + c as i64 * 900).as_bytes());
        s.extend_from_slice(format!("data {}\n{msg}\n", msg.len()).as_bytes());
        if c == 0 {
            for i in 0..1_200 {
                blob(&mut s, &format!("crates/c{}/f_{i}.rs", i / 100), &format!("pub const V_{i}: u32 = {i};\n"));
            }
            blob(&mut s, "README.md", "# medium_synth\n\nSynthetic mid-size repo.\n");
        } else {
            let i = c % 1_200;
            blob(&mut s, &format!("crates/c{}/f_{i}.rs", i / 100), &format!("pub const V_{i}: u32 = {};\n", i + c));
        }
    }
    for b in 1..=9usize {
        let msg = format!("Branch feature-{b} tip");
        s.extend_from_slice(format!("commit refs/heads/feature-{b}\n").as_bytes());
        s.extend_from_slice(format!("committer Dev{b} <dev{b}@example.invalid> {} +0000\n", t0 + 5_000 * 900 + b as i64 * 60).as_bytes());
        s.extend_from_slice(format!("data {}\n{msg}\nfrom :{b}\n", msg.len()).as_bytes());
        blob(&mut s, &format!("branch_{b}.txt"), &format!("branch {b}\n"));
    }
    fast_import(dir, &s)?;
    let _ = git(dir, &["commit-graph", "write", "--reachable", "--split"]);
    Ok(())
}

pub const NAMES: [&str; 5] = ["small", "dirty", "conflict", "busy", "medium_synth"];

pub fn ensure_synthetic(root: &Path, name: &str) -> Result<PathBuf> {
    let p = root.join(name);
    if p.join(".git").exists() && std::fs::read_to_string(stamp_path(root, name)).is_ok_and(|v| v == FIXTURE_VERSION) {
        return Ok(p);
    }
    eprintln!("generating synthetic fixture '{name}' in {}...", p.display());
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    generate(root, name)
}

pub fn generate_all(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for name in NAMES {
        eprintln!("generating {name} in {}", root.join(name).display());
        out.push((name.to_string(), generate(root, name)?));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_generated_fixtures_are_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(ensure_replaceable(&empty).is_ok());
        assert!(ensure_replaceable(&tmp.path().join("missing")).is_ok());
        let foreign = tmp.path().join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("notes.txt"), "keep me").unwrap();
        assert!(ensure_replaceable(&foreign).is_err());
        // A repo emptied down to `.git` is still not ours.
        let bare = tmp.path().join("only_git");
        std::fs::create_dir_all(bare.join(".git")).unwrap();
        assert!(ensure_replaceable(&bare).is_err());
    }
}
