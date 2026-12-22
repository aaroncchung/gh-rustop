//! Stashing the ticked changes, showing what a stash holds, and restoring
//! one over uncommitted changes (F4).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use gh_rustop_git::commit::Selection;
use gh_rustop_git::diff::RawEntry;
use gh_rustop_git::errors::GitError;
use gh_rustop_git::ops::{self, StashEntry};
use gh_rustop_git::runner::GitRunner;
use gh_rustop_git::stash::{self, RestorePlan};
use gh_rustop_git::status::{ChangeKind, FileChange};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_store::{RepoId, Store};

use crate::Action;
use crate::branches::drop_stash_backed_up;
use crate::changes::backup_files;
use crate::controller::{Engine, OpCtx};
use crate::history::read_file_diff;
use crate::model::*;

impl Engine {
    /// Stashes `picks` ([`RepoState::stash_picks`] when the user chose to).
    pub fn stash_selected(&mut self, picks: StashPicks, name: String) {
        let Some(r) = self.repo() else { return };
        if r.conflicts.is_some() {
            self.error_text("Couldn't stash", "Resolve the conflicts first.", None);
            return;
        }
        if picks.is_empty() {
            self.toast("Nothing is selected to stash");
            return;
        }
        // Everything: `git stash` itself does that, in one step. The files may
        // have changed since `picks` was made, so they're compared too.
        let files = &r.status.files;
        let everything =
            picks.len() == files.len() && picks.iter().zip(files.iter()).all(|((p, s), f)| p.path == f.path && matches!(s, FileSel::All) && !f.submodule);
        let name = if name.trim().is_empty() { default_stash_name(&picks) } else { name.trim().to_string() };
        let paths: Vec<String> = picks.iter().map(|(f, _)| f.path.clone()).collect();
        let dest = self.dirs.discarded();
        self.run_op(
            "Stashing changes",
            HelperPermissions::default(),
            move |ctx| async move {
                if everything {
                    let stashed = ops::stash_push(&ctx.runner, ctx.wd(), &name).await?;
                    return stashed.map(|_| name).ok_or_else(|| GitError::other("There was nothing left to stash."));
                }
                let picks = picks.into_iter().map(|(f, s)| (f, selection(s))).collect::<Vec<_>>();
                stash_picks(&ctx, &picks, &name, &dest).await?;
                Ok(name)
            },
            move |e, repo_id, r| match r {
                Ok(name) => {
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        let sel = Arc::make_mut(&mut rs.selection);
                        for p in &paths {
                            sel.remove(p);
                        }
                    }
                    e.toast(format!("Stashed \"{name}\""));
                }
                Err(err) => e.repo_error(repo_id, "Couldn't stash the changes", &err),
            },
        );
    }

    /// Restores a stash into a working tree that has other edits, by merging
    /// it into the files. When both change the same lines, nothing happens
    /// and the user is offered to stash those edits first (F5).
    pub(crate) fn stash_apply_over_changes(&mut self, oid: String, pop: bool) {
        let Some(r) = self.repo() else { return };
        let edited: Vec<String> = r.status.files.iter().map(|f| f.path.clone()).collect();
        let dest = self.dirs.discarded();
        let then = Action::StashApply { oid: oid.clone(), pop };
        self.run_op(
            "Restoring stash",
            HelperPermissions::default(),
            move |ctx| async move {
                let contents = stash::contents(&ctx.runner, ctx.wd(), &oid).await?;
                if merge_into_files(&ctx, &contents.files, edited, &dest).await?.is_none() {
                    return Ok(false);
                }
                if pop {
                    drop_stash_backed_up(&ctx, &oid).await?;
                }
                Ok(true)
            },
            move |e, repo_id, r| match r {
                Ok(true) => e.toast("Restored the stashed changes"),
                Ok(false) if e.is_current(repo_id) => {
                    e.set_prompt(Prompt::StashBeforeOperation { label: "Restore stash".into(), then: Box::new(then), pushed_confirmed: false }, Some(repo_id))
                }
                Ok(false) => {}
                Err(err) => e.repo_error(repo_id, "Couldn't restore the stash", &err),
            },
        );
    }

    /// Puts one file of a stash back and keeps the stash. It merges like
    /// [`Self::stash_apply_over_changes`], also when the tree is clean.
    pub fn restore_stash_file(&mut self, entry: RawEntry) {
        let Some(r) = self.repo() else { return };
        if r.conflicts.is_some() {
            self.error_text("Couldn't restore the file", "Resolve the conflicts first.", None);
            return;
        }
        // After "Stash and continue" the loaded status is from before the stash.
        let edited: Vec<String> =
            if self.confirmed { Vec::new() } else { r.status.files.iter().flat_map(|f| [Some(f.path.clone()), f.old_path.clone()]).flatten().collect() };
        let path = if entry.new_path.is_empty() { &entry.old_path } else { &entry.new_path }.clone();
        let can_stash = edited.iter().any(|p| *p == entry.new_path || *p == entry.old_path);
        let dest = self.dirs.discarded();
        let then = Action::RestoreStashFile(Box::new(entry.clone()));
        self.run_op(
            "Restoring file",
            HelperPermissions::default(),
            move |ctx| async move { merge_into_files(&ctx, std::slice::from_ref(&entry), edited, &dest).await },
            move |e, repo_id, r| match r {
                Ok(Some(0)) => e.toast(format!("\"{path}\" already has the stashed changes")),
                Ok(Some(_)) => e.toast(format!("Restored \"{path}\" from the stash")),
                Ok(None) if !e.is_current(repo_id) => {}
                Ok(None) if can_stash => {
                    e.set_prompt(Prompt::StashBeforeOperation { label: "Restore file".into(), then: Box::new(then), pushed_confirmed: false }, Some(repo_id))
                }
                Ok(None) => e.error_text(
                    "Couldn't restore the file",
                    &format!("The stashed \"{path}\" clashes with what's there now, so nothing was changed. Restore the whole stash to resolve the conflict."),
                    None,
                ),
                Err(err) => e.repo_error(repo_id, "Couldn't restore the file", &err),
            },
        );
    }

    /// The view of stash `oid`, while it's still on screen.
    fn stash_view_mut(&mut self, oid: &str) -> Option<&mut StashView> {
        self.repo_mut()?.stash_view.as_mut().filter(|v| v.oid == oid)
    }

    /// Loads the files of the stash on screen, or frees them (None).
    pub fn open_stash(&mut self, oid: Option<String>) {
        if let Some(task) = self.stash_task.take() {
            task.abort();
        }
        let Some(r) = self.repo_mut() else { return };
        r.stash_view = oid.clone().map(|oid| StashView { oid, ..Default::default() });
        let Some(oid) = oid else { return };
        let wd = r.paths.workdir.clone();
        let runner = self.runner.clone();
        let shown = oid.clone();
        self.stash_task = Some(self.spawn(async move { stash::contents(&runner, &wd, &oid).await }, move |e, res| {
            let Some(v) = e.stash_view_mut(&shown) else { return };
            match res {
                Ok(c) => {
                    v.contents = Some(Arc::new(c));
                    e.select_stash_file(0);
                }
                Err(err) => v.error = Some(gh_rustop_platform::redact::redact(&err.message)),
            }
        }));
    }

    pub fn select_stash_file(&mut self, i: usize) {
        let Some(r) = self.repo_mut() else { return };
        let wd = r.paths.workdir.clone();
        let Some(v) = r.stash_view.as_mut() else { return };
        let Some(contents) = v.contents.clone().filter(|c| i < c.files.len()) else { return };
        v.selected_file = Some(i);
        v.diff = None;
        if let Some(task) = self.stash_task.take() {
            task.abort();
        }
        let oid = contents.oid.clone();
        let runner = self.runner.clone();
        let diffs = self.state.settings.diffs.clone();
        self.stash_task = Some(self.spawn(
            async move {
                let (commit, parent) = contents.diff_source(i);
                read_file_diff(&runner, &wd, commit, parent, &contents.files[i], &diffs).await
            },
            move |e, res| {
                let Some(v) = e.stash_view_mut(&oid).filter(|v| v.selected_file == Some(i)) else { return };
                match res {
                    Ok(d) => v.diff = Some(d),
                    Err(err) => e.error("Couldn't load the diff", &err),
                }
            },
        ));
    }
}

/// Merges a stash's `entries` into the working tree, backing up the `edited`
/// files it changes (§9.3). Returns how many files changed, or None when the
/// same lines clash and nothing was done.
async fn merge_into_files(ctx: &OpCtx, entries: &[RawEntry], edited: Vec<String>, dest: &Path) -> Result<Option<usize>, GitError> {
    let RestorePlan::Merged { patch, paths } = stash::plan_restore(&ctx.runner, &ctx.paths, entries).await? else { return Ok(None) };
    let changed: Vec<String> = edited.into_iter().filter(|p| paths.contains(p)).collect();
    if !changed.is_empty() {
        backup_files(ctx, dest, &changed, &[]).await?;
    }
    stash::apply(&ctx.runner, ctx.wd(), patch).await?;
    Ok(Some(paths.len()))
}

/// `{stash OID: branch}` for stashes whose branch was renamed. The message
/// that names the branch can't change without rewriting the stash list.
const RENAMED_KEY: &str = "stash_branches";

fn renamed_branches(store: &Store, repo_id: RepoId) -> BTreeMap<String, String> {
    store.answer(repo_id, RENAMED_KEY).ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// The stash list, with each stash on its branch's current name.
pub(crate) async fn list(runner: &GitRunner, wd: &Path, store: &Store, repo_id: RepoId) -> Result<Vec<StashEntry>, GitError> {
    let mut stashes = ops::stash_list(runner, wd).await?;
    let mut renamed = renamed_branches(store, repo_id);
    for s in &mut stashes {
        if let Some(b) = renamed.remove(&s.oid) {
            s.branch_marker = s.branch_marker.take().map(|_| b.clone());
            s.branch = Some(b);
        }
    }
    Ok(stashes)
}

/// Keeps the stashes of a renamed branch with it, and forgets those that are
/// gone from the list.
pub(crate) async fn follow_rename(ctx: &OpCtx, old: &str, new: &str) -> Result<(), GitError> {
    let mut stashes = list(&ctx.runner, ctx.wd(), &ctx.store, ctx.repo_id).await?;
    let mut renamed = renamed_branches(&ctx.store, ctx.repo_id);
    renamed.retain(|oid, _| stashes.iter().any(|s| s.oid == *oid));
    stashes.retain(|s| s.branch.as_deref() == Some(old));
    renamed.extend(stashes.into_iter().map(|s| (s.oid, new.to_string())));
    let json = serde_json::to_string(&renamed).ok().filter(|_| !renamed.is_empty());
    ctx.store.set_answer(ctx.repo_id, RENAMED_KEY, json.as_deref()).map_err(|e| GitError::other(e.to_string()))
}

fn selection(s: FileSel) -> Selection {
    match s {
        FileSel::Lines { diff, text, selected, .. } => Selection::Lines { diff: (*diff).clone(), text, selected },
        FileSel::All | FileSel::None => Selection::All,
    }
}

/// Stores a stash of `picks`, then takes them out of the working tree.
/// Anything the stash itself doesn't keep is copied to the discard backups
/// first (§9.3).
async fn stash_picks(ctx: &OpCtx, picks: &[(FileChange, Selection)], name: &str, dest: &Path) -> Result<(), GitError> {
    let whole: Vec<FileChange> = picks.iter().filter(|(_, s)| matches!(s, Selection::All)).map(|(f, _)| f.clone()).collect();
    ops::check_discard_files(ctx.wd(), &whole, true)?;
    // Taking a rename out puts its old file back, over any new file there.
    for f in whole.iter().filter(|f| f.kind == ChangeKind::Renamed) {
        let Some(old) = f.old_path.as_ref().filter(|old| !(cfg!(windows) && old.eq_ignore_ascii_case(&f.path))) else { continue };
        if std::fs::symlink_metadata(ctx.wd().join(old)).is_ok() && !whole.iter().any(|w| w.path == *old) {
            return Err(GitError::other(format!("'{}' was renamed from '{old}', which is a new file now. Stash both, or move one first.", f.path)));
        }
    }
    let built = stash::build(&ctx.runner, &ctx.paths, picks, name).await?;
    let partial: Vec<String> = picks.iter().filter(|(_, s)| !matches!(s, Selection::All)).map(|(f, _)| f.path.clone()).collect();
    let staged = staged_only_contents(ctx, &whole).await?;
    if !partial.is_empty() || !staged.is_empty() {
        backup_files(ctx, dest, &partial, &staged).await?;
    }
    ops::stash_store(&ctx.runner, ctx.wd(), &built.oid, &built.message).await?;
    if !built.reverse.is_empty()
        && let Err(err) = ops::apply_reverse(&ctx.runner, ctx.wd(), built.reverse).await
    {
        // Git changed nothing, so the stash would only repeat what's there.
        let _ = ops::stash_drop(&ctx.runner, ctx.wd(), &built.oid).await;
        return Err(err);
    }
    ops::discard_files(&ctx.runner, ctx.wd(), &whole, true).await.map_err(|e| {
        let message = format!("The changes are safe in the stash \"{name}\", but some couldn't be taken out of the working tree: {}", e.message);
        GitError { message, ..e }
    })
}

/// Paths of `files` whose staged content differs from the working tree's.
/// The stash holds only the latter, and discarding resets the index.
async fn staged_only_contents(ctx: &OpCtx, files: &[FileChange]) -> Result<Vec<String>, GitError> {
    let paths: Vec<&str> = files.iter().filter(|f| f.staged && f.kind != ChangeKind::Untracked).map(|f| f.path.as_str()).collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let out = ctx.runner.cmd(ctx.wd()).args(["diff-files", "--name-only", "-z", "--ignore-submodules=none"]).run().await?.stdout;
    let differ: HashSet<&[u8]> = out.split(|b| *b == 0).collect();
    Ok(paths.into_iter().filter(|p| differ.contains(p.as_bytes())).map(String::from).collect())
}
