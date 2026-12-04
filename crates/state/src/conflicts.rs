//! Resolving conflicts and continuing/aborting operations (F5).

use gh_rustop_git::conflict::{self, OperationKind, Resolution};
use gh_rustop_git::errors::GitErrorKind;
use gh_rustop_git::ops;
use gh_rustop_platform::ipc::HelperPermissions;

use crate::branches::{clear_stash_untracked, drop_stash_backed_up, finish_squash, stash_untracked};
use crate::controller::Engine;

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
                match &op {
                    OperationKind::SquashMerge => {
                        ops::stage_paths(&ctx.runner, ctx.wd(), &resolved).await?;
                        let msg = finish_squash(&ctx).await?;
                        Ok(msg)
                    }
                    OperationKind::StashApply { stash_oid, pop } => {
                        ops::stage_paths(&ctx.runner, ctx.wd(), &resolved).await?;
                        let paths = ops::stash_paths(&ctx.runner, ctx.wd(), stash_oid).await.unwrap_or_default();
                        let mut all = paths;
                        for p in &resolved {
                            if !all.contains(p) {
                                all.push(p.clone());
                            }
                        }
                        conflict::continue_operation(&ctx.runner, ctx.wd(), &op, &all).await?;
                        if *pop {
                            drop_stash_backed_up(&ctx, stash_oid).await?;
                        }
                        let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                        clear_stash_untracked(&ctx.store, ctx.repo_id);
                        Ok(None)
                    }
                    _ => {
                        conflict::continue_operation(&ctx.runner, ctx.wd(), &op, &resolved).await?;
                        let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                        Ok(None)
                    }
                }
            },
            |e, repo_id, r| match r {
                Ok(msg) => {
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
                    // Remove the untracked files the stash restored; none of
                    // them existed before (Git won't overwrite untracked files).
                    for f in &untracked {
                        if let Some(p) = gh_rustop_platform::url::resolve_inside(ctx.wd(), f) {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                    clear_stash_untracked(&ctx.store, ctx.repo_id);
                }
                if let OperationKind::SquashMerge = op {
                    let _ = std::fs::remove_file(ctx.paths.git_dir.join("SQUASH_MSG"));
                }
                let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                Ok(())
            },
            |e, repo_id, r| match r {
                Ok(()) => e.toast("Aborted"),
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
            move |ctx| async move { conflict::skip_operation(&ctx.runner, ctx.wd(), &op).await },
            |e, repo_id, r| match r {
                Ok(()) => {}
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.toast("More conflicts to resolve");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't skip", &err),
            },
        );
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
