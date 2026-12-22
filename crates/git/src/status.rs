//! `git status --porcelain=v2 -z --branch --untracked-files=all` (§5.4).

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::errors::GitError;
use crate::runner::GitRunner;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Conflicted,
    TypeChanged,
    /// Differs only between HEAD and the index; the working tree matches
    /// HEAD (§5.5 last paragraph). Its diff is empty and it can't be checked.
    IndexOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
    BothModified,
    BothAdded,
    BothDeleted,
    AddedByUs,
    AddedByThem,
    DeletedByUs,
    DeletedByThem,
}

impl ConflictKind {
    fn from_xy(xy: &str) -> Self {
        match xy {
            "DD" => Self::BothDeleted,
            "AU" => Self::AddedByUs,
            "UD" => Self::DeletedByThem,
            "UA" => Self::AddedByThem,
            "DU" => Self::DeletedByUs,
            "AA" => Self::BothAdded,
            _ => Self::BothModified,
        }
    }

    /// Deleted/modified conflicts offer "Keep file" / "Delete file" (F5).
    pub fn is_delete_modify(self) -> bool {
        matches!(self, Self::DeletedByUs | Self::DeletedByThem)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// For renames and copies: the path in HEAD.
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    pub conflict: Option<ConflictKind>,
    /// True when the index differs from HEAD for this path (staged elsewhere).
    pub staged: bool,
    pub submodule: bool,
    pub mode_head: Option<u32>,
    pub mode_worktree: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchStatus {
    /// None on a branch with no commits yet.
    pub oid: Option<String>,
    /// None when HEAD is detached.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingStatus {
    pub branch: BranchStatus,
    pub files: Vec<FileChange>,
}

impl WorkingStatus {
    pub fn has_conflicts(&self) -> bool {
        self.files.iter().any(|f| f.kind == ChangeKind::Conflicted)
    }

    /// True if anything at all would show in the Changes list.
    pub fn is_dirty(&self) -> bool {
        !self.files.is_empty()
    }

    /// Paths whose index differs from HEAD (staged elsewhere, §5.5).
    pub fn has_staged(&self) -> bool {
        self.files.iter().any(|f| f.staged && f.kind != ChangeKind::Conflicted)
    }
}

pub async fn status(runner: &GitRunner, workdir: &Path) -> Result<WorkingStatus, GitError> {
    let out = runner
        .cmd(workdir)
        .light()
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all", "--ignore-submodules=none"])
        .run()
        .await?;
    Ok(parse_status(&out.stdout))
}

fn parse_mode_bytes(b: &[u8]) -> Option<u32> {
    let mut val = 0u32;
    if b.is_empty() {
        return None;
    }
    for &c in b {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        val = val.checked_mul(8)?.checked_add(u32::from(c - b'0'))?;
    }
    (val != 0).then_some(val)
}

#[inline]
fn next_space_token<'a>(slice: &mut &'a [u8]) -> Option<&'a [u8]> {
    let pos = slice.iter().position(|&b| b == b' ')?;
    let tok = &slice[..pos];
    *slice = &slice[pos + 1..];
    Some(tok)
}

pub fn parse_status(bytes: &[u8]) -> WorkingStatus {
    let mut st = WorkingStatus::default();
    if bytes.len() > 256 {
        let mut count = 0usize;
        let mut scan = bytes.split(|&b| b == 0);
        while let Some(rec) = scan.next() {
            match rec.first().copied() {
                Some(b'1' | b'u' | b'?') => count += 1,
                Some(b'2') => {
                    count += 1;
                    let _ = scan.next();
                }
                _ => {}
            }
        }
        st.files.reserve_exact(count);
    }
    // Paths with a staged deletion and nothing in the worktree per Git (`D.`):
    // after `git rm --cached` the file is still there and is also listed as
    // untracked (R-69).
    let mut staged_deletions: HashSet<String> = HashSet::new();
    let mut fields = bytes.split(|&b| b == 0);
    while let Some(rec) = fields.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix(b"# ") {
            if let Some(v) = h.strip_prefix(b"branch.oid ") {
                if v != b"(initial)" {
                    st.branch.oid = Some(String::from_utf8_lossy(v).into_owned());
                }
            } else if let Some(v) = h.strip_prefix(b"branch.head ") {
                if v != b"(detached)" {
                    st.branch.head = Some(String::from_utf8_lossy(v).into_owned());
                }
            } else if let Some(v) = h.strip_prefix(b"branch.upstream ") {
                st.branch.upstream = Some(String::from_utf8_lossy(v).into_owned());
            } else if let Some(v) = h.strip_prefix(b"branch.ab ") {
                if let Ok(s) = std::str::from_utf8(v) {
                    let mut it = s.split(' ');
                    st.branch.ahead = it.next().and_then(|a| a.trim_start_matches('+').parse().ok()).unwrap_or(0);
                    st.branch.behind = it.next().and_then(|b| b.trim_start_matches('-').parse().ok()).unwrap_or(0);
                }
            }
            continue;
        }
        let kind = rec[0];
        match kind {
            b'1' | b'2' => {
                // 1 XY sub mH mI mW hH hI path
                // 2 XY sub mH mI mW hH hI Xscore path\0origPath
                let mut rest = rec;
                let Some(_) = next_space_token(&mut rest) else { continue };
                let Some(xy) = next_space_token(&mut rest) else { continue };
                let Some(sub_b) = next_space_token(&mut rest) else { continue };
                let Some(mh_b) = next_space_token(&mut rest) else { continue };
                let Some(_mi_b) = next_space_token(&mut rest) else { continue };
                let Some(mw_b) = next_space_token(&mut rest) else { continue };
                let Some(_hh_b) = next_space_token(&mut rest) else { continue };
                let Some(_hi_b) = next_space_token(&mut rest) else { continue };
                let xscore = if kind == b'2' {
                    let Some(xs) = next_space_token(&mut rest) else { continue };
                    xs
                } else {
                    &[]
                };
                if xy.len() < 2 {
                    continue;
                }
                let (x, y) = (xy[0], xy[1]);
                let sub = sub_b.first() == Some(&b'S');
                let m_head = parse_mode_bytes(mh_b);
                let m_wt = parse_mode_bytes(mw_b);
                let path = String::from_utf8_lossy(rest).into_owned();
                let old_path = if kind == b'2' { fields.next().map(|f| String::from_utf8_lossy(f).into_owned()) } else { None };
                // R-69: whether HEAD has the path comes from its HEAD mode,
                // not from X: an intent-to-add file (`git add -N`) is `.A`.
                let head_exists = m_head.is_some();
                let wt_exists = y != b'D' && !(x == b'D' && y == b'.');
                let ck = if kind == b'2' {
                    if xscore.first() == Some(&b'C') { ChangeKind::Copied } else { ChangeKind::Renamed }
                } else if x == b'T' || y == b'T' {
                    ChangeKind::TypeChanged
                } else {
                    match (head_exists, wt_exists) {
                        (false, true) => ChangeKind::Added,
                        (true, false) => ChangeKind::Deleted,
                        (true, true) => ChangeKind::Modified,
                        (false, false) => ChangeKind::IndexOnly,
                    }
                };
                if kind == b'1' && x == b'D' && y == b'.' {
                    staged_deletions.insert(path.clone());
                }
                st.files.push(FileChange {
                    path,
                    old_path,
                    kind: ck,
                    conflict: None,
                    staged: x != b'.',
                    submodule: sub,
                    mode_head: m_head,
                    mode_worktree: m_wt,
                });
            }
            b'u' => {
                // u XY sub m1 m2 m3 mW h1 h2 h3 path
                let mut rest = rec;
                let Some(_) = next_space_token(&mut rest) else { continue };
                let Some(xy) = next_space_token(&mut rest) else { continue };
                let Some(sub_b) = next_space_token(&mut rest) else { continue };
                let Some(_m1) = next_space_token(&mut rest) else { continue };
                let Some(m2) = next_space_token(&mut rest) else { continue };
                let Some(_m3) = next_space_token(&mut rest) else { continue };
                let Some(mw) = next_space_token(&mut rest) else { continue };
                let Some(_h1) = next_space_token(&mut rest) else { continue };
                let Some(_h2) = next_space_token(&mut rest) else { continue };
                let Some(_h3) = next_space_token(&mut rest) else { continue };
                let xy_str = std::str::from_utf8(xy).unwrap_or("");
                st.files.push(FileChange {
                    path: String::from_utf8_lossy(rest).into_owned(),
                    old_path: None,
                    kind: ChangeKind::Conflicted,
                    conflict: Some(ConflictKind::from_xy(xy_str)),
                    staged: true,
                    submodule: sub_b.first() == Some(&b'S'),
                    mode_head: parse_mode_bytes(m2),
                    mode_worktree: parse_mode_bytes(mw),
                });
            }
            b'?' if rec.len() >= 2 => {
                st.files.push(FileChange {
                    path: String::from_utf8_lossy(&rec[2..]).into_owned(),
                    old_path: None,
                    kind: ChangeKind::Untracked,
                    conflict: None,
                    staged: false,
                    submodule: false,
                    mode_head: None,
                    mode_worktree: None,
                });
            }
            _ => {}
        }
    }
    reconcile_unstaged_removals(&mut st, &staged_deletions);
    st
}

/// `git rm --cached f` with `f` kept in the worktree shows as a staged
/// deletion plus an untracked `f`. Against HEAD the file is still there, so
/// it's one row: modified, with the deletion staged. Two rows for one path
/// would share one selection, and discarding the untracked row would delete
/// the worktree copy instead of restoring it from HEAD (R-69).
fn reconcile_unstaged_removals(st: &mut WorkingStatus, staged_deletions: &HashSet<String>) {
    if staged_deletions.is_empty() {
        return;
    }
    let kept_in_worktree: HashSet<String> =
        st.files.iter().filter(|f| f.kind == ChangeKind::Untracked && staged_deletions.contains(&f.path)).map(|f| f.path.clone()).collect();
    if kept_in_worktree.is_empty() {
        return;
    }
    st.files.retain(|f| !(f.kind == ChangeKind::Untracked && kept_in_worktree.contains(&f.path)));
    for f in st.files.iter_mut().filter(|f| f.kind == ChangeKind::Deleted && kept_in_worktree.contains(&f.path)) {
        f.kind = ChangeKind::Modified;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_v2() {
        let raw = [
            "# branch.oid 1234567890abcdef1234567890abcdef12345678",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -3",
            "1 .M N... 100644 100644 100644 aaaa bbbb src/lib.rs",
            "1 A. N... 000000 100644 100644 0000 cccc new file.txt",
            "1 D. N... 100644 000000 000000 aaaa 0000 gone.txt",
            "1 AD N... 000000 100644 000000 0000 cccc ghost.txt",
            "2 R. N... 100644 100644 100644 aaaa aaaa R100 renamed.txt",
            "orig.txt",
            "u UU N... 100644 100644 100644 100644 a b c conflict.txt",
            "? untracked dir/file.md",
            "",
        ]
        .join("\0");
        let st = parse_status(raw.as_bytes());
        assert_eq!(st.branch.head.as_deref(), Some("main"));
        assert_eq!(st.branch.upstream.as_deref(), Some("origin/main"));
        assert_eq!((st.branch.ahead, st.branch.behind), (2, 3));
        let kinds: Vec<_> = st.files.iter().map(|f| (f.path.as_str(), f.kind)).collect();
        assert_eq!(
            kinds,
            vec![
                ("src/lib.rs", ChangeKind::Modified),
                ("new file.txt", ChangeKind::Added),
                ("gone.txt", ChangeKind::Deleted),
                ("ghost.txt", ChangeKind::IndexOnly),
                ("renamed.txt", ChangeKind::Renamed),
                ("conflict.txt", ChangeKind::Conflicted),
                ("untracked dir/file.md", ChangeKind::Untracked),
            ]
        );
        assert_eq!(st.files[4].old_path.as_deref(), Some("orig.txt"));
        assert!(!st.files[0].staged);
        assert!(st.files[1].staged);
        assert_eq!(st.files[5].conflict, Some(ConflictKind::BothModified));
        assert!(st.has_conflicts());
    }

    #[test]
    fn intent_to_add_is_added() {
        // R-69: `git add -N` gives `.A` with no HEAD mode.
        let raw = "1 .A N... 000000 000000 100644 0000000000000000000000000000000000000000 0000000000000000000000000000000000000000 n.txt\0";
        let st = parse_status(raw.as_bytes());
        assert_eq!(st.files.len(), 1);
        assert_eq!(st.files[0].kind, ChangeKind::Added);
        assert!(!st.files[0].staged);
        assert_eq!(st.files[0].mode_head, None);
    }

    #[test]
    fn rm_cached_rows_are_reconciled() {
        // R-69: `git rm --cached kept.txt` (file still on disk) next to a
        // real staged deletion and an unrelated untracked file.
        let raw = [
            "1 D. N... 100644 000000 000000 6e9f0da13f19b444ec3a9c3d6e795ad35c0554a2 0000000000000000000000000000000000000000 kept.txt",
            "1 D. N... 100644 000000 000000 6e9f0da13f19b444ec3a9c3d6e795ad35c0554a2 0000000000000000000000000000000000000000 gone.txt",
            "? kept.txt",
            "? other.txt",
            "",
        ]
        .join("\0");
        let st = parse_status(raw.as_bytes());
        let kinds: Vec<_> = st.files.iter().map(|f| (f.path.as_str(), f.kind, f.staged)).collect();
        assert_eq!(
            kinds,
            vec![("kept.txt", ChangeKind::Modified, true), ("gone.txt", ChangeKind::Deleted, true), ("other.txt", ChangeKind::Untracked, false),]
        );
    }

    #[test]
    fn initial_and_detached() {
        let st = parse_status(b"# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!(st.branch.oid, None);
        assert_eq!(st.branch.head, None);
    }
}
