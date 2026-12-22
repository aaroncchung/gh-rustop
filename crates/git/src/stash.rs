//! Stashing part of the working tree, reading what a stash holds, and
//! putting a stash back over uncommitted changes (F4).
//!
//! A stash is a commit whose first parent is its base, so what it holds is
//! the diff from that parent. Restoring merges that diff into the files.

use std::path::Path;

use crate::commit::{FileSelection, Selection, TempIndex, blob_at, diff_still_current, head_symref, rev_parse_opt, stage_selection};
use crate::diff::{RawEntry, RawStatus, parse_raw};
use crate::errors::{GitError, GitErrorKind};
use crate::ops::{is_full_hex_oid, merge_tree};
use crate::patch::{build_reverse_patch, expected_content};
use crate::repo::RepoPaths;
use crate::runner::{GitCommand, GitRunner, reject_option_like};
use crate::status::FileChange;

const GITLINK: u32 = 0o160000;

// ------------------------------------------------------------------ create

/// A stash commit that isn't in the stash list yet.
#[derive(Debug)]
pub struct BuiltStash {
    pub oid: String,
    /// The reflog message to store it under (`On <branch>: <name>`).
    pub message: String,
    /// Takes the picked lines of partly picked files out of the working
    /// tree when applied with [`crate::ops::apply_reverse`]. Empty without any.
    pub reverse: Vec<u8>,
}

/// Builds a stash of the picked files and lines, changing neither the
/// working tree nor the real index.
///
/// Whole files are stashed against HEAD, like `git stash`. For a partly
/// picked file the stash's base also has the lines that were *not* picked,
/// so the stash holds exactly the picked ones: they go back next to the
/// edits left behind even when those touch neighbouring lines or the file is
/// new, which against HEAD would conflict.
pub async fn build(runner: &GitRunner, paths: &RepoPaths, picks: &[(FileChange, Selection)], name: &str) -> Result<BuiltStash, GitError> {
    let wd = &paths.workdir;
    let invalid = |m: String| GitError::new(GitErrorKind::InvalidArgument, m);
    let Some(head) = rev_parse_opt(runner, wd, "HEAD").await? else {
        return Err(invalid("Stashing needs at least one commit.".into()));
    };
    if let Some((f, _)) = picks.iter().find(|(f, _)| f.submodule) {
        return Err(invalid(format!("'{}' is a submodule, so it can't be stashed. Untick it and try again.", f.path)));
    }
    let tmp = TempIndex::create(&paths.git_dir)?;
    let idx = tmp.path();
    runner.cmd(wd).args(["read-tree", head.as_str()]).index_file(idx).run().await?;

    let mut files = Vec::with_capacity(picks.len());
    let mut kept = Vec::new();
    let mut full_contents = Vec::new();
    let mut reverse = Vec::new();
    for (fc, sel) in picks {
        // The whole file goes into the stash's own tree either way.
        let mut file = FileSelection::for_change(fc, Selection::All);
        if let Selection::Lines { diff, text, selected } = sel {
            let path = &fc.path;
            if diff.status == RawStatus::TypeChanged {
                return Err(invalid(format!("'{path}' changed between a file and a link, so it can only be stashed as a whole.")));
            }
            if !diff_still_current(runner, wd, Some(&head), path, file.old_path.as_deref(), diff, text).await? {
                return Err(GitError::new(
                    GitErrorKind::SelectionMismatch,
                    format!("'{path}' changed after its lines were picked, so nothing was stashed. Check the lines and try again."),
                ));
            }
            let picked = |i: usize| selected.get(i).copied().unwrap_or(false);
            let Some(patch) = build_reverse_patch(diff, text, &picked) else { continue };
            reverse.extend_from_slice(&patch);
            let old_path = if diff.status == RawStatus::Renamed { &diff.old_path } else { &diff.new_path };
            let old = if diff.status == RawStatus::Added { Vec::new() } else { blob_at(runner, wd, &format!("{head}:{old_path}"), None).await? };
            let kept_oid = write_blob(runner, wd, expected_content(&old, text, &|i| !picked(i))).await?;
            let mode = [diff.new_mode, diff.old_mode].into_iter().find(|m| *m != 0).unwrap_or(0o100644);
            push_index_info(&mut kept, mode, &kept_oid, path);
            if diff.status != RawStatus::Deleted {
                full_contents.push((path.clone(), expected_content(&old, text, &|_| true)));
            }
            // The rename itself stays behind with the lines that weren't picked.
            file.old_path = None;
        }
        files.push(file);
    }

    let base = if kept.is_empty() {
        head.clone()
    } else {
        runner.cmd(wd).args(["update-index", "-z", "--index-info"]).stdin(kept).index_file(idx).run().await?;
        let tree = write_tree(runner, wd, idx).await?;
        commit_tree(runner.cmd(wd), &tree, &[&head], "Changes left behind by a partial stash").await?
    };
    stage_selection(runner, wd, idx, Some(&head), &head, &files).await?;
    for (path, expected) in &full_contents {
        if blob_at(runner, wd, &format!(":0:{path}"), Some(idx)).await? != *expected {
            return Err(GitError::new(
                GitErrorKind::SelectionMismatch,
                format!("'{path}' changed while it was being stashed, so nothing was stashed. Try again."),
            ));
        }
    }
    let tree = write_tree(runner, wd, idx).await?;
    let base_tree = rev_parse_opt(runner, wd, &format!("{base}^{{tree}}")).await?;
    if base_tree.as_deref() == Some(tree.as_str()) {
        return Err(invalid("Nothing is selected to stash.".into()));
    }

    let branch = head_symref(runner, wd).await?;
    let branch = branch.as_deref().map(|b| b.strip_prefix("refs/heads/").unwrap_or(b)).unwrap_or("(no branch)");
    let message = format!("On {branch}: {name}");
    // Git's own layout: the second parent is the index, here with nothing staged.
    let index = commit_tree(runner.cmd(wd), &format!("{base}^{{tree}}"), &[&base], &format!("index on {branch}")).await?;
    let oid = commit_tree(runner.cmd(wd), &tree, &[&base, &index], &message).await?;
    Ok(BuiltStash { oid, message, reverse })
}

async fn write_blob(runner: &GitRunner, wd: &Path, content: Vec<u8>) -> Result<String, GitError> {
    Ok(runner.cmd(wd).args(["hash-object", "-w", "--stdin"]).stdin(content).run().await?.stdout_trimmed())
}

async fn write_tree(runner: &GitRunner, wd: &Path, index: &Path) -> Result<String, GitError> {
    Ok(runner.cmd(wd).arg("write-tree").index_file(index).run().await?.stdout_trimmed())
}

async fn commit_tree(cmd: GitCommand, tree: &str, parents: &[&str], message: &str) -> Result<String, GitError> {
    let mut cmd = cmd.args(["commit-tree", tree]);
    for p in parents {
        cmd = cmd.args(["-p", p]);
    }
    Ok(cmd.args(["-F", "-"]).stdin(message.as_bytes().to_vec()).run().await?.stdout_trimmed())
}

/// One `update-index -z --index-info` record; mode 0 removes the path.
fn push_index_info(out: &mut Vec<u8>, mode: u32, oid: &str, path: &str) {
    out.extend_from_slice(format!("{mode:o} {oid}\t{path}\0").as_bytes());
}

// -------------------------------------------------------------------- read

/// The files a stash changes. Untracked files come last, as added ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashContents {
    pub oid: String,
    pub base: String,
    /// The commit holding the untracked files of a `git stash -u`.
    pub untracked: Option<String>,
    pub files: Vec<RawEntry>,
    /// How many of `files` are tracked ones.
    pub tracked: usize,
}

impl StashContents {
    /// The commit and parent whose diff shows file `i`.
    pub fn diff_source(&self, i: usize) -> (&str, Option<&str>) {
        match &self.untracked {
            Some(u) if i >= self.tracked => (u, None),
            _ => (&self.oid, Some(&self.base)),
        }
    }
}

pub async fn contents(runner: &GitRunner, wd: &Path, oid: &str) -> Result<StashContents, GitError> {
    reject_option_like(oid)?;
    let out = runner.cmd(wd).args(["rev-list", "--parents", "-n", "1", oid, "--"]).run().await?.stdout_trimmed();
    let mut parents = out.split(' ').skip(1).map(str::to_string);
    let (Some(base), Some(_index)) = (parents.next(), parents.next()) else {
        return Err(GitError::other("That commit isn't a stash."));
    };
    let untracked = parents.next();
    let out = runner
        .cmd(wd)
        .args(["diff", "--no-ext-diff", "--raw", "-z", "-M", "--no-abbrev", "--no-relative", "--ignore-submodules=none"])
        .args([base.as_str(), oid])
        .run()
        .await?;
    let mut files = parse_raw(&out.stdout).0;
    let tracked = files.len();
    if let Some(u) = &untracked {
        let out = runner.cmd(wd).args(["ls-tree", "-r", "-z", "--full-tree"]).arg(u).run().await?;
        files.extend(out.stdout.split(|b| *b == 0).filter_map(|rec| {
            let rec = String::from_utf8_lossy(rec);
            let (meta, path) = rec.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, _kind, new_oid) = (meta.next()?, meta.next()?, meta.next()?);
            Some(RawEntry {
                old_mode: 0,
                new_mode: u32::from_str_radix(mode, 8).ok()?,
                old_oid: "0".repeat(new_oid.len()),
                new_oid: new_oid.to_string(),
                status: RawStatus::Added,
                score: None,
                old_path: path.to_string(),
                new_path: path.to_string(),
            })
        }));
    }
    Ok(StashContents { oid: oid.to_string(), base, untracked, files, tracked })
}

// ----------------------------------------------------------------- restore

#[derive(Debug)]
pub enum RestorePlan {
    /// The stash and the files as they are now change the same lines.
    Clash,
    /// `patch` (for [`apply`]) puts the stash's changes into the working
    /// tree, touching only `paths`. Empty when they're all there already.
    Merged { patch: Vec<u8>, paths: Vec<String> },
}

/// Merges a stash's `entries` into the working tree's files as they are now,
/// uncommitted edits included, without writing to either the working tree or
/// the index.
///
/// `git stash apply` refuses any file with local edits. Here the three
/// versions of just the stashed paths (base, working tree, stash) become
/// small trees that `git merge-tree` merges, so the cost follows the size of
/// the stash, not of the repository.
pub async fn plan_restore(runner: &GitRunner, paths: &RepoPaths, entries: &[RawEntry]) -> Result<RestorePlan, GitError> {
    let wd = &paths.workdir;
    // Git never restores a submodule's checkout from a stash either.
    let entries: Vec<&RawEntry> = entries.iter().filter(|e| e.old_mode != GITLINK && e.new_mode != GITLINK).collect();
    let (mut base, mut removed, mut stashed) = (Vec::new(), Vec::new(), Vec::new());
    let mut present: Vec<&str> = Vec::new();
    for e in &entries {
        let in_base = !matches!(e.status, RawStatus::Added | RawStatus::Copied);
        if in_base {
            push_index_info(&mut base, e.old_mode, &e.old_oid, &e.old_path);
            push_index_info(&mut removed, 0, &e.old_oid, &e.old_path);
            present.push(&e.old_path);
        }
        if e.status != RawStatus::Deleted {
            push_index_info(&mut stashed, e.new_mode, &e.new_oid, &e.new_path);
            // `git add` fails for a path that's neither on disk nor in the index.
            if (!in_base || e.new_path != e.old_path) && std::fs::symlink_metadata(wd.join(&e.new_path)).is_ok() {
                present.push(&e.new_path);
            }
        }
    }
    if base.is_empty() && stashed.is_empty() {
        return Ok(RestorePlan::Merged { patch: Vec::new(), paths: Vec::new() });
    }
    let tmp = TempIndex::create(&paths.git_dir)?;
    let idx = tmp.path();
    let index_info = |info: Vec<u8>| runner.cmd(wd).args(["update-index", "-z", "--index-info"]).stdin(info).index_file(idx).run();
    if !base.is_empty() {
        index_info(base).await?;
    }
    let base_tree = write_tree(runner, wd, idx).await?;
    if !present.is_empty() {
        // Forced: a path the stash holds may be ignored by now.
        runner.cmd(wd).args(["add", "--all", "--force"]).pathspecs_stdin(&present).index_file(idx).run().await?;
    }
    let ours_tree = write_tree(runner, wd, idx).await?;
    runner.cmd(wd).args(["read-tree", base_tree.as_str()]).index_file(idx).run().await?;
    // Removals first, so a file can take the place of a folder.
    removed.extend_from_slice(&stashed);
    index_info(removed).await?;
    let theirs_tree = write_tree(runner, wd, idx).await?;

    // `merge-tree` takes commits; these are never referenced, so Git's own
    // clean-up removes them.
    let cmd = || {
        ["AUTHOR", "COMMITTER"]
            .iter()
            .fold(runner.cmd(wd), |c, who| c.env(format!("GIT_{who}_NAME"), "gh-rustop").env(format!("GIT_{who}_EMAIL"), "gh-rustop@localhost"))
    };
    let base = commit_tree(cmd(), &base_tree, &[], "base").await?;
    let ours = commit_tree(cmd(), &ours_tree, &[&base], "working tree").await?;
    let theirs = commit_tree(cmd(), &theirs_tree, &[&base], "stash").await?;
    let merged = merge_tree(runner, wd, &ours, &theirs).await?;
    if !merged.is_clean() {
        return Ok(RestorePlan::Clash);
    }
    let tree = merged.tree.filter(|t| is_full_hex_oid(t)).ok_or_else(|| GitError::other("git merge-tree returned no tree"))?;
    let out = runner
        .cmd(wd)
        .args(["diff", "--no-ext-diff", "--no-textconv", "--patch-with-raw", "-z", "--binary", "--full-index", "--no-renames", "--no-color", "--no-relative"])
        .args(["--src-prefix=a/", "--dst-prefix=b/", "--unified=3", &ours_tree, &tree])
        .run()
        .await?
        .stdout;
    let (raw, patch_start) = parse_raw(&out);
    Ok(RestorePlan::Merged { patch: out[patch_start..].to_vec(), paths: raw.into_iter().map(|e| e.new_path).collect() })
}

/// Applies a [`RestorePlan::Merged`] patch to the working tree. Git checks
/// every file first and changes none if one doesn't match any more.
pub async fn apply(runner: &GitRunner, wd: &Path, patch: Vec<u8>) -> Result<(), GitError> {
    if !patch.is_empty() {
        runner.cmd(wd).args(["apply", "--whitespace=nowarn", "-"]).stdin(patch).run().await?;
    }
    Ok(())
}
