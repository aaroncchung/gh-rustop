//! Detecting in-progress operations and scanning conflict markers (F5).

use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::errors::{GitError, GitErrorKind};
use crate::repo::RepoPaths;
use crate::runner::GitRunner;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationKind {
    Merge {
        merge_head: String,
    },
    SquashMerge,
    Rebase {
        step: Option<u32>,
        total: Option<u32>,
        onto: Option<String>,
        head_name: Option<String>,
        stopped_at: Option<String>,
    },
    CherryPick {
        head: String,
    },
    Revert {
        head: String,
    },
    /// A stash apply/pop started by gh-rustop (saved in the database).
    StashApply {
        stash_oid: String,
        pop: bool,
    },
    /// Unmerged entries with no other clue: Abort is disabled because
    /// `git reset --merge` could discard staged work without a backup.
    Unknown,
}

impl OperationKind {
    pub fn label(&self) -> &'static str {
        match self {
            OperationKind::Merge { .. } => "Merge",
            OperationKind::SquashMerge => "Squash merge",
            OperationKind::Rebase { .. } => "Rebase",
            OperationKind::CherryPick { .. } => "Cherry-pick",
            OperationKind::Revert { .. } => "Revert",
            OperationKind::StashApply { .. } => "Stash",
            OperationKind::Unknown => "Conflicts",
        }
    }

    pub fn supports_skip(&self) -> bool {
        matches!(self, OperationKind::Rebase { .. } | OperationKind::CherryPick { .. })
    }

    pub fn supports_abort(&self) -> bool {
        !matches!(self, OperationKind::Unknown)
    }
}

fn read_trim(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Reads the state files from the git dir. `has_unmerged` comes from status;
/// `saved` is gh-rustop's own record for squash merges and stash applies.
pub fn detect_operation(paths: &RepoPaths, has_unmerged: bool, saved: Option<&OperationKind>) -> Option<OperationKind> {
    let g = &paths.git_dir;
    for dir in ["rebase-merge", "rebase-apply"] {
        let d = g.join(dir);
        if d.is_dir() {
            let (step, total) = if dir == "rebase-merge" {
                (read_trim(&d.join("msgnum")), read_trim(&d.join("end")))
            } else {
                (read_trim(&d.join("next")), read_trim(&d.join("last")))
            };
            // `git am` also uses rebase-apply; treat it as a rebase only when
            // it says so.
            if dir == "rebase-apply" && d.join("applying").exists() {
                continue;
            }
            return Some(OperationKind::Rebase {
                step: step.and_then(|s| s.parse().ok()),
                total: total.and_then(|s| s.parse().ok()),
                onto: read_trim(&d.join("onto")),
                head_name: read_trim(&d.join("head-name")).map(|h| h.trim_start_matches("refs/heads/").to_string()),
                stopped_at: read_trim(&d.join("stopped-sha")),
            });
        }
    }
    if let Some(h) = read_trim(&g.join("MERGE_HEAD")) {
        return Some(OperationKind::Merge { merge_head: h.lines().next().unwrap_or_default().to_string() });
    }
    if let Some(h) = read_trim(&g.join("CHERRY_PICK_HEAD")) {
        return Some(OperationKind::CherryPick { head: h });
    }
    if let Some(h) = read_trim(&g.join("REVERT_HEAD")) {
        return Some(OperationKind::Revert { head: h });
    }
    if let Some(s) = saved {
        // A squash merge is only in progress while Git's SQUASH_MSG exists;
        // a stale record must never show a phantom conflict banner (R-91).
        if *s != OperationKind::SquashMerge || g.join("SQUASH_MSG").is_file() {
            return Some(s.clone());
        }
    }
    if has_unmerged {
        if g.join("SQUASH_MSG").exists() {
            return Some(OperationKind::SquashMerge);
        }
        return Some(OperationKind::Unknown);
    }
    // A squash merge without conflicts leaves SQUASH_MSG and staged changes;
    // it's not "in progress" from our point of view.
    None
}

/// The file gh-rustop writes into a rebase's state folder
/// (`rebase-merge`/`rebase-apply`) to tell its own rebase from a later one
/// with the same commits. Git removes it with the folder.
pub const REBASE_TOKEN_FILE: &str = "gh-rustop-op-id";

fn rebase_state_dir(paths: &RepoPaths) -> Option<std::path::PathBuf> {
    ["rebase-merge", "rebase-apply"].iter().map(|d| paths.git_dir.join(d)).find(|d| d.is_dir() && !d.join("applying").exists())
}

/// A fresh random token for [`write_rebase_token`].
pub fn new_operation_token() -> String {
    use rand::RngExt;
    let n: u128 = rand::rng().random();
    format!("{n:032x}")
}

/// Marks the rebase in progress as gh-rustop's with `token` (R-153). Fails
/// when no rebase is in progress.
pub fn write_rebase_token(paths: &RepoPaths, token: &str) -> std::io::Result<()> {
    let dir = rebase_state_dir(paths).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no rebase in progress"))?;
    std::fs::write(dir.join(REBASE_TOKEN_FILE), format!("{token}\n"))
}

/// The token [`write_rebase_token`] wrote into the rebase in progress.
pub fn read_rebase_token(paths: &RepoPaths) -> Option<String> {
    read_trim(&rebase_state_dir(paths)?.join(REBASE_TOKEN_FILE))
}

/// FNV-1a, stable across Rust versions (fingerprints are saved).
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// Identifies one paused operation instance, so saved messages and backups
/// recorded for it aren't applied to a different operation of the same
/// kind started later (R-153). None when the operation isn't (or is no
/// longer) in progress, or for [`OperationKind::Unknown`].
///
/// - Rebase: `orig-head`, `onto` and `head-name` from the state folder, plus
///   the [`write_rebase_token`] token when there is one (so the exact same
///   rebase aborted and restarted elsewhere still differs).
/// - Merge / cherry-pick / revert: `MERGE_HEAD` / `CHERRY_PICK_HEAD` /
///   `REVERT_HEAD`.
/// - Squash merge: a hash of `SQUASH_MSG`.
/// - Stash apply: the stash commit and whether it's a pop.
pub fn operation_fingerprint(paths: &RepoPaths, op: &OperationKind) -> Option<String> {
    let g = &paths.git_dir;
    match op {
        OperationKind::Rebase { .. } => rebase_fingerprint(paths),
        OperationKind::Merge { .. } => read_trim(&g.join("MERGE_HEAD")).map(|h| format!("merge:{}", h.split_whitespace().collect::<Vec<_>>().join(","))),
        OperationKind::CherryPick { .. } => read_trim(&g.join("CHERRY_PICK_HEAD")).map(|h| format!("cherry-pick:{h}")),
        OperationKind::Revert { .. } => read_trim(&g.join("REVERT_HEAD")).map(|h| format!("revert:{h}")),
        OperationKind::SquashMerge => std::fs::read(g.join("SQUASH_MSG")).ok().map(|m| format!("squash:{:016x}:{}", fnv1a(&m), m.len())),
        OperationKind::StashApply { stash_oid, pop } => Some(format!("stash:{stash_oid}:{}", if *pop { "pop" } else { "apply" })),
        OperationKind::Unknown => None,
    }
}

/// [`operation_fingerprint`] of the rebase in progress, if any.
pub fn rebase_fingerprint(paths: &RepoPaths) -> Option<String> {
    let dir = rebase_state_dir(paths)?;
    let kind = dir.file_name()?.to_string_lossy().into_owned();
    let field = |name: &str| read_trim(&dir.join(name)).unwrap_or_default();
    Some(format!("rebase:{kind}:{}:{}:{}:{}", field("orig-head"), field("onto"), field("head-name"), field(REBASE_TOKEN_FILE)))
}

/// Reads `SQUASH_MSG` with Git's comment lines removed.
pub fn read_squash_msg(paths: &RepoPaths, comment_char: &str) -> Option<String> {
    let s = std::fs::read_to_string(paths.git_dir.join("SQUASH_MSG")).ok()?;
    Some(strip_comments(&s, comment_char))
}

/// Git's `-v` / `commit.verbose` scissors marker (without the leading comment
/// prefix). Everything from this line onward is a diff preview, not the message.
pub const SCISSORS_LINE: &str = "------------------------ >8 ------------------------";

pub fn strip_comments(s: &str, comment: &str) -> String {
    let before_scissors = s.lines().take_while(|l| !l.strip_prefix(comment).is_some_and(|rest| rest.trim() == SCISSORS_LINE));
    let kept: Vec<&str> = before_scissors.filter(|l| !l.starts_with(comment)).collect();
    kept.join("\n").trim().to_string()
}

/// Conflict marker size from the `conflict-marker-size` attribute.
pub async fn marker_size(runner: &GitRunner, wd: &Path, path: &str) -> usize {
    let out = runner.cmd(wd).args(["check-attr", "conflict-marker-size", "--"]).arg(path).run().await;
    out.ok().and_then(|o| o.stdout_str().rsplit(": ").next().and_then(|v| v.trim().parse().ok())).unwrap_or(7)
}

/// True if the content still contains conflict markers. Only lines that
/// start with a marker count (F5).
pub fn has_conflict_markers(content: &[u8], size: usize) -> bool {
    let size = if size == 0 { 7 } else { size };
    content.split(|b| *b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some((marker, suffix)) = line.split_at_checked(size) else { return false };
        let byte = marker[0];
        let valid_suffix = match byte {
            b'=' => suffix.is_empty(),
            b'<' | b'>' | b'|' => suffix.is_empty() || suffix.starts_with(b" "),
            _ => false,
        };
        valid_suffix && marker.iter().all(|b| *b == byte)
    })
}

pub fn looks_binary(content: &[u8]) -> bool {
    content.iter().take(8000).any(|b| *b == 0)
}

/// Resolution state of one conflicted path (F5 resolving rules).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    Unresolved,
    /// No markers left (text files only).
    MarkersGone,
    /// The entry is a symlink, binary file or other non-text entry.
    NeedsSide,
    /// The file was deleted from the working tree.
    Deleted,
}

pub async fn scan_conflicted_file(runner: &GitRunner, wd: &Path, path: &str) -> Result<Resolution, GitError> {
    let full = crate::ops::join_lexical_inside(wd, path)
        .ok_or_else(|| GitError::new(GitErrorKind::InvalidArgument, "Couldn't safely scan the conflicted path. Check its parent folders."))?;
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if !meta.file_type().is_file() => return Ok(Resolution::NeedsSide),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Resolution::Deleted),
        Err(err) => return Err(err.into()),
    }
    // With `core.symlinks=false` (the Git for Windows default) a conflicted
    // symlink is a plain file holding its target, so the index decides
    // (R-33). Submodule stages need a side too.
    if has_special_stage(runner, wd, path).await? {
        return Ok(Resolution::NeedsSide);
    }
    let content = match std::fs::read(&full) {
        Ok(content) => content,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Resolution::Deleted),
        Err(err) => return Err(err.into()),
    };
    if looks_binary(&content) {
        return Ok(Resolution::NeedsSide);
    }
    // Files Git doesn't treat as text (e.g. `-text`/`binary` attributes).
    let attr = runner.cmd(wd).args(["check-attr", "text", "diff", "--"]).arg(path).run().await.ok();
    if let Some(a) = attr {
        let s = a.stdout_str();
        if s.contains("diff: unset") || s.contains("text: unset") {
            return Ok(Resolution::NeedsSide);
        }
    }
    let size = marker_size(runner, wd, path).await;
    Ok(if has_conflict_markers(&content, size) { Resolution::Unresolved } else { Resolution::MarkersGone })
}

/// True when any unmerged stage of `path` is a symlink (`120000`) or a
/// submodule (`160000`).
async fn has_special_stage(runner: &GitRunner, wd: &Path, path: &str) -> Result<bool, GitError> {
    let out = runner.cmd(wd).args(["ls-files", "-u", "-z", "--"]).arg(crate::runner::literal_pathspec(path)).run().await?;
    Ok(out.stdout.split(|b| *b == 0).any(|entry| {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else { return false };
        let (meta, name) = (&entry[..tab], &entry[tab + 1..]);
        name == path.as_bytes() && (meta.starts_with(b"120000 ") || meta.starts_with(b"160000 "))
    }))
}

/// The two sides' display names (F5 table), never "ours"/"theirs".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideNames {
    pub ours: String,
    pub theirs: String,
}

pub fn side_names(op: &OperationKind, current_branch: Option<&str>, other: Option<&str>) -> SideNames {
    let cur = current_branch.unwrap_or("current branch").to_string();
    match op {
        OperationKind::Merge { .. } | OperationKind::SquashMerge => SideNames { ours: cur, theirs: other.unwrap_or("the merged branch").to_string() },
        // During a rebase "ours" is the base plus commits already replayed,
        // and "theirs" is the commit being replayed (`other` = its summary).
        OperationKind::Rebase { onto, .. } => SideNames {
            ours: onto.as_ref().map(|o| format!("the base ({})", &o[..o.len().min(7)])).unwrap_or_else(|| "the base".into()),
            theirs: other.map(|s| format!("\"{s}\"")).unwrap_or_else(|| "the commit being replayed".into()),
        },
        OperationKind::CherryPick { .. } => SideNames { ours: cur, theirs: other.unwrap_or("the commit being picked").into() },
        OperationKind::Revert { head } => SideNames { ours: cur, theirs: format!("before {}", &head[..head.len().min(7)]) },
        OperationKind::StashApply { .. } => SideNames { ours: cur, theirs: "your stashed changes".into() },
        OperationKind::Unknown => SideNames { ours: cur, theirs: "the other side".into() },
    }
}

/// Continue/abort/skip commands (F5 recovery table). `messages_dir` is the
/// prepared-messages folder of a gh-rustop rebase plan, so squash/reword
/// steps reached after a conflict still get the user's message (R-25).
pub async fn continue_operation(runner: &GitRunner, wd: &Path, op: &OperationKind, resolved: &[String], messages_dir: Option<&Path>) -> Result<(), GitError> {
    match op {
        OperationKind::Merge { .. } => {
            crate::ops::stage_paths(runner, wd, resolved).await?;
            runner.cmd(wd).args(["commit", "--no-edit"]).run().await?;
        }
        OperationKind::Rebase { .. } => {
            crate::ops::stage_paths(runner, wd, resolved).await?;
            let mut cmd = runner.cmd(wd).config("commit.cleanup", "whitespace");
            if let Some(dir) = messages_dir {
                cmd = cmd.env(crate::rebase::MESSAGES_ENV, dir.as_os_str());
            }
            cmd.args(["rebase", "--continue"]).run().await?;
        }
        OperationKind::CherryPick { .. } => {
            crate::ops::stage_paths(runner, wd, resolved).await?;
            runner.cmd(wd).config("commit.cleanup", "whitespace").args(["cherry-pick", "--continue"]).run().await?;
        }
        OperationKind::Revert { .. } => {
            crate::ops::stage_paths(runner, wd, resolved).await?;
            runner.cmd(wd).config("commit.cleanup", "whitespace").args(["revert", "--continue"]).run().await?;
        }
        OperationKind::SquashMerge => {
            // Unstage the resolved tree; the caller reads SQUASH_MSG first
            // and removes it afterwards.
            runner.cmd(wd).args(["reset", "-q"]).run().await?;
        }
        OperationKind::StashApply { .. } => {
            if !resolved.is_empty() {
                runner.cmd(wd).args(["reset", "-q"]).pathspecs_stdin(resolved).run().await?;
            }
        }
        OperationKind::Unknown => {
            crate::ops::stage_paths(runner, wd, resolved).await?;
        }
    }
    Ok(())
}

pub async fn abort_operation(runner: &GitRunner, wd: &Path, op: &OperationKind) -> Result<(), GitError> {
    let args: &[&str] = match op {
        OperationKind::Merge { .. } => &["merge", "--abort"],
        OperationKind::Rebase { .. } => &["rebase", "--abort"],
        OperationKind::CherryPick { .. } => &["cherry-pick", "--abort"],
        OperationKind::Revert { .. } => &["revert", "--abort"],
        OperationKind::SquashMerge | OperationKind::StashApply { .. } => &["reset", "--merge"],
        OperationKind::Unknown => return Err(crate::ops::not_supported("Abort isn't available for this conflict state.")),
    };
    runner.cmd(wd).args(args).run().await?;
    Ok(())
}

pub async fn skip_operation(runner: &GitRunner, wd: &Path, op: &OperationKind, messages_dir: Option<&Path>) -> Result<(), GitError> {
    match op {
        OperationKind::Rebase { .. } => {
            let mut cmd = runner.cmd(wd).config("commit.cleanup", "whitespace");
            if let Some(dir) = messages_dir {
                cmd = cmd.env(crate::rebase::MESSAGES_ENV, dir.as_os_str());
            }
            cmd.args(["rebase", "--skip"]).run().await?
        }
        OperationKind::CherryPick { .. } => runner.cmd(wd).args(["cherry-pick", "--skip"]).run().await?,
        _ => return Err(crate::ops::not_supported("Skip isn't available for this operation.")),
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers() {
        let c = b"a\n<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> branch\nb\n";
        assert!(has_conflict_markers(c, 7));
        assert!(!has_conflict_markers(b"a\n  <<<<<<< not at start\n", 7));
        assert!(!has_conflict_markers(b"========\nunderline\n", 7));
        assert!(has_conflict_markers(b"<<<<<<<<<< a\nx\n==========\ny\n>>>>>>>>>> b\n", 10));
        assert!(!has_conflict_markers(b"resolved\n", 7));
    }

    #[test]
    fn each_conflict_marker_is_unresolved_on_its_own() {
        for line in [b"<<<<<<< HEAD".as_slice(), b"<<<<<<<", b"=======", b"=======\r\n", b">>>>>>> feature\r\n", b">>>>>>>\r\n", b"||||||| base", b"|||||||"] {
            assert!(has_conflict_markers(line, 7), "{line:?}");
        }
        for line in [b"======= heading".as_slice(), b"=======\rtext", b"x >>>>>>> feature", b">>>>>>>> feature", b"|||||| base"] {
            assert!(!has_conflict_markers(line, 7), "{line:?}");
        }
        assert!(has_conflict_markers(b">>>>> feature", 5));
        assert!(!has_conflict_markers(b">>>>> feature", 7));
    }

    #[test]
    fn strips_comments() {
        assert_eq!(strip_comments("Squashed commit\n# comment\n\nbody", "#"), "Squashed commit\n\nbody");
    }

    // M-1: `commit.verbose=true` puts a diff below the scissors line; drop
    // everything from the scissors line onward.
    #[test]
    fn strips_verbose_diff_after_scissors() {
        let verbose = "Fix bug\n\nDetails\n# Please enter the commit message\n# ------------------------ >8 ------------------------\n# Do not modify\ndiff --git a/f b/f\n-old\n+new\n";
        assert_eq!(strip_comments(verbose, "#"), "Fix bug\n\nDetails");
        let custom = "Fix #1\n// ------------------------ >8 ------------------------\ndiff --git a/f b/f\n+line\n";
        assert_eq!(strip_comments(custom, "//"), "Fix #1");
    }

    // V2-14: Unknown conflicts must not support Abort.
    #[tokio::test]
    async fn unknown_operation_does_not_support_abort() {
        assert!(!OperationKind::Unknown.supports_abort());
        assert!(OperationKind::SquashMerge.supports_abort());
        let runner = GitRunner::new("missing-test-git");
        let err = abort_operation(&runner, Path::new("."), &OperationKind::Unknown).await.unwrap_err();
        assert_eq!(err.kind, GitErrorKind::InvalidArgument);
    }
}
