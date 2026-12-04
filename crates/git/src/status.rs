//! `git status --porcelain=v2 -z --branch --untracked-files=all` (§5.4).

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
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain=v2", "-z", "--branch", "--untracked-files=all", "--ignore-submodules=none"])
        .run()
        .await?;
    Ok(parse_status(&out.stdout))
}

fn parse_mode(s: &str) -> Option<u32> {
    u32::from_str_radix(s, 8).ok().filter(|m| *m != 0)
}

pub fn parse_status(bytes: &[u8]) -> WorkingStatus {
    let mut st = WorkingStatus::default();
    let mut fields = bytes.split(|b| *b == 0).map(|f| String::from_utf8_lossy(f).into_owned());
    while let Some(rec) = fields.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(h) = rec.strip_prefix("# ") {
            if let Some(v) = h.strip_prefix("branch.oid ") {
                st.branch.oid = (v != "(initial)").then(|| v.to_string());
            } else if let Some(v) = h.strip_prefix("branch.head ") {
                st.branch.head = (v != "(detached)").then(|| v.to_string());
            } else if let Some(v) = h.strip_prefix("branch.upstream ") {
                st.branch.upstream = Some(v.to_string());
            } else if let Some(v) = h.strip_prefix("branch.ab ") {
                let mut it = v.split(' ');
                st.branch.ahead = it.next().and_then(|a| a.trim_start_matches('+').parse().ok()).unwrap_or(0);
                st.branch.behind = it.next().and_then(|b| b.trim_start_matches('-').parse().ok()).unwrap_or(0);
            }
            continue;
        }
        let kind = rec.as_bytes()[0];
        match kind {
            b'1' | b'2' => {
                // 1 XY sub mH mI mW hH hI path
                // 2 XY sub mH mI mW hH hI Xscore path\0origPath
                let n = if kind == b'1' { 9 } else { 10 };
                let parts: Vec<&str> = rec.splitn(n, ' ').collect();
                if parts.len() < n {
                    continue;
                }
                let xy = parts[1];
                let (x, y) = (xy.as_bytes()[0], xy.as_bytes()[1]);
                let sub = parts[2].starts_with('S');
                let m_head = parse_mode(parts[3]);
                let m_wt = parse_mode(parts[5]);
                let path = parts[n - 1].to_string();
                let old_path = if kind == b'2' { fields.next() } else { None };
                let head_exists = x != b'A';
                let wt_exists = y != b'D' && !(x == b'D' && y == b'.');
                let ck = if kind == b'2' {
                    if parts[8].starts_with('C') { ChangeKind::Copied } else { ChangeKind::Renamed }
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
                let parts: Vec<&str> = rec.splitn(11, ' ').collect();
                if parts.len() < 11 {
                    continue;
                }
                st.files.push(FileChange {
                    path: parts[10].to_string(),
                    old_path: None,
                    kind: ChangeKind::Conflicted,
                    conflict: Some(ConflictKind::from_xy(parts[1])),
                    staged: true,
                    submodule: parts[2].starts_with('S'),
                    mode_head: parse_mode(parts[4]),
                    mode_worktree: parse_mode(parts[6]),
                });
            }
            b'?' => {
                st.files.push(FileChange {
                    path: rec[2..].to_string(),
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
    st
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
    fn initial_and_detached() {
        let st = parse_status(b"# branch.oid (initial)\0# branch.head (detached)\0");
        assert_eq!(st.branch.oid, None);
        assert_eq!(st.branch.head, None);
    }
}
