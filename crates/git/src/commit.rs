//! How checked changes become a commit (§5.5).
//!
//! The commit is built in a temporary index seeded from HEAD, so the real
//! index is untouched unless the commit succeeds. After the commit, the real
//! index is synced for exactly the committed paths.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rand::RngExt;

use crate::diff::{DiffText, FileDiff, RawStatus, empty_tree};
use crate::errors::{GitError, GitErrorKind};
use crate::patch::{build_forward_patch, expected_content};
use crate::repo::RepoPaths;
use crate::runner::{GitRunner, literal_pathspec};

/// What the user checked for one file.
#[derive(Debug, Clone)]
pub enum Selection {
    /// The whole file (also deletions, and both sides of a rename).
    All,
    /// Only some lines; `selected[i]` refers to `text.lines[i]`.
    Lines { diff: FileDiff, text: Arc<DiffText>, selected: Arc<Vec<bool>> },
}

#[derive(Debug, Clone)]
pub struct FileSelection {
    pub path: String,
    /// The old path of a rename.
    pub old_path: Option<String>,
    pub selection: Selection,
}

#[derive(Debug, Clone, Default)]
pub struct CommitRequest {
    pub files: Vec<FileSelection>,
    pub message: String,
    pub amend: bool,
    pub co_authors: Vec<(String, String)>,
}

/// The real index couldn't be synced after a successful commit (§5.5 step 7).
/// Saved in the database and retried on refresh and restart.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingSync {
    pub paths: Vec<String>,
    pub new_head: String,
    /// `git ls-files -s` lines for those paths at the time of the failure.
    pub index_entries: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitWarning {
    /// Another tool committed between the HEAD check and the commit; the new
    /// commit may undo that commit's changes. Offer "Undo commit".
    ParentMismatch { expected: Option<String>, actual: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub new_head: String,
    pub old_head: Option<String>,
    pub warning: Option<CommitWarning>,
    pub pending_sync: Option<(PendingSync, GitError)>,
    /// Paths that went into the commit (for the index sync and Undo).
    pub committed_paths: Vec<String>,
}

/// Deletes the temporary index when dropped, whatever happens.
struct TempIndex(PathBuf);

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

pub const TEMP_INDEX_PREFIX: &str = "gh-rustop-index-";

/// Temp indexes modified more recently than this may belong to a running
/// commit (this or another gh-rustop instance) and are left alone.
pub const TEMP_INDEX_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Deletes temporary index files left behind by a crash (§5.5 step 8).
/// Skips any modified within the last hour (R-8).
pub fn cleanup_temp_indexes(git_dir: &Path) {
    cleanup_temp_indexes_older_than(git_dir, TEMP_INDEX_MIN_AGE);
}

pub fn cleanup_temp_indexes_older_than(git_dir: &Path, min_age: std::time::Duration) {
    let Ok(rd) = std::fs::read_dir(git_dir) else { return };
    let now = std::time::SystemTime::now();
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with(TEMP_INDEX_PREFIX) {
            continue;
        }
        // Unknown or future mtimes count as fresh.
        let old_enough = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).map(|age| age >= min_age).unwrap_or(false);
        if old_enough {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub async fn rev_parse_opt(runner: &GitRunner, workdir: &Path, rev: &str) -> Result<Option<String>, GitError> {
    let out = runner.cmd(workdir).args(["rev-parse", "--verify", "-q"]).arg(rev).ok_codes(&[0, 1, 128]).run().await?;
    Ok((out.exit_code == 0).then(|| out.stdout_trimmed()).filter(|s| !s.is_empty()))
}

/// Appends `Co-authored-by:` trailers.
pub fn message_with_trailers(message: &str, co_authors: &[(String, String)]) -> String {
    let mut m = message.trim_end().to_string();
    if co_authors.is_empty() {
        m.push('\n');
        return m;
    }
    let last_para_is_trailers =
        m.rsplit("\n\n").next().map(|p| p.lines().all(|l| l.contains(": ") && !l.starts_with(' '))).unwrap_or(false) && m.contains("\n\n");
    m.push_str(if last_para_is_trailers { "\n" } else { "\n\n" });
    for (name, email) in co_authors {
        m.push_str(&format!("Co-authored-by: {name} <{email}>\n"));
    }
    m
}

async fn blob_at(runner: &GitRunner, workdir: &Path, spec: &str, index: Option<&Path>) -> Result<Vec<u8>, GitError> {
    let mut cmd = runner.cmd(workdir).args(["cat-file", "blob"]).arg(spec);
    if let Some(i) = index {
        cmd = cmd.index_file(i);
    }
    Ok(cmd.run().await?.stdout)
}

/// `git diff --name-only --no-renames -z` between two trees (or the index).
async fn changed_paths(runner: &GitRunner, workdir: &Path, base: &str, target: Option<&str>, index: Option<&Path>) -> Result<BTreeSet<String>, GitError> {
    let mut cmd = runner.cmd(workdir).args(["diff", "--name-only", "--no-renames", "-z", "--no-relative"]);
    match target {
        Some(t) => cmd = cmd.arg(base).arg(t),
        None => cmd = cmd.arg("--cached").arg(base),
    }
    if let Some(i) = index {
        cmd = cmd.index_file(i);
    }
    let out = cmd.run().await?;
    Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

/// Runs the whole §5.5 pipeline.
pub async fn create_commit(runner: &GitRunner, paths: &RepoPaths, req: &CommitRequest) -> Result<CommitOutcome, GitError> {
    let wd = &paths.workdir;
    // 1. Record HEAD and seed the temporary index from it.
    let head = rev_parse_opt(runner, wd, "HEAD").await?;
    let amend_parent = if req.amend {
        match &head {
            Some(_) => rev_parse_opt(runner, wd, "HEAD^").await?,
            None => return Err(GitError::new(GitErrorKind::InvalidArgument, "There is no commit to amend.")),
        }
    } else {
        None
    };
    let suffix: u64 = rand::rng().random();
    let tmp = TempIndex(paths.git_dir.join(format!("{TEMP_INDEX_PREFIX}{suffix:016x}")));
    let idx = tmp.0.as_path();
    match &head {
        Some(h) => runner.cmd(wd).args(["read-tree", h.as_str()]).index_file(idx).run().await?,
        None => runner.cmd(wd).args(["read-tree", "--empty"]).index_file(idx).run().await?,
    };

    // 2. Fully selected files (deletions and both sides of renames included).
    let mut full: Vec<String> = Vec::new();
    let mut expected_paths: BTreeSet<String> = BTreeSet::new();
    for f in &req.files {
        if let Selection::All = f.selection {
            full.push(f.path.clone());
            expected_paths.insert(f.path.clone());
            if let Some(op) = &f.old_path {
                full.push(op.clone());
                expected_paths.insert(op.clone());
            }
        }
    }
    if !full.is_empty() {
        runner.cmd(wd).args(["add", "--all"]).pathspecs_stdin(&full).index_file(idx).run().await?;
    }

    // 3. Partly selected files: one patch applied to the temporary index.
    let mut patch = Vec::new();
    let mut partial_checks: Vec<(String, Vec<u8>)> = Vec::new();
    let empty = empty_tree(runner, wd).await?;
    let base = head.clone().unwrap_or_else(|| empty.clone());
    for f in &req.files {
        if let Selection::Lines { diff, text, selected } = &f.selection {
            let sel = |i: usize| selected.get(i).copied().unwrap_or(false);
            let Some(p) = build_forward_patch(diff, text, &sel) else { continue };
            patch.extend_from_slice(&p);
            let old_spec_path = f.old_path.as_deref().unwrap_or(&f.path);
            let old = if diff.status == RawStatus::Added || head.is_none() {
                Vec::new()
            } else {
                blob_at(runner, wd, &format!("{base}:{old_spec_path}"), None).await.unwrap_or_default()
            };
            let expected = expected_content(&old, text, &sel);
            expected_paths.insert(f.path.clone());
            if let Some(op) = &f.old_path {
                expected_paths.insert(op.clone());
            }
            partial_checks.push((f.path.clone(), expected));
        }
    }
    if !patch.is_empty() {
        runner.cmd(wd).args(["apply", "--cached", "--unidiff-zero", "--whitespace=nowarn", "-"]).stdin(patch).index_file(idx).run().await?;
    }

    // 4. Check the temporary index holds exactly the selection.
    let staged = changed_paths(runner, wd, &base, None, Some(idx)).await?;
    if let Some(extra) = staged.iter().find(|p| !expected_paths.contains(*p)) {
        return Err(GitError::new(
            GitErrorKind::SelectionMismatch,
            format!("{} ('{extra}' was staged but not selected)", crate::errors::friendly_message(GitErrorKind::SelectionMismatch)),
        ));
    }
    for (path, expected) in &partial_checks {
        let actual = blob_at(runner, wd, &format!(":0:{path}"), Some(idx)).await.unwrap_or_default();
        if &actual != expected {
            return Err(GitError::new(
                GitErrorKind::SelectionMismatch,
                format!("{} ('{path}' differs)", crate::errors::friendly_message(GitErrorKind::SelectionMismatch)),
            ));
        }
    }
    if staged.is_empty() && !req.amend {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "Nothing is selected to commit."));
    }

    // 5. HEAD must not have moved.
    let now = rev_parse_opt(runner, wd, "HEAD").await?;
    if now != head {
        return Err(GitError::new(GitErrorKind::HeadMoved, crate::errors::friendly_message(GitErrorKind::HeadMoved)));
    }

    // 6. Commit with the temporary index. Hooks see it via GIT_INDEX_FILE.
    let message = message_with_trailers(&req.message, &req.co_authors);
    let mut cmd = runner.cmd(wd).arg("commit").arg("-F").arg("-").index_file(idx).stdin(message.into_bytes());
    if req.amend {
        cmd = cmd.arg("--amend");
    }
    cmd.run().await?;
    let new_head = rev_parse_opt(runner, wd, "HEAD").await?.ok_or_else(|| GitError::other("HEAD is missing after commit"))?;
    let parents_out = runner.cmd(wd).args(["rev-list", "--parents", "-n", "1", &new_head]).run().await?;
    let actual_parents: Vec<String> = parents_out.stdout_trimmed().split(' ').skip(1).map(str::to_string).collect();
    let expected_parent = if req.amend { amend_parent.clone() } else { head.clone() };
    let warning = match (&expected_parent, actual_parents.as_slice()) {
        (None, []) => None,
        (Some(e), [a, ..]) if a == e => None,
        _ => Some(CommitWarning::ParentMismatch { expected: expected_parent.clone(), actual: actual_parents }),
    };

    // 7. Sync the real index for the committed paths.
    let committed = changed_paths(runner, wd, &base, Some(&new_head), None).await?;
    let committed: Vec<String> = committed.into_iter().collect();
    let pending_sync = match sync_index(runner, wd, &committed).await {
        Ok(()) => None,
        Err(e) => {
            let entries = ls_files_stage(runner, wd, &committed).await.unwrap_or_default();
            Some((PendingSync { paths: committed.clone(), new_head: new_head.clone(), index_entries: entries }, e))
        }
    };
    refresh_index(runner, wd).await;
    drop(tmp);
    Ok(CommitOutcome { new_head, old_head: head, warning, pending_sync, committed_paths: committed })
}

/// `git reset -q -- <paths>` with literal pathspecs.
pub async fn sync_index(runner: &GitRunner, workdir: &Path, paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    runner.cmd(workdir).args(["reset", "-q"]).pathspecs_stdin(paths).run().await?;
    Ok(())
}

pub async fn ls_files_stage(runner: &GitRunner, workdir: &Path, paths: &[String]) -> Result<String, GitError> {
    let mut cmd = runner.cmd(workdir).args(["ls-files", "-s", "-z", "--"]);
    for p in paths {
        cmd = cmd.arg(literal_pathspec(p));
    }
    Ok(cmd.run().await?.stdout_str())
}

/// Retries a pending index sync, but only while it's still safe (§5.5).
pub async fn retry_pending_sync(runner: &GitRunner, workdir: &Path, pending: &PendingSync) -> Result<RetryOutcome, GitError> {
    let head = rev_parse_opt(runner, workdir, "HEAD").await?;
    if head.as_deref() != Some(pending.new_head.as_str()) {
        return Ok(RetryOutcome::Dropped);
    }
    let now = ls_files_stage(runner, workdir, &pending.paths).await?;
    if now != pending.index_entries {
        return Ok(RetryOutcome::Dropped);
    }
    sync_index(runner, workdir, &pending.paths).await?;
    Ok(RetryOutcome::Synced)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryOutcome {
    Synced,
    /// HEAD or the index changed since; running it would wipe newer staging.
    Dropped,
}

/// `git update-index -q --refresh` after our own writes (§5.4 status note).
pub async fn refresh_index(runner: &GitRunner, workdir: &Path) {
    let _ = runner.cmd(workdir).args(["update-index", "-q", "--refresh"]).ok_codes(&[0, 1]).run().await;
}

/// Undo last commit (F6): soft reset (or delete HEAD for a first commit),
/// then unstage the commit's paths. Returns the commit's message.
pub async fn undo_last_commit(runner: &GitRunner, paths: &RepoPaths) -> Result<UndoOutcome, GitError> {
    let wd = &paths.workdir;
    let head = rev_parse_opt(runner, wd, "HEAD").await?.ok_or_else(|| GitError::other("There is no commit to undo."))?;
    let parent = rev_parse_opt(runner, wd, "HEAD^").await?;
    let parents = runner.cmd(wd).args(["rev-list", "--parents", "-n", "1", &head]).run().await?.stdout_trimmed();
    if parents.split(' ').count() > 2 {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "Merge commits can't be undone this way."));
    }
    let message = runner.cmd(wd).args(["log", "-1", "--format=%B", &head]).run().await?.stdout_str();
    let base = match &parent {
        Some(p) => p.clone(),
        None => empty_tree(runner, wd).await?,
    };
    let committed: Vec<String> = changed_paths(runner, wd, &base, Some(&head), None).await?.into_iter().collect();
    match &parent {
        Some(_) => {
            runner.cmd(wd).args(["reset", "--soft", "HEAD~1"]).run().await?;
        }
        None => {
            runner.cmd(wd).args(["update-ref", "-d", "HEAD"]).run().await?;
        }
    }
    if parent.is_some() {
        sync_index(runner, wd, &committed).await?;
    } else if !committed.is_empty() {
        // Unborn branch: remove them from the index entirely.
        runner.cmd(wd).args(["rm", "--cached", "-q", "-r", "-f", "--ignore-unmatch"]).pathspecs_stdin(&committed).run().await?;
    }
    refresh_index(runner, wd).await;
    let trimmed = message.trim_end().to_string();
    Ok(UndoOutcome { undone: head, new_head: parent, message: trimmed })
}

#[derive(Debug, Clone)]
pub struct UndoOutcome {
    pub undone: String,
    pub new_head: Option<String>,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailers() {
        assert_eq!(message_with_trailers("fix", &[]), "fix\n");
        assert_eq!(message_with_trailers("fix\n\nbody", &[("A".into(), "a@x".into())]), "fix\n\nbody\n\nCo-authored-by: A <a@x>\n");
        assert_eq!(
            message_with_trailers("fix\n\nSigned-off-by: B <b@x>", &[("A".into(), "a@x".into())]),
            "fix\n\nSigned-off-by: B <b@x>\nCo-authored-by: A <a@x>\n"
        );
    }
}
