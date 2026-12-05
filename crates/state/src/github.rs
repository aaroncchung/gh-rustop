//! GitHub: account, clone, publish, pull requests and checks (F1, F7, §8).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::{commit, ops, refs};
use gh_rustop_github::{ApiError, CheckState, Conditional, DevicePoll, GitHub, PullRequest};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::{keychain, launch, url};
use gh_rustop_store::RepoId;

use crate::controller::{Engine, other};
use crate::model::*;
use crate::{Action, PublishOptions};

const ENDPOINT: &str = "github.com";
const RELEASE_REPO: &str = match option_env!("GH_RUSTOP_RELEASE_REPO") {
    Some(r) => r,
    None => "aaroncchung/gh-rustop",
};

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedAccount {
    endpoint: String,
    login: String,
}

fn account_key(login: &str) -> String {
    format!("{ENDPOINT}|{login}")
}

impl Engine {
    pub fn api_error(&mut self, title: &str, e: &ApiError) {
        match e {
            ApiError::Unauthorized => self.error_text(title, "Your GitHub sign-in has expired or was revoked.", Some(ErrorFix::SignInAgain)),
            ApiError::SsoRequired { url } => self.error_text(
                title,
                "This organisation uses SAML single sign-on. Authorise gh-rustop for it, then try again.",
                Some(ErrorFix::OpenUrl(url.clone())),
            ),
            ApiError::RateLimited { .. } => self.toast("GitHub's API rate limit was reached. gh-rustop will try again later."),
            other => self.error_text(title, &other.to_string(), None),
        }
    }

    // ----------------------------------------------------------- account

    pub fn restore_account(&mut self) {
        let Some(saved) = self.store.ui::<SavedAccount>("account").ok().flatten() else { return };
        self.spawn_blocking(
            move || keychain::load_token(&account_key(&saved.login)).map(|t| (saved.login, t)),
            |e, found| {
                let Some((_login, token)) = found else { return };
                e.set_token(Some(token));
                let gh = e.github.clone();
                e.spawn(async move { gh.user().await }, |e, r| match r {
                    Ok(u) => e.state.account.user = Some(u),
                    Err(ApiError::Unauthorized) => {
                        e.set_token(None);
                        e.notice("Your GitHub sign-in has expired. Sign in again to use GitHub features.", vec![]);
                    }
                    Err(err) => tracing::info!(error = %err, "couldn't refresh the GitHub user"),
                });
            },
        );
    }

    fn set_token(&mut self, token: Option<String>) {
        self.github = GitHub::new(token.clone());
        self.token = token;
    }

    pub fn sign_in_with_token(&mut self, token: String) {
        let token = token.trim().to_string();
        if token.is_empty() {
            return;
        }
        self.state.account.signing_in = true;
        self.state.account.error = None;
        let gh = GitHub::new(Some(token.clone()));
        self.spawn(async move { gh.user().await.map(|u| (u, token)) }, |e, r| {
            e.state.account.signing_in = false;
            match r {
                Ok((user, token)) => e.finish_sign_in(user, token),
                Err(ApiError::Unauthorized) => e.state.account.error = Some("GitHub didn't accept that token.".into()),
                Err(err) => e.state.account.error = Some(err.to_string()),
            }
        });
    }

    fn finish_sign_in(&mut self, user: gh_rustop_github::User, token: String) {
        let key = account_key(&user.login);
        let memory_only = keychain::store_kind() == keychain::StoreKind::MemoryOnly || keychain::save_token(&key, &token).is_err();
        if memory_only {
            self.notice(
                "No keyring (Secret Service) is available, so your GitHub sign-in is kept in memory for this session only. It's never written to disk.",
                vec![],
            );
        } else {
            let _ = self.store.set_ui("account", &SavedAccount { endpoint: ENDPOINT.into(), login: user.login.clone() });
        }
        self.state.account.memory_only = memory_only;
        self.state.account.user = Some(user);
        self.state.account.device_code = None;
        self.state.errors.retain(|e| e.fix != Some(ErrorFix::SignInAgain));
        self.set_token(Some(token));
        self.refresh_pull_requests(false);
        self.check_protected_branch();
    }

    pub fn start_device_flow(&mut self) {
        let Some(client_id) = gh_rustop_github::oauth_client_id() else {
            self.state.account.error = Some(
                "This build has no GitHub OAuth app configured (GH_RUSTOP_OAUTH_CLIENT_ID is unset). Sign in with a personal access token instead, or set GH_RUSTOP_OAUTH_CLIENT_ID."
                    .into(),
            );
            return;
        };
        self.cancel_device_flow();
        self.state.account.signing_in = true;
        self.state.account.error = None;
        let gh = GitHub::new(None);
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            let send = |f: Box<dyn FnOnce(&mut Engine) + Send>| {
                let _ = tx.send(crate::controller::Msg::Apply(f));
            };
            let code = match gh.device_flow_start(&client_id).await {
                Ok(c) => c,
                Err(err) => {
                    let msg = err.to_string();
                    send(Box::new(move |e| {
                        e.state.account.signing_in = false;
                        e.state.account.error = Some(msg);
                    }));
                    return;
                }
            };
            let uri = code.verification_uri.clone();
            let c2 = code.clone();
            send(Box::new(move |e| {
                e.state.account.device_code = Some(c2);
            }));
            let open_uri = uri.clone();
            if let Ok(Err(err)) = tokio::task::spawn_blocking(move || launch::open_url(&open_uri)).await {
                tracing::warn!(error = %err, "couldn't open browser for GitHub device sign-in");
                let msg = format!("Couldn't open your browser automatically ({err}). Open {uri} manually and enter the code below.");
                send(Box::new(move |e| {
                    e.state.account.error = Some(msg);
                }));
            }
            let mut interval = code.interval.max(5);
            let deadline = Instant::now() + Duration::from_secs(code.expires_in);
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_secs(interval)).await;
                match gh.device_flow_poll(&client_id, &code.device_code).await {
                    Ok(DevicePoll::Pending) => {}
                    Ok(DevicePoll::SlowDown(n)) => interval = n.max(interval + 5),
                    Ok(DevicePoll::Token(t)) => {
                        let gh2 = GitHub::new(Some(t.clone()));
                        let user = gh2.user().await;
                        send(Box::new(move |e| {
                            e.state.account.signing_in = false;
                            match user {
                                Ok(u) => e.finish_sign_in(u, t),
                                Err(err) => {
                                    e.state.account.device_code = None;
                                    e.state.account.error = Some(err.to_string());
                                }
                            }
                        }));
                        return;
                    }
                    Ok(DevicePoll::Denied) => {
                        send(Box::new(|e| {
                            e.state.account.signing_in = false;
                            e.state.account.device_code = None;
                            e.state.account.error = Some("Sign-in was cancelled on GitHub.".into());
                        }));
                        return;
                    }
                    Ok(DevicePoll::Error(msg)) => {
                        send(Box::new(move |e| {
                            e.state.account.signing_in = false;
                            e.state.account.device_code = None;
                            e.state.account.error = Some(msg);
                        }));
                        return;
                    }
                    Ok(DevicePoll::Expired) => break,
                    Err(ApiError::Network(_)) => {}
                    Err(err) => {
                        let msg = err.to_string();
                        send(Box::new(move |e| {
                            e.state.account.signing_in = false;
                            e.state.account.device_code = None;
                            e.state.account.error = Some(msg);
                        }));
                        return;
                    }
                }
            }
            send(Box::new(|e| {
                e.state.account.signing_in = false;
                e.state.account.device_code = None;
                e.state.account.error = Some("The code expired. Start again.".into());
            }));
        });
        self.device_task = Some(task.abort_handle());
    }

    pub fn cancel_device_flow(&mut self) {
        if let Some(t) = self.device_task.take() {
            t.abort();
        }
        self.state.account.device_code = None;
        self.state.account.signing_in = false;
    }

    pub fn sign_out(&mut self) {
        if let Some(u) = self.state.account.user.take() {
            let key = account_key(&u.login);
            tokio::task::spawn_blocking(move || {
                let _ = keychain::delete_token(&key);
            });
        }
        let _ = self.store.set_ui::<Option<SavedAccount>>("account", &None);
        self.set_token(None);
        self.state.account = Account::default();
        if let Some(r) = self.repo_mut() {
            r.prs = PrState::default();
            r.protected_branch = None;
        }
    }

    pub fn load_github_repos(&mut self) {
        if self.token.is_none() {
            return;
        }
        self.state.account.repos_loading = true;
        let gh = self.github.clone();
        self.spawn(async move { gh.repositories().await }, |e, r| {
            e.state.account.repos_loading = false;
            match r {
                Ok(v) => e.state.account.repos = Arc::new(v),
                Err(err) => e.api_error("Couldn't load your repositories", &err),
            }
        });
    }

    // -------------------------------------------------------------- clone

    /// Opens the Clone dialog. Never clones without the user confirming (§9.1).
    pub fn open_clone_dialog(&mut self, url: String, followup: Option<url::OpenRepoRequest>) {
        let dest = self.default_clone_dest(&url);
        self.state.clone = Some(CloneState { url, dest, running: false, progress: None, error: None, followup });
    }

    pub fn default_clone_dest(&self, u: &str) -> PathBuf {
        let base = self.state.settings.git.clone_folder.clone().unwrap_or_else(default_clone_folder);
        let name = url::owner_repo_of(u)
            .map(|(_, r)| r)
            .or_else(|| u.trim_end_matches('/').rsplit(['/', ':']).next().map(|s| s.trim_end_matches(".git").to_string()))
            .filter(|n| !n.is_empty() && n != "." && n != "..")
            .unwrap_or_else(|| "repository".into());
        base.join(name)
    }

    pub fn start_clone(&mut self, u: String, dest: PathBuf) {
        let u = u.trim().to_string();
        let followup = self.state.clone.as_ref().and_then(|c| c.followup.clone());
        // Accept owner/repo shorthand and github.com web URLs.
        let clone_url = if let Ok(req) = url::parse_github_web_url(&u) {
            req.clone_url()
        } else if !u.contains(':') && u.split('/').count() == 2 {
            format!("https://github.com/{u}.git")
        } else {
            u.clone()
        };
        if dest.exists() && std::fs::read_dir(&dest).map(|mut d| d.next().is_some()).unwrap_or(true) {
            if let Some(c) = self.state.clone.as_mut() {
                c.error = Some(format!("{} already exists and isn't empty.", dest.display()));
            }
            return;
        }
        let st = self.state.clone.get_or_insert_with(|| CloneState {
            url: u.clone(),
            dest: dest.clone(),
            running: false,
            progress: None,
            error: None,
            followup: followup.clone(),
        });
        st.running = true;
        st.error = None;
        st.dest = dest.clone();
        let (runner, guard) = self.helper_runner(HelperPermissions { credential: true, askpass: true, editor: false });
        let net = self.network_config();
        let tx = self.tx.clone();
        let progress: gh_rustop_git::runner::ProgressFn = Arc::new(move |p| {
            let _ = tx.send(crate::controller::Msg::Apply(Box::new(move |e: &mut Engine| {
                if let Some(c) = e.state.clone.as_mut() {
                    c.progress = Some(p);
                }
            })));
        });
        let gh = self.github.clone();
        let signed_in = self.token.is_some();
        let d2 = dest.clone();
        let cu = clone_url.clone();
        self.spawn(
            async move {
                let cfg: Vec<(&str, &str)> = net.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let r = ops::clone(&runner, &cu, &d2, Some(progress), &cfg).await;
                drop(guard);
                r?;
                let _ = ops::write_commit_graph(&runner, &d2).await;
                // Is it a fork? Offer to add the parent as `upstream` (F1).
                let mut parent = None;
                if signed_in {
                    if let Some((o, n)) = url::owner_repo_of(&cu) {
                        if let Ok(repo) = gh.repository(&o, &n).await {
                            parent = repo
                                .parent
                                .map(|p| if cu.starts_with("git@") || cu.starts_with("ssh://") { p.ssh_url } else { p.clone_url })
                                .filter(|u| url::valid_github_clone_url(u));
                        }
                    }
                }
                Ok::<_, GitError>(parent)
            },
            move |e, r| match r {
                Ok(parent) => {
                    e.state.clone = None;
                    e.add_local_repo_then(dest, true, move |e, id| {
                        if let Some(p) = parent {
                            e.set_prompt(Prompt::AddUpstream { repo_id: id, url: p }, Some(id));
                        }
                        if let Some(f) = followup {
                            e.run_followup(id, f);
                        }
                    });
                }
                Err(err) => {
                    if let Some(c) = e.state.clone.as_mut() {
                        c.running = false;
                        c.progress = None;
                        c.error = Some(gh_rustop_platform::redact::redact(&err.message));
                    }
                }
            },
        );
    }

    pub fn add_upstream_remote(&mut self, repo_id: RepoId, u: String) {
        if !self.is_current(repo_id) {
            return;
        }
        self.clear_prompt_if(|p| matches!(p, Prompt::AddUpstream { repo_id: id, .. } if *id == repo_id));
        if !url::valid_github_clone_url(&u) {
            self.error_text("Couldn't add the upstream remote", "GitHub returned an invalid upstream clone URL.", None);
            return;
        }
        let net = self.network_config();
        self.run_op(
            "Adding upstream",
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                ops::add_remote(&ctx.runner, ctx.wd(), "upstream", &u).await?;
                ops::fetch(&ctx.runner, ctx.wd(), Some("upstream"), None, &net).await
            },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.refresh_pull_requests(true);
                    }
                }
                Err(err) => e.network_error(repo_id, "Couldn't add the upstream remote", &err),
            },
        );
    }

    // ------------------------------------------------------------ publish

    pub fn publish_repo(&mut self, o: PublishOptions) {
        let Some(r) = self.repo() else { return };
        if self.token.is_none() {
            self.error_text("Couldn't publish", "Sign in to GitHub first.", Some(ErrorFix::SignInAgain));
            return;
        }
        if r.remotes.iter().any(|x| x.name == "origin") {
            self.error_text("Couldn't publish", "This repository already has an origin remote.", None);
            return;
        }
        let gh = self.github.clone();
        let net = self.network_config();
        self.run_op(
            "Publishing repository",
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                // A newly opened repository may still be loading its first refs snapshot.
                if refs::remotes(&ctx.paths)?.iter().any(|r| r.name == "origin") {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, "This repository already has an origin remote."));
                }
                let head = refs::head(&ctx.paths)?;
                let repo = match gh.create_repository(&o.name, o.private, o.org.as_deref(), &o.description).await {
                    Ok(r) => r,
                    Err(e) => return Err(GitError::new(GitErrorKind::Other, e.to_string())),
                };
                if !url::valid_github_clone_url(&repo.clone_url) {
                    return Err(GitError::new(GitErrorKind::InvalidArgument, "GitHub returned an invalid clone URL for the new repository."));
                }
                ops::add_remote(&ctx.runner, ctx.wd(), "origin", &repo.clone_url).await?;
                // If the push fails the repo and remote stay; Push retries (F1).
                if let Some(b) = head.branch().filter(|_| !head.is_unborn()) {
                    let opts = ops::PushOptions { set_upstream: true, ..Default::default() };
                    ops::push(&ctx.runner, ctx.wd(), "origin", b, b, &opts, None, &net).await?;
                }
                Ok(repo.html_url)
            },
            |e, repo_id, r| match r {
                Ok(u) => e.toast(format!("Published to {u}")),
                Err(err) => e.network_error(repo_id, "Couldn't publish the repository", &err),
            },
        );
    }

    // ------------------------------------------------------- pull requests

    /// Which GitHub repo PRs belong to (F7): the parent via `upstream` if
    /// it exists, else `origin`.
    fn pr_base(&self) -> Option<(String, String, String)> {
        let r = self.repo()?;
        let pick = |name: &str| {
            r.remotes.iter().find(|x| x.name == name).and_then(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of).map(|(o, n)| (o, n, x.name.clone())))
        };
        pick("upstream")
            .or_else(|| pick("origin"))
            .or_else(|| r.remotes.iter().find_map(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of).map(|(o, n)| (o, n, x.name.clone()))))
    }

    pub fn refresh_pull_requests(&mut self, user: bool) {
        if self.token.is_none() || !self.state.focused && !user {
            return;
        }
        let Some((owner, name, remote)) = self.pr_base() else { return };
        let Some(r) = self.repo_mut() else { return };
        if r.prs.loading {
            return;
        }
        r.prs.loading = true;
        r.prs.base_repo = Some((owner.clone(), name.clone()));
        r.prs.base_remote = Some(remote);
        let id = r.id;
        self.last_pr_refresh = Some(Instant::now());
        let gh = self.github.clone();
        self.spawn(async move { gh.pull_requests(&owner, &name).await }, move |e, res| {
            let Some(r) = e.repo_mut().filter(|r| r.id == id) else { return };
            r.prs.loading = false;
            match res {
                Ok(list) => {
                    r.prs.list = Arc::new(list);
                    r.prs.fetched_at = Some(Instant::now());
                    r.prs.error = None;
                }
                Err(ApiError::RateLimited { .. }) => {
                    r.prs.error = Some("GitHub's API rate limit was reached. Trying again later.".into());
                }
                Err(err) => {
                    r.prs.error = Some(err.to_string());
                    if matches!(err, ApiError::Unauthorized | ApiError::SsoRequired { .. }) {
                        e.api_error("Couldn't load pull requests", &err);
                    }
                }
            }
        });
    }

    /// Check out a PR (F7): same-repo PRs track `<base remote>/<head>`;
    /// fork PRs get a `gh-rustop-fork-<owner>` remote and `pr/<n>`;
    /// deleted forks fetch `refs/pull/<n>/head`.
    pub fn checkout_pr(&mut self, number: u64, name_override: Option<String>) {
        let title = "Couldn't check out the pull request";
        let Some(r) = self.repo() else { return };
        let Some(pr) = r.prs.list.iter().find(|p| p.number == number).cloned() else {
            self.error_text(title, &format!("Pull request #{number} wasn't found. Refresh the list and try again."), None);
            return;
        };
        if !url::valid_branch_name(&pr.head_ref) {
            self.error_text(title, "GitHub returned an invalid branch name for the pull request.", None);
            return;
        }
        let Some(base_remote) = r.prs.base_remote.clone() else { return };
        let base_url = r.remotes.iter().find(|x| x.name == base_remote).and_then(|x| x.fetch_url.clone()).unwrap_or_default();
        let ssh = base_url.starts_with("git@") || base_url.starts_with("ssh://");
        let fork = if pr.is_cross_repository && pr.head_repo.is_some() {
            let Some(owner) = pr.head_owner.as_deref().filter(|o| url::valid_name_component(o)) else {
                self.error_text(title, "GitHub returned an invalid repository owner for the fork.", None);
                return;
            };
            let fork_url = if ssh { &pr.head_repo_ssh_url } else { &pr.head_repo_clone_url };
            let Some(fork_url) = fork_url else {
                self.error_text(title, "The fork's URL is unknown.", None);
                return;
            };
            if !url::valid_github_clone_url(fork_url) {
                self.error_text(title, "GitHub returned an invalid clone URL for the fork.", None);
                return;
            }
            let fork_url = if !ssh && !fork_url.ends_with(".git") { format!("{fork_url}.git") } else { fork_url.clone() };
            Some((format!("gh-rustop-fork-{owner}"), fork_url))
        } else {
            None
        };
        let local = name_override.clone().unwrap_or_else(|| if pr.is_cross_repository { format!("pr/{number}") } else { pr.head_ref.clone() });
        // Name clash: exists and tracks something else → ask (F7).
        let expected_upstream = if pr.is_cross_repository {
            fork.as_ref().map(|(remote, _)| format!("refs/remotes/{remote}/{}", pr.head_ref))
        } else {
            Some(format!("refs/remotes/{base_remote}/{}", pr.head_ref))
        };
        if let Some(existing) = r.branches.iter().find(|b| !b.is_remote && b.name == local) {
            if existing.upstream.is_some() && existing.upstream != expected_upstream && name_override.is_none() {
                self.set_prompt(Prompt::PrBranchName { number, suggestion: format!("{local}-2") }, Some(r.id));
                return;
            }
            if r.current_branch() != Some(local.as_str()) {
                self.switch_to(SwitchTarget::Branch(local), None);
            }
            return;
        }
        if r.status.files.iter().any(|f| f.kind != gh_rustop_git::status::ChangeKind::IndexOnly) && !self.confirmed {
            // Make sure the fetch happens first; switching then asks about changes.
        }
        let net = self.network_config();
        let store = self.store.clone();
        let local2 = local.clone();
        self.run_op(
            &format!("Fetching pull request #{number}"),
            HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                let wd = ctx.wd().to_path_buf();
                let target = match (pr.is_cross_repository, fork) {
                    (false, _) => {
                        ops::fetch_refspec(&ctx.runner, &wd, &base_remote, &format!("+refs/heads/{0}:refs/remotes/{base_remote}/{0}", pr.head_ref), &net)
                            .await?;
                        SwitchTarget::Track(local2, format!("refs/remotes/{base_remote}/{}", pr.head_ref))
                    }
                    (true, Some((remote, fork_url))) => {
                        let remotes = refs::remotes(&ctx.paths).unwrap_or_default();
                        if !remotes.iter().any(|r| r.name == remote) {
                            ops::add_remote(&ctx.runner, &wd, &remote, &fork_url).await?;
                        }
                        let _ = store.touch_fork_remote(ctx.repo_id, &remote);
                        ops::fetch_refspec(&ctx.runner, &wd, &remote, &format!("+refs/heads/{0}:refs/remotes/{remote}/{0}", pr.head_ref), &net).await?;
                        SwitchTarget::Track(local2, format!("refs/remotes/{remote}/{}", pr.head_ref))
                    }
                    (true, None) => {
                        // Deleted fork: read-only from refs/pull/<n>/head, no upstream.
                        // Never force over an existing local branch (R-13).
                        crate::links::fetch_pull_head_into(&ctx, &base_remote, number, &local2, &net).await?;
                        SwitchTarget::Branch(local2)
                    }
                };
                // What was fetched, so a background checkout can check the
                // ref still points there (R-157).
                let fetched_ref = match &target {
                    SwitchTarget::Track(_, remote_ref) => remote_ref.clone(),
                    SwitchTarget::Branch(b) => format!("refs/heads/{b}"),
                    _ => String::new(),
                };
                let fetched = commit::rev_parse_opt(&ctx.runner, &wd, &format!("{fetched_ref}^{{commit}}")).await?;
                Ok((target, fetched, ctx.paths.clone()))
            },
            move |e, repo_id, r| match r {
                Ok((target, fetched, paths)) => {
                    if e.is_current(repo_id) {
                        e.switch_to(target, None);
                    } else if e.state.repo_entry(repo_id).is_none() {
                        // R-157: removed from the list while fetching.
                        tracing::info!(repo_id, "dropped a pull request checkout for a removed repo");
                    } else {
                        // R-157: the user switched repos meanwhile. Finish on
                        // this repo, never the one selected now.
                        e.switch_unselected_repo(repo_id, paths, target, fetched, number);
                    }
                }
                Err(err) => e.network_error(repo_id, title, &err),
            },
        );
    }

    /// Checks out a fetched pull request's branch in `repo_id`, a repo that
    /// isn't selected any more (R-157). Only when its working tree has no
    /// uncommitted changes and nothing is in progress, since nobody is there
    /// to answer the usual questions; otherwise it says where the branch is.
    ///
    /// Only while the fetched ref still points at `fetched`, and never over
    /// an ignored file in the way (`--no-overwrite-ignore`).
    pub(crate) fn switch_unselected_repo(
        &mut self,
        repo_id: RepoId,
        paths: gh_rustop_git::RepoPaths,
        target: SwitchTarget,
        fetched: Option<String>,
        number: u64,
    ) {
        let (SwitchTarget::Branch(local) | SwitchTarget::Track(local, _)) = &target else { return };
        let local = local.clone();
        let name = self.state.repo_entry(repo_id).map(|r| r.record.name.clone()).unwrap_or_else(|| "the other repository".into());
        let ctx = crate::controller::OpCtx { runner: self.runner.clone(), paths, store: self.store.clone(), repo_id, exe: self.exe.clone() };
        let key = crate::controller::QueueKey::Repo(ctx.paths.common_dir.clone());
        self.repo_common_dirs.insert(repo_id, ctx.paths.common_dir.clone());
        self.enqueue_write(
            key,
            Some(repo_id),
            Some(&format!("Checking out pull request #{number}")),
            async move {
                let wd = ctx.wd();
                let unmerged = !ctx.runner.cmd(wd).args(["ls-files", "-u", "-z"]).run().await?.stdout.is_empty();
                let saved: Option<gh_rustop_git::conflict::OperationKind> = ctx.store.operation(repo_id).ok().flatten();
                if gh_rustop_git::conflict::detect_operation(&ctx.paths, unmerged, saved.as_ref()).is_some() {
                    return Ok(false);
                }
                let dirty = !ctx.runner.cmd(wd).args(["status", "--porcelain", "-z", "--untracked-files=no", "--ignore-submodules=none"]).run().await?.stdout.is_empty();
                if dirty {
                    return Ok(false);
                }
                let (refname, track) = match &target {
                    SwitchTarget::Track(local, remote_ref) => (remote_ref.clone(), Some((local.as_str(), remote_ref.as_str()))),
                    SwitchTarget::Branch(b) => (format!("refs/heads/{b}"), None),
                    _ => return Ok(false),
                };
                let now = commit::rev_parse_opt(&ctx.runner, wd, &format!("{refname}^{{commit}}")).await?;
                if fetched.is_none() || now != fetched {
                    return Err(GitError::new(
                        GitErrorKind::HeadMoved,
                        format!("{} changed after it was fetched, so it wasn't checked out.", refname.trim_start_matches("refs/heads/").trim_start_matches("refs/remotes/")),
                    ));
                }
                match track {
                    Some((local, remote_ref)) => ops::checkout_keep_ignored(&ctx.runner, wd, local, Some(remote_ref)).await?,
                    None => ops::checkout_keep_ignored(&ctx.runner, wd, refname.trim_start_matches("refs/heads/"), None).await?,
                }
                Ok::<_, GitError>(true)
            },
            move |e, r| match r {
                Ok(true) => e.toast(format!("Checked out pull request #{number} in {name}")),
                Ok(false) => e.notice(
                    format!("Pull request #{number} was fetched into {local} in {name}, but not checked out because that repository has uncommitted changes or an operation in progress."),
                    vec![],
                ),
                Err(err) => e.repo_error(repo_id, "Couldn't check out the pull request", &err),
            },
        );
    }

    pub fn rerun_failed_checks(&mut self, number: u64) {
        let Some(r) = self.repo() else { return };
        let Some(pr) = r.prs.list.iter().find(|p| p.number == number).cloned() else { return };
        let Some((owner, name)) = r.prs.base_repo.clone() else { return };
        let id = r.id;
        let gh = self.github.clone();
        self.spawn(
            async move {
                let mut runs = Vec::new();
                let mut suites = Vec::new();
                for c in pr.checks.iter().filter(|c| matches!(c.state, CheckState::Failure | CheckState::Error)) {
                    match (c.workflow_run_id, c.check_suite_id) {
                        (Some(run), _) if !runs.contains(&run) => runs.push(run),
                        (None, Some(s)) if !suites.contains(&s) => suites.push(s),
                        _ => {}
                    }
                }
                let mut denied = Vec::new();
                let mut err = None;
                for run in runs {
                    if let Err(e) = gh.rerun_failed_jobs(&owner, &name, run).await {
                        err = Some(e);
                    }
                }
                for s in suites {
                    match gh.rerequest_check_suite(&owner, &name, s).await {
                        Ok(()) => {}
                        Err(ApiError::Forbidden(_) | ApiError::NotFound) => denied.push(s),
                        Err(e) => err = Some(e),
                    }
                }
                (denied, err)
            },
            move |e, (denied, err)| {
                if let Some(r) = e.repo_mut().filter(|r| r.id == id) {
                    r.prs.rerun_denied.extend(denied);
                }
                match err {
                    Some(err) => e.api_error("Couldn't re-run the checks", &err),
                    None => e.toast("Re-running failed checks"),
                }
                if e.is_current(id) {
                    e.refresh_pull_requests(true);
                }
            },
        );
    }

    /// Opens GitHub's compare page, publishing the branch first (F7).
    pub fn create_pull_request(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else { return };
        if info.upstream.is_none() {
            self.publish_branch(Some(Action::CreatePullRequest));
            return;
        }
        let Some((owner, name, base_remote)) = self.pr_base() else {
            self.error_text("Couldn't create a pull request", "This repository isn't on GitHub.", None);
            return;
        };
        let up_remote = info.upstream_remote.clone().unwrap_or_default();
        let head_owner = if up_remote != base_remote {
            r.remotes.iter().find(|x| x.name == up_remote).and_then(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of)).map(|(o, _)| o)
        } else {
            None
        };
        // Base: the base remote's default branch.
        let head_file = r.paths.common_dir.join("refs/remotes").join(&base_remote).join("HEAD");
        let base = std::fs::read_to_string(head_file)
            .ok()
            .and_then(|s| s.trim().strip_prefix(&format!("ref: refs/remotes/{base_remote}/")).map(String::from))
            .unwrap_or_else(|| "main".into());
        let head = info.upstream_branch.clone().unwrap_or(info.name.clone());
        let u = url::compare_url(&owner, &name, &base, head_owner.as_deref(), &head);
        if let Err(err) = launch::open_url(&u) {
            self.error_text("Couldn't open the browser", &err.to_string(), None);
        }
    }

    /// F2: warn before committing to a protected branch.
    pub fn check_protected_branch(&mut self) {
        if self.token.is_none() {
            return;
        }
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else { return };
        let Some(remote) = info.upstream_remote.clone() else { return };
        let Some((o, n)) = r.remotes.iter().find(|x| x.name == remote).and_then(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of)) else { return };
        let branch = info.upstream_branch.clone().unwrap_or(info.name.clone());
        let id = r.id;
        let local = info.name.clone();
        let gh = self.github.clone();
        self.spawn(async move { gh.is_branch_protected(&o, &n, &branch).await }, move |e, res| {
            if let Some(r) = e.repo_mut().filter(|r| r.id == id && r.current_branch() == Some(local.as_str())) {
                r.protected_branch = res.ok();
            }
        });
    }

    // ------------------------------------------------------------ updates

    /// §11.3: at most once a day, with an ETag; off on apt installs.
    pub fn check_updates(&mut self, user: bool) {
        if !self.state.settings.advanced.check_for_updates && !user {
            return;
        }
        if cfg!(target_os = "linux") && std::path::Path::new("/etc/apt/sources.list.d/gh-rustop.sources").exists() {
            return;
        }
        let store = self.store.clone();
        let cached = store.cache_get("latest_release").ok().flatten();
        if !user {
            if let Some((_, _, at)) = &cached {
                if crate::controller::now() - at < 86400 {
                    if let Some((json, _, _)) = &cached {
                        self.apply_release(json);
                    }
                    return;
                }
            }
        }
        let etag = cached.as_ref().and_then(|c| c.1.clone());
        let gh = GitHub::new(None);
        let (owner, repo) = RELEASE_REPO.split_once('/').unwrap_or(("", ""));
        let (owner, repo) = (owner.to_string(), repo.to_string());
        self.spawn(
            async move {
                match gh.latest_release(&owner, &repo, etag.as_deref()).await {
                    Ok(Conditional::Fresh { value, etag }) => {
                        let json = serde_json::to_string(&value).map_err(other)?;
                        let _ = store.cache_put("latest_release", &json, etag.as_deref());
                        Ok(Some(json))
                    }
                    Ok(Conditional::NotModified) => {
                        let json = cached.map(|c| c.0);
                        if let Some(j) = &json {
                            let _ = store.cache_put("latest_release", j, etag.as_deref());
                        }
                        Ok(json)
                    }
                    Err(e) => Err(other(e)),
                }
            },
            move |e, r: Result<Option<String>, GitError>| match r {
                Ok(Some(json)) => {
                    e.apply_release(&json);
                    if user && e.state.update_available.is_none() {
                        e.toast("gh-rustop is up to date");
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    if user {
                        e.error("Couldn't check for updates", &err)
                    }
                }
            },
        );
    }

    fn apply_release(&mut self, json: &str) {
        let Ok(rel) = serde_json::from_str::<gh_rustop_github::Release>(json) else { return };
        let latest = rel.tag_name.trim_start_matches('v');
        if version_newer(latest, env!("CARGO_PKG_VERSION")) {
            self.state.update_available = Some((latest.to_string(), rel.html_url));
        }
    }
}

fn default_clone_folder() -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default();
    let docs = home.join("Documents");
    if docs.is_dir() { docs.join("GitHub") } else { home.join("GitHub") }
}

pub fn version_newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> { s.split(['.', '-']).take(3).map(|x| x.parse().unwrap_or(0)).collect() };
    parse(a) > parse(b)
}

#[allow(dead_code)]
fn pr_matches(pr: &PullRequest, branch: &str) -> bool {
    pr.head_ref == branch
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions() {
        assert!(super::version_newer("0.2.0", "0.1.9"));
        assert!(!super::version_newer("0.1.0", "0.1.0"));
        assert!(super::version_newer("1.0.0", "0.9.12"));
    }
}
