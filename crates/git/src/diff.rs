//! Diff loading and parsing (§5.4, §5.7).
//!
//! A diff is kept as one byte buffer plus a compact line index, never one
//! `String` per line, so even a 20,000-line diff stays small.

use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::errors::{GitError, GitErrorKind};
use crate::runner::{GitRunner, literal_pathspec};

/// Large-diff limits (§5.7).
pub const LARGE_DIFF_BYTES: usize = 2 * 1024 * 1024;
pub const LARGE_DIFF_LINES: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineKind {
    Context,
    Add,
    Delete,
    HunkHeader,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLine {
    /// Byte range of the line's text in `DiffText::buf`, without the
    /// leading `+`/`-`/` ` and without the trailing `\n`.
    pub start: u32,
    pub len: u32,
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    /// Followed by "\ No newline at end of file".
    pub no_newline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    /// Index of the header line in `DiffText::lines`.
    pub header: usize,
    /// Line indices of the hunk's body (after the header).
    pub body: Range<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DiffText {
    pub buf: Vec<u8>,
    pub lines: Vec<DiffLine>,
    pub hunks: Vec<Hunk>,
}

impl DiffText {
    pub fn line_bytes(&self, i: usize) -> &[u8] {
        let l = &self.lines[i];
        &self.buf[l.start as usize..(l.start + l.len) as usize]
    }

    pub fn line_str(&self, i: usize) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.line_bytes(i))
    }

    pub fn hunk_of_line(&self, i: usize) -> Option<usize> {
        self.hunks.iter().position(|h| h.body.contains(&i) || h.header == i)
    }

    pub fn is_change(&self, i: usize) -> bool {
        matches!(self.lines[i].kind, LineKind::Add | LineKind::Delete)
    }

    pub fn change_count(&self) -> usize {
        self.lines.iter().filter(|l| matches!(l.kind, LineKind::Add | LineKind::Delete)).count()
    }

    /// The changed lines (kind, line numbers, newline marker and bytes),
    /// which don't depend on the context size.
    fn changes(&self) -> impl Iterator<Item = (LineKind, Option<u32>, Option<u32>, bool, &[u8])> + '_ {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l.kind, LineKind::Add | LineKind::Delete))
            .map(|(i, l)| (l.kind, l.old_no, l.new_no, l.no_newline, self.line_bytes(i)))
    }

    /// True when both diffs make exactly the same changes, whatever their
    /// context size (R-12).
    pub fn same_changes(&self, other: &DiffText) -> bool {
        self.changes().eq(other.changes())
    }

    pub fn added(&self) -> usize {
        self.lines.iter().filter(|l| l.kind == LineKind::Add).count()
    }

    pub fn deleted(&self) -> usize {
        self.lines.iter().filter(|l| l.kind == LineKind::Delete).count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RawStatus {
    Added,
    Copied,
    Deleted,
    Modified,
    Renamed,
    TypeChanged,
    Unmerged,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEntry {
    pub old_mode: u32,
    pub new_mode: u32,
    pub old_oid: String,
    pub new_oid: String,
    pub status: RawStatus,
    pub score: Option<u32>,
    pub old_path: String,
    pub new_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffContent {
    Text(Arc<DiffText>),
    Binary,
    /// The text diff is empty: only modes changed, or nothing at all.
    Empty,
    Submodule {
        old: Option<String>,
        new: Option<String>,
    },
    /// Over the large-diff limits and not forced (§5.7).
    TooLarge {
        bytes: usize,
        lines: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    pub old_path: String,
    pub new_path: String,
    pub status: RawStatus,
    pub old_mode: u32,
    pub new_mode: u32,
    pub content: DiffContent,
}

impl FileDiff {
    pub fn mode_changed(&self) -> bool {
        self.old_mode != 0 && self.new_mode != 0 && self.old_mode != self.new_mode
    }
    pub fn is_symlink(&self) -> bool {
        self.new_mode == 0o120000 || self.old_mode == 0o120000
    }
    pub fn text(&self) -> Option<&Arc<DiffText>> {
        match &self.content {
            DiffContent::Text(t) => Some(t),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DiffOptions {
    pub ignore_whitespace: bool,
    pub context: u32,
    /// Skip the large-diff limits (bench builds, or "load anyway").
    pub force_large: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self { ignore_whitespace: false, context: 3, force_large: false }
    }
}

fn base_diff_args(opts: &DiffOptions) -> Vec<String> {
    let mut v: Vec<String> = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--patch-with-raw",
        "-z",
        "--no-color",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
        "-M",
        "--full-index",
        // Full OIDs in the raw lines too (R-69 reads HEAD's blob from them).
        "--no-abbrev",
        // Like status: a submodule it lists must have a diff (R-24).
        "--ignore-submodules=none",
        // A user's `diff.submodule=log`/`diff` replaces the `diff --git`
        // section and its `Subproject commit` lines (R-70).
        "--submodule=short",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    v.push(format!("--unified={}", opts.context));
    if opts.ignore_whitespace {
        v.push("--ignore-all-space".into());
    }
    v
}

/// The OID of the empty tree in this repository's hash format (§5.4).
pub async fn empty_tree(runner: &GitRunner, workdir: &Path) -> Result<String, GitError> {
    Ok(runner.cmd(workdir).light().args(["hash-object", "-t", "tree", "--stdin"]).stdin(Vec::new()).run().await?.stdout_trimmed())
}

/// HEAD vs the working tree for one changed file (the Changes tab).
/// `head` is `None` on a branch with no commits yet.
pub async fn working_tree_diff(
    runner: &GitRunner,
    workdir: &Path,
    head: Option<&str>,
    path: &str,
    old_path: Option<&str>,
    untracked: bool,
    opts: DiffOptions,
) -> Result<FileDiff, GitError> {
    if untracked {
        let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let out = runner.cmd(workdir).light().args(base_diff_args(&opts)).args(["--no-index", "--", null, path]).ok_codes(&[0, 1]).run().await?;
        if !out.stderr.trim().is_empty() && out.stdout.is_empty() {
            return Err(GitError::from_output(out));
        }
        let mut files = parse_diff_output(&out.stdout, &opts);
        let mut f = files.pop().unwrap_or_else(|| empty_file(path, RawStatus::Added));
        f.old_path = path.to_string();
        f.new_path = path.to_string();
        f.status = RawStatus::Added;
        return Ok(f);
    }
    let base = match head {
        Some(h) => h.to_string(),
        None => empty_tree(runner, workdir).await?,
    };
    let diff_against = |index: Option<&Path>| {
        let mut cmd = runner.cmd(workdir).light().args(base_diff_args(&opts)).arg(&base).arg("--");
        if let Some(index) = index {
            cmd = cmd.index_file(index);
        }
        if let Some(op) = old_path {
            cmd = cmd.arg(literal_pathspec(op));
        }
        cmd.arg(literal_pathspec(path)).run()
    };
    let out = diff_against(None).await?;
    let removed_from_index = || {
        let (raw, _) = parse_raw(&out.stdout);
        raw.into_iter().find(|e| e.status == RawStatus::Deleted && e.old_path == path && e.old_mode != 0o160000)
    };
    let found = parse_diff_output(&out.stdout, &opts).into_iter().find(|f| f.new_path == path || f.old_path == path);
    match found {
        Some(f) if f.status == RawStatus::Deleted && old_path.is_none() && is_file_or_link(&workdir.join(path)) => {
            let Some(entry) = removed_from_index() else { return Ok(f) };
            // R-69: after `git rm --cached f` with `f` kept, `git diff HEAD`
            // skips the worktree file (it's untracked), so the row's diff
            // is a full deletion. Compare HEAD's `f` with the worktree's via
            // a throwaway index holding just HEAD's entry; Git still applies
            // the file's filters (eol, clean) like any tracked file.
            let tmp = crate::rebase::tempfile_dir::TempDir::new_in(&std::env::temp_dir(), "gh-rustop-diff-")?;
            let index = tmp.path().join("index");
            let mut info = format!("{:o} {}\t", entry.old_mode, entry.old_oid).into_bytes();
            info.extend_from_slice(path.as_bytes());
            info.push(0);
            runner.cmd(workdir).index_file(&index).args(["update-index", "-z", "--index-info"]).stdin(info).run().await?;
            let out = diff_against(Some(&index)).await?;
            Ok(parse_diff_output(&out.stdout, &opts).into_iter().find(|f| f.new_path == path).unwrap_or_else(|| empty_file(path, RawStatus::Modified)))
        }
        Some(f) => Ok(f),
        None => Ok(empty_file(path, RawStatus::Modified)),
    }
}

fn is_file_or_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file() || m.file_type().is_symlink())
}

/// True when the working tree's `path` has exactly HEAD's content and mode
/// (whitespace included), however the index differs (R-21).
pub async fn worktree_matches_head(runner: &GitRunner, workdir: &Path, head: &str, path: &str) -> Result<bool, GitError> {
    let out = runner
        .cmd(workdir)
        .light()
        .args(["diff", "--quiet", "--no-ext-diff", "--no-textconv", "--ignore-submodules=none", head, "--"])
        .arg(literal_pathspec(path))
        .ok_codes(&[0, 1])
        .run()
        .await?;
    Ok(out.exit_code == 0)
}

/// The list of files changed by a commit (history commit detail).
pub async fn commit_files(runner: &GitRunner, workdir: &Path, commit: &str, parent: Option<&str>) -> Result<Vec<RawEntry>, GitError> {
    let base = match parent {
        Some(p) => p.to_string(),
        None => empty_tree(runner, workdir).await?,
    };
    let out = runner
        .cmd(workdir)
        .light()
        .args(["diff", "--no-ext-diff", "--raw", "-z", "-M", "--no-abbrev", "--no-relative", "--ignore-submodules=none", &base, commit])
        .run()
        .await?;
    Ok(parse_raw(&out.stdout).0)
}

/// Lines added and deleted in each file [`commit_files`] lists, in the same
/// order; `None` for a binary file.
pub async fn commit_line_counts(runner: &GitRunner, workdir: &Path, commit: &str, parent: &str) -> Result<Vec<Option<(u32, u32)>>, GitError> {
    let out = runner
        .cmd(workdir)
        .light()
        .args(["diff", "--no-ext-diff", "--numstat", "-z", "-M", "--no-relative", "--ignore-submodules=none", parent, commit])
        .run()
        .await?;
    Ok(parse_line_counts(&out.stdout))
}

fn parse_line_counts(bytes: &[u8]) -> Vec<Option<(u32, u32)>> {
    let mut fields = bytes.split(|b| *b == 0);
    let mut counts = Vec::new();
    while let Some(field) = fields.next().filter(|f| !f.is_empty()) {
        let mut parts = field.splitn(3, |b| *b == b'\t');
        let mut number = || std::str::from_utf8(parts.next()?).ok()?.parse().ok();
        counts.push(number().zip(number()));
        // A rename leaves the path empty and puts both paths after it.
        if parts.next().is_none_or(<[u8]>::is_empty) {
            fields.nth(1);
        }
    }
    counts
}

/// One file's diff inside a commit.
pub async fn commit_file_diff(
    runner: &GitRunner,
    workdir: &Path,
    commit: &str,
    parent: Option<&str>,
    path: &str,
    old_path: Option<&str>,
    opts: DiffOptions,
) -> Result<FileDiff, GitError> {
    let base = match parent {
        Some(p) => p.to_string(),
        None => empty_tree(runner, workdir).await?,
    };
    let mut cmd = runner.cmd(workdir).light().args(base_diff_args(&opts)).arg(&base).arg(commit).arg("--");
    if let Some(op) = old_path {
        cmd = cmd.arg(literal_pathspec(op));
    }
    cmd = cmd.arg(literal_pathspec(path));
    let out = cmd.run().await?;
    Ok(parse_diff_output(&out.stdout, &opts).into_iter().find(|f| f.new_path == path).unwrap_or_else(|| empty_file(path, RawStatus::Modified)))
}

/// Diff between two arbitrary trees/commits for a stash entry, etc.
pub async fn tree_diff(runner: &GitRunner, workdir: &Path, from: &str, to: &str, opts: DiffOptions) -> Result<Vec<FileDiff>, GitError> {
    let out = runner.cmd(workdir).light().args(base_diff_args(&opts)).arg(from).arg(to).run().await?;
    Ok(parse_diff_output(&out.stdout, &opts))
}

fn empty_file(path: &str, status: RawStatus) -> FileDiff {
    FileDiff { old_path: path.to_string(), new_path: path.to_string(), status, old_mode: 0, new_mode: 0, content: DiffContent::Empty }
}

fn parse_status_letter(s: &str) -> (RawStatus, Option<u32>) {
    let (letter, score) = s.split_at(1.min(s.len()));
    let st = match letter {
        "A" => RawStatus::Added,
        "C" => RawStatus::Copied,
        "D" => RawStatus::Deleted,
        "M" => RawStatus::Modified,
        "R" => RawStatus::Renamed,
        "T" => RawStatus::TypeChanged,
        "U" => RawStatus::Unmerged,
        _ => RawStatus::Unknown,
    };
    (st, score.parse().ok())
}

/// Parses the raw section of `-z` output. Returns the entries and the byte
/// offset where the patch section starts.
pub fn parse_raw(bytes: &[u8]) -> (Vec<RawEntry>, usize) {
    let mut entries = Vec::new();
    let mut pos = 0;
    let next_field = |pos: &mut usize| -> Option<String> {
        let rest = &bytes[*pos..];
        let end = rest.iter().position(|b| *b == 0)?;
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        *pos += end + 1;
        Some(s)
    };
    while pos < bytes.len() && bytes[pos] == b':' {
        let Some(head) = next_field(&mut pos) else { break };
        let parts: Vec<&str> = head[1..].split(' ').collect();
        if parts.len() < 5 {
            break;
        }
        let (status, score) = parse_status_letter(parts[4]);
        let p1 = next_field(&mut pos).unwrap_or_default();
        let p2 = if matches!(status, RawStatus::Renamed | RawStatus::Copied) { next_field(&mut pos).unwrap_or_default() } else { p1.clone() };
        entries.push(RawEntry {
            old_mode: u32::from_str_radix(parts[0], 8).unwrap_or(0),
            new_mode: u32::from_str_radix(parts[1], 8).unwrap_or(0),
            old_oid: parts[2].to_string(),
            new_oid: parts[3].to_string(),
            status,
            score,
            old_path: p1,
            new_path: p2,
        });
    }
    // The patch section is separated from the raw section by one NUL.
    if pos < bytes.len() && bytes[pos] == 0 {
        pos += 1;
    }
    (entries, pos)
}

/// Parses `--patch-with-raw -z` output into per-file diffs.
///
/// Raw entries and `diff --git` sections aren't one-to-one (R-22): Git
/// writes a type change (file ↔ symlink) as one raw entry but two sections
/// (delete, then add), both with the same header line. Sections are matched
/// to entries by their header (the entry's paths), and a type change gets
/// both of its sections.
pub fn parse_diff_output(bytes: &[u8], opts: &DiffOptions) -> Vec<FileDiff> {
    let (raw, patch_start) = parse_raw(bytes);
    let patch = &bytes[patch_start..];
    let sections = split_sections(patch);
    let headers: Vec<&[u8]> = sections.iter().map(|r| first_line(&patch[r.clone()])).collect();
    let mut ranges = Vec::with_capacity(raw.len());
    let mut next = 0;
    for (i, entry) in raw.iter().enumerate() {
        let start = next;
        if let Some(h) = headers.get(start).copied() {
            if header_matches(h, entry) || !raw[i + 1..].iter().any(|e| header_matches(h, e)) {
                // This entry's section; or, when the header can't be matched
                // to any entry (a path Git spells differently), the next one.
                next += 1;
                if entry.status == RawStatus::TypeChanged && headers.get(next) == Some(&h) {
                    next += 1;
                }
            }
            // Otherwise the section belongs to a later entry: this one has none.
        }
        ranges.push(start..next);
    }
    raw.into_iter().zip(ranges).map(|(entry, r)| file_diff_from_sections(entry, patch, &sections[r], opts)).collect()
}

fn first_line(section: &[u8]) -> &[u8] {
    section.split(|b| *b == b'\n').next().unwrap_or(&[])
}

/// Whether a `diff --git a/<old> b/<new>` line is this raw entry's. Either
/// path may be C-quoted by Git (R-22).
fn header_matches(header: &[u8], e: &RawEntry) -> bool {
    fn side<'a>(rest: &'a [u8], prefix: &[u8], path: &str) -> Option<&'a [u8]> {
        if rest.first() == Some(&b'"') {
            let (name, rest) = unquote_c(rest)?;
            (name.strip_prefix(prefix)? == path.as_bytes()).then_some(rest)
        } else {
            rest.strip_prefix(prefix)?.strip_prefix(path.as_bytes())
        }
    }
    (|| {
        let rest = header.strip_prefix(b"diff --git ")?;
        let rest = side(rest, b"a/", &e.old_path)?.strip_prefix(b" ")?;
        side(rest, b"b/", &e.new_path)
    })()
    .is_some_and(|rest| rest.is_empty())
}

/// Unquotes a C-style quoted name as Git writes it (`quote_c_style`): the
/// name's bytes and what follows the closing quote.
pub fn unquote_c(s: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut out = Vec::new();
    let mut i = 1;
    if s.first() != Some(&b'"') {
        return None;
    }
    while i < s.len() {
        match s[i] {
            b'"' => return Some((out, &s[i + 1..])),
            b'\\' => {
                let c = *s.get(i + 1)?;
                i += 2;
                out.push(match c {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    b'\\' | b'"' => c,
                    b'0'..=b'3' => {
                        let d = |k: usize| s.get(k).filter(|b| (b'0'..=b'7').contains(b)).map(|b| b - b'0');
                        let (d1, d2) = (d(i)?, d(i + 1)?);
                        i += 2;
                        ((c - b'0') << 6) | (d1 << 3) | d2
                    }
                    _ => return None,
                });
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Byte ranges of each `diff --git` section.
fn split_sections(patch: &[u8]) -> Vec<Range<usize>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i < patch.len() {
        if patch[i..].starts_with(b"diff --git ") || patch[i..].starts_with(b"diff --cc ") {
            starts.push(i);
        }
        match patch[i..].iter().position(|b| *b == b'\n') {
            Some(n) => i += n + 1,
            None => break,
        }
    }
    let mut ranges = Vec::new();
    for (k, s) in starts.iter().enumerate() {
        let e = starts.get(k + 1).copied().unwrap_or(patch.len());
        ranges.push(*s..e);
    }
    ranges
}

/// One entry's diff from its sections (two for a type change, which are
/// contiguous in the output, so their hunks parse as one file).
fn file_diff_from_sections(entry: RawEntry, patch: &[u8], parts: &[Range<usize>], opts: &DiffOptions) -> FileDiff {
    let section: &[u8] = match (parts.first(), parts.last()) {
        (Some(first), Some(last)) => &patch[first.start..last.end],
        _ => &[],
    };
    let binary =
        parts.iter().any(|r| contains_line_prefix(&patch[r.clone()], b"Binary files ") || contains_line_prefix(&patch[r.clone()], b"GIT binary patch"));
    let submodule = entry.old_mode == 0o160000 || entry.new_mode == 0o160000;
    let content = if submodule {
        let z = |s: &str| (!s.chars().all(|c| c == '0')).then(|| s.to_string());
        // R-70: a worktree side has no OID in the raw line (all zeros); the
        // patch has the checked-out commit as `+Subproject commit <oid>`.
        let new = z(&entry.new_oid).or_else(|| if entry.new_mode == 0o160000 { subproject_commit(section, b'+') } else { None });
        DiffContent::Submodule { old: z(&entry.old_oid), new }
    } else if binary {
        DiffContent::Binary
    } else {
        let lines = section.iter().filter(|b| **b == b'\n').count();
        if !opts.force_large && (section.len() > LARGE_DIFF_BYTES || lines > LARGE_DIFF_LINES) {
            DiffContent::TooLarge { bytes: section.len(), lines }
        } else {
            let text = parse_hunks(section);
            if text.hunks.is_empty() { DiffContent::Empty } else { DiffContent::Text(Arc::new(text)) }
        }
    };
    FileDiff { old_path: entry.old_path, new_path: entry.new_path, status: entry.status, old_mode: entry.old_mode, new_mode: entry.new_mode, content }
}

/// The OID in a `Subproject commit <oid>[-dirty]` line on the given side
/// (`+` or `-`) of a submodule's patch.
fn subproject_commit(section: &[u8], side: u8) -> Option<String> {
    section.split(|b| *b == b'\n').find_map(|l| {
        let rest = l.strip_prefix(&[side][..])?.strip_prefix(b"Subproject commit ")?;
        let s = std::str::from_utf8(rest).ok()?.trim_end();
        let oid = s.strip_suffix("-dirty").unwrap_or(s);
        (!oid.is_empty() && oid.bytes().all(|b| b.is_ascii_hexdigit()) && !oid.bytes().all(|b| b == b'0')).then(|| oid.to_string())
    })
}

fn contains_line_prefix(section: &[u8], prefix: &[u8]) -> bool {
    section.split(|b| *b == b'\n').take_while(|l| !l.starts_with(b"@@")).any(|l| l.starts_with(prefix))
}

/// Parses `@@ -a,b +c,d @@` → (a, b, c, d).
pub fn parse_hunk_header(line: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let s = std::str::from_utf8(line).ok()?;
    let s = s.strip_prefix("@@ -")?;
    let end = s.find(" @@")?;
    let s = &s[..end];
    let (old, new) = s.split_once(" +")?;
    let parse = |p: &str| -> Option<(u32, u32)> {
        match p.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((p.parse().ok()?, 1)),
        }
    };
    let (a, b) = parse(old)?;
    let (c, d) = parse(new)?;
    Some((a, b, c, d))
}

/// Parses hunks from one file's patch section into a compact `DiffText`.
pub fn parse_hunks(section: &[u8]) -> DiffText {
    let mut text = DiffText { buf: Vec::with_capacity(section.len()), lines: Vec::new(), hunks: Vec::new() };
    let mut in_hunk = false;
    let (mut old_no, mut new_no) = (0u32, 0u32);
    let mut rest = section;
    while !rest.is_empty() {
        let (line, next) = match rest.iter().position(|b| *b == b'\n') {
            Some(n) => (&rest[..n], &rest[n + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        rest = next;
        if line.starts_with(b"@@") {
            if let Some((a, b, c, d)) = parse_hunk_header(line) {
                if let Some(h) = text.hunks.last_mut() {
                    h.body.end = text.lines.len();
                }
                let start = text.buf.len() as u32;
                text.buf.extend_from_slice(line);
                let header = text.lines.len();
                text.lines.push(DiffLine { start, len: line.len() as u32, kind: LineKind::HunkHeader, old_no: None, new_no: None, no_newline: false });
                text.hunks.push(Hunk { old_start: a, old_count: b, new_start: c, new_count: d, header, body: header + 1..header + 1 });
                old_no = a;
                new_no = c;
                in_hunk = true;
                continue;
            }
        }
        if !in_hunk {
            continue;
        }
        let Some(&first) = line.first() else {
            // A completely empty line inside a hunk is a context line whose
            // content is empty (some tools strip the leading space).
            push_line(&mut text, b"", LineKind::Context, &mut old_no, &mut new_no);
            continue;
        };
        match first {
            b' ' => push_line(&mut text, &line[1..], LineKind::Context, &mut old_no, &mut new_no),
            b'+' => push_line(&mut text, &line[1..], LineKind::Add, &mut old_no, &mut new_no),
            b'-' => push_line(&mut text, &line[1..], LineKind::Delete, &mut old_no, &mut new_no),
            b'\\' => {
                if let Some(l) = text.lines.last_mut() {
                    l.no_newline = true;
                }
            }
            _ => {
                // Start of the next section's header or trailing garbage.
                in_hunk = false;
            }
        }
    }
    if let Some(h) = text.hunks.last_mut() {
        h.body.end = text.lines.len();
    }
    text.buf.shrink_to_fit();
    text.lines.shrink_to_fit();
    text
}

fn push_line(text: &mut DiffText, content: &[u8], kind: LineKind, old_no: &mut u32, new_no: &mut u32) {
    let start = text.buf.len() as u32;
    text.buf.extend_from_slice(content);
    let (o, n) = match kind {
        LineKind::Context => {
            let r = (Some(*old_no), Some(*new_no));
            *old_no += 1;
            *new_no += 1;
            r
        }
        LineKind::Add => {
            let r = (None, Some(*new_no));
            *new_no += 1;
            r
        }
        LineKind::Delete => {
            let r = (Some(*old_no), None);
            *old_no += 1;
            r
        }
        LineKind::HunkHeader => (None, None),
    };
    text.lines.push(DiffLine { start, len: content.len() as u32, kind, old_no: o, new_no: n, no_newline: false });
}

/// Word-level highlights within a pair of changed lines (F2), computed with
/// imara-diff over word tokens. Returns byte ranges that differ in each line.
pub fn word_diff(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};

    struct WordIter<'a> {
        src: &'a str,
        ranges: std::slice::Iter<'a, Range<usize>>,
    }
    impl<'a> Iterator for WordIter<'a> {
        type Item = &'a str;
        #[inline]
        fn next(&mut self) -> Option<Self::Item> {
            self.ranges.next().map(|r| &self.src[r.start..r.end])
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            self.ranges.size_hint()
        }
    }
    struct Words<'a> {
        src: &'a str,
        ranges: &'a [Range<usize>],
    }
    impl<'a> TokenSource for Words<'a> {
        type Token = &'a str;
        type Tokenizer = WordIter<'a>;
        fn tokenize(&self) -> Self::Tokenizer {
            WordIter { src: self.src, ranges: self.ranges.iter() }
        }
        fn estimate_tokens(&self) -> u32 {
            self.ranges.len() as u32
        }
    }
    // Long lines would make highlights noisy and slow; skip them.
    if old.len() > 2000 || new.len() > 2000 {
        return (Vec::new(), Vec::new());
    }
    let old_tokens = tokenize_words(old);
    let new_tokens = tokenize_words(new);
    let input = InternedInput::new(Words { src: old, ranges: &old_tokens }, Words { src: new, ranges: &new_tokens });
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);
    let mut a = Vec::new();
    let mut b = Vec::new();
    for h in diff.hunks() {
        if h.before.start < h.before.end {
            let s = old_tokens[h.before.start as usize].start;
            let e = old_tokens[h.before.end as usize - 1].end;
            a.push(s..e);
        }
        if h.after.start < h.after.end {
            let s = new_tokens[h.after.start as usize].start;
            let e = new_tokens[h.after.end as usize - 1].end;
            b.push(s..e);
        }
    }
    (a, b)
}

/// Splits into runs of word characters, runs of whitespace, and single
/// punctuation characters.
pub fn tokenize_words(s: &str) -> Vec<Range<usize>> {
    #[derive(PartialEq, Clone, Copy)]
    enum C {
        Word,
        Space,
        Punct,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            C::Word
        } else if c.is_whitespace() {
            C::Space
        } else {
            C::Punct
        }
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut cur: Option<C> = None;
    for (i, ch) in s.char_indices() {
        let c = class(ch);
        match cur {
            Some(p) if p == c && c != C::Punct => {}
            Some(_) => {
                out.push(start..i);
                start = i;
            }
            None => start = i,
        }
        cur = Some(c);
    }
    if cur.is_some() {
        out.push(start..s.len());
    }
    out
}

/// Errors for invalid inputs to diff functions.
pub fn invalid(msg: &str) -> GitError {
    GitError::new(GitErrorKind::InvalidArgument, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_line_counts_of_renames_and_binaries() {
        let out = b"3\t1\ta\tb.txt\0-\t-\tpic.png\x000\t2\t\0old.txt\0new.txt\x005\t0\tz.txt\0";
        assert_eq!(parse_line_counts(out), [Some((3, 1)), None, Some((0, 2)), Some((5, 0))]);
        assert_eq!(parse_line_counts(b""), []);
    }

    #[test]
    fn parses_raw_and_patch() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b":100644 100644 aaaa bbbb M\0f.txt\0");
        bytes.extend_from_slice(b":100644 100644 cccc dddd R090\0old.txt\0new.txt\0");
        bytes.push(0);
        bytes.extend_from_slice(
            b"diff --git a/f.txt b/f.txt\nindex aaaa..bbbb 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n\\ No newline at end of file\n",
        );
        bytes.extend_from_slice(b"diff --git a/old.txt b/new.txt\nsimilarity index 90%\nrename from old.txt\nrename to new.txt\n");
        let files = parse_diff_output(&bytes, &DiffOptions::default());
        assert_eq!(files.len(), 2);
        let t = files[0].text().unwrap();
        assert_eq!(t.hunks.len(), 1);
        assert_eq!(t.lines.len(), 4);
        assert_eq!(t.line_str(3), "B");
        assert!(t.lines[3].no_newline);
        assert_eq!(t.lines[2].old_no, Some(2));
        assert_eq!(t.lines[3].new_no, Some(2));
        assert_eq!(files[1].status, RawStatus::Renamed);
        assert_eq!(files[1].old_path, "old.txt");
        assert_eq!(files[1].new_path, "new.txt");
        assert_eq!(files[1].content, DiffContent::Empty);
    }

    #[test]
    fn hunk_headers() {
        assert_eq!(parse_hunk_header(b"@@ -1,2 +3 @@ fn x"), Some((1, 2, 3, 1)));
        assert_eq!(parse_hunk_header(b"@@ -0,0 +1,3 @@"), Some((0, 0, 1, 3)));
    }

    #[test]
    fn detects_binary() {
        let mut bytes = b":100644 100644 a b M\0x.png\0\0".to_vec();
        bytes.extend_from_slice(b"diff --git a/x.png b/x.png\nindex a..b 100644\nBinary files a/x.png and b/x.png differ\n");
        let f = parse_diff_output(&bytes, &DiffOptions::default());
        assert_eq!(f[0].content, DiffContent::Binary);
    }

    /// `--patch-with-raw -z` output for a file → symlink type change `f`,
    /// then a modified `g`, then a symlink → file type change `s` (R-22).
    fn type_change_output() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b":100644 120000 b77b4eb 0000000 T\0f\0:100644 100644 01058d8 0000000 M\0g\0:120000 100644 7937c68 0000000 T\0s\0\0");
        b.extend_from_slice(b"diff --git a/f b/f\ndeleted file mode 100644\nindex b77b4eb..0000000\n--- a/f\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n");
        b.extend_from_slice(
            b"diff --git a/f b/f\nnew file mode 120000\nindex 0000000..7937c68\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n+g\n\\ No newline at end of file\n",
        );
        b.extend_from_slice(b"diff --git a/g b/g\nindex 01058d8..247c4ab 100644\n--- a/g\n+++ b/g\n@@ -1 +1 @@\n-g\n+g2\n");
        b.extend_from_slice(
            b"diff --git a/s b/s\ndeleted file mode 120000\nindex 7937c68..0000000\n--- a/s\n+++ /dev/null\n@@ -1 +0,0 @@\n-g\n\\ No newline at end of file\n",
        );
        b.extend_from_slice(b"diff --git a/s b/s\nnew file mode 100644\nindex 0000000..bfe47d3\n--- /dev/null\n+++ b/s\n@@ -0,0 +1 @@\n+now file\n");
        b
    }

    fn changes(f: &FileDiff) -> Vec<(LineKind, String)> {
        let t = f.text().unwrap();
        (0..t.lines.len()).filter(|i| t.is_change(*i)).map(|i| (t.lines[i].kind, t.line_str(i).into_owned())).collect()
    }

    #[test]
    fn type_change_sections_dont_shift_later_files() {
        let files = parse_diff_output(&type_change_output(), &DiffOptions::default());
        assert_eq!(files.len(), 3);
        assert_eq!((files[0].new_path.as_str(), files[0].status), ("f", RawStatus::TypeChanged));
        // Both sides of the type change, in one diff.
        assert_eq!(changes(&files[0]), vec![(LineKind::Delete, "x".into()), (LineKind::Delete, "y".into()), (LineKind::Add, "g".into())]);
        assert_eq!(files[0].text().unwrap().hunks.len(), 2);
        // The next file gets its own patch, not the symlink's.
        assert_eq!(files[1].new_path, "g");
        assert_eq!(changes(&files[1]), vec![(LineKind::Delete, "g".into()), (LineKind::Add, "g2".into())]);
        // Symlink → file keeps both of its sections too.
        assert_eq!((files[2].new_path.as_str(), files[2].status), ("s", RawStatus::TypeChanged));
        assert_eq!(changes(&files[2]), vec![(LineKind::Delete, "g".into()), (LineKind::Add, "now file".into())]);
    }

    #[test]
    fn entry_without_a_section_gets_none() {
        // A section is matched by its header, so an entry Git wrote no patch
        // for doesn't take the next file's.
        let mut b = b":100644 100644 a b M\0e.txt\0:100644 100644 c d M\0g.txt\0\0".to_vec();
        b.extend_from_slice(b"diff --git a/g.txt b/g.txt\nindex c..d 100644\n--- a/g.txt\n+++ b/g.txt\n@@ -1 +1 @@\n-g\n+G\n");
        let files = parse_diff_output(&b, &DiffOptions::default());
        assert_eq!(files[0].content, DiffContent::Empty);
        assert_eq!(changes(&files[1]), vec![(LineKind::Delete, "g".into()), (LineKind::Add, "G".into())]);
    }

    #[test]
    fn quoted_headers_are_matched() {
        let mut b = b":000000 100644 0 a A\0t\tab\0:000000 100644 0 b A\0z.txt\0\0".to_vec();
        b.extend_from_slice(b"diff --git \"a/t\\tab\" \"b/t\\tab\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/t\\tab\"\n@@ -0,0 +1 @@\n+q\n");
        b.extend_from_slice(b"diff --git a/z.txt b/z.txt\nnew file mode 100644\n--- /dev/null\n+++ b/z.txt\n@@ -0,0 +1 @@\n+z\n");
        let files = parse_diff_output(&b, &DiffOptions::default());
        assert_eq!(changes(&files[0]), vec![(LineKind::Add, "q".into())]);
        assert_eq!(changes(&files[1]), vec![(LineKind::Add, "z".into())]);
    }

    #[test]
    fn c_quoted_headers_are_unquoted() {
        // R-22: Git writes BEL as `\a`, other controls and (with
        // core.quotepath) non-ASCII bytes as octal.
        assert_eq!(unquote_c(b"\"a/x\\a\\b\\f\\n\\r\\t\\v\\\\\\\"\\303\\251\" rest"), Some((b"a/x\x07\x08\x0c\n\r\t\x0b\\\"\xc3\xa9".to_vec(), &b" rest"[..])));
        assert_eq!(unquote_c(b"\"a/unterminated"), None);
        assert_eq!(unquote_c(b"\"a/bad\\q\""), None);
        let e = |old: &str, new: &str| RawEntry {
            old_mode: 0o100644,
            new_mode: 0o100644,
            old_oid: "0".into(),
            new_oid: "0".into(),
            status: RawStatus::Renamed,
            score: None,
            old_path: old.into(),
            new_path: new.into(),
        };
        assert!(header_matches(b"diff --git \"a/b\\al\" \"b/b\\al\"", &e("b\x07l", "b\x07l")));
        assert!(header_matches(b"diff --git \"a/b\\007l\" b/c d", &e("b\x07l", "c d")));
        assert!(header_matches(b"diff --git a/a b/c \"b/\\303\\251\"", &e("a b/c", "\u{e9}")));
        assert!(!header_matches(b"diff --git a/a b/a", &e("a", "a b/a")));
        assert!(!header_matches(b"diff --git a/ab b/ab", &e("a", "a")));
    }

    #[test]
    fn bell_named_file_keeps_its_own_section() {
        // R-22: `s` has no section (a submodule under diff.submodule=log, say);
        // the BEL-named file's `\a`-quoted header must not be given to it.
        let mut b = b":160000 160000 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 M\0s\0".to_vec();
        b.extend_from_slice(b":000000 100644 0 b A\0b\x07l\0\0");
        b.extend_from_slice(b"diff --git \"a/b\\al\" \"b/b\\al\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/b\\al\"\n@@ -0,0 +1 @@\n+bell\n");
        let files = parse_diff_output(&b, &DiffOptions::default());
        assert_eq!(files[0].new_path, "s");
        assert!(matches!(files[0].content, DiffContent::Submodule { .. }));
        assert_eq!(files[1].new_path, "b\x07l");
        assert_eq!(changes(&files[1]), vec![(LineKind::Add, "bell".into())]);
    }

    #[test]
    fn worktree_submodule_shows_new_commit() {
        // R-70: the raw line has zeros for the worktree side.
        let old = "908f3b046c960f73c60755e9c4f1c2af3dcc0310";
        let new = "614e363586f7127f804e93601a67434ffec61da8";
        for suffix in ["", "-dirty"] {
            let mut b = format!(":160000 160000 {old} 0000000000000000000000000000000000000000 M\0sub\0\0").into_bytes();
            b.extend_from_slice(
                format!("diff --git a/sub b/sub\nindex 908f3b0..614e363 160000\n--- a/sub\n+++ b/sub\n@@ -1 +1 @@\n-Subproject commit {old}\n+Subproject commit {new}{suffix}\n")
                    .as_bytes(),
            );
            let files = parse_diff_output(&b, &DiffOptions::default());
            assert_eq!(files[0].content, DiffContent::Submodule { old: Some(old.into()), new: Some(new.into()) }, "suffix {suffix:?}");
        }
        // A removed submodule still has no new side.
        let b = format!(
            ":160000 000000 {old} 0000000000000000000000000000000000000000 D\0sub\0\0diff --git a/sub b/sub\ndeleted file mode 160000\n--- a/sub\n+++ /dev/null\n@@ -1 +0,0 @@\n-Subproject commit {old}\n"
        );
        let files = parse_diff_output(b.as_bytes(), &DiffOptions::default());
        assert_eq!(files[0].content, DiffContent::Submodule { old: Some(old.into()), new: None });
    }

    #[test]
    fn same_changes_ignores_context() {
        let a = parse_hunks(b"@@ -1,3 +1,3 @@\n x\n-y\n+Y\n z\n");
        let b = parse_hunks(b"@@ -2 +2 @@\n-y\n+Y\n");
        assert!(a.same_changes(&b));
        let c = parse_hunks(b"@@ -2 +2 @@\n-y\n+Z\n");
        assert!(!a.same_changes(&c));
    }

    #[test]
    fn word_diff_highlights_changed_words() {
        let (a, b) = word_diff("let x = foo(1);", "let x = bar(1);");
        assert_eq!(a, vec![8..11]);
        assert_eq!(b, vec![8..11]);
    }
}
