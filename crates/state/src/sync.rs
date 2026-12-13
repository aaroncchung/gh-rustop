//! Fetch, pull, push, force push and publish (F4).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gh_rustop_git::backup::BackedUpRef;
use gh_rustop_git::errors::{GitError, GitErrorKind, SuggestedFix};
use gh_rustop_git::ops::{self, PullMode, PushOptions};
use gh_rustop_git::runner::GitRunner;
use gh_rustop_git::{ObjectId, backup, commit, history};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_store::RepoId;
use gh_rustop_store::settings::PullStrategy;

use crate::Action;
use crate::changes::save_backup;
use crate::controller::{Engine, QueueKey};
use crate::model::*;

fn net_perms(user: bool) -> HelperPermissions {
    HelperPermissions { credential: true, askpass: user, editor: false }
}

/// The diverged-pull mode from `pull.rebase`, or None when it's unset.
async fn configured_pull_rebase(runner: &GitRunner, wd: &Path) -> Result<Option<PullMode>, GitError> {
    let out = runner.cmd(wd).args(["config", "--null", "--type=bool-or-str", "--get", "pull.rebase"]).ok_codes(&[0, 1]).run().await?;
    if out.exit_code == 1 {
        return Ok(None);
    }
    // `preserve`/`p` were removed in Git 2.34 and are rejected like typos (R-34).
    match out.stdout.as_slice() {
        b"false\0" => Ok(Some(PullMode::Merge)),
        b"true\0" | b"interactive\0" | b"i\0" => Ok(Some(PullMode::Rebase)),
        b"merges\0" | b"m\0" => Ok(Some(PullMode::RebaseMerges)),
        _ => Err(GitError::new(GitErrorKind::InvalidArgument, "Invalid pull.rebase value in Git config. Use true, false, merges, or interactive.")),
    }
}

/// How one repo fared in "Pull all repositories".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PullAllOutcome {
    Updated,
    UpToDate,
    /// Nothing to pull into: detached HEAD or no upstream.
    Skipped,
    /// The branch has local commits too, so a fast-forward isn't possible.
    Diverged,
}

/// Progress of a running "Pull all repositories".
#[derive(Debug, Default)]
pub(crate) struct PullAllTally {
    pending: usize,
    updated: usize,
    up_to_date: usize,
    skipped: usize,
    /// "name: reason" for each repo that needs attention.
    problems: Vec<String>,
}

/// Repos pulled at once.
const PULL_ALL_PARALLEL: usize = 4;

/// Fast-forwards the checked-out branch from its upstream; never merges,
/// rebases or touches another branch.
async fn pull_ff_only(runner: &GitRunner, wd: &Path, net: &[(String, String)]) -> Result<PullAllOutcome, GitError> {
    // A listed repo whose `.git` is gone mustn't resolve to a parent repo.
    let runner = &match wd.parent() {
        Some(parent) => runner.clone().with_env("GIT_CEILING_DIRECTORIES", parent),
        None => runner.clone(),
    };
    // Autostash could fast-forward, then leave conflicts in a repo nobody is looking at.
    let net = &[net, &[("merge.autoStash".to_string(), "false".to_string())]].concat();
    let Some(head_ref) = commit::head_symref(runner, wd).await? else { return Ok(PullAllOutcome::Skipped) };
    let out = runner.cmd(wd).args(["for-each-ref", "--format=%(upstream:remotename)%00%(upstream:remoteref)"]).arg(&head_ref).run().await?;
    let upstream = out.stdout_trimmed();
    let (remote, branch) = upstream.split_once('\0').unwrap_or_default();
    let Some(branch) = branch.strip_prefix("refs/heads/").filter(|_| !remote.is_empty()) else { return Ok(PullAllOutcome::Skipped) };
    let before = commit::rev_parse_opt(runner, wd, "HEAD").await?;
    match ops::pull(runner, wd, remote, branch, PullMode::FastForward, None, net).await {
        Ok(()) if commit::rev_parse_opt(runner, wd, "HEAD").await? == before => Ok(PullAllOutcome::UpToDate),
        Ok(()) => Ok(PullAllOutcome::Updated),
        Err(err) => {
            // The pull fetched before refusing, so `@{upstream}` is current.
            let counts = runner.cmd(wd).args(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]).run().await.map(|o| o.stdout_trimmed());
            let diverged = counts.is_ok_and(|c| c.split_whitespace().all(|n| n != "0"));
            if diverged { Ok(PullAllOutcome::Diverged) } else { Err(err) }
        }
    }
}

impl Engine {
    /// Remotes to fetch: the current branch's upstream remote (or origin),
    /// plus the PR base remote if different.
    fn fetch_remotes(&self) -> Vec<String> {
        let Some(r) = self.repo() else { return vec![] };
        let mut v = Vec::new();
        let primary = r
            .current_branch_info()
            .and_then(|b| b.upstream_remote.clone())
            .or_else(|| r.remotes.iter().find(|x| x.name == "origin").map(|x| x.name.clone()))
            .or_else(|| r.remotes.first().map(|x| x.name.clone()));
        if let Some(p) = primary {
            v.push(p);
        }
        if let Some(b) = &r.prs.base_remote {
            if !v.contains(b) {
                v.push(b.clone());
            }
        }
        v
    }

    pub fn fetch(&mut self, user: bool) {
        let remotes = self.fetch_remotes();
        if remotes.is_empty() {
            if user {
                self.toast("This repository has no remotes to fetch from");
            }
            return;
        }
        if !user && self.repo().map(|r| r.busy.is_some()).unwrap_or(true) {
            return;
        }
        let progress = if user { self.progress_fn() } else { None };
        let net = self.network_config();
        self.run_op(
            "Fetching",
            net_perms(user),
            move |ctx| async move {
                for r in &remotes {
                    ops::fetch(&ctx.runner, ctx.wd(), Some(r), progress.clone(), &net).await?;
                }
                Ok(())
            },
            move |e, repo_id, r| {
                // R-95: per repo, kept across switches, so back-off holds.
                e.record_fetch(repo_id, r.is_ok());
                match r {
                    Ok(()) => {
                        if e.is_current(repo_id) {
                            e.refresh_pull_requests(false);
                        }
                    }
                    Err(err) if user => e.network_error(repo_id, "Couldn't fetch", &err),
                    Err(err) => {
                        if err.kind == GitErrorKind::AuthenticationFailed && e.token.is_some() {
                            e.network_error(repo_id, "Couldn't fetch", &err);
                        } else {
                            tracing::info!(error = %err.message, "background fetch failed");
                        }
                    }
                }
            },
        );
    }

    /// Auth failures offer "Sign in again" for github.com (§8.3).
    pub fn network_error(&mut self, repo_id: RepoId, title: &str, err: &GitError) {
        let is_github = self.repo_if(repo_id).map_or_else(
            || self.state.repo_entry(repo_id).is_some_and(|entry| entry.record.remote_keys.iter().any(|k| k.starts_with("github.com/"))),
            |r| r.is_github,
        );
        if err.kind == GitErrorKind::AuthenticationFailed && is_github {
            let id = self.id();
            self.state.errors.push(ErrorBanner {
                id,
                title: title.to_string(),
                message: "GitHub didn't accept your credentials. Sign in again to continue.".into(),
                git_output: err.git_output().map(|s| gh_rustop_platform::redact::redact(&s)),
                fix: Some(ErrorFix::SignInAgain),
            });
        } else {
            self.remote_repo_error(repo_id, title, err);
        }
    }

    pub fn pull(&mut self, rebase: Option<bool>) {
        self.pull_mode(rebase.map(|rebase| if rebase { PullMode::Rebase } else { PullMode::Merge }))
    }

    /// `requested` is how to reconcile a diverged branch (None: from Git
    /// config, the saved answer or settings).
    pub fn pull_mode(&mut self, requested: Option<PullMode>) {
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else {
            self.error_text("Couldn't pull", "Pulling needs a branch to be checked out.", None);
            return;
        };
        let (Some(remote), Some(up_branch)) = (info.upstream_remote.clone(), info.upstream_branch.clone()) else {
            self.error("Couldn't pull", &GitError::new(GitErrorKind::NoUpstream, format!("{} hasn't been published yet.", info.name)));
            return;
        };
        let diverged = info.ahead > 0 && info.behind > 0;
        let mode = match (diverged, requested) {
            (false, _) => PullMode::FastForward,
            (true, Some(mode)) => mode,
            (true, None) => {
                let id = r.id;
                let head = r.head.clone();
                let wd = r.paths.workdir.clone();
                let runner = self.runner.clone();
                self.spawn(async move { configured_pull_rebase(&runner, &wd).await }, move |e, result| {
                    let Some(r) = e.repo_if(id) else { return };
                    if r.head != head || r.current_branch_info() != Some(&info) {
                        return;
                    }
                    let mode = match result {
                        Ok(Some(mode)) => mode,
                        Ok(None) => match (e.store.answer(id, "pull").ok().flatten().as_deref(), e.state.settings.behaviour.pull_strategy) {
                            (Some("rebase"), _) => PullMode::Rebase,
                            (Some("merge"), _) => PullMode::Merge,
                            (_, PullStrategy::Rebase) => PullMode::Rebase,
                            (_, PullStrategy::Merge) => PullMode::Merge,
                            (_, PullStrategy::Ask) => {
                                e.set_prompt(Prompt::PullDiverged, Some(id));
                                return;
                            }
                        },
                        Err(err) => return e.repo_error(id, "Couldn't pull", &err),
                    };
                    e.pull_mode(Some(mode));
                });
                return;
            }
        };
        let then = match mode {
            PullMode::RebaseMerges => Action::PullRebaseMerges,
            _ => Action::PullWith { rebase: mode == PullMode::Rebase, remember: false },
        };
        if diverged && !self.confirmed && !self.require_clean("Pull", then) {
            return;
        }
        let progress = self.progress_fn();
        let net = self.network_config();
        let branch_ref = info.full_name;
        let expected_head = info.oid;
        self.run_op(
            "Pulling",
            HelperPermissions { credential: true, askpass: true, editor: true },
            move |ctx| async move {
                if diverged
                    && (commit::head_symref(&ctx.runner, ctx.wd()).await?.as_deref() != Some(branch_ref.as_str())
                        || commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?.as_deref() != Some(expected_head.as_str()))
                {
                    return Err(GitError::new(GitErrorKind::HeadMoved, "The branch changed while preparing to pull. Try pulling again."));
                }
                if mode.is_rebase() {
                    crate::changes::with_backup(&ctx, "Pull with rebase", vec![branch_ref], || async {
                        ops::pull(&ctx.runner, ctx.wd(), &remote, &up_branch, mode, progress, &net).await
                    })
                    .await
                    .map(|_| ())
                } else {
                    ops::pull(&ctx.runner, ctx.wd(), &remote, &up_branch, mode, progress, &net).await
                }
            },
            move |e, repo_id, r| {
                if mode.is_rebase() && e.is_current(repo_id) {
                    e.load_backups();
                }
                match r {
                    Ok(()) => {
                        // A pull fetched too.
                        e.record_fetch(repo_id, true);
                        if e.is_current(repo_id) {
                            e.refresh_pull_requests(false);
                        }
                    }
                    Err(err) if err.kind == GitErrorKind::MergeConflict || err.kind == GitErrorKind::RebaseInProgress => {
                        if e.is_current(repo_id) {
                            e.toast("There are conflicts to resolve");
                        }
                    }
                    Err(err) => e.network_error(repo_id, "Couldn't pull", &err),
                }
            },
        );
    }

    /// Fast-forwards every listed repo's checked-out branch from its
    /// upstream, a few at a time, each on its own write queue, then reports
    /// once. Diverged branches are left for a normal pull.
    pub fn pull_all(&mut self) {
        if self.pull_all.is_some() {
            self.toast("Already pulling all repositories");
            return;
        }
        if self.is_installing_update() {
            self.toast("An update is being installed; wait for it to finish");
            return;
        }
        let repos: Vec<(RepoId, String, PathBuf)> =
            self.state.repos.iter().filter(|r| !r.missing).map(|r| (r.record.id, r.record.name.clone(), r.record.path.clone())).collect();
        let mut jobs: Vec<_> = repos.into_iter().filter_map(|(id, name, path)| Some((self.common_dir_of(id)?, id, name, path))).collect();
        // The open repo first: each job holds its repo's queue while it waits for a slot.
        let current = self.state.selected;
        jobs.sort_by_key(|j| Some(j.1) != current);
        if jobs.is_empty() {
            self.toast("No repositories to pull");
            return;
        }
        self.pull_all = Some(PullAllTally { pending: jobs.len(), ..Default::default() });
        let net = self.network_config();
        let limit = Arc::new(tokio::sync::Semaphore::new(PULL_ALL_PARALLEL));
        for (common_dir, id, name, path) in jobs {
            // No askpass: several repos at once mustn't each pop a prompt.
            let (runner, guard) = self.helper_runner(net_perms(false));
            let refresh_runner = self.runner.clone();
            let (net, limit) = (net.clone(), limit.clone());
            self.enqueue_write(
                QueueKey::Repo(common_dir),
                Some(id),
                Some("Pulling"),
                async move {
                    let _permit = limit.acquire_owned().await;
                    let r = pull_ff_only(&runner, &path, &net).await;
                    drop(guard);
                    commit::refresh_index(&refresh_runner, &path).await;
                    r
                },
                move |e, r| e.pull_all_done(id, name, r),
            );
        }
    }

    fn pull_all_done(&mut self, id: RepoId, name: String, r: Result<PullAllOutcome, GitError>) {
        match &r {
            Ok(PullAllOutcome::Skipped) => {}
            Ok(_) => self.record_fetch(id, true),
            Err(_) => self.record_fetch(id, false),
        }
        if self.is_current(id) {
            self.refresh_status();
            self.refresh_refs();
        } else {
            self.refresh_summary_of(id);
        }
        let Some(t) = self.pull_all.as_mut() else { return };
        match r {
            Ok(PullAllOutcome::Updated) => t.updated += 1,
            Ok(PullAllOutcome::UpToDate) => t.up_to_date += 1,
            Ok(PullAllOutcome::Skipped) => t.skipped += 1,
            Ok(PullAllOutcome::Diverged) => t.problems.push(format!("{name}: has local commits too; pull it on its own")),
            Err(err) => t.problems.push(format!("{name}: {}", err.message.lines().next().unwrap_or("failed"))),
        }
        t.pending -= 1;
        if t.pending > 0 {
            return;
        }
        let Some(t) = self.pull_all.take() else { return };
        let mut parts = vec![format!("{} updated", t.updated), format!("{} up to date", t.up_to_date)];
        if t.skipped > 0 {
            parts.push(format!("{} skipped (no upstream)", t.skipped));
        }
        self.toast(format!("Pulled all repositories: {}", parts.join(", ")));
        if !t.problems.is_empty() {
            let n = t.problems.len();
            self.error_text(&format!("Couldn't pull {n} {}", if n == 1 { "repository" } else { "repositories" }), &t.problems.join("\n"), None);
        }
    }

    pub fn push(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else {
            self.error_text("Couldn't push", "Pushing needs a branch to be checked out.", None);
            return;
        };
        let (Some(remote), Some(up_branch), Some(upstream)) = (info.upstream_remote.clone(), info.upstream_branch.clone(), info.upstream.clone()) else {
            self.publish_branch(None);
            return;
        };
        if info.behind > 0 {
            if info.ahead == 0 {
                self.error(
                    "Couldn't push",
                    &GitError::new(GitErrorKind::PushRejectedNonFastForward, "The remote branch has commits you don't have yet. Pull first."),
                );
                return;
            }
            // Diverged: offer a force push listing what it overwrites (F4).
            let Some(up) = r.branches.iter().find(|b| b.full_name == upstream).cloned() else { return };
            self.prompt_force_push(up.oid);
            return;
        }
        let progress = self.progress_fn();
        let net = self.network_config();
        let local = info.name.clone();
        self.run_op(
            "Pushing",
            net_perms(true),
            move |ctx| async move { ops::push(&ctx.runner, ctx.wd(), &remote, &local, &up_branch, &PushOptions::default(), progress, &net).await },
            |e, repo_id, r| match r {
                Ok(_) => {
                    if e.is_current(repo_id) {
                        e.refresh_pull_requests(false);
                    }
                }
                Err(err) => e.network_error(repo_id, "Couldn't push", &err),
            },
        );
    }

    /// Builds the force-push confirmation from the upstream OID we know now.
    pub fn prompt_force_push(&mut self, upstream_oid: String) {
        let Some(r) = self.repo() else { return };
        // R-30: the confirmation is for this branch, this commit and this
        // upstream only.
        let Some(info) = r.current_branch_info().cloned() else { return };
        let branch = info.name.clone();
        let (Some(remote), Some(remote_branch)) = (info.upstream_remote.clone(), info.upstream_branch.clone()) else { return };
        let Some(local_oid) = r.head.as_ref().and_then(|h| h.oid()).map(String::from) else { return };
        let Ok(head) = ObjectId::from_hex(local_oid.as_bytes()) else { return };
        let Ok(up) = ObjectId::from_hex(upstream_oid.as_bytes()) else { return };
        let paths = r.paths.clone();
        let repo_id = r.id;
        let runner = self.runner.clone();
        let remote2 = remote.clone();
        self.spawn(
            async move {
                // R-148: pin where the push goes, not just the remote's name.
                let push_urls = ops::remote_push_urls(&runner, &paths.workdir, &remote2).await?;
                let overwritten = tokio::task::spawn_blocking(move || {
                    let ids = history::commits_between(&paths, up, head, 50).unwrap_or_default();
                    let repo = paths.open_gix().ok();
                    ids.into_iter()
                        .map(|id| {
                            let s = repo.as_ref().and_then(|r| history::commit_info_of(r, id).ok()).map(|c| c.summary).unwrap_or_default();
                            (id.to_string(), s)
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .map_err(crate::controller::other)?;
                Ok::<_, GitError>((push_urls, overwritten))
            },
            move |e, r| {
                if !e.is_current(repo_id) {
                    return;
                }
                let (push_urls, overwritten) = match r {
                    Ok(v) => v,
                    Err(err) => return e.repo_error(repo_id, "Couldn't force push", &err),
                };
                if e.state.settings.behaviour.confirm_force_push || !overwritten.is_empty() {
                    e.set_prompt(Prompt::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls, overwritten }, Some(repo_id));
                } else {
                    e.force_push(ForcePushTarget { branch, local_oid, remote, remote_branch, upstream_oid, push_urls });
                }
            },
        );
    }

    /// Force pushes exactly what was confirmed (R-30): the pinned commit of
    /// the pinned branch to the pinned upstream, leased on the upstream tip
    /// the confirmation listed.
    pub fn force_push(&mut self, t: ForcePushTarget) {
        let Some(r) = self.repo() else { return };
        let ForcePushTarget { branch, local_oid, remote, remote_branch: up_branch, upstream_oid: expected, push_urls } = t;
        // R-30: refuse if HEAD moved to another branch since the confirmation.
        if r.current_branch() != Some(branch.as_str()) {
            self.error_text("Couldn't force push", &format!("You switched away from {branch} since confirming. Force push it again from that branch."), None);
            return;
        }
        let Some(info) = r.current_branch_info().cloned() else { return };
        if info.upstream_remote.as_deref() != Some(remote.as_str()) || info.upstream_branch.as_deref() != Some(up_branch.as_str()) {
            self.error_text("Couldn't force push", &format!("The upstream of {branch} changed since confirming. Force push it again."), None);
            return;
        }
        let Some(upstream) = info.upstream.clone() else { return };
        let progress = self.progress_fn();
        let net = self.network_config();
        let local = info.name.clone();
        self.run_op(
            "Force pushing",
            net_perms(true),
            move |ctx| async move {
                // The loaded state can lag; check the live HEAD too (R-30).
                let live = gh_rustop_git::commit::head_symref(&ctx.runner, ctx.wd()).await?;
                if live.as_deref() != Some(format!("refs/heads/{local}").as_str()) {
                    return Err(GitError::new(
                        GitErrorKind::InvalidArgument,
                        format!("You switched away from {local} since confirming. Force push it again from that branch."),
                    ));
                }
                let head = gh_rustop_git::commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?;
                if head.as_deref() != Some(local_oid.as_str()) {
                    return Err(GitError::new(
                        GitErrorKind::InvalidArgument,
                        format!("{local} has new commits since confirming. Force push it again to review what it overwrites."),
                    ));
                }
                // The upstream as Git resolves it (the first `merge` value, R-149).
                if ops::branch_upstream(&ctx.runner, ctx.wd(), &local).await? != Some((remote.clone(), up_branch.clone())) {
                    return Err(GitError::new(
                        GitErrorKind::InvalidArgument,
                        format!("The upstream of {local} changed since confirming. Force push it again."),
                    ));
                }
                // R-148: the remote's push URL is part of what was confirmed.
                crate::branches::check_push_urls(&ctx, &remote, Some(&push_urls), "Force push it again to review.").await?;
                // Keep the overwritten remote commits reachable (§9.3).
                let b = backup::create_with_values(
                    &ctx.runner,
                    ctx.wd(),
                    "Force push",
                    vec![BackedUpRef { name: upstream.clone(), old: Some(expected.clone()), new: None }],
                )
                .await?;
                save_backup(&ctx, &b);
                let opts = PushOptions { set_upstream: false, force_with_lease: Some(expected.clone()), source_oid: Some(local_oid.clone()) };
                let r = ops::push(&ctx.runner, ctx.wd(), &remote, &local, &up_branch, &opts, progress, &net).await;
                if let Err(err) = &r {
                    let out = format!("{} {}", err.message, err.git_output().unwrap_or_default());
                    if out.contains("stale info") || out.contains("fetch first") {
                        // The lease failed: fetch and ask again with the new commits.
                        ops::fetch(&ctx.runner, ctx.wd(), Some(&remote), None, &net).await?;
                        let now = gh_rustop_git::commit::rev_parse_opt(&ctx.runner, ctx.wd(), &upstream).await?;
                        return Ok(Some(now.unwrap_or_default()));
                    }
                }
                r.map(|_| None)
            },
            |e, repo_id, r| {
                if e.is_current(repo_id) {
                    e.load_backups();
                }
                match r {
                    Ok(None) => {
                        e.toast("Force pushed");
                        if e.is_current(repo_id) {
                            e.refresh_pull_requests(false);
                        }
                    }
                    Ok(Some(new_up)) => {
                        if e.is_current(repo_id) {
                            e.toast("Someone pushed new commits meanwhile. Check them before force pushing.");
                            e.prompt_force_push(new_up);
                        }
                    }
                    Err(err) => e.network_error(repo_id, "Couldn't force push", &err),
                }
            },
        );
    }

    /// Pushes the current branch with `--set-upstream` (F4). `then` runs
    /// afterwards (Create PR publishes first).
    pub fn publish_branch(&mut self, then: Option<Action>) {
        let Some(r) = self.repo() else { return };
        let Some(branch) = r.current_branch().map(String::from) else {
            self.error_text("Couldn't publish", "Publishing needs a branch to be checked out.", None);
            return;
        };
        let remote = r.remotes.iter().find(|x| x.name == "origin").or_else(|| r.remotes.first()).map(|x| x.name.clone());
        let Some(remote) = remote else {
            if self.token.is_some() {
                self.error_text("Couldn't publish the branch", "This repository isn't on GitHub yet. Publish the repository first.", None);
            } else {
                self.error_text("Couldn't publish the branch", "This repository has no remote. Sign in to publish it to GitHub.", Some(ErrorFix::SignInAgain));
            }
            return;
        };
        if r.head.as_ref().map(|h| h.is_unborn()).unwrap_or(true) {
            self.error_text("Couldn't publish the branch", "Make a commit first.", None);
            return;
        }
        let progress = self.progress_fn();
        let net = self.network_config();
        self.run_op(
            "Publishing branch",
            net_perms(true),
            move |ctx| async move {
                let opts = PushOptions { set_upstream: true, ..Default::default() };
                ops::push(&ctx.runner, ctx.wd(), &remote, &branch, &branch, &opts, progress, &net).await
            },
            move |e, repo_id, r| match r {
                Ok(_) if e.is_current(repo_id) => {
                    e.state.errors.retain(|x| !matches!(x.fix, Some(ErrorFix::Git(SuggestedFix::PublishBranch, _))));
                    if let Some(a) = then {
                        // Refs must be re-read before the follow-up runs.
                        let tx = e.tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            let _ = tx.send(crate::controller::Msg::Apply(Box::new(move |e| {
                                if e.is_current(repo_id) {
                                    e.handle(a);
                                }
                            })));
                        });
                    }
                }
                Ok(_) => {}
                Err(err) => e.network_error(repo_id, "Couldn't publish the branch", &err),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_pull_rebase_using_git_config_boolean_rules() {
        let dir = tempfile::tempdir().unwrap();
        let runner = GitRunner::new("git").with_env("GIT_CONFIG_NOSYSTEM", "1").with_env("GIT_CONFIG_GLOBAL", dir.path().join("global-config"));
        let wd = dir.path();
        runner.cmd(wd).args(["init", "-q"]).run().await.unwrap();
        assert_eq!(configured_pull_rebase(&runner, wd).await.unwrap(), None);
        for (value, expected) in [
            ("false", PullMode::Merge),
            ("no", PullMode::Merge),
            ("off", PullMode::Merge),
            ("0", PullMode::Merge),
            ("true", PullMode::Rebase),
            ("yes", PullMode::Rebase),
            ("on", PullMode::Rebase),
            ("1", PullMode::Rebase),
            ("interactive", PullMode::Rebase),
            ("i", PullMode::Rebase),
            ("merges", PullMode::RebaseMerges),
            ("m", PullMode::RebaseMerges),
        ] {
            runner.cmd(wd).args(["config", "--local", "pull.rebase", value]).run().await.unwrap();
            assert_eq!(configured_pull_rebase(&runner, wd).await.unwrap(), Some(expected), "{value}");
        }
        // Removed in Git 2.34 (R-34).
        for value in ["preserve", "p"] {
            runner.cmd(wd).args(["config", "--local", "pull.rebase", value]).run().await.unwrap();
            assert_eq!(configured_pull_rebase(&runner, wd).await.unwrap_err().kind, GitErrorKind::InvalidArgument, "{value}");
        }
        runner.cmd(wd).args(["config", "--local", "pull.rebase", "typo"]).run().await.unwrap();
        assert_eq!(configured_pull_rebase(&runner, wd).await.unwrap_err().kind, GitErrorKind::InvalidArgument);
    }

    #[tokio::test]
    async fn pull_ff_only_fast_forwards_and_leaves_diverged_branches() {
        let dir = tempfile::tempdir().unwrap();
        let runner = GitRunner::new("git")
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
            .with_env("GIT_CONFIG_GLOBAL", dir.path().join("global-config"))
            .with_env("GIT_AUTHOR_NAME", "t")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.com")
            .with_env("GIT_COMMITTER_NAME", "t")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.com");
        let git = |wd: &Path, args: &[&str]| {
            let (runner, wd, args) = (runner.clone(), wd.to_path_buf(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
            async move { runner.cmd(&wd).args(args).run().await.unwrap().stdout_trimmed() }
        };
        let (origin, a, b) = (dir.path().join("origin.git"), dir.path().join("a"), dir.path().join("b"));
        git(dir.path(), &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]).await;
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), a.to_str().unwrap()]).await;
        git(&a, &["commit", "-q", "--allow-empty", "-m", "one"]).await;
        git(&a, &["push", "-q", "-u", "origin", "main"]).await;
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), b.to_str().unwrap()]).await;
        git(&a, &["commit", "-q", "--allow-empty", "-m", "two"]).await;
        git(&a, &["push", "-q"]).await;
        assert_eq!(pull_ff_only(&runner, &b, &[]).await.unwrap(), PullAllOutcome::Updated);
        assert_eq!(pull_ff_only(&runner, &b, &[]).await.unwrap(), PullAllOutcome::UpToDate);

        git(&a, &["commit", "-q", "--allow-empty", "-m", "three"]).await;
        git(&a, &["push", "-q"]).await;
        git(&b, &["commit", "-q", "--allow-empty", "-m", "local"]).await;
        let local = git(&b, &["rev-parse", "HEAD"]).await;
        assert_eq!(pull_ff_only(&runner, &b, &[]).await.unwrap(), PullAllOutcome::Diverged);
        assert_eq!(git(&b, &["rev-parse", "HEAD"]).await, local);

        git(&b, &["switch", "-q", "-c", "unpublished"]).await;
        assert_eq!(pull_ff_only(&runner, &b, &[]).await.unwrap(), PullAllOutcome::Skipped);
        git(&b, &["switch", "-q", "--detach"]).await;
        assert_eq!(pull_ff_only(&runner, &b, &[]).await.unwrap(), PullAllOutcome::Skipped);
    }

    #[tokio::test]
    async fn pull_ff_only_never_autostashes_or_pulls_a_parent_repo() {
        let dir = tempfile::tempdir().unwrap();
        let runner = GitRunner::new("git")
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
            .with_env("GIT_CONFIG_GLOBAL", dir.path().join("global-config"))
            .with_env("GIT_AUTHOR_NAME", "t")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.com")
            .with_env("GIT_COMMITTER_NAME", "t")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.com");
        let git = |wd: &Path, args: &[&str]| {
            let (runner, wd, args) = (runner.clone(), wd.to_path_buf(), args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
            async move { runner.cmd(&wd).args(args).run().await.unwrap().stdout_trimmed() }
        };
        let (origin, a, b) = (dir.path().join("origin.git"), dir.path().join("a"), dir.path().join("b"));
        git(dir.path(), &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]).await;
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), a.to_str().unwrap()]).await;
        std::fs::write(a.join("f"), "1\n").unwrap();
        git(&a, &["add", "f"]).await;
        git(&a, &["commit", "-q", "-m", "one"]).await;
        git(&a, &["push", "-q", "-u", "origin", "main"]).await;
        git(dir.path(), &["clone", "-q", origin.to_str().unwrap(), b.to_str().unwrap()]).await;
        std::fs::write(a.join("f"), "2\n").unwrap();
        git(&a, &["commit", "-q", "-am", "two"]).await;
        git(&a, &["push", "-q"]).await;
        let before = git(&b, &["rev-parse", "HEAD"]).await;

        // A listed nested repo whose `.git` is gone must not pull its parent.
        let child = b.join("child");
        std::fs::create_dir(&child).unwrap();
        assert!(pull_ff_only(&runner, &child, &[]).await.is_err());
        assert_eq!(git(&b, &["rev-parse", "HEAD"]).await, before);

        // merge.autoStash would fast-forward, then leave conflicts behind.
        git(&b, &["config", "merge.autoStash", "true"]).await;
        std::fs::write(b.join("f"), "local\n").unwrap();
        assert!(pull_ff_only(&runner, &b, &[]).await.is_err());
        assert_eq!(git(&b, &["rev-parse", "HEAD"]).await, before);
        assert_eq!(std::fs::read_to_string(b.join("f")).unwrap(), "local\n");
    }
}
