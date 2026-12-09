//! Resolving conflicts and continuing/aborting operations (F5).

use gh_rustop_git::conflict::{self, OperationKind, Resolution};
use gh_rustop_git::errors::GitErrorKind;
use gh_rustop_git::ops;
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::url;

use gh_rustop_git::GitRunner;
use gh_rustop_git::backup::Backup;
use gh_rustop_git::runner::HelperConfig;

use crate::branches::{clear_stash_untracked, drop_stash_backed_up, finish_squash, stash_untracked};
use crate::changes::{drop_rebase_messages, finish_paused_operation, rebase_messages, rewrite_label};
use crate::controller::{Engine, OpCtx};
use crate::model::UndoBanner;
use gh_rustop_store::RepoId;

/// The prepared rebase messages for Continue/Skip (R-25), and a runner whose
/// `GIT_EDITOR` is gh-rustop's editor helper so it can supply them.
///
/// R-153: the messages are only used for the very rebase they were
/// prepared for (`live_fp`, its fingerprint read now). Messages recorded
/// for another rebase, one aborted outside gh-rustop say, are removed so
/// they can never be applied to this one.
fn rebase_editor(ctx: &OpCtx, op: &OperationKind, live_fp: Option<&str>) -> (GitRunner, Option<std::path::PathBuf>) {
    let dir = match op {
        OperationKind::Rebase { .. } => match rebase_messages(&ctx.store, ctx.repo_id) {
            Some(m) if live_fp.is_some() && m.fingerprint.as_deref() == live_fp => Some(m.dir).filter(|d| d.is_dir()),
            Some(_) => {
                drop_rebase_messages(ctx);
                None
            }
            None => None,
        },
        _ => None,
    };
    let runner =
        if dir.is_some() && ctx.runner.helper().is_none() { ctx.runner.clone().with_helper(HelperConfig { exe: ctx.exe.clone() }) } else { ctx.runner.clone() };
    (runner, dir)
}

impl Engine {
    pub fn use_side(&mut self, path: String, ours: bool) {
        self.run_op(
            "Resolving",
            HelperPermissions::default(),
            move |ctx| async move {
                ops::checkout_side(&ctx.runner, ctx.wd(), &path, ours).await?;
                ops::stage_paths(&ctx.runner, ctx.wd(), std::slice::from_ref(&path)).await
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't use that version", &err)
                }
            },
        );
    }

    /// Deleted/modified conflicts: keep the file or delete it (F5).
    pub fn keep_or_delete(&mut self, path: String, keep: bool) {
        self.run_op(
            if keep { "Keeping file" } else { "Deleting file" },
            HelperPermissions::default(),
            move |ctx| async move {
                if keep {
                    // Whichever side still has the file.
                    if !ctx.wd().join(&path).exists() {
                        let _ = ops::checkout_side(&ctx.runner, ctx.wd(), &path, true).await;
                        if !ctx.wd().join(&path).exists() {
                            ops::checkout_side(&ctx.runner, ctx.wd(), &path, false).await?;
                        }
                    }
                    ops::stage_paths(&ctx.runner, ctx.wd(), std::slice::from_ref(&path)).await
                } else {
                    ops::remove_path(&ctx.runner, ctx.wd(), &path).await
                }
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't resolve the file", &err)
                }
            },
        );
    }

    pub fn mark_resolved(&mut self, path: String, resolved: bool) {
        let Some(c) = self.repo_mut().and_then(|r| r.conflicts.as_mut()) else { return };
        if let Some(f) = c.files.iter_mut().find(|f| f.path == path) {
            // Binary files must pick a side; marking by hand is for text
            // files that legitimately contain marker lines.
            if f.resolution == Resolution::NeedsSide && resolved {
                return;
            }
            f.marked_resolved = resolved;
        }
    }

    pub fn continue_operation(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(c) = r.conflicts.clone() else { return };
        let unresolved = c.unresolved();
        if !unresolved.is_empty() {
            self.error_text("Some files still have conflicts", &unresolved.join("\n"), None);
            return;
        }
        // Stage files that no longer contain markers (or were marked by hand,
        // including deleted files: `stage_paths` runs `git add --all`).
        let resolved: Vec<String> = c
            .files
            .iter()
            .filter(|f| {
                (f.resolution == Resolution::Deleted && f.marked_resolved) || (f.resolution != Resolution::Deleted && r.paths.workdir.join(&f.path).exists())
            })
            .map(|f| f.path.clone())
            .collect();
        let op = c.op.clone();
        let expected_fp = c.fingerprint.clone();
        self.run_op(
            "Continuing",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                // R-153: which operation instance this is, read before Git
                // moves on; it must be the one the user resolved.
                let live_fp = same_operation(&ctx, &op, &expected_fp)?;
                let r: Result<Option<String>, gh_rustop_git::GitError> = async {
                    match &op {
                        OperationKind::SquashMerge => {
                            ops::stage_paths(&ctx.runner, ctx.wd(), &resolved).await?;
                            let msg = finish_squash(&ctx).await?;
                            Ok(msg)
                        }
                        OperationKind::StashApply { stash_oid, pop } => {
                            let paths = ops::stash_paths(&ctx.runner, ctx.wd(), stash_oid).await.unwrap_or_default();
                            let mut all = paths;
                            for p in &resolved {
                                if !all.contains(p) {
                                    all.push(p.clone());
                                }
                            }
                            conflict::continue_operation(&ctx.runner, ctx.wd(), &op, &all, None).await?;
                            if *pop {
                                drop_stash_backed_up(&ctx, stash_oid).await?;
                            }
                            let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                            clear_stash_untracked(&ctx.store, ctx.repo_id);
                            Ok(None)
                        }
                        _ => {
                            let (runner, dir) = rebase_editor(&ctx, &op, live_fp.as_deref());
                            conflict::continue_operation(&runner, ctx.wd(), &op, &resolved, dir.as_deref()).await?;
                            let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                            Ok(None)
                        }
                    }
                }
                .await;
                let msg = r?;
                Ok((msg, finish_paused_operation(&ctx, &op, false, live_fp.as_deref()).await))
            },
            |e, repo_id, r| match r {
                Ok((msg, finished)) => {
                    e.show_finished_undo(repo_id, finished);
                    if let Some(m) = msg {
                        let (s, d) = gh_rustop_git::history::split_message(&m);
                        let nonce = e.id();
                        if let Some(rs) = e.repo_mut_if(repo_id) {
                            rs.message_restore = Some((s, d, nonce));
                        }
                    }
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                }
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.toast("More conflicts to resolve");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't continue", &err),
            },
        );
    }

    pub fn abort_operation(&mut self) {
        let Some(c) = self.repo().and_then(|r| r.conflicts.clone()) else { return };
        if !c.op.supports_abort() {
            return;
        }
        let op = c.op.clone();
        let expected_fp = c.fingerprint.clone();
        let untracked = self.repo().map(|r| stash_untracked(&self.store, r.id)).unwrap_or_default();
        self.run_op(
            "Aborting",
            HelperPermissions::default(),
            move |ctx| async move {
                let live_fp = same_operation(&ctx, &op, &expected_fp)?;
                conflict::abort_operation(&ctx.runner, ctx.wd(), &op).await?;
                if let OperationKind::StashApply { .. } = op {
                    // This list includes only paths that were absent before apply.
                    for f in &untracked {
                        remove_untracked_inside(ctx.wd(), f)?;
                    }
                    clear_stash_untracked(&ctx.store, ctx.repo_id);
                }
                if let OperationKind::SquashMerge = op {
                    let _ = std::fs::remove_file(ctx.paths.git_dir.join("SQUASH_MSG"));
                }
                let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                finish_paused_operation(&ctx, &op, true, live_fp.as_deref()).await;
                Ok(())
            },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                    e.toast("Aborted")
                }
                Err(err) => e.repo_error(repo_id, "Couldn't abort", &err),
            },
        );
    }

    pub fn skip_operation(&mut self) {
        let Some(c) = self.repo().and_then(|r| r.conflicts.clone()) else { return };
        let op = c.op.clone();
        let expected_fp = c.fingerprint.clone();
        self.run_op(
            "Skipping",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                let live_fp = same_operation(&ctx, &op, &expected_fp)?;
                let (runner, dir) = rebase_editor(&ctx, &op, live_fp.as_deref());
                conflict::skip_operation(&runner, ctx.wd(), &op, dir.as_deref()).await?;
                Ok(finish_paused_operation(&ctx, &op, false, live_fp.as_deref()).await)
            },
            |e, repo_id, r| match r {
                Ok(finished) => {
                    e.show_finished_undo(repo_id, finished);
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                }
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.toast("More conflicts to resolve");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't skip", &err),
            },
        );
    }

    /// After Continue/Skip finished a paused operation: offer Undo (R-26).
    fn show_finished_undo(&mut self, repo_id: RepoId, finished: Option<Backup>) {
        let Some(b) = finished else { return };
        if let Some(rs) = self.repo_mut_if(repo_id) {
            rs.undo = Some(UndoBanner::Rewrite { label: rewrite_label(&b.action), backup_id: b.id, moved_ref: None });
        }
    }

    /// Runs `git mergetool` for one file, only if `merge.tool` is set (F5).
    pub fn open_merge_tool(&mut self, path: String) {
        self.run_op(
            "Opening merge tool",
            HelperPermissions::default(),
            move |ctx| async move {
                let tool = ops::config_get(&ctx.runner, ctx.wd(), None, "merge.tool").await?;
                if tool.is_none() {
                    return Err(ops::not_supported("No merge tool is configured (merge.tool)."));
                }
                ctx.runner.cmd(ctx.wd()).args(["mergetool", "--no-prompt", "--"]).arg(gh_rustop_git::runner::literal_pathspec(&path)).run().await?;
                Ok(())
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't open the merge tool", &err)
                }
            },
        );
    }
}

/// The live fingerprint of `op`, refusing when it isn't the operation
/// instance the user saw (`expected`, read with the status): a different
/// rebase, or the next step of this one, say (R-153).
fn same_operation(ctx: &OpCtx, op: &OperationKind, expected: &Option<String>) -> Result<Option<String>, gh_rustop_git::GitError> {
    let live = conflict::operation_fingerprint(&ctx.paths, op);
    if live != *expected {
        return Err(gh_rustop_git::GitError::new(
            GitErrorKind::HeadMoved,
            "The operation in progress changed since the conflicts were shown, so nothing was done. Check them again.",
        ));
    }
    Ok(live)
}

/// Deletes a file or link a stash apply created, then the folders that
/// leaves empty, never recursing into a folder and without following a
/// link anywhere in the path (R-152). Whatever is there now that isn't a
/// file or link (a folder made since, say) is left alone.
fn remove_untracked_inside(root: &std::path::Path, rel: &str) -> Result<(), gh_rustop_git::GitError> {
    let unsafe_path = || gh_rustop_git::GitError::new(GitErrorKind::InvalidArgument, format!("Couldn't safely remove '{rel}'. Check its parent folders."));
    match url::entry_kind_lexical_inside(root, rel) {
        Ok(Some(url::EntryKind::File | url::EntryKind::Symlink { .. })) => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return Err(unsafe_path()),
        Err(e) => return Err(e.into()),
    }
    match url::remove_file_or_link_and_prune_lexical_inside(root, rel) {
        Ok(()) => Ok(()),
        // Replaced by a folder (or a FIFO) since the check: left alone.
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Err(unsafe_path()),
        Err(e) => Err(e.into()),
    }
}
