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
use crate::changes::{finish_paused_operation, rebase_messages_dir, rewrite_label};
use crate::controller::{Engine, OpCtx};
use crate::model::UndoBanner;
use gh_rustop_store::RepoId;

/// The prepared rebase messages for Continue/Skip (R-25), and a runner whose
/// `GIT_EDITOR` is gh-rustop's editor helper so it can supply them.
fn rebase_editor(ctx: &OpCtx, op: &OperationKind) -> (GitRunner, Option<std::path::PathBuf>) {
    let dir = match op {
        OperationKind::Rebase { .. } => rebase_messages_dir(&ctx.store, ctx.repo_id).filter(|d| d.is_dir()),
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
        // Stage files that no longer contain markers (or were marked by hand).
        let resolved: Vec<String> = c
            .files
            .iter()
            .filter(|f| f.resolution != Resolution::Deleted || f.marked_resolved)
            .filter(|f| r.paths.workdir.join(&f.path).exists())
            .map(|f| f.path.clone())
            .collect();
        let op = c.op.clone();
        self.run_op(
            "Continuing",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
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
                            let (runner, dir) = rebase_editor(&ctx, &op);
                            conflict::continue_operation(&runner, ctx.wd(), &op, &resolved, dir.as_deref()).await?;
                            let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                            Ok(None)
                        }
                    }
                }
                .await;
                let msg = r?;
                Ok((msg, finish_paused_operation(&ctx, &op, false).await))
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
        let op = c.op.clone();
        let untracked = self.repo().map(|r| stash_untracked(&self.store, r.id)).unwrap_or_default();
        self.run_op(
            "Aborting",
            HelperPermissions::default(),
            move |ctx| async move {
                conflict::abort_operation(&ctx.runner, ctx.wd(), &op).await?;
                if let OperationKind::StashApply { .. } = op {
                    // This list includes only paths that were absent before apply.
                    for f in &untracked {
                        if let Some(p) = url::join_lexical_inside(ctx.wd(), f) {
                            url::remove_file_or_link(&p)?;
                            ops::remove_empty_parents(ctx.wd(), &p);
                        }
                    }
                    clear_stash_untracked(&ctx.store, ctx.repo_id);
                }
                if let OperationKind::SquashMerge = op {
                    let _ = std::fs::remove_file(ctx.paths.git_dir.join("SQUASH_MSG"));
                }
                let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                finish_paused_operation(&ctx, &op, true).await;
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
        self.run_op(
            "Skipping",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                let (runner, dir) = rebase_editor(&ctx, &op);
                conflict::skip_operation(&runner, ctx.wd(), &op, dir.as_deref()).await?;
                Ok(finish_paused_operation(&ctx, &op, false).await)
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
