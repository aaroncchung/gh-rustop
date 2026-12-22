//! Branches: switching (with Leave/Bring changes), create, rename, delete,
//! merge, rebase, stash, and confirming prompts (F4, F5).

use gh_rustop_git::backup::{self, BackedUpRef};
use gh_rustop_git::conflict::OperationKind;
use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::{GitOutput, commit, ops};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::url;
use gh_rustop_store::settings::SwitchChanges;

use crate::Action;
use crate::changes::{drop_backup, save_backup, with_backup};
use crate::controller::Engine;
use crate::model::*;
use crate::stashes::follow_rename;

const STASH_UNTRACKED_KEY: &str = "stash_untracked";

impl Engine {
    fn has_changes(&self) -> bool {
        self.repo().map(|r| r.status.files.iter().any(|f| f.kind != gh_rustop_git::status::ChangeKind::IndexOnly)).unwrap_or(false)
    }

    /// Switches branch, asking about uncommitted changes (F4).
    pub fn switch_to(&mut self, target: SwitchTarget, bring: Option<bool>) -> CheckoutStart {
        let Some(r) = self.repo() else { return CheckoutStart::Refused };
        if r.conflicts.is_some() {
            self.error_text("Couldn't switch branches", "Finish or abort the operation in progress first.", None);
            return CheckoutStart::Refused;
        }
        let current = r.current_branch().map(String::from);
        // R-105: the link this switch is for, if any, so its completion opens
        // only that link's file.
        let link = self.current_link(r.id);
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
                return CheckoutStart::AlreadyOn;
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
                    self.set_prompt(Prompt::SwitchWithChanges { target, link }, Some(r.id));
                    return CheckoutStart::Queued;
                }
            },
        };
        if !bring && current.is_none() {
            self.error_text("Couldn't leave the changes", "Changes can only be left on a branch, not on a detached HEAD.", None);
            return CheckoutStart::Refused;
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
                let (pre_head, pre_symref, stashed) = if let Some(b) = &leave_on {
                    let pre_head = commit::rev_parse_opt(&ctx.runner, &wd, "HEAD").await?;
                    let pre_symref = commit::head_symref(&ctx.runner, &wd).await?;
                    let stashed = ops::stash_push(&ctx.runner, &wd, &ops::stash_marker(b)).await?;
                    (pre_head, pre_symref, stashed)
                } else {
                    (None, None, None)
                };
                let r: Result<Option<(GitOutput, Option<gh_rustop_git::backup::Backup>)>, GitError> = async {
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
                // Roll back the stash only if checkout left HEAD on the same
                // branch and commit it started from (M1 / R-5).
                if r.is_err()
                    && !matches!(target2, SwitchTarget::CherryPickOnto { .. })
                    && let Some(oid) = stashed
                    && matches!(commit::rev_parse_opt(&ctx.runner, &wd, "HEAD").await, Ok(live) if live == pre_head)
                    && matches!(commit::head_symref(&ctx.runner, &wd).await, Ok(sym) if sym == pre_symref)
                    && ops::stash_apply_index(&ctx.runner, &wd, &oid).await.is_ok()
                {
                    let _ = ops::stash_drop(&ctx.runner, &wd, &oid).await;
                }
                r
            },
            move |e, repo_id, r| {
                // R-105: a link's file opens only once its checkout worked.
                let link_file = e.take_link_file(repo_id, link);
                match r {
                    Ok(Some((out, b))) => e.after_rewrite(repo_id, Ok((out, b)), "Cherry-picked the commits", "Couldn't cherry-pick"),
                    Ok(None) => {
                        if matches!(target, SwitchTarget::Detached(_)) && e.is_current(repo_id) {
                            e.toast("You're not on a branch now (detached HEAD). Create a branch to keep new commits.");
                        }
                        if let Some(fp) = link_file.filter(|_| matches!(target, SwitchTarget::Branch(_) | SwitchTarget::Track(..))) {
                            // R-105: the status read before the switch is stale.
                            // Changes left behind went with the old branch, so
                            // the file is clean here; brought changes are still
                            // changed.
                            e.open_link_file(repo_id, fp, bring);
                        }
                    }
                    Err(err) if err.kind == GitErrorKind::MergeConflict => {
                        if e.is_current(repo_id) {
                            e.load_backups();
                            e.toast("There are conflicts to resolve");
                        }
                    }
                    Err(err) => e.repo_error(repo_id, "Couldn't switch branches", &err),
                }
            },
        );
        CheckoutStart::Queued
    }

    /// The default branch to base new branches on: `<remote>/HEAD`'s target
    /// or a local `main`/`master`.
    pub(crate) fn default_branch(&self) -> Option<String> {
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
            move |ctx| async move {
                ops::rename_branch(&ctx.runner, ctx.wd(), &old, &new).await?;
                if let Err(err) = follow_rename(&ctx, &old, &new).await {
                    tracing::warn!(error = %err.message, "keeping the renamed branch's stashes failed");
                }
                Ok(())
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't rename the branch", &err)
                }
            },
        );
    }

    /// Deletes a branch with `-d` (or `-D` when `force`), and with
    /// `delete_remote` its upstream branch too. The branch's tip, upstream
    /// and push URL are read live inside the queued job, never from the
    /// loaded snapshot; when `-d` refuses an unmerged branch, the force
    /// prompt pins exactly those (R-149).
    pub fn delete_branch(&mut self, name: String, delete_remote: bool, force: bool) {
        self.delete_branch_pinned(name, delete_remote, force, None);
    }

    /// The confirmed `-D` of the force-delete prompt: deletes only while the
    /// branch, its upstream and the remote's push URL are still what the
    /// prompt showed (R-149).
    pub fn force_delete_branch(&mut self, target: ForceDeleteTarget) {
        let ForceDeleteTarget { name, delete_remote, .. } = target.clone();
        self.delete_branch_pinned(name, delete_remote, true, Some(target));
    }

    fn delete_branch_pinned(&mut self, name: String, delete_remote: bool, force: bool, pinned: Option<ForceDeleteTarget>) {
        let Some(r) = self.repo() else { return };
        if r.current_branch() == Some(name.as_str()) {
            self.error_text("Couldn't delete the branch", "Switch to another branch first.", None);
            return;
        }
        let net = self.network_config();
        self.run_op(
            "Deleting branch",
            HelperPermissions { credential: delete_remote, askpass: delete_remote, ..Default::default() },
            move |ctx| async move {
                let local_ref = format!("refs/heads/{name}");
                let Some(local_oid) = commit::rev_parse_opt(&ctx.runner, ctx.wd(), &local_ref).await? else {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, format!("'{name}' no longer exists.")));
                };
                let upstream = if delete_remote { ops::branch_upstream(&ctx.runner, ctx.wd(), &name).await? } else { None };
                if let Some(p) = &pinned {
                    if delete_remote && upstream != p.expected_upstream {
                        return Err(GitError::new(
                            GitErrorKind::HeadMoved,
                            format!("The upstream of '{name}' changed since you confirmed, so nothing was deleted. Delete it again to review."),
                        ));
                    }
                }
                // R-148: exactly one push URL, still the confirmed one.
                let (push_urls, push_url) = match &upstream {
                    Some((remote, _)) => {
                        let again = "Delete it again to review.";
                        let url = check_push_urls(&ctx, remote, pinned.as_ref().map(|p| p.push_urls.as_slice()), again).await?;
                        (vec![url.clone()], Some(url))
                    }
                    None => (Vec::new(), None),
                };
                // R-31: the remote branch goes too. Fetch its actual tip from
                // the server the delete is pushed to (the tracking ref may be
                // stale or mapped elsewhere, and `url` may differ from
                // `pushurl`), so the lease and the backup are exactly what
                // gets deleted.
                let fetched = match (&upstream, &push_url) {
                    (Some((_, rb)), Some(url)) => {
                        ops::fetch_ref_isolated(&ctx.runner, ctx.wd(), url, &format!("refs/heads/{rb}"), "branch-delete", &net).await?
                    }
                    _ => None,
                };
                let remote_target = upstream.as_ref().zip(fetched.as_ref()).map(|((remote, rb), f)| (remote.as_str(), rb.as_str(), f.oid.as_str()));
                let mode = match &pinned {
                    Some(p) => DeleteMode::Expect(&p.expected_oid),
                    None if force => DeleteMode::Force,
                    None => DeleteMode::Safe,
                };
                let r = delete_branch_backed_up(&ctx, &name, mode, remote_target, &net).await;
                if let Some(f) = &fetched {
                    let _ = ops::delete_temp_ref(&ctx.runner, ctx.wd(), &f.refname).await;
                }
                match r {
                    Ok(_) => Ok(None),
                    Err(err) if !force && is_not_fully_merged(&err) => {
                        Ok(Some(ForceDeleteTarget { name, expected_oid: local_oid, delete_remote, expected_upstream: upstream, push_urls }))
                    }
                    Err(err) => Err(err),
                }
            },
            move |e, repo_id, r| match r {
                Ok(None) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                    e.toast("Branch deleted. It can be restored from the backups list.");
                }
                Ok(Some(target)) => {
                    if e.is_current(repo_id) {
                        e.set_prompt(Prompt::ForceDeleteBranch(target), Some(repo_id));
                    }
                }
                Err(err) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                    e.repo_error(repo_id, "Couldn't delete the branch", &err)
                }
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
                let out = match ops::merge(&ctx.runner, ctx.wd(), &branch, squash).await {
                    Ok(out) => out,
                    Err(err) => {
                        // R-91: record the squash merge only once Git has
                        // paused on conflicts. Recording it up front raced
                        // status refreshes, and a refused merge must leave
                        // no operation behind.
                        if squash {
                            let unmerged = ctx.runner.cmd(ctx.wd()).args(["ls-files", "-u", "-z"]).run().await.map(|o| !o.stdout.is_empty()).unwrap_or(false);
                            if err.kind == GitErrorKind::MergeConflict || (unmerged && ctx.paths.git_dir.join("SQUASH_MSG").is_file()) {
                                let _ = ctx.store.set_operation(ctx.repo_id, Some(&OperationKind::SquashMerge));
                            }
                        }
                        return Err(err);
                    }
                };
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
        if !self.confirmed && self.repo().is_some_and(|r| r.conflicts.is_none() && r.has_local_edits()) {
            return self.stash_apply_over_changes(oid, pop);
        }
        if !self.confirmed && !self.require_clean("Restore stash", Action::StashApply { oid: oid.clone(), pop }) {
            return;
        }
        self.run_op(
            "Restoring stash",
            HelperPermissions::default(),
            move |ctx| async move {
                let staged = if commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?.is_some() {
                    ctx.runner.cmd(ctx.wd()).args(["diff-index", "--cached", "--quiet", "HEAD", "--"]).ok_codes(&[0, 1]).run().await?.exit_code == 1
                } else {
                    !ctx.runner.cmd(ctx.wd()).args(["ls-files", "--cached"]).run().await?.stdout.is_empty()
                };
                if staged {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, "Restoring a stash requires nothing staged. Commit your staged changes first."));
                }
                let mut untracked = ops::stash_untracked_files(&ctx.runner, ctx.wd(), &oid).await.unwrap_or_default();
                // R-152: checked without following links; a path whose parent
                // isn't a plain folder is never recorded (so never deleted).
                untracked.retain(|path| matches!(url::entry_kind_lexical_inside(ctx.wd(), path), Ok(None)));
                let _ = ctx.store.set_operation(ctx.repo_id, Some(&OperationKind::StashApply { stash_oid: oid.clone(), pop }));
                let _ = ctx.store.set_answer(ctx.repo_id, STASH_UNTRACKED_KEY, Some(&serde_json_vec(&untracked)));
                if let Err(mut err) = ops::stash_apply(&ctx.runner, ctx.wd(), &oid).await {
                    // Narrow recorded untracked paths to those Git actually created on disk (L7).
                    untracked.retain(|path| matches!(url::entry_kind_lexical_inside(ctx.wd(), path), Ok(Some(_))));
                    let _ = ctx.store.set_answer(ctx.repo_id, STASH_UNTRACKED_KEY, Some(&serde_json_vec(&untracked)));
                    let has_unmerged = ctx.runner.cmd(ctx.wd()).args(["ls-files", "-u", "-z"]).run().await.map(|o| !o.stdout.is_empty()).unwrap_or(false);
                    if has_unmerged {
                        err.kind = GitErrorKind::MergeConflict;
                    }
                    let partial_apply = err.kind == GitErrorKind::MergeConflict
                        || !untracked.is_empty()
                        || ctx.runner.cmd(ctx.wd()).args(["status", "--porcelain"]).run().await.map(|o| !o.stdout.is_empty()).unwrap_or(false);
                    if !partial_apply {
                        let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                        clear_stash_untracked(&ctx.store, ctx.repo_id);
                    }
                    return Err(err);
                }
                let _ = ctx.store.set_operation::<OperationKind>(ctx.repo_id, None);
                clear_stash_untracked(&ctx.store, ctx.repo_id);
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
            Some(
                Prompt::StashBeforeOperation { .. }
                | Prompt::RewritePushed { .. }
                | Prompt::DiscardWithoutBackup { .. }
                | Prompt::AddUpstream { .. }
                | Prompt::ForceDeleteBranch(_),
            ) => {}
            _ => return,
        }
        let Some((p, prompt_repo)) = self.take_prompt() else { return };
        match p {
            Prompt::StashBeforeOperation { then, pushed_confirmed, .. } => {
                let Some(branch) = self.repo().and_then(|r| r.current_branch()).map(String::from) else {
                    self.error_text("Couldn't stash", "Stashing needs a branch to be checked out.", None);
                    return;
                };
                let head_oid = self.repo().and_then(|r| r.head.as_ref()).and_then(|h| h.oid()).map(String::from);
                self.stash_then(branch, head_oid, *then, pushed_confirmed);
            }
            Prompt::RewritePushed { then, branch } => {
                // R-83: the warning was about the branch checked out when it
                // was asked. Never apply it to another one.
                let live = self.repo().and_then(|r| r.current_branch()).map(String::from);
                if live != branch {
                    self.error_text(
                        "Couldn't rewrite the branch",
                        &format!(
                            "The checked-out branch changed from {} to {} while the warning was open, so nothing was changed. Try again.",
                            branch.as_deref().unwrap_or("a detached HEAD"),
                            live.as_deref().unwrap_or("a detached HEAD")
                        ),
                        None,
                    );
                    return;
                }
                if dont_ask_again {
                    if let Some(id) = prompt_repo {
                        let _ = self.store.set_answer(id, "rewrite_pushed", Some("dont_warn"));
                    }
                }
                // Only the pushed warning is answered: a dirty tree still
                // gets "Stash and continue" (R-82).
                self.run_with_confirmations(*then, false, true);
            }
            Prompt::DiscardWithoutBackup { paths, .. } => self.discard_files(paths, false),
            Prompt::AddUpstream { repo_id, url } => self.add_upstream_remote(repo_id, url),
            Prompt::ForceDeleteBranch(target) => self.force_delete_branch(target),
            _ => {}
        }
    }

    /// Re-runs `a` with the questions the user has answered for it: `clean`
    /// for "Stash and continue" (F5) and `pushed` for the rewrite-pushed
    /// warning (F6). Kept apart so neither answer skips the other (R-82).
    pub fn run_with_confirmations(&mut self, a: Action, clean: bool, pushed: bool) {
        let prev = (self.confirmed, self.pushed_confirmed);
        (self.confirmed, self.pushed_confirmed) = (clean, pushed);
        self.handle(a);
        (self.confirmed, self.pushed_confirmed) = prev;
    }

    /// "Stash and continue" (R-157): queues the confirmed operation now,
    /// while its repo is selected, with the stash as the first step of the
    /// same queued job. The job and its result are bound to this repo, so
    /// switching repos meanwhile neither drops the operation nor runs it on
    /// the newly selected repo; if the stash fails, the operation doesn't
    /// run.
    ///
    /// The stash is only made while HEAD is still on `branch` at `head_oid`
    /// (what the user confirmed): a switch meanwhile would stash another
    /// branch's changes under this branch's name and run the operation there.
    fn stash_then(&mut self, branch: String, head_oid: Option<String>, then: Action, pushed_confirmed: bool) {
        self.pre_op = Some(Box::new(move |ctx| {
            Box::pin(async move {
                let live_ref = commit::head_symref(&ctx.runner, ctx.wd()).await?;
                let live_oid = commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?;
                if live_ref.as_deref() != Some(format!("refs/heads/{branch}").as_str()) || live_oid != head_oid {
                    return Err(GitError::new(
                        GitErrorKind::HeadMoved,
                        format!("HEAD moved away from {branch} since you confirmed, so nothing was stashed. Try again."),
                    ));
                }
                ops::stash_push(&ctx.runner, ctx.wd(), &ops::stash_marker(&branch))
                    .await
                    .map(|_| ())
                    .map_err(|e| GitError::new(e.kind, format!("Couldn't stash the changes first: {}", e.message)))
            })
        }));
        self.run_with_confirmations(then, true, pushed_confirmed);
        // Not consumed: the operation refused before queueing anything, so
        // nothing was stashed either.
        self.pre_op = None;
    }
}

/// How [`delete_branch_backed_up`] deletes the local branch.
#[derive(Clone, Copy)]
enum DeleteMode<'a> {
    /// `git branch -d`: refuses an unmerged branch.
    Safe,
    /// `git branch -D`.
    Force,
    /// Only while the branch is still at this commit (R-149).
    Expect(&'a str),
}

/// Deletes `name` (and, with `remote`, `(remote, branch, server_oid)`, the
/// remote branch leased on that tip) under one backup that keeps the local
/// tip and the server's tip (R-31). `-d` runs first unless `force`, so an
/// unmerged branch asks before `-D` (R-90); when the local delete is
/// refused nothing changed, so the backup is dropped.
async fn delete_branch_backed_up(
    ctx: &crate::controller::OpCtx,
    name: &str,
    mode: DeleteMode<'_>,
    remote: Option<(&str, &str, &str)>,
    net: &[(String, String)],
) -> Result<(), GitError> {
    let wd = ctx.wd();
    let local_ref = format!("refs/heads/{name}");
    // A pinned delete backs up exactly the commit it deletes, or nothing.
    let local_old = match mode {
        DeleteMode::Expect(oid) => Some(oid.to_string()),
        _ => commit::rev_parse_opt(&ctx.runner, wd, &local_ref).await?,
    };
    let mut refs = vec![BackedUpRef { name: local_ref.clone(), old: local_old, new: None }];
    if let Some((r, rb, server_oid)) = remote {
        refs.push(BackedUpRef { name: format!("refs/remotes/{r}/{rb}"), old: Some(server_oid.to_string()), new: None });
    }
    let mut b = backup::create_with_values(&ctx.runner, wd, "Delete branch", refs).await?;
    save_backup(ctx, &b);
    let deleted = match mode {
        DeleteMode::Safe => ops::delete_branch(&ctx.runner, wd, name, false).await,
        DeleteMode::Force => ops::delete_branch(&ctx.runner, wd, name, true).await,
        DeleteMode::Expect(oid) => ops::delete_branch_cas(&ctx.runner, wd, name, oid).await,
    };
    if let Err(e) = deleted {
        // Nothing was deleted: the branch is still there, or (pinned) it
        // moved, was replaced or was deleted by someone else.
        if e.kind == GitErrorKind::HeadMoved || commit::rev_parse_opt(&ctx.runner, wd, &local_ref).await?.is_some() {
            drop_backup(ctx, &b).await;
            return Err(e);
        }
    }
    let mut result = Ok(());
    if let Some((r, rb, server_oid)) = remote {
        let cfg: Vec<(&str, &str)> = net.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        if let Err(e) = ops::delete_remote_branch(&ctx.runner, wd, r, rb, server_oid, &cfg).await {
            // Still on the server: the backup's remote entry is unchanged.
            if let Some(br) = b.refs.get_mut(1) {
                br.new = Some(server_oid.to_string());
            }
            result = Err(e);
        }
    }
    save_backup(ctx, &b);
    result
}

/// Where a push to `remote` goes, refusing a remote that pushes to several
/// URLs (each would need its own lease and backup) and, when `pinned`, one
/// whose push URLs changed since the confirmation (R-148).
pub(crate) async fn check_push_urls(ctx: &crate::controller::OpCtx, remote: &str, pinned: Option<&[String]>, again: &str) -> Result<String, GitError> {
    let live = ops::remote_push_urls(&ctx.runner, ctx.wd(), remote).await?;
    if live.len() > 1 {
        return Err(GitError::new(
            GitErrorKind::InvalidArgument,
            format!("'{remote}' pushes to more than one URL, so gh-rustop can't check what this would overwrite. Use the command line for this remote."),
        ));
    }
    if pinned.is_some_and(|p| p != live.as_slice()) {
        return Err(GitError::new(
            GitErrorKind::InvalidArgument,
            format!("Where '{remote}' pushes to changed since you confirmed, so nothing was changed. {again}"),
        ));
    }
    live.into_iter().next().ok_or_else(|| GitError::new(GitErrorKind::InvalidArgument, format!("'{remote}' has no URL to push to.")))
}

fn is_not_fully_merged(err: &GitError) -> bool {
    let out = format!("{} {}", err.message, err.git_output().unwrap_or_default());
    out.contains("not fully merged")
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
