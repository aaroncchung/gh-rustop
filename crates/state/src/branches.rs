//! Branches: switching (with Leave/Bring changes), create, rename, delete,
//! merge, rebase, stash, and confirming prompts (F4, F5).

use gh_rustop_git::backup::{self, BackedUpRef};
use gh_rustop_git::conflict::OperationKind;
use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::{GitOutput, ops};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_store::settings::SwitchChanges;

use crate::Action;
use crate::changes::{save_backup, with_backup};
use crate::controller::Engine;
use crate::model::*;

const STASH_UNTRACKED_KEY: &str = "stash_untracked";

impl Engine {
    fn has_changes(&self) -> bool {
        self.repo().map(|r| r.status.files.iter().any(|f| f.kind != gh_rustop_git::status::ChangeKind::IndexOnly)).unwrap_or(false)
    }

    /// Switches branch, asking about uncommitted changes (F4).
    pub fn switch_to(&mut self, target: SwitchTarget, bring: Option<bool>) {
        let Some(r) = self.repo() else { return };
        if r.conflicts.is_some() {
            self.error_text("Couldn't switch branches", "Finish or abort the operation in progress first.", None);
            return;
        }
        let current = r.current_branch().map(String::from);
        // Resolve a plain branch name: local, or a remote branch to track.
        let target = match target {
            SwitchTarget::Branch(name) if !r.branches.iter().any(|b| !b.is_remote && b.name == name) => {
                match r.branches.iter().find(|b| b.is_remote && b.name == name) {
                    Some(rb) => {
                        let local = rb.name.split_once('/').map(|(_, b)| b.to_string()).unwrap_or(rb.name.clone());
                        if r.branches.iter().any(|b| !b.is_remote && b.name == local) {
                            SwitchTarget::Branch(local)
                        } else {
                            SwitchTarget::Track(local, rb.full_name.clone())
                        }
                    }
                    None => SwitchTarget::Branch(name),
                }
            }
            t => t,
        };
        if let SwitchTarget::Branch(b) = &target {
            if Some(b) == current.as_ref() {
                return;
            }
        }
        let dirty = self.has_changes();
        let bring = match (dirty, bring) {
            (false, _) => true,
            (true, Some(b)) => b,
            (true, None) => match self.state.settings.behaviour.switch_changes {
                SwitchChanges::Leave if current.is_some() => false,
                SwitchChanges::Bring => true,
                _ => {
                    self.set_prompt(Prompt::SwitchWithChanges { target }, Some(r.id));
                    return;
                }
            },
        };
        if !bring && current.is_none() {
            self.error_text("Couldn't leave the changes", "Changes can only be left on a branch, not on a detached HEAD.", None);
            return;
        }
        let leave_on = if bring { None } else { current.clone() };
        let target2 = target.clone();
        let label = match &target {
            SwitchTarget::Branch(b) | SwitchTarget::Track(b, _) => format!("Switching to {b}"),
            SwitchTarget::Detached(o) => format!("Checking out {}", &o[..7.min(o.len())]),
            SwitchTarget::CherryPickOnto { branch, .. } => format!("Cherry-picking onto {branch}"),
        };
        self.run_op(
            &label,
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                let wd = ctx.wd().to_path_buf();
                let mut stashed = None;
                if let Some(b) = &leave_on {
                    stashed = ops::stash_push(&ctx.runner, &wd, &ops::stash_marker(b)).await?;
                }
                let r: Result<Option<(GitOutput, gh_rustop_git::backup::Backup)>, GitError> = async {
                    match &target2 {
                        SwitchTarget::Branch(b) => ops::checkout_branch(&ctx.runner, &wd, b).await.map(|_| None),
                        SwitchTarget::Track(local, remote) => ops::checkout_tracking(&ctx.runner, &wd, local, remote).await.map(|_| None),
                        SwitchTarget::Detached(o) => ops::checkout_detached(&ctx.runner, &wd, o).await.map(|_| None),
                        SwitchTarget::CherryPickOnto { branch, oids } => {
                            ops::checkout_branch(&ctx.runner, &wd, branch).await?;
                            let refname = format!("refs/heads/{branch}");
                            with_backup(&ctx, "Cherry-pick", vec![refname], || ops::cherry_pick(&ctx.runner, &wd, oids)).await.map(Some)
                        }
                    }
                }
                .await;
                // Never lose changes: if the checkout failed, put them back.
                if r.is_err() && stashed.is_some() && !matches!(target2, SwitchTarget::CherryPickOnto { .. }) {
                    if let Some(oid) = &stashed {
                        if ops::stash_apply(&ctx.runner, &wd, oid).await.is_ok() {
                            let _ = ops::stash_drop(&ctx.runner, &wd, oid).await;
                        }
                    }
                }
                r
            },
            move |e, repo_id, r| match r {
                Ok(Some((out, b))) => e.after_rewrite(repo_id, Ok((out, b)), "Cherry-picked the commits", "Couldn't cherry-pick"),
                Ok(None) => {
                    if matches!(target, SwitchTarget::Detached(_)) && e.is_current(repo_id) {
                        e.toast("You're not on a branch now (detached HEAD). Create a branch to keep new commits.");
                    }
                }
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                        e.toast("There are conflicts to resolve");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't switch branches", &err),
            },
        );
    }

    /// The default branch to base new branches on: `<remote>/HEAD`'s target
    /// or a local `main`/`master`.
    fn default_branch(&self) -> Option<String> {
        let r = self.repo()?;
        let remote = r.current_branch_info().and_then(|b| b.upstream_remote.clone()).unwrap_or_else(|| "origin".into());
        let head_file = r.paths.common_dir.join("refs/remotes").join(&remote).join("HEAD");
        if let Ok(s) = std::fs::read_to_string(head_file) {
            if let Some(t) = s.trim().strip_prefix("ref: refs/remotes/") {
                return Some(t.to_string());
            }
        }
        let local_default = &self.state.settings.git.default_branch;
        [format!("{remote}/{local_default}"), format!("{remote}/main"), format!("{remote}/master"), local_default.clone(), "main".into(), "master".into()]
            .into_iter()
            .find(|cand| r.branches.iter().any(|b| &b.name == cand))
    }

    pub fn create_branch(&mut self, name: String, from_current: bool) {
        if !ops::branch_name_ok(&name) {
            self.error_text("Couldn't create the branch", &format!("\"{name}\" isn't a valid branch name."), None);
            return;
        }
        let start = if from_current { None } else { self.default_branch() };
        self.run_op(
            "Creating branch",
            HelperPermissions::default(),
            move |ctx| async move {
                ops::create_branch(&ctx.runner, ctx.wd(), &name, start.as_deref(), true).await?;
                // Don't track the start point: the branch gets its own upstream on publish.
                if start.is_some() {
                    let _ = ctx.runner.cmd(ctx.wd()).args(["branch", "--unset-upstream", &name]).ok_codes(&[0, 1, 128]).run().await;
                }
                Ok(())
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't create the branch", &err)
                }
            },
        );
    }

    pub fn rename_branch(&mut self, old: String, new: String) {
        if !ops::branch_name_ok(&new) {
            self.error_text("Couldn't rename the branch", &format!("\"{new}\" isn't a valid branch name."), None);
            return;
        }
        self.run_op(
            "Renaming branch",
            HelperPermissions::default(),
            move |ctx| async move { ops::rename_branch(&ctx.runner, ctx.wd(), &old, &new).await },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't rename the branch", &err)
                }
            },
        );
    }

    pub fn delete_branch(&mut self, name: String, delete_remote: bool) {
        let Some(r) = self.repo() else { return };
        if r.current_branch() == Some(name.as_str()) {
            self.error_text("Couldn't delete the branch", "Switch to another branch first.", None);
            return;
        }
        let info = r.branches.iter().find(|b| !b.is_remote && b.name == name).cloned();
        let net = self.network_config();
        self.run_op(
            "Deleting branch",
            HelperPermissions { credential: delete_remote, askpass: delete_remote, ..Default::default() },
            move |ctx| async move {
                let refname = format!("refs/heads/{name}");
                with_backup(&ctx, "Delete branch", vec![refname], || ops::delete_branch(&ctx.runner, ctx.wd(), &name, true)).await?;
                if delete_remote {
                    if let Some(b) = &info {
                        if let (Some(remote), Some(rb)) = (&b.upstream_remote, &b.upstream_branch) {
                            let cfg: Vec<(&str, &str)> = net.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                            ops::delete_remote_branch(&ctx.runner, ctx.wd(), remote, rb, &cfg).await?;
                        }
                    }
                }
                Ok(())
            },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                    e.toast("Branch deleted. It can be restored from the backups list.");
                }
                Err(err) => e.repo_error(repo_id, "Couldn't delete the branch", &err),
            },
        );
    }

    pub fn merge_branch(&mut self, branch: String, squash: bool) {
        if !self.confirmed && !self.require_clean("Merge", Action::MergeBranch { branch: branch.clone(), squash }) {
            return;
        }
        let Some(head) = self.repo().and_then(|r| r.head.as_ref()).and_then(|h| h.oid()).map(String::from) else {
            self.error_text("Couldn't merge", "The current branch has no commits yet.", None);
            return;
        };
        let _ = head;
        self.run_op(
            if squash { "Squash merging" } else { "Merging" },
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                if squash {
                    let _ = ctx.store.set_operation(ctx.repo_id, Some(&OperationKind::SquashMerge));
                }
                let out = ops::merge(&ctx.runner, ctx.wd(), &branch, squash).await?;
                let mut msg = None;
                if squash {
                    // No conflicts: bring the changes back as normal
                    // uncommitted changes with the message in the box (F5).
                    msg = finish_squash(&ctx).await?;
                }
                Ok((out, msg))
            },
            move |e, repo_id, r| match r {
                Ok((_, Some(m))) => {
                    let (s, d) = gh_rustop_git::history::split_message(&m);
                    let nonce = e.id();
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        rs.message_restore = Some((s, d, nonce));
                        rs.compare = None;
                    }
                    e.toast("Squashed the changes. Review and commit them.");
                }
                Ok((_, None)) => {
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        rs.compare = None;
                    }
                    e.toast("Merged")
                }
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.toast("There are conflicts to resolve");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't merge", &err),
            },
        );
    }

    pub fn rebase_onto(&mut self, base: String) {
        if !self.confirmed && !self.require_clean("Rebase", Action::RebaseOnto(base.clone())) {
            return;
        }
        let Some(branch) = self.repo().and_then(|r| r.current_branch()).map(|b| format!("refs/heads/{b}")) else {
            self.error_text("Couldn't rebase", "Rebasing needs a branch to be checked out.", None);
            return;
        };
        let progress = self.progress_fn();
        self.run_op(
            "Rebasing",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move { with_backup(&ctx, "Rebase", vec![branch], || ops::rebase_onto(&ctx.runner, ctx.wd(), &base, progress)).await },
            |e, repo_id, r| {
                if let Some(rs) = e.repo_mut_if(repo_id) {
                    rs.compare = None;
                }
                e.after_rewrite(repo_id, r, "Rebased the branch", "Couldn't rebase")
            },
        );
    }

    // ------------------------------------------------------------- stash

    pub fn stash_apply(&mut self, oid: String, pop: bool) {
        if !self.confirmed && !self.require_clean("Restore stash", Action::StashApply { oid: oid.clone(), pop }) {
            return;
        }
        self.run_op(
            "Restoring stash",
            HelperPermissions::default(),
            move |ctx| async move {
                let untracked = ops::stash_untracked_files(&ctx.runner, ctx.wd(), &oid).await.unwrap_or_default();
                let _ = ctx.store.set_operation(ctx.repo_id, Some(&OperationKind::StashApply { stash_oid: oid.clone(), pop }));
                let _ = ctx.store.set_answer(ctx.repo_id, STASH_UNTRACKED_KEY, Some(&serde_json_vec(&untracked)));
                ops::stash_apply(&ctx.runner, ctx.wd(), &oid).await?;
                let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                let _ = ctx.store.set_answer(ctx.repo_id, STASH_UNTRACKED_KEY, None);
                // Unstage what apply staged so it's all in the Changes list.
                let paths = ops::stash_paths(&ctx.runner, ctx.wd(), &oid).await.unwrap_or_default();
                let _ = ops::unstage_paths(&ctx.runner, ctx.wd(), &paths).await;
                if pop {
                    drop_stash_backed_up(&ctx, &oid).await?;
                }
                Ok(())
            },
            |e, repo_id, r| match r {
                Ok(()) => e.toast("Restored the stashed changes"),
                Err(err) if err.kind == GitErrorKind::MergeConflict => {
                    if e.is_current(repo_id) {
                        e.toast("The stashed changes conflict. Resolve them, or abort to undo.");
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't restore the stash", &err),
            },
        );
    }

    pub fn stash_drop(&mut self, oid: String) {
        self.run_op(
            "Dropping stash",
            HelperPermissions::default(),
            move |ctx| async move { drop_stash_backed_up(&ctx, &oid).await },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't drop the stash", &err),
            },
        );
    }

    // ----------------------------------------------------------- prompts

    pub fn confirm_prompt(&mut self, dont_ask_again: bool) {
        if self.discard_stale_prompt() {
            return;
        }
        match &self.state.prompt {
            Some(Prompt::AddFoundRepo { .. }) => return self.confirm_add_found_repo(),
            Some(Prompt::SchemeOwnedByOther { .. }) => return self.use_scheme_anyway(),
            Some(Prompt::StashBeforeOperation { .. } | Prompt::RewritePushed { .. } | Prompt::DiscardWithoutBackup { .. } | Prompt::AddUpstream { .. }) => {}
            _ => return,
        }
        let Some((p, prompt_repo)) = self.take_prompt() else { return };
        match p {
            Prompt::StashBeforeOperation { then, .. } => {
                let Some(branch) = self.repo().and_then(|r| r.current_branch()).map(String::from) else {
                    self.error_text("Couldn't stash", "Stashing needs a branch to be checked out.", None);
                    return;
                };
                self.run_op(
                    "Stashing changes",
                    HelperPermissions::default(),
                    move |ctx| async move { ops::stash_push(&ctx.runner, ctx.wd(), &ops::stash_marker(&branch)).await },
                    move |e, repo_id, r| match r {
                        Ok(_) => {
                            if e.is_current(repo_id) {
                                e.run_confirmed(*then);
                            }
                        }
                        Err(err) => e.repo_error(repo_id, "Couldn't stash the changes", &err),
                    },
                );
            }
            Prompt::RewritePushed { then } => {
                if dont_ask_again {
                    if let Some(id) = prompt_repo {
                        let _ = self.store.set_answer(id, "rewrite_pushed", Some("dont_warn"));
                    }
                }
                self.run_confirmed(*then);
            }
            Prompt::DiscardWithoutBackup { paths, .. } => self.discard_files(paths, false),
            Prompt::AddUpstream { repo_id, url } => self.add_upstream_remote(repo_id, url),
            _ => {}
        }
    }

    pub fn run_confirmed(&mut self, a: Action) {
        self.confirmed = true;
        self.handle(a);
        self.confirmed = false;
    }
}

fn serde_json_vec(v: &[String]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".into())
}

pub(crate) fn stash_untracked(store: &gh_rustop_store::Store, repo_id: i64) -> Vec<String> {
    store.answer(repo_id, STASH_UNTRACKED_KEY).ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub(crate) fn clear_stash_untracked(store: &gh_rustop_store::Store, repo_id: i64) {
    let _ = store.set_answer(repo_id, STASH_UNTRACKED_KEY, None);
}

/// Drops a stash by OID after backing it up so Restore can `stash store`
/// it again (§9.3).
pub(crate) async fn drop_stash_backed_up(ctx: &crate::controller::OpCtx, oid: &str) -> Result<(), GitError> {
    let b =
        backup::create_with_values(&ctx.runner, ctx.wd(), "Drop stash", vec![BackedUpRef { name: "refs/stash".into(), old: Some(oid.to_string()), new: None }])
            .await?;
    save_backup(ctx, &b);
    ops::stash_drop(&ctx.runner, ctx.wd(), oid).await
}

/// After a conflict-free (or resolved) squash merge: read SQUASH_MSG, unstage
/// the result and remove SQUASH_MSG (F5 table).
pub(crate) async fn finish_squash(ctx: &crate::controller::OpCtx) -> Result<Option<String>, GitError> {
    let comment = ops::config_get(&ctx.runner, ctx.wd(), None, "core.commentChar").await.ok().flatten().unwrap_or_else(|| "#".into());
    let msg = gh_rustop_git::conflict::read_squash_msg(&ctx.paths, &comment);
    ctx.runner.cmd(ctx.wd()).args(["reset", "-q"]).run().await?;
    let _ = std::fs::remove_file(ctx.paths.git_dir.join("SQUASH_MSG"));
    let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
    Ok(msg)
}
