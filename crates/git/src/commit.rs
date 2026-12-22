//! How checked changes become a commit (§5.5).
//!
//! The commit is built in a temporary index seeded from HEAD, so the real
//! index is untouched unless the commit succeeds. After the commit, the real
//! index is synced for exactly the committed paths.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rand::RngExt;

use crate::diff::{DiffOptions, DiffText, FileDiff, RawStatus, empty_tree, working_tree_diff};
use crate::errors::{GitError, GitErrorKind};
use crate::patch::{build_forward_patch, expected_content};
use crate::repo::RepoPaths;
use crate::runner::{GitRunner, literal_pathspec};
use crate::status::{ChangeKind, FileChange};

/// What the user checked for one file.
#[derive(Debug, Clone)]
pub enum Selection {
    /// The whole file (also deletions, and the removal of a rename's old path).
    All,
    /// Only some lines; `selected[i]` refers to `text.lines[i]`.
    Lines { diff: FileDiff, text: Arc<DiffText>, selected: Arc<Vec<bool>> },
}

#[derive(Debug, Clone)]
pub struct FileSelection {
    pub path: String,
    /// The old path of a rename, which the commit removes. Whatever is at
    /// that path now is never added unless it's selected as its own file
    /// (R-11). Never set for a copy: a copy leaves its source alone. Use
    /// [`FileSelection::for_change`] to get this right.
    pub old_path: Option<String>,
    pub selection: Selection,
}

impl FileSelection {
    /// The selection for a row of the Changes list: only a rename carries
    /// its old path (R-11).
    pub fn for_change(fc: &FileChange, selection: Selection) -> Self {
        let old_path = if fc.kind == ChangeKind::Renamed { fc.old_path.clone() } else { None };
        Self { path: fc.path.clone(), old_path, selection }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommitRequest {
    pub files: Vec<FileSelection>,
    pub message: String,
    pub amend: bool,
    pub co_authors: Vec<(String, String)>,
    /// When set, the ref HEAD must still point at (`refs/heads/<b>`, None for
    /// a detached HEAD) right before `git commit` runs (R-160).
    pub expected_symref: Option<Option<String>>,
}

/// The real index couldn't be synced after a successful commit (§5.5 step 7).
/// Saved in the database and retried on refresh and restart.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingSync {
    pub paths: Vec<String>,
    pub new_head: String,
    /// `git ls-files -s -z` records for those paths at the time of the
    /// failure. None when they couldn't be read: the retry can then never
    /// prove the index is unchanged, so it's dropped (R-67).
    #[serde(default)]
    pub index_entries: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitWarning {
    /// Another tool committed between the HEAD check and the commit; the new
    /// commit may undo that commit's changes. Offer "Undo commit".
    ///
    /// For an amend, `replaced` is the commit the amend actually replaced
    /// (`HEAD@{1}`), when the reflog shows it (R-48).
    ParentMismatch { expected: Option<String>, actual: Vec<String>, replaced: Option<String> },
}

#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub new_head: String,
    pub old_head: Option<String>,
    /// The ref the commit was made on (`refs/heads/<b>`), or None when
    /// detached. Undo pins it alongside the OID (R-23/R-87). A hook that
    /// switches branches after the commit doesn't change it (R-161).
    pub head_ref: Option<String>,
    pub warning: Option<CommitWarning>,
    pub pending_sync: Option<(PendingSync, GitError)>,
    /// Paths that went into the commit (for the index sync and Undo).
    pub committed_paths: Vec<String>,
    /// HEAD when `git commit` returned, when a post-commit hook or another
    /// tool had already moved it away from `new_head` or switched to another
    /// branch (R-161); empty when HEAD no longer resolves. `new_head` is still
    /// the commit gh-rustop made; Undo for it will refuse, and the real index
    /// isn't synced against the moved HEAD.
    pub head_moved_after_commit: Option<String>,
}

/// A temporary index plus its `.owner` file. The owner file stays
/// exclusively locked for as long as the index is in use, so cleanup (in
/// this or another gh-rustop instance) never deletes a live index however
/// long its hooks run (R-156). The lock is on a separate file so Git can
/// still read, write and replace the index itself, including under
/// Windows' sharing rules. Everything is deleted when dropped.
pub(crate) struct TempIndex {
    path: PathBuf,
    owner: Option<std::fs::File>,
}

impl TempIndex {
    pub(crate) fn create(git_dir: &Path) -> std::io::Result<Self> {
        let suffix: u64 = rand::rng().random();
        let path = git_dir.join(format!("{TEMP_INDEX_PREFIX}{suffix:016x}"));
        let owner = std::fs::OpenOptions::new().write(true).create_new(true).open(owner_path(&path))?;
        // Blocking: a cleanup pass may hold the fresh file's lock for a
        // moment while it checks its age; it never deletes a fresh one.
        if let Err(e) = owner.lock() {
            drop(owner);
            let _ = std::fs::remove_file(owner_path(&path));
            return Err(e);
        }
        // A cleanup pass that locked the file first may have deleted it
        // before we got the lock; a lock on an unlinked file protects nothing.
        if !same_file(&owner, &owner_path(&path)) {
            return Err(std::io::Error::other("the temporary index's owner file was removed while it was being locked"));
        }
        Ok(Self { path, owner: Some(owner) })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("lock"));
        // Unlock (by closing) before deleting, which Windows needs.
        drop(self.owner.take());
        let _ = std::fs::remove_file(owner_path(&self.path));
    }
}

fn owner_path(index: &Path) -> PathBuf {
    index.with_extension("owner")
}

/// True while `path` is still the file `f` has open (not deleted or replaced).
fn same_file(f: &std::fs::File, path: &Path) -> bool {
    let (Ok(a), Ok(b)) = (f.metadata(), std::fs::symlink_metadata(path)) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        // Windows: a file with an open handle can't be deleted outright (only
        // marked for deletion), so it still existing is the check available.
        let _ = a;
        b.is_file()
    }
}

pub const TEMP_INDEX_PREFIX: &str = "gh-rustop-index-";

/// Temp-index files without a held owner lock (left by a crash, or by an
/// older gh-rustop without owner files) are only deleted once they are at
/// least this old.
pub const TEMP_INDEX_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Deletes temporary index files left behind by a crash (§5.5 step 8).
/// Never touches one whose owner lock is held (R-156); others are skipped
/// while modified within the last hour (R-8).
pub fn cleanup_temp_indexes(git_dir: &Path) {
    cleanup_temp_indexes_older_than(git_dir, TEMP_INDEX_MIN_AGE);
}

pub fn cleanup_temp_indexes_older_than(git_dir: &Path, min_age: std::time::Duration) {
    let Ok(rd) = std::fs::read_dir(git_dir) else { return };
    let now = std::time::SystemTime::now();
    // Group each index with its `.lock` and `.owner` files.
    let mut groups: std::collections::BTreeMap<String, Vec<PathBuf>> = std::collections::BTreeMap::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with(TEMP_INDEX_PREFIX) {
            continue;
        }
        let base = name.strip_suffix(".owner").or_else(|| name.strip_suffix(".lock")).unwrap_or(&name).to_string();
        groups.entry(base).or_default().push(e.path());
    }
    for (base, files) in groups {
        let owner = git_dir.join(format!("{base}.owner"));
        // Holding the owner lock (if there is one) while deleting keeps a
        // live commit from starting to use these files meanwhile.
        // Opened for writing too: `flock` emulation on NFS needs it.
        let guard = match std::fs::OpenOptions::new().read(true).write(true).open(&owner) {
            Ok(f) => match f.try_lock() {
                Ok(()) => Some(f),
                Err(std::fs::TryLockError::WouldBlock) => continue, // held: a live commit, whatever its age
                Err(std::fs::TryLockError::Error(e)) => {
                    tracing::debug!(error = %e, "couldn't lock a temporary index's owner file; leaving it");
                    continue;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => continue,
        };
        // Unknown or future mtimes count as fresh.
        let old_enough = files
            .iter()
            .all(|p| std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok().and_then(|t| now.duration_since(t).ok()).is_some_and(|age| age >= min_age));
        if !old_enough {
            continue;
        }
        for p in files.iter().filter(|p| **p != owner) {
            let _ = std::fs::remove_file(p);
        }
        drop(guard);
        let _ = std::fs::remove_file(&owner);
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

pub(crate) async fn blob_at(runner: &GitRunner, workdir: &Path, spec: &str, index: Option<&Path>) -> Result<Vec<u8>, GitError> {
    let mut cmd = runner.cmd(workdir).args(["cat-file", "blob"]).arg(spec);
    if let Some(i) = index {
        cmd = cmd.index_file(i);
    }
    Ok(cmd.run().await?.stdout)
}

/// `git diff --name-only --no-renames -z` between two trees (or the index).
/// Submodules are never ignored, whatever `diff.ignoreSubmodules` says, or
/// a committed gitlink would be missed (R-24).
async fn changed_paths(runner: &GitRunner, workdir: &Path, base: &str, target: Option<&str>, index: Option<&Path>) -> Result<BTreeSet<String>, GitError> {
    let mut cmd = runner.cmd(workdir).args(["diff", "--name-only", "--no-renames", "-z", "--no-relative", "--no-ext-diff", "--ignore-submodules=none"]);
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

/// Stages `files` in the temporary index `idx`, which holds `base` (HEAD, or
/// the empty tree on an unborn branch), and checks that it then differs from
/// `base` by exactly that selection (§5.5 steps 2-4). Returns the staged paths.
pub(crate) async fn stage_selection(
    runner: &GitRunner,
    wd: &Path,
    idx: &Path,
    head: Option<&str>,
    base: &str,
    files: &[FileSelection],
) -> Result<BTreeSet<String>, GitError> {
    // 2. Sort out fully selected files (deletions included). A rename's old
    // path is never added: the file there now may be something else entirely (R-11).
    let mut full: Vec<String> = Vec::new();
    let mut expected_paths: BTreeSet<String> = BTreeSet::new();
    let selected_paths: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    // Old paths of renames whose current file isn't selected itself: the
    // commit only removes them.
    let mut removed_old_paths: Vec<String> = Vec::new();
    for f in files {
        if let Some(op) = &f.old_path {
            expected_paths.insert(op.clone());
            if !selected_paths.contains(op.as_str()) && !removed_old_paths.contains(op) {
                removed_old_paths.push(op.clone());
            }
        }
        if let Selection::All = f.selection {
            full.push(f.path.clone());
            expected_paths.insert(f.path.clone());
        }
    }

    // 3. Partly selected files: one patch applied to the temporary index
    // first, while it still equals HEAD, so a partial rename's patch finds
    // its old path (R-11).
    let mut patch = Vec::new();
    let mut partial_checks: Vec<(String, Vec<u8>, u32)> = Vec::new();
    for f in files {
        if let Selection::Lines { diff, text, selected } = &f.selection {
            if diff.status == RawStatus::TypeChanged {
                return Err(GitError::new(
                    GitErrorKind::InvalidArgument,
                    format!("'{}' changed between a file and a link, so it can only be committed as a whole.", f.path),
                ));
            }
            // R-12: the lines were picked from a diff read earlier; the file
            // (or HEAD) may have changed since. Only commit them while the
            // live diff still makes exactly those changes.
            if !lines_still_current(runner, wd, head, f, diff, text).await? {
                return Err(GitError::new(
                    GitErrorKind::SelectionMismatch,
                    format!(
                        "{} ('{}' changed after its lines were picked; check them again)",
                        crate::errors::friendly_message(GitErrorKind::SelectionMismatch),
                        f.path
                    ),
                ));
            }
            let sel = |i: usize| selected.get(i).copied().unwrap_or(false);
            let Some(p) = build_forward_patch(diff, text, &sel) else { continue };
            patch.extend_from_slice(&p);
            // The patch's old side: the rename source for a renamed diff,
            // the path itself otherwise.
            let old_spec_path = if diff.status == RawStatus::Renamed { diff.old_path.as_str() } else { diff.new_path.as_str() };
            let old = if diff.status == RawStatus::Added || head.is_none() {
                Vec::new()
            } else {
                blob_at(runner, wd, &format!("{base}:{old_spec_path}"), None).await.unwrap_or_default()
            };
            let expected = expected_content(&old, text, &sel);
            expected_paths.insert(f.path.clone());
            partial_checks.push((f.path.clone(), expected, diff.new_mode));
        }
    }
    if !patch.is_empty() {
        runner.cmd(wd).args(["apply", "--cached", "--unidiff-zero", "--whitespace=nowarn", "-"]).stdin(patch).index_file(idx).run().await?;
    }
    // A rename removes its old path (a renamed patch already did). Before
    // the fully selected files are added: with `core.ignoreCase`, `git add F`
    // for a case-only rename `f` -> `F` updates the entry `f`, which a later
    // removal of `f` would then delete (R-11).
    if !removed_old_paths.is_empty() {
        runner.cmd(wd).args(["rm", "--cached", "-q", "-f", "--ignore-unmatch"]).pathspecs_stdin(&removed_old_paths).index_file(idx).run().await?;
    }
    // Fully selected files (deletions included) last, so a recreated old
    // path selected as its own file is added after a partial rename's patch
    // removed it (R-11).
    if !full.is_empty() {
        runner.cmd(wd).args(["add", "--all"]).pathspecs_stdin(&full).index_file(idx).run().await?;
    }

    // 4. Check the temporary index holds exactly the selection.
    let staged = changed_paths(runner, wd, base, None, Some(idx)).await?;
    if let Some(extra) = staged.iter().find(|p| !expected_paths.contains(*p)) {
        return Err(GitError::new(
            GitErrorKind::SelectionMismatch,
            format!("{} ('{extra}' was staged but not selected)", crate::errors::friendly_message(GitErrorKind::SelectionMismatch)),
        ));
    }
    // A rename's old path that isn't selected itself must be gone (R-11).
    if !removed_old_paths.is_empty() {
        let left = ls_files_stage_in(runner, wd, &removed_old_paths, Some(idx), false).await?;
        if let Some(rec) = left.split('\0').find(|r| !r.is_empty()) {
            let path = rec.split_once('\t').map(|(_, p)| p).unwrap_or(rec);
            return Err(GitError::new(
                GitErrorKind::SelectionMismatch,
                format!("{} ('{path}' was staged but not selected)", crate::errors::friendly_message(GitErrorKind::SelectionMismatch)),
            ));
        }
    }
    // Every selected file still on disk must be in the commit, with the
    // picked lines and mode (R-11/R-12).
    let check_paths: Vec<String> = full.iter().cloned().chain(partial_checks.iter().map(|(p, ..)| p.clone())).collect();
    let staged_modes: std::collections::HashMap<String, String> = ls_files_stage_in(runner, wd, &check_paths, Some(idx), false)
        .await?
        .split('\0')
        .filter_map(|rec| {
            let (meta, path) = rec.split_once('\t')?;
            Some((path.to_string(), meta.split(' ').next()?.to_string()))
        })
        .collect();
    let differs = |path: &str| {
        GitError::new(GitErrorKind::SelectionMismatch, format!("{} ('{path}' differs)", crate::errors::friendly_message(GitErrorKind::SelectionMismatch)))
    };
    for path in &full {
        let on_disk = std::fs::symlink_metadata(wd.join(path)).is_ok_and(|m| m.file_type().is_file() || m.file_type().is_symlink());
        if on_disk && !staged_modes.contains_key(path) {
            return Err(differs(path));
        }
    }
    for (path, expected, mode) in &partial_checks {
        let actual = blob_at(runner, wd, &format!(":0:{path}"), Some(idx)).await.unwrap_or_default();
        if &actual != expected || (*mode != 0 && staged_modes.get(path) != Some(&format!("{mode:o}"))) {
            return Err(differs(path));
        }
    }
    Ok(staged)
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
    let tmp = TempIndex::create(&paths.git_dir)?;
    let idx = tmp.path();
    match &head {
        Some(h) => runner.cmd(wd).args(["read-tree", h.as_str()]).index_file(idx).run().await?,
        None => runner.cmd(wd).args(["read-tree", "--empty"]).index_file(idx).run().await?,
    };

    // 2-4. Stage the selection there.
    let base = match &head {
        Some(h) => h.clone(),
        None => empty_tree(runner, wd).await?,
    };
    let staged = stage_selection(runner, wd, idx, head.as_deref(), &base, &req.files).await?;
    if staged.is_empty() && !req.amend {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "Nothing is selected to commit."));
    }

    // 5. HEAD must not have moved, nor (when asked) switched branches.
    let now = rev_parse_opt(runner, wd, "HEAD").await?;
    let pre_head_ref = head_symref(runner, wd).await?;
    if now != head || req.expected_symref.as_ref().is_some_and(|want| *want != pre_head_ref) {
        return Err(GitError::new(GitErrorKind::HeadMoved, crate::errors::friendly_message(GitErrorKind::HeadMoved)));
    }

    // 6. Commit with the temporary index. Hooks see it via GIT_INDEX_FILE.
    let message = message_with_trailers(&req.message, &req.co_authors);
    let mut cmd = runner.cmd(wd).arg("commit").arg("-F").arg("-").index_file(idx).stdin(message.into_bytes());
    if req.amend {
        cmd = cmd.arg("--amend");
    }
    let commit_out = cmd.run().await?;
    // R-161: `git commit` prints the commit it made after the post-commit
    // hook has run, so a hook (or another tool) that moved HEAD since can't
    // make Undo target the later commit. The abbreviation is only matched
    // against full OIDs HEAD recently held, never resolved as a name (a ref
    // named like it would win).
    let head_now = rev_parse_opt(runner, wd, "HEAD").await?;
    let ref_now = head_symref(runner, wd).await?;
    let ours = match summary_abbrev(&commit_out.stdout_str()) {
        Some(abbrev) => commit_from_abbrev(runner, paths, abbrev, head_now.as_deref()).await?,
        None => None,
    };
    let head_ref = match &ours {
        Some(o) if ref_now != pre_head_ref => landed_on(runner, wd, &pre_head_ref, &ref_now, o).await,
        _ => pre_head_ref.clone(),
    };
    let (new_head, head_moved_after_commit) = match (&ours, head_now) {
        (Some(o), Some(h)) if *o == h && ref_now == head_ref => (o.clone(), None),
        (Some(o), Some(h)) => (o.clone(), Some(h)),
        // A hook deleted the branch: the commit was still made.
        (Some(o), None) => (o.clone(), Some(String::new())),
        (None, Some(h)) => {
            let moved = (ref_now != pre_head_ref).then(|| h.clone());
            (h, moved)
        }
        (None, None) => return Err(GitError::other("HEAD is missing after commit")),
    };
    let parents_out = runner.cmd(wd).args(["rev-list", "--parents", "-n", "1", &new_head]).run().await?;
    let actual_parents: Vec<String> = parents_out.stdout_trimmed().split(' ').skip(1).map(str::to_string).collect();
    let expected_parent = if req.amend { amend_parent.clone() } else { head.clone() };
    // R-48: an amend replaced whatever HEAD was at commit time, which may be
    // another tool's commit (even one with the same parent). The reflog says
    // which; read its two newest entries in one command and only trust them
    // while the newest is our commit.
    let replaced = if req.amend { amend_replaced(runner, wd, &new_head).await? } else { None };
    let parents_match = match (&expected_parent, actual_parents.as_slice()) {
        (None, []) => true,
        (Some(e), [a, ..]) => a == e,
        _ => false,
    };
    let replaced_other = replaced.as_deref().is_some_and(|r| Some(r) != head.as_deref());
    let warning = (!parents_match || replaced_other).then(|| CommitWarning::ParentMismatch {
        expected: expected_parent.clone(),
        actual: actual_parents,
        replaced: replaced.clone(),
    });

    // 7. Sync the real index for the committed paths.
    let committed = changed_paths(runner, wd, &base, Some(&new_head), None).await?;
    let committed: Vec<String> = committed.into_iter().collect();
    // `git reset` syncs to HEAD, so it only runs (now or as a retry) while
    // HEAD is the commit just made: never against a hook's commit or branch.
    let synced = if ours.is_some() && head_moved_after_commit.is_none() {
        sync_index(runner, wd, &committed).await
    } else {
        Err(GitError::other("HEAD moved after the commit (a hook or another tool), so the staging area wasn't updated."))
    };
    let pending_sync = match synced {
        Ok(()) => None,
        Err(e) => {
            // R-67: if the entries can't be read, the retry can never prove
            // the index is unchanged, so it will be dropped (with a notice)
            // rather than match an empty record.
            let entries = match pending_sync_entries(runner, wd, &committed).await {
                Ok(s) => Some(s),
                Err(le) => {
                    tracing::warn!(error = %le.message, "couldn't record the index entries for the pending sync");
                    None
                }
            };
            Some((PendingSync { paths: committed.clone(), new_head: new_head.clone(), index_entries: entries }, e))
        }
    };
    refresh_index(runner, wd).await;
    drop(tmp);
    Ok(CommitOutcome { new_head, old_head: head, head_ref, warning, pending_sync, committed_paths: committed, head_moved_after_commit })
}

/// The abbreviated hash in `git commit`'s summary line:
/// `[main 1a2b3c4] subject`, `[main (root-commit) 1a2b3c4] subject` or
/// `[detached HEAD 1a2b3c4] subject`. Hook output goes to stderr.
fn summary_abbrev(stdout: &str) -> Option<&str> {
    let line = stdout.lines().find(|l| l.starts_with('['))?;
    // Branch names have no spaces, so the hash is never the first word.
    line.split(' ').skip(1).find_map(|w| w.strip_suffix(']').filter(|h| h.len() >= 4 && h.bytes().all(|b| b.is_ascii_hexdigit())))
}

/// The full OID `git commit`'s summary abbreviation stands for, matched only
/// against what HEAD recently held (its reflog, or HEAD itself), and only
/// when exactly one commit matches.
async fn commit_from_abbrev(runner: &GitRunner, paths: &RepoPaths, abbrev: &str, head_now: Option<&str>) -> Result<Option<String>, GitError> {
    let abbrev = abbrev.to_ascii_lowercase();
    let out = runner.cmd(&paths.workdir).args(["log", "-g", "-n", "16", "--no-show-signature", "--format=%H", "HEAD", "--"]).ok_codes(&[0, 128]).run().await?;
    let mut candidates: Vec<String> = if out.exit_code == 0 {
        out.stdout_str().lines().map(|l| l.trim().to_string()).collect()
    } else {
        // HEAD doesn't resolve (a hook deleted the branch); its reflog file
        // is still there. Each line is `<old> <new> <who> <when>\t<msg>`.
        std::fs::read_to_string(paths.git_dir.join("logs").join("HEAD"))
            .unwrap_or_default()
            .lines()
            .rev()
            .take(16)
            .filter_map(|l| l.split(' ').nth(1).map(str::to_string))
            .collect()
    };
    candidates.extend(head_now.map(str::to_string));
    let mut matches = candidates.into_iter().filter(|c| crate::ops::is_full_hex_oid(c) && c.to_ascii_lowercase().starts_with(&abbrev));
    let first = matches.next();
    Ok(match first {
        Some(f) if matches.all(|m| m == f) => Some(f),
        _ => None,
    })
}

/// The ref `ours` was committed on when HEAD points at a different ref after
/// `git commit` than before. A pre-commit hook's switch (to a branch at the
/// same commit) makes the commit land on the new ref; a post-commit hook's
/// switch leaves it on the old one. The ref whose newest reflog entry is
/// that commit's `commit…` entry is the one; when unclear, the old ref.
async fn landed_on(runner: &GitRunner, wd: &Path, before: &Option<String>, after: &Option<String>, ours: &str) -> Option<String> {
    let last_entry_is_ours = |r: Option<String>| async move {
        let Some(r) = r else { return false };
        let Ok(out) = runner.cmd(wd).args(["log", "-g", "-n", "1", "--no-show-signature", "--format=%H %gs"]).arg(&r).arg("--").ok_codes(&[0, 128]).run().await
        else {
            return false;
        };
        out.exit_code == 0 && out.stdout_str().trim().strip_prefix(ours).is_some_and(|rest| rest.starts_with(" commit"))
    };
    if after.is_some() && last_entry_is_ours(after.clone()).await && !last_entry_is_ours(before.clone()).await { after.clone() } else { before.clone() }
}

/// The commit an amend replaced: the reflog entry just below the amend's
/// own entry, read in one `git log -g` so another write can't slip in
/// between (R-48). Entries above it (a post-commit hook's) are skipped.
async fn amend_replaced(runner: &GitRunner, workdir: &Path, new_head: &str) -> Result<Option<String>, GitError> {
    let out = runner.cmd(workdir).args(["log", "-g", "-n", "16", "--no-show-signature", "--format=%H", "HEAD", "--"]).ok_codes(&[0, 128]).run().await?;
    if out.exit_code != 0 {
        return Ok(None);
    }
    let s = out.stdout_str();
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    Ok(lines.iter().position(|l| *l == new_head).and_then(|i| lines.get(i + 1)).map(|p| p.to_string()))
}

/// `git reset -q -- <paths>` with literal pathspecs.
pub async fn sync_index(runner: &GitRunner, workdir: &Path, paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    runner.cmd(workdir).args(["reset", "-q"]).pathspecs_stdin(paths).run().await?;
    Ok(())
}

/// Syncs the index entries of `paths` to `target` (a commit or tree; `None`
/// removes them from the index), but only for paths whose index entry
/// still matches `expected_tree` (`None`: the empty tree, so the path must
/// not be in the index). A path staged differently since, or with
/// unmerged entries, is left alone so staged content is never lost
/// (R-142/R-146). Returns the paths left alone.
///
/// Another tool could still stage one of these paths between the check and
/// the reset; Git offers no way to hold `index.lock` across both.
pub async fn sync_index_matching(
    runner: &GitRunner,
    workdir: &Path,
    expected_tree: Option<&str>,
    target: Option<&str>,
    paths: &[String],
) -> Result<Vec<String>, GitError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let expected = match expected_tree {
        Some(t) => crate::runner::reject_option_like(t)?.to_string(),
        None => empty_tree(runner, workdir).await?,
    };
    if let Some(t) = target {
        crate::runner::reject_option_like(t)?;
    }
    let differs = index_differs_from(runner, workdir, &expected).await?;
    // A path also conflicts with differences below it (`a` vs a staged
    // `a/x`) or above it (`a/x` vs a staged `a`): resetting it would drop
    // those entries in the file/folder swap (R-142/R-146).
    let conflicts = |p: &String| {
        let below = format!("{p}/");
        differs.contains(p)
            || differs.range(below.clone()..).next().is_some_and(|d| d.starts_with(&below))
            || p.match_indices('/').any(|(i, _)| differs.contains(&p[..i]))
    };
    let (kept, sync): (Vec<String>, Vec<String>) = paths.iter().cloned().partition(|p| conflicts(p));
    if !sync.is_empty() {
        match target {
            Some(t) => runner.cmd(workdir).args(["reset", "-q", t]).pathspecs_stdin(&sync).run().await?,
            None => runner.cmd(workdir).args(["rm", "--cached", "-q", "-r", "-f", "--ignore-unmatch"]).pathspecs_stdin(&sync).run().await?,
        };
    }
    Ok(kept)
}

/// Paths whose index entries differ from `tree` (added, removed, changed,
/// or unmerged). The output is as long as the differences, not the index.
async fn index_differs_from(runner: &GitRunner, workdir: &Path, tree: &str) -> Result<BTreeSet<String>, GitError> {
    let out = runner
        .cmd(workdir)
        .args(["diff-index", "--cached", "--no-renames", "--name-only", "-z", "--no-relative", "--ignore-submodules=none", "--no-ext-diff"])
        .arg(tree)
        .arg("--")
        .run()
        .await?;
    let mut set: BTreeSet<String> = out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    // Unmerged entries are listed by diff-index too; this is belt and braces.
    let unmerged = runner.cmd(workdir).args(["ls-files", "-u", "-z", "--full-name"]).run().await?;
    for rec in unmerged.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        if let Some(tab) = rec.iter().position(|b| *b == b'\t') {
            set.insert(String::from_utf8_lossy(&rec[tab + 1..]).into_owned());
        }
    }
    Ok(set)
}

/// `git ls-files -s -z` records (each NUL-terminated) of the real index for
/// exactly `paths`.
pub async fn ls_files_stage(runner: &GitRunner, workdir: &Path, paths: &[String]) -> Result<String, GitError> {
    ls_files_stage_in(runner, workdir, paths, None, false).await
}

/// The index records a pending sync of `paths` is checked against: those of
/// `paths` themselves plus any entry below or above one of them. `git reset
/// -- a` also drops a staged `a/child` (or `a` for `a/child`) when the commit
/// has no `a`, so staging there since must make the retry drop (R-49/R-67).
pub async fn pending_sync_entries(runner: &GitRunner, workdir: &Path, paths: &[String]) -> Result<String, GitError> {
    ls_files_stage_in(runner, workdir, paths, None, true).await
}

/// Paths of one `ls-files` call, in bytes. `ls-files` has no
/// `--pathspec-from-file`, so paths go on the command line, in batches well
/// under Windows' 32K-character limit (R-67).
const LS_FILES_BATCH_BYTES: usize = 8 * 1024;

/// Records sorted by path (then stage), each once. `related` also keeps
/// entries below or above a wanted path (see [`pending_sync_entries`]).
async fn ls_files_stage_in(runner: &GitRunner, workdir: &Path, paths: &[String], index: Option<&Path>, related: bool) -> Result<String, GitError> {
    let wanted: HashSet<&str> = paths.iter().map(String::as_str).collect();
    // Folders above a wanted path. A pathspec for a path never matches an
    // entry above it, so they're asked for too.
    let ancestors: BTreeSet<String> = if related {
        paths.iter().flat_map(|p| p.match_indices('/').map(move |(i, _)| p[..i].to_string())).filter(|a| !wanted.contains(a.as_str())).collect()
    } else {
        BTreeSet::new()
    };
    let keep = |p: &str| wanted.contains(p) || (related && (ancestors.contains(p) || p.match_indices('/').any(|(i, _)| wanted.contains(&p[..i]))));
    let specs: Vec<&String> = paths.iter().chain(ancestors.iter()).collect();
    let mut records: BTreeSet<(String, String)> = BTreeSet::new();
    let mut rest = specs.as_slice();
    while !rest.is_empty() {
        let mut cmd = runner.cmd(workdir).args(["ls-files", "-s", "-z", "--"]);
        if let Some(i) = index {
            cmd = cmd.index_file(i);
        }
        let mut bytes = 0;
        let mut n = 0;
        while n < rest.len() && (n == 0 || bytes + rest[n].len() < LS_FILES_BATCH_BYTES) {
            bytes += rest[n].len() + 16;
            cmd = cmd.arg(literal_pathspec(rest[n]));
            n += 1;
        }
        rest = &rest[n..];
        let stdout = cmd.run().await?.stdout;
        // A pathspec also matches entries below a folder of that name; keep
        // only the paths asked for.
        for rec in stdout.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let rec = String::from_utf8_lossy(rec);
            if let Some((_, p)) = rec.split_once('\t') {
                if keep(p) {
                    records.insert((p.to_string(), rec.to_string()));
                }
            }
        }
    }
    let mut out = String::new();
    for (_, rec) in records {
        out.push_str(&rec);
        out.push('\0');
    }
    Ok(out)
}

/// Retries a pending index sync, but only while it's still safe (§5.5):
/// HEAD is still the commit made, nothing holds `index.lock`, and the index
/// entries of those paths are exactly as recorded when the sync failed.
/// The reset then syncs to that commit, not to whatever HEAD is by then.
///
/// R-49: Git can't hold `index.lock` across the check and the reset, so
/// staging by another tool in the few milliseconds between them can still
/// be overwritten. The checks keep that window as short as Git allows.
pub async fn retry_pending_sync(runner: &GitRunner, paths: &RepoPaths, pending: &PendingSync) -> Result<RetryOutcome, GitError> {
    let workdir = &paths.workdir;
    let Some(recorded) = &pending.index_entries else { return Ok(RetryOutcome::Dropped) };
    if !crate::ops::is_full_hex_oid(&pending.new_head) {
        return Ok(RetryOutcome::Dropped);
    }
    let head = rev_parse_opt(runner, workdir, "HEAD").await?;
    if head.as_deref() != Some(pending.new_head.as_str()) {
        return Ok(RetryOutcome::Dropped);
    }
    // Another Git command is writing the index; try again later.
    if paths.git_dir.join("index.lock").exists() {
        return Err(GitError::new(GitErrorKind::IndexLocked, crate::errors::friendly_message(GitErrorKind::IndexLocked)));
    }
    let now = pending_sync_entries(runner, workdir, &pending.paths).await?;
    if now != *recorded {
        return Ok(RetryOutcome::Dropped);
    }
    if !pending.paths.is_empty() {
        runner.cmd(workdir).args(["reset", "-q", pending.new_head.as_str()]).pathspecs_stdin(&pending.paths).run().await?;
    }
    Ok(RetryOutcome::Synced)
}

/// True while the working-tree diff of `f` still makes exactly the changes
/// of `diff`/`text`, the diff its lines were picked from (R-12).
async fn lines_still_current(runner: &GitRunner, wd: &Path, head: Option<&str>, f: &FileSelection, diff: &FileDiff, text: &DiffText) -> Result<bool, GitError> {
    diff_still_current(runner, wd, head, &f.path, f.old_path.as_deref(), diff, text).await
}

/// True while the working-tree diff of `path` (against `head`) still makes
/// exactly the changes of `diff`/`text`, whatever its context size. Used
/// before acting on lines picked from a diff read earlier (R-12, R-44).
pub async fn diff_still_current(
    runner: &GitRunner,
    wd: &Path,
    head: Option<&str>,
    path: &str,
    old_path: Option<&str>,
    diff: &FileDiff,
    text: &DiffText,
) -> Result<bool, GitError> {
    // Same as the Changes tab, without hidden whitespace (lines can't be
    // picked then) and without the large-diff cut-off.
    let opts = DiffOptions { ignore_whitespace: false, context: 3, force_large: true };
    let old_path = (diff.status == RawStatus::Renamed).then_some(diff.old_path.as_str()).or(old_path);
    let mut live = working_tree_diff(runner, wd, head, path, old_path, false, opts).await?;
    if diff.status == RawStatus::Added && live.text().is_none() {
        // An untracked file isn't in `git diff HEAD`.
        live = working_tree_diff(runner, wd, head, path, None, true, opts).await?;
    }
    Ok(live.status == diff.status
        && live.old_path == diff.old_path
        && live.new_path == diff.new_path
        && live.old_mode == diff.old_mode
        && live.new_mode == diff.new_mode
        && live.text().is_some_and(|t| t.same_changes(text)))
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

/// `refs/heads/<name>` (or whatever HEAD points at), or None when detached.
pub async fn head_symref(runner: &GitRunner, workdir: &Path) -> Result<Option<String>, GitError> {
    let out = runner.cmd(workdir).args(["symbolic-ref", "-q", "HEAD"]).ok_codes(&[0, 1]).run().await?;
    Ok((out.exit_code == 0).then(|| out.stdout_trimmed()).filter(|s| !s.is_empty()))
}

/// What "Undo last commit" will do, worked out before anything changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoPlan {
    /// The commit being undone.
    pub head: String,
    /// Its parent; None for a root commit.
    pub parent: Option<String>,
    /// The ref HEAD points at; None when detached.
    pub head_ref: Option<String>,
    /// Paths the commit changed.
    pub committed: Vec<String>,
    pub message: String,
}

fn head_moved() -> GitError {
    GitError::new(GitErrorKind::HeadMoved, crate::errors::friendly_message(GitErrorKind::HeadMoved))
}

/// Checks the undo is safe and works out what it changes (F6).
///
/// Refuses when HEAD is no longer `expected_oid` or no longer points at
/// `expected_symref` (R-23/R-87: a switch to another branch at the same
/// commit counts as moved), while a merge/rebase/cherry-pick/revert is in
/// progress, for a root commit on a detached HEAD (R-1), when the parent
/// isn't present locally (R-10), and for merge commits.
pub async fn plan_undo(runner: &GitRunner, paths: &RepoPaths, expected_oid: &str, expected_symref: Option<&str>) -> Result<UndoPlan, GitError> {
    let wd = &paths.workdir;
    ensure_no_operation(runner, paths).await?;
    let head_ref = head_symref(runner, wd).await?;
    if head_ref.as_deref() != expected_symref {
        return Err(head_moved());
    }
    let head = rev_parse_opt(runner, wd, "HEAD").await?;
    let Some(head) = head.filter(|h| h == expected_oid) else {
        return Err(head_moved());
    };
    // Raw header: `rev-parse HEAD^` / `rev-list --parents` can't tell a root
    // commit from a shallow one (R-10).
    let raw = runner.cmd(wd).args(["cat-file", "commit", &head]).run().await?.stdout_str();
    let parents: Vec<String> = raw.lines().take_while(|l| !l.is_empty()).filter_map(|l| l.strip_prefix("parent ")).map(|p| p.trim().to_string()).collect();
    let parent = match parents.as_slice() {
        [] => {
            if head_ref.is_none() {
                return Err(GitError::new(GitErrorKind::InvalidArgument, "Can't undo the first commit on a detached HEAD."));
            }
            None
        }
        [p] => {
            if rev_parse_opt(runner, wd, &format!("{p}^{{commit}}")).await?.is_none() {
                return Err(GitError::new(
                    GitErrorKind::InvalidArgument,
                    "The previous commit hasn't been downloaded (shallow clone), so this commit can't be undone.",
                ));
            }
            Some(p.clone())
        }
        _ => return Err(GitError::new(GitErrorKind::InvalidArgument, "Merge commits can't be undone this way.")),
    };
    let message = runner.cmd(wd).args(["log", "-1", "--no-show-signature", "--format=%B", &head]).run().await?.stdout_str().trim_end().to_string();
    let base = match &parent {
        Some(p) => p.clone(),
        None => empty_tree(runner, wd).await?,
    };
    let committed: Vec<String> = changed_paths(runner, wd, &base, Some(&head), None).await?.into_iter().collect();
    Ok(UndoPlan { head, parent, head_ref, committed, message })
}

async fn ensure_no_operation(runner: &GitRunner, paths: &RepoPaths) -> Result<(), GitError> {
    let unmerged = !runner.cmd(&paths.workdir).args(["ls-files", "-u", "-z"]).run().await?.stdout.is_empty();
    if crate::conflict::detect_operation(paths, unmerged, None).is_some() {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "Finish or abort the operation in progress before undoing a commit."));
    }
    Ok(())
}

/// Moves a detached HEAD from `old` to `new`, and only while it stays
/// detached (R-145). `update-ref --no-deref HEAD` compares the resolved OID
/// and would detach a HEAD another tool attached to a branch at `old`; here
/// the check runs while the prepared transaction holds HEAD's lock.
async fn move_detached_head(runner: &GitRunner, wd: &Path, new: &str, old: &str) -> Result<(), GitError> {
    let commands = format!("option no-deref\nupdate HEAD {new} {old}\n");
    let committed =
        runner.ref_transaction(wd, &commands, move || async move { Ok(head_symref(runner, wd).await?.is_none()) }).await.map_err(head_moved_if_cas)?;
    if committed { Ok(()) } else { Err(head_moved()) }
}

/// Runs a plan from [`plan_undo`]: moves the planned branch (or the
/// detached HEAD) back to the parent, or deletes the branch ref for a first
/// commit, only while HEAD still points at the planned ref and commit, then
/// unstages the commit's paths. A different branch is never moved (R-23).
///
/// All or nothing (R-144): if the index can't be synced afterwards, the
/// ref is moved back before the error is returned. Paths staged
/// differently since the commit keep their staged content (R-142).
pub async fn apply_undo(runner: &GitRunner, paths: &RepoPaths, plan: &UndoPlan) -> Result<UndoOutcome, GitError> {
    let wd = &paths.workdir;
    // R-143: a merge or similar may have started since the plan.
    ensure_no_operation(runner, paths).await?;
    if head_symref(runner, wd).await? != plan.head_ref {
        return Err(head_moved());
    }
    if paths.git_dir.join("index.lock").exists() {
        return Err(GitError::new(GitErrorKind::IndexLocked, crate::errors::friendly_message(GitErrorKind::IndexLocked)));
    }
    let msg = "gh-rustop: undo commit";
    match (&plan.parent, &plan.head_ref) {
        (Some(p), Some(rf)) => {
            runner.cmd(wd).args(["update-ref", "-m", msg, rf, p, &plan.head]).run().await.map_err(head_moved_if_cas)?;
        }
        (Some(p), None) => move_detached_head(runner, wd, p, &plan.head).await?,
        (None, Some(rf)) => {
            // Never `-d HEAD`: on a detached HEAD that deletes HEAD itself.
            runner.cmd(wd).args(["update-ref", "-m", msg, "-d", rf, &plan.head]).run().await.map_err(head_moved_if_cas)?;
        }
        (None, None) => return Err(GitError::new(GitErrorKind::InvalidArgument, "Can't undo the first commit on a detached HEAD.")),
    }
    // HEAD can't be locked together with its branch, so a switch to another
    // branch right before the update is caught here instead.
    let synced = match head_symref(runner, wd).await {
        Ok(r) if r == plan.head_ref => sync_index_matching(runner, wd, Some(&plan.head), plan.parent.as_deref(), &plan.committed).await.map(|_| ()),
        Ok(_) => Err(head_moved()),
        Err(e) => Err(e),
    };
    if let Err(e) = synced {
        if let Err(re) = rollback_undo(runner, wd, plan).await {
            tracing::warn!(error = %re.message, "couldn't move the branch back after a failed undo");
            return Err(GitError::new(
                e.kind,
                format!("{} The branch was moved back one commit but couldn't be restored; its previous commit is {}.", e.message, plan.head),
            ));
        }
        return Err(e);
    }
    refresh_index(runner, wd).await;
    Ok(UndoOutcome { undone: plan.head.clone(), new_head: plan.parent.clone(), message: plan.message.clone() })
}

/// Puts the ref an undo moved back where it was, compare-and-swap.
async fn rollback_undo(runner: &GitRunner, wd: &Path, plan: &UndoPlan) -> Result<(), GitError> {
    let msg = "gh-rustop: undo failed, restoring";
    match (&plan.parent, &plan.head_ref) {
        (Some(p), Some(rf)) => {
            runner.cmd(wd).args(["update-ref", "-m", msg, rf, &plan.head, p]).run().await?;
        }
        (Some(p), None) => move_detached_head(runner, wd, &plan.head, p).await?,
        (None, Some(rf)) => {
            crate::ops::update_refs(runner, wd, &[crate::ops::RefUpdate { name: rf.clone(), new: Some(plan.head.clone()), old: None }]).await?;
        }
        (None, None) => {}
    }
    Ok(())
}

/// The compare-and-swap failed: HEAD moved between plan and apply.
fn head_moved_if_cas(e: GitError) -> GitError {
    let out = e.git_output().unwrap_or_default();
    if out.contains("cannot lock ref") || out.contains("but expected") || out.contains("is at") { head_moved() } else { e }
}

/// Undo last commit (F6): soft reset (or delete the branch ref for a first
/// commit), then unstage the commit's paths. `expected_oid` is the commit
/// the user is undoing and `expected_symref` the ref HEAD pointed at; nothing
/// happens if either has changed since (R-23).
pub async fn undo_last_commit(runner: &GitRunner, paths: &RepoPaths, expected_oid: &str, expected_symref: Option<&str>) -> Result<UndoOutcome, GitError> {
    let plan = plan_undo(runner, paths, expected_oid, expected_symref).await?;
    apply_undo(runner, paths, &plan).await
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
