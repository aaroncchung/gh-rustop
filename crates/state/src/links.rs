//! "Open in Desktop" links, `gh-rustop open`, and the URL scheme (§7).
//!
//! A web link can never choose a local folder: local paths are accepted
//! only from the command line (`open <path>`), and a link only selects a
//! repo that's already in the list or that the user confirms adding.

use std::path::{Path, PathBuf};

use gh_rustop_platform::scheme::{self, SchemeOwner};
use gh_rustop_platform::url::{self, OpenRepoRequest};
use gh_rustop_store::RepoId;

use crate::Action;
use crate::controller::Engine;
use crate::model::*;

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
        let matched_remote =
            r.remotes.iter().find(|x| x.fetch_url.as_deref().and_then(url::normalize_remote).as_deref() == Some(req.key().as_str())).map(|x| x.name.clone());
        if let Some(n) = req.pr {
            if r.prs.list.iter().any(|p| p.number == n) {
                self.checkout_pr(n, None);
            } else if let Some(remote) = matched_remote {
                self.checkout_pull_ref(n, remote);
            }
        } else if let Some(b) = &req.branch {
            if r.branches.iter().any(|x| !x.is_remote && &x.name == b) {
                self.switch_to(SwitchTarget::Branch(b.clone()), None);
            } else if let Some(remote) = matched_remote {
                self.fetch_and_track(remote, b.clone());
            }
        }
        if let Some(fp) = &req.filepath {
            let r = self.repo().unwrap();
            if url::resolve_inside(&r.paths.workdir, fp).is_none() {
                return;
            }
            if r.status.files.iter().any(|f| &f.path == fp) {
                self.state.tab = Tab::Changes;
                self.select_file(Some(fp.clone()));
            } else {
                self.open_in_editor(Some(fp.clone()));
            }
        }
    }

    /// PR from a link when the PR list isn't loaded (signed out): fetch
    /// `refs/pull/<n>/head` into `pr/<n>` (no upstream).
    fn checkout_pull_ref(&mut self, n: u64, remote: String) {
        let net = self.network_config();
        let local = format!("pr/{n}");
        let l2 = local.clone();
        self.run_op(
            &format!("Fetching pull request #{n}"),
            gh_rustop_platform::ipc::HelperPermissions { credential: true, askpass: true, editor: false },
            move |ctx| async move {
                gh_rustop_git::ops::fetch_refspec(&ctx.runner, ctx.wd(), &remote, &format!("+refs/pull/{n}/head:refs/heads/{l2}"), &net).await
            },
            move |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.switch_to(SwitchTarget::Branch(local), None);
                    }
                }
                Err(err) => e.network_error(repo_id, "Couldn't fetch the pull request", &err),
            },
        );
    }

    fn fetch_and_track(&mut self, remote: String, branch: String) {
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
                        e.switch_to(SwitchTarget::Track(branch.clone(), format!("refs/remotes/{remote}/{branch}")), None);
                    }
                }
                Err(err) => e.network_error(repo_id, "Couldn't fetch the branch", &err),
            },
        );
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
                let st = scheme::status();
                if st == SchemeOwner::Nobody {
                    let _ = scheme::register(&exe);
                }
                st
            },
            move |e, st| {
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
}
