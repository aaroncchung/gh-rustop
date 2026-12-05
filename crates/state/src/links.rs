//! "Open in Desktop" links, `gh-rustop open`, and the URL scheme (§7).
//!
//! A web link can never choose a local folder: local paths are accepted
//! only from the command line (`open <path>`), and a link only selects a
//! repo that's already in the list or that the user confirms adding.

use std::path::{Path, PathBuf};

use gh_rustop_platform::scheme::{self, SchemeOwner};
use gh_rustop_platform::url::{self, OpenRepoRequest};
use gh_rustop_store::RepoId;

use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::{commit, ops};

use crate::Action;
use crate::changes::with_backup;
use crate::controller::{Engine, OpCtx};
use crate::model::*;

/// Fetches `refs/pull/<n>/head` and points `refs/heads/<local>` at it
/// without ever losing local commits (R-13): a missing branch is created,
/// a branch behind the PR is fast-forwarded under a backup, and a branch
/// with commits that aren't in the PR is left alone with an error.
///
/// The fetch goes into a private temporary ref with `--refmap=` (see
/// [`ops::fetch_ref_isolated`]), so a configured mapping like
/// `+refs/pull/*/head:refs/heads/pr/*` can't overwrite `pr/<n>` before
/// these checks, and `FETCH_HEAD` races don't matter.
pub(crate) async fn fetch_pull_head_into(ctx: &OpCtx, remote: &str, n: u64, local: &str, net: &[(String, String)]) -> Result<(), GitError> {
    let wd = ctx.wd();
    let Some(f) = ops::fetch_ref_isolated(&ctx.runner, wd, remote, &format!("refs/pull/{n}/head"), &format!("pr-fetch-{n}"), net).await? else {
        return Err(GitError::other(format!("Pull request #{n} couldn't be fetched.")));
    };
    let r = point_branch_at_pull_head(ctx, n, local, &f.oid).await;
    let _ = ops::delete_temp_ref(&ctx.runner, wd, &f.refname).await;
    r
}

async fn point_branch_at_pull_head(ctx: &OpCtx, n: u64, local: &str, fetched: &str) -> Result<(), GitError> {
    let wd = ctx.wd();
    let fetched = fetched.to_string();
    let refname = format!("refs/heads/{local}");
    // R-150: before the branch is created or moved. A linked worktree can
    // have `pr/<n>` checked out while it's still unborn; creating the ref
    // would give that worktree a HEAD its index knows nothing about.
    if let Some(wt) = ops::checked_out_elsewhere(&ctx.runner, wd, &refname).await? {
        return Err(GitError::new(
            GitErrorKind::InvalidArgument,
            format!("{local} is checked out in another worktree ({}), so it wasn't updated.", wt.display()),
        ));
    }
    let is_current = commit::head_symref(&ctx.runner, wd).await?.as_deref() == Some(refname.as_str());
    let Some(cur) = commit::rev_parse_opt(&ctx.runner, wd, &refname).await? else {
        // The same in this worktree: HEAD names the unborn branch, so
        // creating it would show every file as a staged deletion.
        if is_current {
            return Err(GitError::new(
                GitErrorKind::InvalidArgument,
                format!(
                    "{local} is checked out here but has no commits yet, so it wasn't created. Switch to another branch, then open pull request #{n} again."
                ),
            ));
        }
        return ops::update_refs(&ctx.runner, wd, &[ops::RefUpdate { name: refname, new: Some(fetched), old: None }]).await;
    };
    if cur == fetched {
        return Ok(());
    }
    let ff = ctx.runner.cmd(wd).args(["merge-base", "--is-ancestor", &cur, &fetched]).ok_codes(&[0, 1]).run().await?.exit_code == 0;
    if !ff {
        return Err(GitError::new(
            GitErrorKind::InvalidArgument,
            format!(
                "{local} has commits that aren't in pull request #{n}, so it wasn't updated. Rename or delete {local} (or push its commits), then open the pull request again."
            ),
        ));
    }
    with_backup(ctx, "Update pull request branch", vec![refname.clone()], || async {
        if is_current {
            ctx.runner.cmd(wd).args(["merge", "--ff-only", "-q", &fetched]).run().await?;
            Ok(())
        } else {
            ops::update_refs(&ctx.runner, wd, &[ops::RefUpdate { name: refname.clone(), new: Some(fetched.clone()), old: Some(cur.clone()) }]).await
        }
    })
    .await?;
    Ok(())
}

/// What to do with launch arguments (also used by tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchIntent {
    None,
    OpenPath(PathBuf),
    OpenRequest(OpenRepoRequest),
    LinksDisabled,
    Invalid(String),
}

/// Decides what argv means (§7.1, §8.3 step 3). An `x-github-client://`
/// argument is only ever parsed as a URL.
pub fn parse_launch(argv: &[String], cwd: &Path, links_enabled: bool) -> LaunchIntent {
    let Some(first) = argv.first() else { return LaunchIntent::None };
    if first.to_ascii_lowercase().starts_with(&format!("{}:", url::SCHEME)) {
        if !links_enabled {
            return LaunchIntent::LinksDisabled;
        }
        return match url::parse_app_url(first) {
            Ok(r) => LaunchIntent::OpenRequest(r),
            Err(e) => LaunchIntent::Invalid(e.to_string()),
        };
    }
    if first == "open" {
        let Some(arg) = argv.get(1) else { return LaunchIntent::Invalid("open needs a path or a GitHub URL".into()) };
        let looks_url = arg.contains("://") || arg.starts_with("github.com/");
        if looks_url {
            return match url::parse_github_web_url(arg) {
                Ok(r) => LaunchIntent::OpenRequest(r),
                Err(e) => LaunchIntent::Invalid(e.to_string()),
            };
        }
        let p = if Path::new(arg).is_absolute() { PathBuf::from(arg) } else { cwd.join(arg) };
        return match std::fs::canonicalize(&p) {
            Ok(c) => LaunchIntent::OpenPath(gh_rustop_git::repo::dunce_canonicalize(&c)),
            Err(_) => LaunchIntent::Invalid(format!("{} doesn't exist", p.display())),
        };
    }
    LaunchIntent::None
}

/// The remote whose GitHub repo is the link's.
fn matching_remote(r: &RepoState, req: &OpenRepoRequest) -> Option<String> {
    r.remotes.iter().find(|x| x.fetch_url.as_deref().and_then(url::normalize_remote).as_deref() == Some(req.key().as_str())).map(|x| x.name.clone())
}

/// How a link's PR `#n` is checked out.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrRoute {
    /// From the loaded PR list, which is the link's repo's.
    List,
    /// `refs/pull/<n>/head` from this remote (the link's repo).
    PullRef(String),
    /// Neither the list nor any remote is the link's repo.
    Unknown,
}

/// R-39: the loaded PR list is used only when it's the link's repo's; a PR
/// number in another repo is another PR.
pub(crate) fn link_pr_route(r: &RepoState, req: &OpenRepoRequest, n: u64) -> PrRoute {
    let link_repo = format!("{}/{}", req.owner, req.repo);
    let list_is_links = r.prs.owner_repo.as_deref().is_some_and(|o| o.eq_ignore_ascii_case(&link_repo));
    if list_is_links && r.prs.list.iter().any(|p| p.number == n) {
        return PrRoute::List;
    }
    matching_remote(r, req).map_or(PrRoute::Unknown, PrRoute::PullRef)
}

impl Engine {
    pub fn handle_launch_args(&mut self, argv: Vec<String>, cwd: PathBuf) {
        match parse_launch(&argv, &cwd, self.state.settings.advanced.handle_links) {
            LaunchIntent::None => {}
            LaunchIntent::OpenPath(p) => self.add_local_repo(p, true),
            LaunchIntent::OpenRequest(r) => self.open_request(r),
            LaunchIntent::LinksDisabled => {
                self.state.links_disabled_notice = true;
            }
            LaunchIntent::Invalid(msg) => {
                tracing::info!(reason = %msg, "rejected a link");
                self.error_text("This link couldn't be opened", &msg, None);
            }
        }
    }

    /// "Open from URL…" (Ctrl+Shift+O).
    pub fn open_link(&mut self, u: String) {
        let r = url::parse_github_web_url(&u).or_else(|_| url::parse_app_url(&u));
        match r {
            Ok(req) => self.open_request(req),
            Err(e) => self.error_text("This link couldn't be opened", &e.to_string(), None),
        }
    }

    /// The `openRepo` flow (§7.1).
    pub fn open_request(&mut self, req: OpenRepoRequest) {
        let key = req.key();
        if let Some(id) = self.state.repos.iter().find(|r| r.record.remote_keys.contains(&key)).map(|r| r.record.id) {
            self.select_repo_then(id, Some(Box::new(move |e, id| e.run_followup(id, req))));
            return;
        }
        // Look in the default clone folder for a matching repo on disk.
        let base = self.default_clone_dest(&req.clone_url()).parent().map(Path::to_path_buf);
        let req2 = req.clone();
        self.spawn_blocking(
            move || base.and_then(|b| find_on_disk(&b, &key)),
            move |e, found| match found {
                Some(path) => e.set_prompt(Prompt::AddFoundRepo { path, request: req2 }, None),
                None => {
                    // Never clone without confirmation: fill in the dialog.
                    e.open_clone_dialog(req2.clone_url(), Some(req2));
                }
            },
        );
    }

    pub fn confirm_add_found_repo(&mut self) {
        if !matches!(self.state.prompt, Some(Prompt::AddFoundRepo { .. })) {
            return;
        }
        let Some((Prompt::AddFoundRepo { path, request }, _)) = self.take_prompt() else { return };
        self.add_local_repo_then(path, true, move |e, id| e.run_followup(id, request));
    }

    /// Runs `pr`/`branch`/`filepath` once the repo is selected and its refs
    /// are loaded.
    pub fn run_followup(&mut self, id: RepoId, req: OpenRepoRequest) {
        if req.pr.is_none() && req.branch.is_none() && req.filepath.is_none() {
            return;
        }
        let Some(r) = self.repo_if(id) else { return };
        if r.branches.is_empty() || !r.status_loaded {
            // Try again shortly while refs and status load in the background.
            let tx = self.tx.clone();
            let open_gen = self.open_gen;
            let attempts = self.followup_attempts.entry(id).or_insert(0);
            *attempts += 1;
            if *attempts > 100 {
                self.followup_attempts.remove(&id);
                return;
            }
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = tx.send(crate::controller::Msg::Apply(Box::new(move |e: &mut Engine| {
                    if e.open_gen == open_gen {
                        e.run_followup(id, req);
                    }
                })));
            });
            return;
        }
        self.followup_attempts.remove(&id);
        let r = self.repo().unwrap();
        let matched_remote = matching_remote(r, &req);
        let pr_route = req.pr.map(|n| (n, link_pr_route(r, &req, n)));
        let local_branch = req.branch.as_ref().is_some_and(|b| r.branches.iter().any(|x| !x.is_remote && &x.name == b));
        // R-105: the file waits for the checkout and opens only if it worked.
        // Each link gets its own id, so an earlier link's checkout finishing
        // later never opens this one's file.
        let link = req.filepath.is_some().then(|| self.id());
        self.pending_link_file = req.filepath.clone().zip(link).map(|(fp, link)| (link, id, fp));
        let start = self.with_link(link, |e| {
            if let Some((n, route)) = pr_route {
                match route {
                    PrRoute::List => e.checkout_pr(n, None),
                    PrRoute::PullRef(remote) => e.checkout_pull_ref(n, remote),
                    PrRoute::Unknown => CheckoutStart::Refused,
                }
            } else if let Some(b) = &req.branch {
                if local_branch {
                    e.switch_to(SwitchTarget::Branch(b.clone()), None)
                } else if let Some(remote) = matched_remote {
                    e.fetch_and_track(remote, b.clone())
                } else {
                    CheckoutStart::Refused
                }
            } else {
                CheckoutStart::AlreadyOn
            }
        });
        self.after_link_switch_started(id, link, start);
    }

    /// Runs `f` on behalf of `link` (R-105): checkouts it starts belong to
    /// that link, while it's still the one waiting.
    pub(crate) fn with_link<T>(&mut self, link: Option<u64>, f: impl FnOnce(&mut Self) -> T) -> T {
        let prev = std::mem::replace(&mut self.link_ctx, link);
        let out = f(self);
        self.link_ctx = prev;
        out
    }

    /// The link a checkout started now in `repo_id` belongs to: the one
    /// being followed, if its file is still waiting.
    pub(crate) fn current_link(&self, repo_id: RepoId) -> Option<u64> {
        self.link_ctx.filter(|link| self.pending_link_file.as_ref().is_some_and(|(t, id, _)| t == link && *id == repo_id))
    }

    /// A link's checkout either already finished or never will: open its
    /// file now or forget it (R-105). `Queued` waits for the switch.
    pub(crate) fn after_link_switch_started(&mut self, repo_id: RepoId, link: Option<u64>, start: CheckoutStart) {
        match start {
            CheckoutStart::Queued => {}
            CheckoutStart::AlreadyOn => {
                // Nothing switched, so the status is current.
                if let Some(fp) = self.take_link_file(repo_id, link) {
                    self.open_link_file(repo_id, fp, true);
                }
            }
            CheckoutStart::Refused => {
                self.take_link_file(repo_id, link);
            }
        }
    }

    /// Takes the file `link` left waiting on `repo_id`'s checkout, if it's
    /// still the one waiting (R-105). A newer link's file is left alone.
    pub(crate) fn take_link_file(&mut self, repo_id: RepoId, link: Option<u64>) -> Option<String> {
        let link = link?;
        if self.pending_link_file.as_ref().is_some_and(|(t, id, _)| *t == link && *id == repo_id) {
            self.pending_link_file.take().map(|(_, _, fp)| fp)
        } else {
            None
        }
    }

    /// Shows a link's `filepath` in the selected repo: in Changes if it's
    /// changed, else in the editor. Never outside the working tree.
    /// `status_current` is false right after a switch that left changes
    /// behind: the status read before it is stale and the file is clean on
    /// the new branch (R-105).
    pub(crate) fn open_link_file(&mut self, repo_id: RepoId, fp: String, status_current: bool) {
        let Some(r) = self.repo_if(repo_id) else { return };
        if url::resolve_inside(&r.paths.workdir, &fp).is_none() {
            return;
        }
        if status_current && r.status.files.iter().any(|f| f.path == fp) {
            self.state.tab = Tab::Changes;
            self.select_file(Some(fp));
        } else {
            self.open_in_editor(Some(fp));
        }
    }

    /// PR from a link when the PR list isn't loaded (signed out): fetch
    /// `refs/pull/<n>/head` into `pr/<n>` (no upstream), never overwriting
    /// local commits on `pr/<n>` (R-13).
    fn checkout_pull_ref(&mut self, n: u64, remote: String) -> CheckoutStart {
        let link = self.repo().and_then(|r| self.current_link(r.id));
        let net = self.network_config();
        let local = format!("pr/{n}");
        let l2 = local.clone();
        self.run_op(
            &format!("Fetching pull request #{n}"),
            gh_rustop_platform::ipc::HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move { fetch_pull_head_into(&ctx, &remote, n, &l2, &net).await },
            move |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                        let start = e.with_link(link, |e| e.switch_to(SwitchTarget::Branch(local), None));
                        e.after_link_switch_started(repo_id, link, start);
                    } else {
                        e.take_link_file(repo_id, link);
                    }
                }
                Err(err) => {
                    e.take_link_file(repo_id, link);
                    if err.kind == GitErrorKind::InvalidArgument {
                        e.repo_error(repo_id, "Couldn't check out the pull request", &err)
                    } else {
                        e.network_error(repo_id, "Couldn't fetch the pull request", &err)
                    }
                }
            },
        );
        CheckoutStart::Queued
    }

    fn fetch_and_track(&mut self, remote: String, branch: String) -> CheckoutStart {
        let link = self.repo().and_then(|r| self.current_link(r.id));
        let net = self.network_config();
        let b2 = branch.clone();
        let r2 = remote.clone();
        self.run_op(
            &format!("Fetching {branch}"),
            gh_rustop_platform::ipc::HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                gh_rustop_git::ops::fetch_refspec(&ctx.runner, ctx.wd(), &r2, &format!("+refs/heads/{b2}:refs/remotes/{r2}/{b2}"), &net).await
            },
            move |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        let target = SwitchTarget::Track(branch.clone(), format!("refs/remotes/{remote}/{branch}"));
                        let start = e.with_link(link, |e| e.switch_to(target, None));
                        e.after_link_switch_started(repo_id, link, start);
                    } else {
                        e.take_link_file(repo_id, link);
                    }
                }
                Err(err) => {
                    e.take_link_file(repo_id, link);
                    e.network_error(repo_id, "Couldn't fetch the branch", &err)
                }
            },
        );
        CheckoutStart::Queued
    }

    // ------------------------------------------------------------ scheme

    /// §7.3: never take the scheme silently from another app.
    pub fn check_scheme(&mut self, user: bool) {
        if !self.os_integration || !self.state.settings.advanced.handle_links {
            return;
        }
        let exe = self.exe.clone();
        let dismissed = self.state.settings.advanced.link_notice_dismissed;
        self.spawn_blocking(
            move || {
                let st = scheme::status(&exe);
                // Only a scheme nobody handles is taken without asking; an
                // unknown owner (the query failed) is left alone (R-53).
                let registered = (st == SchemeOwner::Nobody).then(|| scheme::register(&exe));
                (st, registered)
            },
            move |e, (st, registered)| {
                if let Some(Err(err)) = registered {
                    tracing::warn!(error = %err, "couldn't register for \"Open in Desktop\" links");
                    if user {
                        e.error_text("Couldn't register for links", &err.to_string(), None);
                    }
                    return;
                }
                if let SchemeOwner::Unknown(why) = &st {
                    tracing::warn!(reason = %why, "couldn't tell which app handles \"Open in Desktop\" links; leaving them as they are");
                    // Asked for by the user: say why nothing happened.
                    if user {
                        e.error_text(
                            "Couldn't check which app opens \"Open in Desktop\" links",
                            &format!("gh-rustop left the link settings as they are. {why}"),
                            None,
                        );
                    }
                    return;
                }
                if let SchemeOwner::Other(owner) = st {
                    if dismissed && !user {
                        return;
                    }
                    let mut s = (*e.state.settings).clone();
                    s.advanced.link_notice_dismissed = true;
                    let name = if owner.to_lowercase().contains("github") { "GitHub Desktop".to_string() } else { owner.clone() };
                    e.notice(
                        format!("{name} is currently handling \"Open in Desktop\" links."),
                        vec![
                            ("Use gh-rustop".into(), Action::UseSchemeAnyway),
                            (format!("Keep {name}"), Action::KeepOtherSchemeOwner),
                            ("Don't ask again".into(), Action::UpdateSettings(Box::new(s))),
                        ],
                    );
                }
            },
        );
    }

    pub fn use_scheme_anyway(&mut self) {
        self.clear_prompt_if(|p| matches!(p, Prompt::SchemeOwnedByOther { .. }));
        self.state.notices.retain(|n| !n.actions.iter().any(|a| a.1 == Action::UseSchemeAnyway));
        let exe = self.exe.clone();
        self.spawn_blocking(
            move || scheme::register(&exe),
            |e, r| match r {
                Ok(()) => e.toast("gh-rustop now opens \"Open in Desktop\" links"),
                Err(err) => e.error_text("Couldn't register for links", &err.to_string(), None),
            },
        );
    }

    /// "Keep GitHub Desktop" turns the toggle off (§7.3).
    pub fn keep_other_scheme_owner(&mut self) {
        self.clear_prompt_if(|p| matches!(p, Prompt::SchemeOwnedByOther { .. }));
        self.state.notices.retain(|n| !n.actions.iter().any(|a| a.1 == Action::KeepOtherSchemeOwner));
        let mut s = (*self.state.settings).clone();
        s.advanced.handle_links = false;
        self.update_settings(s);
    }
}

/// Repos up to 2 levels below `base` whose remotes match `key`.
fn find_on_disk(base: &Path, key: &str) -> Option<PathBuf> {
    let mut cands = Vec::new();
    let Ok(rd) = std::fs::read_dir(base) else { return None };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            cands.push(p.clone());
            if let Ok(rd2) = std::fs::read_dir(&p) {
                for e2 in rd2.flatten() {
                    if e2.path().is_dir() {
                        cands.push(e2.path());
                    }
                }
            }
        }
    }
    for c in cands {
        if !c.join(".git").exists() {
            continue;
        }
        let Ok(paths) = gh_rustop_git::repo::open(&c) else { continue };
        let remotes = gh_rustop_git::refs::remotes(&paths).unwrap_or_default();
        if remotes.iter().any(|r| r.fetch_url.as_deref().and_then(url::normalize_remote).as_deref() == Some(key)) {
            return Some(paths.workdir);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_parsing() {
        let cwd = std::env::temp_dir();
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_launch(&[], &cwd, true), LaunchIntent::None);
        match parse_launch(&a(&["x-github-client://openRepo/https://github.com/o/r?branch=main"]), &cwd, true) {
            LaunchIntent::OpenRequest(r) => {
                assert_eq!(r.owner, "o");
                assert_eq!(r.branch.as_deref(), Some("main"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_launch(&a(&["x-github-client://openRepo/https://github.com/o/r"]), &cwd, false), LaunchIntent::LinksDisabled);
        // A link can't be a local path or a subcommand.
        assert!(matches!(parse_launch(&a(&["x-github-client://openLocalRepo//etc"]), &cwd, true), LaunchIntent::Invalid(_)));
        assert!(matches!(parse_launch(&a(&["X-GitHub-Client://open/../../x"]), &cwd, true), LaunchIntent::Invalid(_)));
        match parse_launch(&a(&["open", "."]), &cwd, true) {
            LaunchIntent::OpenPath(p) => assert!(p.is_absolute()),
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_launch(&a(&["open", "https://github.com/o/r/pull/5"]), &cwd, true), LaunchIntent::OpenRequest(r) if r.pr == Some(5)));
        assert!(matches!(parse_launch(&a(&["open", "/definitely/not/here"]), &cwd, true), LaunchIntent::Invalid(_)));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(dir: &Path, file: &str, msg: &str) -> String {
        std::fs::write(dir.join(file), msg).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", msg]);
        git(dir, &["rev-parse", "HEAD"])
    }

    // R-13: fetching a PR by number never overwrites local commits on
    // `pr/<n>`; a branch that's only behind is fast-forwarded under a backup.
    #[tokio::test]
    async fn pull_fetch_never_overwrites_local_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote");
        let wd = tmp.path().join("repo");
        for d in [&remote, &wd] {
            std::fs::create_dir_all(d).unwrap();
            git(d, &["init", "-q", "-b", "main"]);
        }
        let base = commit(&remote, "a.txt", "base");
        git(&remote, &["checkout", "-q", "-b", "pr"]);
        let pr1 = commit(&remote, "b.txt", "pr one");
        git(&remote, &["update-ref", "refs/pull/1/head", &pr1]);
        git(&wd, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&wd, &["fetch", "-q", "origin", "main"]);
        git(&wd, &["reset", "-q", "--hard", &base]);
        // A common setup that maps PR heads straight onto local branches;
        // it must never overwrite a diverged `pr/1` (R-13).
        git(&wd, &["config", "--add", "remote.origin.fetch", "+refs/pull/*/head:refs/heads/pr/*"]);
        std::fs::remove_file(wd.join(".git/FETCH_HEAD")).unwrap();

        let store = std::sync::Arc::new(gh_rustop_store::Store::open_in_memory().unwrap());
        let repo_id = store.add_repo(&wd, "repo", None, &[]).unwrap();
        let runner = gh_rustop_git::GitRunner::new("git")
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_AUTHOR_NAME", "T")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.com")
            .with_env("GIT_COMMITTER_NAME", "T")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.com");
        let paths = gh_rustop_git::repo::open(&wd).unwrap();
        let ctx = OpCtx { runner, paths, store: store.clone(), repo_id, exe: PathBuf::from("gh-rustop") };

        // Missing: created at the PR head.
        fetch_pull_head_into(&ctx, "origin", 1, "pr/1", &[]).await.unwrap();
        assert_eq!(git(&wd, &["rev-parse", "refs/heads/pr/1"]), pr1);

        // Behind: fast-forwarded, with a backup of the old tip.
        let pr1b = commit(&remote, "b.txt", "pr one, updated");
        git(&remote, &["update-ref", "refs/pull/1/head", &pr1b]);
        fetch_pull_head_into(&ctx, "origin", 1, "pr/1", &[]).await.unwrap();
        assert_eq!(git(&wd, &["rev-parse", "refs/heads/pr/1"]), pr1b);
        let backups = store.backups(repo_id).unwrap();
        assert_eq!(backups.len(), 1);
        assert!(backups[0].2.contains(&pr1), "backup should keep the old tip: {}", backups[0].2);

        // Diverged: local commits on pr/1 are kept and the fetch is refused.
        git(&wd, &["checkout", "-q", "pr/1"]);
        let local = commit(&wd, "c.txt", "local work");
        git(&wd, &["checkout", "-q", "main"]);
        let pr1c = commit(&remote, "b.txt", "pr one, force pushed");
        git(&remote, &["update-ref", "refs/pull/1/head", &pr1c]);
        let err = fetch_pull_head_into(&ctx, "origin", 1, "pr/1", &[]).await.unwrap_err();
        assert_eq!(err.kind, GitErrorKind::InvalidArgument);
        assert!(err.message.contains("pr/1 has commits"), "{}", err.message);
        assert_eq!(git(&wd, &["rev-parse", "refs/heads/pr/1"]), local);
        assert_eq!(store.backups(repo_id).unwrap().len(), 1);
        assert_eq!(git(&wd, &["for-each-ref", ops::TEMP_FETCH_PREFIX]), "", "temporary fetch refs must be removed");
        assert!(!wd.join(".git/FETCH_HEAD").exists(), "FETCH_HEAD must not be used");
    }

    fn test_runner() -> gh_rustop_git::GitRunner {
        gh_rustop_git::GitRunner::new("git")
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_AUTHOR_NAME", "T")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.com")
            .with_env("GIT_COMMITTER_NAME", "T")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.com")
    }

    // R-39: a link's PR number means the loaded list's PR only when the
    // list is the link's repo's; otherwise it's fetched from the remote that
    // is.
    #[test]
    fn link_pr_uses_the_list_only_for_the_same_repo() {
        use crate::model::test_support::{pr, repo};
        let remotes = &[("origin", "https://github.com/alice/tool.git"), ("upstream", "https://github.com/parent/tool.git")];
        let r = repo(remotes, "main", None, "parent/tool", vec![pr(12, Some("parent/tool"), "x", false)]);
        let req = |o: &str, n: &str| url::parse_github_web_url(&format!("https://github.com/{o}/{n}/pull/12")).unwrap();
        assert_eq!(link_pr_route(&r, &req("alice", "tool"), 12), PrRoute::PullRef("origin".into()));
        assert_eq!(link_pr_route(&r, &req("Parent", "Tool"), 12), PrRoute::List);
        assert_eq!(link_pr_route(&r, &req("parent", "tool"), 13), PrRoute::PullRef("upstream".into()));
        assert_eq!(link_pr_route(&r, &req("someone", "tool"), 12), PrRoute::Unknown);
        // A list not loaded yet is never trusted.
        let mut r = r;
        r.prs.owner_repo = None;
        assert_eq!(link_pr_route(&r, &req("parent", "tool"), 12), PrRoute::PullRef("upstream".into()));
    }

    // R-150: `pr/<n>` checked out unborn in a linked worktree, or in this
    // one, is never created underneath it.
    #[tokio::test]
    async fn pull_branch_not_created_under_an_unborn_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = tmp.path().join("repo");
        std::fs::create_dir_all(&wd).unwrap();
        git(&wd, &["init", "-q", "-b", "main"]);
        let head = commit(&wd, "a.txt", "base");
        let wt = tmp.path().join("wt");
        git(&wd, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()]);
        git(&wt, &["checkout", "-q", "--orphan", "pr/7"]);
        let store = std::sync::Arc::new(gh_rustop_store::Store::open_in_memory().unwrap());
        let repo_id = store.add_repo(&wd, "repo", None, &[]).unwrap();
        let paths = gh_rustop_git::repo::open(&wd).unwrap();
        let ctx = OpCtx { runner: test_runner(), paths, store, repo_id, exe: PathBuf::from("gh-rustop") };

        let err = point_branch_at_pull_head(&ctx, 7, "pr/7", &head).await.unwrap_err();
        assert!(err.message.contains("checked out in another worktree"), "{}", err.message);
        let exists = |name: &str| {
            std::process::Command::new("git")
                .current_dir(&wd)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["rev-parse", "--verify", "-q", name])
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(!exists("refs/heads/pr/7"), "pr/7 was created under the linked worktree");

        // The same in this worktree.
        git(&wd, &["checkout", "-q", "--orphan", "pr/8"]);
        let err = point_branch_at_pull_head(&ctx, 8, "pr/8", &head).await.unwrap_err();
        assert!(err.message.contains("checked out here"), "{}", err.message);
        assert!(!exists("refs/heads/pr/8"));
        // Elsewhere it's still created as before.
        point_branch_at_pull_head(&ctx, 9, "pr/9", &head).await.unwrap();
        assert!(exists("refs/heads/pr/9"));
    }
}
