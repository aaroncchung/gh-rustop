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
    Submodule { old: Option<String>, new: Option<String> },
    /// Over the large-diff limits and not forced (§5.7).
    TooLarge { bytes: usize, lines: usize },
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
    Ok(runner
        .cmd(workdir)
        .args(["hash-object", "-t", "tree", "--stdin"])
        .stdin(Vec::new())
        .run()
        .await?
        .stdout_trimmed())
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
        let out = runner
            .cmd(workdir)
            .args(base_diff_args(&opts))
            .args(["--no-index", "--", null, path])
            .ok_codes(&[0, 1])
            .run()
            .await?;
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
    let mut cmd = runner.cmd(workdir).args(base_diff_args(&opts)).arg(&base).arg("--");
    if let Some(op) = old_path {
        cmd = cmd.arg(literal_pathspec(op));
    }
    cmd = cmd.arg(literal_pathspec(path));
    let out = cmd.run().await?;
    let files = parse_diff_output(&out.stdout, &opts);
    Ok(files
        .into_iter()
        .find(|f| f.new_path == path || f.old_path == path)
        .unwrap_or_else(|| empty_file(path, RawStatus::Modified)))
}

/// The list of files changed by a commit (history commit detail).
pub async fn commit_files(
    runner: &GitRunner,
    workdir: &Path,
    commit: &str,
    parent: Option<&str>,
) -> Result<Vec<RawEntry>, GitError> {
    let base = match parent {
        Some(p) => p.to_string(),
        None => empty_tree(runner, workdir).await?,
    };
    let out = runner
        .cmd(workdir)
        .args(["diff", "--no-ext-diff", "--raw", "-z", "-M", "--full-index", "--no-relative", &base, commit])
        .run()
        .await?;
    Ok(parse_raw(&out.stdout).0)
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
    let mut cmd = runner.cmd(workdir).args(base_diff_args(&opts)).arg(&base).arg(commit).arg("--");
    if let Some(op) = old_path {
        cmd = cmd.arg(literal_pathspec(op));
    }
    cmd = cmd.arg(literal_pathspec(path));
    let out = cmd.run().await?;
    Ok(parse_diff_output(&out.stdout, &opts)
        .into_iter()
        .find(|f| f.new_path == path)
        .unwrap_or_else(|| empty_file(path, RawStatus::Modified)))
}

/// Diff between two arbitrary trees/commits for a stash entry, etc.
pub async fn tree_diff(
    runner: &GitRunner,
    workdir: &Path,
    from: &str,
    to: &str,
    opts: DiffOptions,
) -> Result<Vec<FileDiff>, GitError> {
    let out = runner.cmd(workdir).args(base_diff_args(&opts)).arg(from).arg(to).run().await?;
    Ok(parse_diff_output(&out.stdout, &opts))
}

fn empty_file(path: &str, status: RawStatus) -> FileDiff {
    FileDiff {
        old_path: path.to_string(),
        new_path: path.to_string(),
        status,
        old_mode: 0,
        new_mode: 0,
        content: DiffContent::Empty,
    }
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
        let p2 = if matches!(status, RawStatus::Renamed | RawStatus::Copied) {
            next_field(&mut pos).unwrap_or_default()
        } else {
            p1.clone()
        };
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
pub fn parse_diff_output(bytes: &[u8], opts: &DiffOptions) -> Vec<FileDiff> {
    let (raw, patch_start) = parse_raw(bytes);
    let patch = &bytes[patch_start..];
    let sections = split_sections(patch);
    let mut out = Vec::with_capacity(raw.len());
    for (i, entry) in raw.into_iter().enumerate() {
        let section = sections.get(i).map(|r| &patch[r.clone()]).unwrap_or(&[]);
        out.push(file_diff_from_section(entry, section, opts));
    }
    out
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

fn file_diff_from_section(entry: RawEntry, section: &[u8], opts: &DiffOptions) -> FileDiff {
    let submodule = entry.old_mode == 0o160000 || entry.new_mode == 0o160000;
    let content = if submodule {
        let z = |s: &str| (!s.chars().all(|c| c == '0')).then(|| s.to_string());
        DiffContent::Submodule { old: z(&entry.old_oid), new: z(&entry.new_oid) }
    } else if contains_line_prefix(section, b"Binary files ") || contains_line_prefix(section, b"GIT binary patch") {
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
    FileDiff {
        old_path: entry.old_path,
        new_path: entry.new_path,
        status: entry.status,
        old_mode: entry.old_mode,
        new_mode: entry.new_mode,
        content,
    }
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
                text.lines.push(DiffLine {
                    start,
                    len: line.len() as u32,
                    kind: LineKind::HunkHeader,
                    old_no: None,
                    new_no: None,
                    no_newline: false,
                });
                text.hunks.push(Hunk {
                    old_start: a,
                    old_count: b,
                    new_start: c,
                    new_count: d,
                    header,
                    body: header + 1..header + 1,
                });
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

    struct Words<'a>(&'a str);
    impl<'a> TokenSource for Words<'a> {
        type Token = &'a str;
        type Tokenizer = std::vec::IntoIter<&'a str>;
        fn tokenize(&self) -> Self::Tokenizer {
            tokenize_words(self.0).into_iter().map(|r| &self.0[r]).collect::<Vec<_>>().into_iter()
        }
        fn estimate_tokens(&self) -> u32 {
            (self.0.len() / 4) as u32
        }
    }
    // Long lines would make highlights noisy and slow; skip them.
    if old.len() > 2000 || new.len() > 2000 {
        return (Vec::new(), Vec::new());
    }
    let old_tokens = tokenize_words(old);
    let new_tokens = tokenize_words(new);
    let input = InternedInput::new(Words(old), Words(new));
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
    fn parses_raw_and_patch() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b":100644 100644 aaaa bbbb M\0f.txt\0");
        bytes.extend_from_slice(b":100644 100644 cccc dddd R090\0old.txt\0new.txt\0");
        bytes.push(0);
        bytes.extend_from_slice(
            b"diff --git a/f.txt b/f.txt\nindex aaaa..bbbb 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n a\n-b\n+B\n\\ No newline at end of file\n",
        );
        bytes.extend_from_slice(
            b"diff --git a/old.txt b/new.txt\nsimilarity index 90%\nrename from old.txt\nrename to new.txt\n",
        );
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

    #[test]
    fn word_diff_highlights_changed_words() {
        let (a, b) = word_diff("let x = foo(1);", "let x = bar(1);");
        assert_eq!(a, vec![8..11]);
        assert_eq!(b, vec![8..11]);
    }
}
