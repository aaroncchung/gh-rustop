//! Synthetic benchmark repos (§3.3). The real-world ones (`medium` =
//! rust-lang/cargo, `large` = torvalds/linux) are never cloned by the bench;
//! pass their paths with `--repo medium=<path>`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type Result<T> = std::result::Result<T, String>;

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
    let mut s = String::with_capacity(lines * 40);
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

pub fn generate_all(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for (name, f) in [("small", small as fn(&Path) -> Result<()>), ("dirty", dirty), ("conflict", conflict)] {
        let p = root.join(name);
        eprintln!("generating {name} in {}", p.display());
        f(&p)?;
        out.push((name.to_string(), p));
    }
    Ok(out)
}
