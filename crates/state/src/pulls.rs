//! Reviewing and managing one pull request (F7): its conversation, its diff,
//! the review being written, and the changes sent to GitHub.

use std::sync::Arc;
use std::time::Duration;

use gh_rustop_git::backup::{self, BackedUpRef};
use gh_rustop_git::errors::GitError;
use gh_rustop_git::{GitRunner, diff, ops};
use gh_rustop_github::{ApiError, DraftComment, GitHub, MergeMethod, NewPullRequest, PrDetail, PrStatus, PrTransition, ReviewVerdict, Reviewer};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::{redact, url};
use gh_rustop_store::RepoId;

use crate::Action;
use crate::branches::check_push_urls;
use crate::changes::{drop_backup, save_backup};
use crate::controller::{Engine, OpCtx};
use crate::github::rate_limit_message;
use crate::history::read_file_diff;
use crate::model::*;

/// GitHub works out whether a PR can be merged after it's asked; ask again
/// this often, at most [`MERGEABLE_RETRIES`] times.
const MERGEABLE_WAIT: Duration = Duration::from_secs(3);
const MERGEABLE_RETRIES: u8 = 5;
const NETWORK: HelperPermissions = HelperPermissions { credential: true, askpass: true, editor: false };

/// A change to a pull request on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrChange {
    /// Adds to the conversation.
    Comment(String),
    /// Replies to the thread that starts with comment `first`.
    Reply {
        first: u64,
        body: String,
    },
    SetResolved {
        thread: String,
        resolved: bool,
    },
    /// Posts a line comment on its own, outside any review.
    CommentOnLine(DraftComment),
    /// Submits the drafts with a verdict on the commit the user saw.
    Review {
        head_oid: String,
        verdict: ReviewVerdict,
        body: String,
    },
    /// Merges the commit the user saw.
    Merge {
        head_oid: String,
        method: MergeMethod,
        delete_branch: bool,
    },
    Transition(PrTransition),
    /// Replaces the title and description, if they're still `old`.
    Edit {
        old: (String, String),
        title: String,
        body: String,
    },
    /// Label IDs.
    Labels {
        add: Vec<String>,
        remove: Vec<String>,
    },
    Reviewers {
        add: Vec<Reviewer>,
        remove: Vec<Reviewer>,
    },
}

impl PrChange {
    /// Whether the list shows what this changes.
    fn in_list(&self) -> bool {
        matches!(self, Self::Review { .. } | Self::Merge { .. } | Self::Transition(_) | Self::Edit { .. })
    }
}

/// A merged PR's branch, to delete.
struct MergedBranch {
    owner: String,
    name: String,
    remote: String,
    branch: String,
    /// The commit that was merged.
    oid: String,
}

/// Where a PR's unsent review comments are kept.
fn drafts_key(owner_repo: &str, number: u64) -> String {
    format!("pr_review/{owner_repo}#{number}")
}

/// What a GitHub error means for the change that failed.
fn change_error(e: &ApiError) -> String {
    let message = match e {
        ApiError::Forbidden(m) | ApiError::Other { message: m, .. } => m.strip_prefix("GraphQL error: ").unwrap_or(m),
        ApiError::Unauthorized => "Your GitHub sign-in has expired or was revoked. Sign in again.",
        ApiError::SsoRequired { .. } => "This organisation uses SAML single sign-on. Authorise gh-rustop for it on GitHub, then try again.",
        ApiError::NotFound => "GitHub couldn't find it, or your sign-in isn't allowed to change it.",
        ApiError::Network(m) => return format!("Couldn't reach GitHub: {}. Refresh to see whether this went through before trying again.", redact::redact(m)),
        ApiError::RateLimited { .. } => return rate_limit_message(e.retry_after().unwrap_or(Duration::from_secs(60))),
    };
    if message.contains("not accessible by") {
        return format!("{message}. The token needs write access to pull requests (and to contents, to merge).");
    }
    if message.contains("one pending review") {
        return "You have a review in progress on GitHub. Submit or discard it there first.".into();
    }
    redact::redact(message)
}

impl Engine {
    /// Runs one GitHub request, refreshing an expiring or refused token once.
    fn github_call<T: Send + 'static, Fut: Future<Output = Result<T, ApiError>> + Send + 'static>(
        &mut self,
        retried: bool,
        call: impl Fn(GitHub) -> Fut + Send + 'static,
        done: impl FnOnce(&mut Engine, Result<T, ApiError>) + Send + 'static,
    ) {
        let auth_gen = self.auth_gen;
        // Never sends one account's change as another.
        let again = move |e: &mut Engine, call, done: Box<dyn FnOnce(&mut Engine, Result<T, ApiError>) + Send>| {
            if e.auth_gen == auth_gen { e.github_call(true, call, done) } else { done(e, Err(ApiError::Unauthorized)) }
        };
        if self.refresh_first(retried) {
            let done = Box::new(done);
            self.refresh_auth(move |e, _| again(e, call, done));
            return;
        }
        let request = call(self.github.clone());
        self.spawn(request, move |e, r| {
            if e.refresh_after(retried, r.as_ref().err()) {
                let done = Box::new(done);
                e.refresh_auth(move |e, _| again(e, call, done));
                return;
            }
            if let Err(err) = &r {
                e.note_rate_limit(err);
            }
            done(e, r)
        });
    }

    /// The open PR view, while it's still the one with this `id`.
    fn pr_view_mut(&mut self, id: u64) -> Option<&mut PrView> {
        self.repo_mut()?.prs.view.as_mut().filter(|v| v.id == id)
    }

    /// The open PR view with the repository it's in.
    fn pr_view(&self) -> Option<(&RepoState, &PrView, &(String, String))> {
        let r = self.repo()?;
        Some((r, r.prs.view.as_ref()?, r.prs.base_repo.as_ref()?))
    }

    /// Shows PR `number`, or none; `files` also reads its diff.
    pub fn open_pull_request(&mut self, number: Option<u64>, files: bool) {
        let open = self.pr_view().map(|(_, v, _)| (v.id, v.pr.number, v.want_files));
        if let Some((id, n, wanted)) = open
            && Some(n) == number
        {
            if files && !wanted {
                if let Some(v) = self.pr_view_mut(id) {
                    v.want_files = true;
                }
                self.load_pr_files();
            }
            return;
        }
        for task in [self.pr_files_task.take(), self.pr_diff_task.take()].into_iter().flatten() {
            task.abort();
        }
        let id = self.id();
        let Some(r) = self.repo() else { return };
        let pr = number.and_then(|n| r.prs.find(n)).cloned();
        let drafts = match (&pr, &r.prs.owner_repo) {
            (Some(pr), Some(owner_repo)) => self.stored_drafts(r.id, &drafts_key(owner_repo, pr.number)),
            _ => Vec::new(),
        };
        let view = pr.map(|pr| PrView::new(id, pr, files, drafts));
        if let Some(r) = self.repo_mut() {
            r.prs.view = view;
        }
        self.load_pr_detail();
    }

    /// Loads the open PR again. What's shown stays until the answer arrives.
    pub(crate) fn load_pr_detail(&mut self) {
        let wait = self.rate_limit_wait();
        let load = self.id();
        let Some((_, v, (owner, name))) = self.pr_view() else { return };
        let (id, number, owner, name) = (v.id, v.pr.number, owner.clone(), name.clone());
        let Some(v) = self.pr_view_mut(id) else { return };
        if let Some(wait) = wait {
            v.error = Some(rate_limit_message(wait));
            return;
        }
        v.loading = Some(load);
        self.github_call(
            false,
            move |gh| {
                let (owner, name) = (owner.clone(), name.clone());
                async move { gh.pull_request(&owner, &name, number).await }
            },
            move |e, r| e.finish_pr_detail(id, load, r),
        );
    }

    fn finish_pr_detail(&mut self, id: u64, load: u64, r: Result<PrDetail, ApiError>) {
        // Only the newest load counts: an older one may have read the PR
        // before a change that's already done.
        let Some(v) = self.pr_view_mut(id).filter(|v| v.loading == Some(load)) else { return };
        v.loading = None;
        let d = match r {
            Ok(d) => d,
            Err(err) => {
                v.error = Some(change_error(&err));
                return;
            }
        };
        v.error = None;
        let pr = Arc::make_mut(&mut v.pr);
        pr.title.clone_from(&d.title);
        pr.status = d.status;
        pr.is_draft = d.is_draft;
        pr.review_decision.clone_from(&d.review_decision);
        let undecided = d.status == PrStatus::Open && d.mergeable.is_none() && v.mergeable_polls < MERGEABLE_RETRIES;
        v.mergeable_polls = if undecided { v.mergeable_polls + 1 } else { 0 };
        v.detail = Some(Arc::new(d));
        if v.want_files {
            self.load_pr_files();
        }
        if undecided {
            self.spawn(tokio::time::sleep(MERGEABLE_WAIT), move |e, ()| {
                if e.pr_view_mut(id).is_some_and(|v| v.loading.is_none()) {
                    e.load_pr_detail();
                }
            });
        }
    }

    /// Reads which files the open PR changes, from the local repository. Its
    /// commits are fetched when they aren't here; nothing is checked out.
    fn load_pr_files(&mut self) {
        let Some((r, v, _)) = self.pr_view() else { return };
        let (Some(d), Some(remote)) = (v.detail.clone(), r.prs.base_remote.clone()) else { return };
        let (id, wd) = (v.id, r.paths.workdir.clone());
        if v.files.as_ref().is_some_and(|f| f.base_oid == d.base_oid && f.head_oid == d.head_oid) {
            if let Some(v) = self.pr_view_mut(id) {
                v.files_error = None;
            }
            return;
        }
        let (runner, guard) = self.helper_runner(NETWORK);
        let net = self.network_config();
        if let Some(task) = self.pr_files_task.take() {
            task.abort();
        }
        self.pr_files_task = Some(self.spawn(
            async move {
                let files = read_pr_files(&runner, &wd, &remote, &d, &net).await;
                drop(guard);
                files
            },
            move |e, res| {
                let Some(v) = e.pr_view_mut(id) else { return };
                let files = match res {
                    Ok(f) => f,
                    Err(err) => {
                        v.files_error = Some(redact::redact(&err.message));
                        return;
                    }
                };
                v.files_error = None;
                let same = v.files.as_ref().is_some_and(|f| f.head_oid == files.head_oid && f.merge_base == files.merge_base);
                let path = v.files.as_ref().zip(v.selected_file).and_then(|(f, i)| f.entries.get(i)).map(|f| f.new_path.clone());
                let at = path.and_then(|p| files.entries.iter().position(|f| f.new_path == p)).unwrap_or(0);
                v.files = Some(Arc::new(files));
                if !same || v.diff.is_none() {
                    // Comments on the old diff's lines would name the new commit.
                    v.diff = None;
                    e.select_pr_file(at);
                }
            },
        ));
    }

    /// Reads the diff of the open PR's file `i`.
    pub fn select_pr_file(&mut self, i: usize) {
        let Some((r, v, _)) = self.pr_view() else { return };
        let Some(files) = v.files.clone().filter(|f| i < f.entries.len()) else { return };
        let (id, wd) = (v.id, r.paths.workdir.clone());
        // A partial clone fetches the file's contents here.
        let (runner, guard) = self.helper_runner(NETWORK);
        let diffs = self.state.settings.diffs.clone();
        if let Some(v) = self.pr_view_mut(id) {
            if v.selected_file != Some(i) {
                v.diff = None;
            }
            v.selected_file = Some(i);
        }
        if let Some(task) = self.pr_diff_task.take() {
            task.abort();
        }
        let of = files.clone();
        self.pr_diff_task = Some(self.spawn(
            async move {
                let diff = read_file_diff(&runner, &wd, &files.head_oid, Some(&files.merge_base), &files.entries[i], &diffs).await;
                drop(guard);
                diff
            },
            move |e, res| {
                let current = |v: &&mut PrView| v.selected_file == Some(i) && v.files.as_ref().is_some_and(|f| Arc::ptr_eq(f, &of));
                let Some(v) = e.pr_view_mut(id).filter(current) else { return };
                match res {
                    Ok(d) => v.diff = Some(d),
                    Err(err) => e.error("Couldn't load the diff", &err),
                }
            },
        ));
    }

    // ------------------------------------------------------------- drafts

    fn stored_drafts(&self, repo_id: RepoId, key: &str) -> Vec<DraftComment> {
        self.store.answer(repo_id, key).ok().flatten().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    /// Changes the stored drafts of a PR, and the ones on screen if it's
    /// open. Those change even when saving fails, so no text is lost.
    fn update_drafts(&mut self, repo_id: RepoId, key: &str, f: impl FnOnce(&mut Vec<DraftComment>)) -> Result<(), String> {
        let mut drafts = self.stored_drafts(repo_id, key);
        let mut shown = None;
        if let Some(r) = self.repo_mut_if(repo_id)
            && let Some(owner_repo) = r.prs.owner_repo.clone()
        {
            shown = r.prs.view.as_mut().filter(|v| drafts_key(&owner_repo, v.pr.number) == key);
        }
        if let Some(v) = &shown {
            drafts = v.drafts.to_vec();
        }
        f(&mut drafts);
        let json = if drafts.is_empty() { None } else { Some(serde_json::to_string(&drafts).map_err(|e| e.to_string())?) };
        if let Some(v) = shown {
            v.drafts = Arc::new(drafts);
        }
        self.store.set_answer(repo_id, key, json.as_deref()).map_err(|e| e.to_string())
    }

    /// Adds `add` to the review being written on PR `number`, replacing `remove`.
    pub fn change_review_drafts(&mut self, number: u64, remove: Option<DraftComment>, add: Option<DraftComment>) {
        let Some(r) = self.repo() else { return };
        let Some(key) = r.prs.owner_repo.as_deref().map(|o| drafts_key(o, number)) else { return };
        let res = self.update_drafts(r.id, &key, |drafts| {
            let at = remove.and_then(|r| drafts.iter().position(|d| *d == r));
            match (at, add) {
                (Some(i), Some(d)) => drafts[i] = d,
                (Some(i), None) => drop(drafts.remove(i)),
                (None, Some(d)) => drafts.push(d),
                (None, None) => {}
            }
        });
        if let Err(err) = res {
            self.error_text("Couldn't save your review comments", &format!("{err}. The change is only kept while this pull request stays open."), None);
        }
    }

    // ------------------------------------------------------------ changes

    /// Sends a change to the open PR to GitHub. One at a time: `posting` is
    /// set until it's answered, and `answered` counts the answers.
    pub fn change_pull_request(&mut self, number: u64, change: PrChange) {
        let wait = self.rate_limit_wait();
        let Some((r, v, (owner, name))) = self.pr_view() else { return };
        if v.pr.number != number || v.posting {
            return;
        }
        let Some(d) = v.detail.clone() else { return };
        let (id, repo_id, owner, name) = (v.id, r.id, owner.clone(), name.clone());
        let key = drafts_key(r.prs.owner_repo.as_deref().unwrap_or_default(), number);
        let drafts = v.drafts.clone();
        let merged = match &change {
            PrChange::Merge { head_oid, delete_branch: true, .. } if !d.is_cross_repository => r.prs.base_remote.clone().map(|remote| MergedBranch {
                owner: owner.clone(),
                name: name.clone(),
                remote,
                branch: d.head_ref.clone(),
                oid: head_oid.clone(),
            }),
            _ => None,
        };
        let Some(v) = self.pr_view_mut(id) else { return };
        if let Some(wait) = wait {
            v.answered += 1;
            v.post_error = Some(rate_limit_message(wait));
            return;
        }
        v.posting = true;
        v.post_error = None;
        let (is_merge, in_list) = (matches!(change, PrChange::Merge { .. }), change.in_list());
        // Reviews of an older version that did go through before a failure.
        let posted = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let posted2 = posted.clone();
        self.github_call(
            false,
            move |gh| {
                let (d, owner, name, change, drafts, posted) = (d.clone(), owner.clone(), name.clone(), change.clone(), drafts.clone(), posted.clone());
                async move { send_change(&gh, &d, &owner, &name, change, &drafts, &posted).await }
            },
            move |e, r| {
                let posted = std::mem::take(&mut *posted2.lock());
                if !posted.is_empty()
                    && let Err(err) = e.update_drafts(repo_id, &key, |drafts| drafts.retain(|d| !posted.contains(d)))
                {
                    e.error_text("Couldn't clear the review comments that were posted", &err, None);
                }
                let shown = if let Some(v) = e.pr_view_mut(id) {
                    v.posting = false;
                    v.answered += 1;
                    v.post_error = r.as_ref().err().map(change_error);
                    true
                } else {
                    false
                };
                match r {
                    Ok(()) => {
                        if is_merge {
                            e.toast(format!("Merged #{number}"));
                        }
                        if e.is_current(repo_id) {
                            match merged {
                                Some(b) => e.delete_merged_branch(b),
                                None if is_merge => e.fetch(false),
                                None => {}
                            }
                            if in_list {
                                e.refresh_pull_requests(true);
                            }
                        }
                    }
                    // The view that would show it is gone.
                    Err(err) if !shown => e.error_text(&format!("Couldn't update pull request #{number}"), &change_error(&err), None),
                    Err(_) => {}
                }
                if shown {
                    e.load_pr_detail();
                }
            },
        );
    }

    /// Deletes a merged PR's branch from its remote, unless another open PR
    /// merges into it: GitHub would close that one.
    fn delete_merged_branch(&mut self, b: MergedBranch) {
        let Some(repo_id) = self.repo().map(|r| r.id) else { return };
        let title = "Couldn't delete the merged branch";
        let (owner, name, base) = (b.owner.clone(), b.name.clone(), b.branch.clone());
        self.github_call(
            false,
            move |gh| {
                let (owner, name, base) = (owner.clone(), name.clone(), base.clone());
                async move { gh.has_pull_requests_into(&owner, &name, &base).await }
            },
            move |e, r| {
                if !e.is_current(repo_id) {
                    return;
                }
                match r {
                    Ok(false) => {}
                    Ok(true) => return e.notice(format!("Kept {}: another open pull request merges into it.", b.branch), vec![]),
                    Err(err) => return e.error_text(title, &change_error(&err), None),
                }
                let net = e.network_config();
                let branch = b.branch.clone();
                e.run_op(
                    "Deleting branch",
                    NETWORK,
                    move |ctx| async move { delete_remote_backed_up(&ctx, &b, &net).await },
                    move |e, repo_id, r| {
                        match r {
                            Ok(()) => e.toast(format!("Deleted {branch} from GitHub")),
                            Err(err) => e.network_error(repo_id, title, &err),
                        }
                        if e.is_current(repo_id) {
                            e.load_backups();
                            e.fetch(false);
                        }
                    },
                );
            },
        );
    }

    /// Loads the labels and people the open PR can be given.
    pub fn load_pr_choices(&mut self) {
        let Some((_, v, (owner, name))) = self.pr_view() else { return };
        let (id, owner, name) = (v.id, owner.clone(), name.clone());
        self.github_call(
            false,
            move |gh| {
                let (owner, name) = (owner.clone(), name.clone());
                async move { gh.pull_request_choices(&owner, &name).await }
            },
            move |e, r| {
                if let Some(v) = e.pr_view_mut(id) {
                    v.choices = Some(r.map(Arc::new).map_err(|err| change_error(&err)));
                }
            },
        );
    }

    /// Lists the PRs that are closed or merged instead of the open ones.
    pub fn show_closed_pull_requests(&mut self, closed: bool) {
        let Some(r) = self.repo_mut() else { return };
        r.prs.show_closed = closed;
        // Every time: one may have been merged or closed since.
        if closed {
            self.load_closed_pull_requests();
        }
    }

    pub(crate) fn load_closed_pull_requests(&mut self) {
        let wait = self.rate_limit_wait();
        let Some(r) = self.repo_mut() else { return };
        let (id, Some(base)) = (r.id, r.prs.base_repo.clone()) else { return };
        if r.prs.closed_loading {
            return;
        }
        if let Some(wait) = wait {
            r.prs.closed_error = Some(rate_limit_message(wait));
            return;
        }
        r.prs.closed_loading = true;
        let auth_gen = self.auth_gen;
        let (owner, name) = base.clone();
        self.github_call(
            false,
            move |gh| {
                let (owner, name) = (owner.clone(), name.clone());
                async move { gh.closed_pull_requests(&owner, &name).await }
            },
            move |e, res| {
                let same_account = e.auth_gen == auth_gen;
                let Some(r) = e.repo_mut_if(id).filter(|r| r.prs.base_repo.as_ref() == Some(&base)) else { return };
                r.prs.closed_loading = false;
                match res {
                    Ok(list) if same_account => {
                        // The open ones may not have loaded.
                        r.prs.owner_repo = Some(format!("{}/{}", base.0, base.1));
                        r.prs.closed = Some(Arc::new(list));
                        r.prs.closed_error = None;
                    }
                    Ok(_) => {}
                    Err(err) => r.prs.closed_error = Some(change_error(&err)),
                }
            },
        );
    }

    // ------------------------------------------------------------- create

    /// Asks for the details of a new PR from the current branch, publishing
    /// the branch first (F7).
    pub fn create_pull_request(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(info) = r.current_branch_info().cloned() else { return };
        if info.upstream.is_none() {
            self.publish_branch(Some(Action::CreatePullRequest));
            return;
        }
        let title = "Couldn't create a pull request";
        let Some((owner, name, base_remote)) = self.pr_base() else {
            self.error_text(title, "This repository isn't on GitHub.", None);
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
        let branch = info.upstream_branch.clone().unwrap_or(info.name.clone());
        // Signed out, GitHub's own page still works.
        if self.token.is_none() {
            let compare_url = url::compare_url(&owner, &name, &base, head_owner.as_deref(), &branch);
            if let Err(err) = gh_rustop_platform::launch::open_url(&compare_url) {
                self.error_text("Couldn't open the browser", &err.to_string(), None);
            }
            return;
        }
        if head_owner.is_none() && branch == base {
            self.error_text(title, &format!("{branch} is the branch pull requests merge into. Switch to a branch with your changes first."), None);
            return;
        }
        let prefix = format!("{base_remote}/");
        let mut bases: Vec<String> = r
            .branches
            .iter()
            .filter(|b| b.is_remote)
            .filter_map(|b| b.name.strip_prefix(&prefix))
            .filter(|b| *b != "HEAD" && (head_owner.is_some() || *b != branch))
            .map(String::from)
            .collect();
        bases.sort_by_key(|b| (*b != base, b.to_lowercase()));
        let head = match &head_owner {
            Some(o) => format!("{o}:{branch}"),
            None => branch.clone(),
        };
        let form = PrForm {
            owner,
            name,
            head,
            bases,
            unpushed: info.ahead,
            draft: NewPullRequest { base: base.clone(), ..Default::default() },
            busy: false,
            error: None,
        };
        let (id, wd, runner) = (r.id, r.paths.workdir.clone(), self.runner.clone());
        self.spawn(
            async move {
                let base_ref = format!("refs/remotes/{base_remote}/{base}");
                pr_text(&runner, &wd, &base_ref, &info.oid, &branch).await
            },
            move |e, (title, body)| {
                if e.is_current(id) {
                    let mut form = form;
                    form.draft.title = title;
                    form.draft.body = body;
                    e.set_prompt(Prompt::CreatePullRequest(Box::new(form)), Some(id));
                }
            },
        );
    }

    /// Opens the PR that the dialog on screen describes. The dialog stays,
    /// with what the user wrote, until GitHub accepts it.
    pub fn submit_new_pull_request(&mut self, new: NewPullRequest) {
        let (prompt_id, repo_id) = (self.state.prompt_id, self.state.prompt_repo);
        let wait = self.rate_limit_wait();
        let (Some(Prompt::CreatePullRequest(form)), Some(repo_id)) = (self.state.prompt.as_mut(), repo_id) else { return };
        if form.busy {
            return;
        }
        form.draft = NewPullRequest { head: form.head.clone(), ..new };
        form.error = wait.map(rate_limit_message);
        form.busy = form.error.is_none();
        if !form.busy {
            return;
        }
        let (owner, name, new) = (form.owner.clone(), form.name.clone(), form.draft.clone());
        self.github_call(
            false,
            move |gh| {
                let (owner, name, new) = (owner.clone(), name.clone(), new.clone());
                async move { gh.create_pull_request(&owner, &name, &new).await }
            },
            move |e, r| {
                let open = e.state.prompt_id == prompt_id;
                match r {
                    Ok(number) => {
                        if open {
                            e.take_prompt();
                        }
                        e.toast(format!("Opened pull request #{number}"));
                        if let Some(r) = e.repo_mut_if(repo_id) {
                            r.prs.created = Some(number);
                            r.prs.show_closed = false;
                            e.select_tab(Tab::PullRequests);
                            e.refresh_pull_requests(true);
                        }
                    }
                    Err(err) => match &mut e.state.prompt {
                        Some(Prompt::CreatePullRequest(form)) if open => {
                            form.busy = false;
                            form.error = Some(change_error(&err));
                        }
                        _ => e.error_text("Couldn't create the pull request", &change_error(&err), None),
                    },
                }
            },
        );
    }
}

/// What `d` changes, compared like GitHub does: from where its branch left
/// the base branch.
async fn read_pr_files(runner: &GitRunner, wd: &std::path::Path, remote: &str, d: &PrDetail, net: &[(String, String)]) -> Result<PrFiles, GitError> {
    let merge_base = ops::merge_base_fetching(runner, wd, remote, &d.base_oid, &d.head_oid, net).await?;
    let entries = diff::commit_files(runner, wd, &d.head_oid, Some(&merge_base)).await?;
    let counts = diff::commit_line_counts(runner, wd, &d.head_oid, &merge_base).await?;
    Ok(PrFiles { base_oid: d.base_oid.clone(), head_oid: d.head_oid.clone(), merge_base, entries, counts })
}

/// Sends `change`. `posted` collects the drafts that GitHub accepted, also
/// when a later step fails.
async fn send_change(
    gh: &GitHub,
    d: &PrDetail,
    owner: &str,
    name: &str,
    change: PrChange,
    drafts: &[DraftComment],
    posted: &parking_lot::Mutex<Vec<DraftComment>>,
) -> Result<(), ApiError> {
    match change {
        PrChange::Comment(body) => gh.comment_on_pull_request(&d.id, &body).await,
        PrChange::Reply { first, body } => gh.reply_to_thread(owner, name, d.number, first, &body).await,
        PrChange::SetResolved { thread, resolved } => gh.set_thread_resolved(&thread, resolved).await,
        PrChange::CommentOnLine(c) => gh.comment_on_line(owner, name, d.number, &c).await,
        PrChange::Review { head_oid, verdict, body } => {
            // Already sent when this runs again with a fresh token.
            let sent = posted.lock().clone();
            let drafts: Vec<&DraftComment> = drafts.iter().filter(|c| !sent.contains(c)).collect();
            // Line numbers only mean something on the commit they were
            // written on, so comments on older ones go first, on their own.
            let mut older: Vec<&str> = Vec::new();
            for c in &drafts {
                if c.head_oid != head_oid && !older.contains(&c.head_oid.as_str()) {
                    older.push(&c.head_oid);
                }
            }
            for oid in &older {
                let group: Vec<DraftComment> = drafts.iter().filter(|c| c.head_oid == *oid).copied().cloned().collect();
                gh.submit_review(&d.id, oid, ReviewVerdict::Comment, "", &group).await?;
                posted.lock().extend(group);
            }
            let current: Vec<DraftComment> = drafts.iter().filter(|c| c.head_oid == head_oid).copied().cloned().collect();
            if older.is_empty() || verdict != ReviewVerdict::Comment || !body.is_empty() || !current.is_empty() {
                gh.submit_review(&d.id, &head_oid, verdict, &body, &current).await?;
                posted.lock().extend(current);
            }
            Ok(())
        }
        PrChange::Merge { head_oid, method, .. } => gh.merge_pull_request(&d.id, &head_oid, method).await,
        PrChange::Transition(to) => gh.change_pull_request(&d.id, to).await,
        PrChange::Edit { old, title, body } => {
            if gh.pull_request_text(&d.id).await? != old {
                let message = "The title or description changed on GitHub since you started editing, so nothing was saved. Copy your text, then edit again.";
                return Err(ApiError::Other { status: 409, message: message.into() });
            }
            gh.set_pull_request_text(&d.id, &title, &body).await
        }
        PrChange::Labels { add, remove } => gh.change_labels(&d.id, &add, &remove).await,
        PrChange::Reviewers { add, remove } => gh.change_reviewers(owner, name, d.number, &add, &remove).await,
    }
}

/// Whether `push_url` is `owner/name` on GitHub. A URL that doesn't say,
/// such as one with an SSH host alias, has to be the one the PRs came from.
fn pushes_to(push_url: &str, fetch_url: &str, owner: &str, name: &str) -> bool {
    match url::owner_repo_of(push_url) {
        Some((o, n)) => o == owner && n == name,
        None => push_url == fetch_url,
    }
}

/// Deletes `branch` from `remote` after backing it up, only while it's still
/// the commit that was merged.
async fn delete_remote_backed_up(ctx: &OpCtx, b: &MergedBranch, net: &[(String, String)]) -> Result<(), GitError> {
    let (remote, branch, merged) = (b.remote.as_str(), b.branch.as_str(), b.oid.as_str());
    let push_url = check_push_urls(ctx, remote, None, "").await?;
    // A remote can fetch from the PR's repository but push to a fork of it.
    let fetch_url = ctx.runner.cmd(ctx.wd()).args(["remote", "get-url", "--", remote]).run().await?.stdout_trimmed();
    if !pushes_to(&push_url, &fetch_url, &b.owner, &b.name) {
        return Err(GitError::other(format!("'{remote}' pushes to another repository than the pull request's, so {branch} was kept.")));
    }
    let src = format!("refs/heads/{branch}");
    let Some(fetched) = ops::fetch_ref_isolated(&ctx.runner, ctx.wd(), &push_url, &src, "branch-delete", net).await? else { return Ok(()) };
    let result = async {
        if fetched.oid != merged {
            return Err(GitError::other(format!("{branch} has commits that weren't part of the merge, so it was kept.")));
        }
        let refs = vec![BackedUpRef { name: format!("refs/remotes/{remote}/{branch}"), old: Some(fetched.oid.clone()), new: None }];
        let b = backup::create_with_values(&ctx.runner, ctx.wd(), "Delete branch", refs).await?;
        save_backup(ctx, &b);
        let cfg: Vec<(&str, &str)> = net.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let deleted = ops::delete_remote_branch(&ctx.runner, ctx.wd(), remote, branch, merged, &cfg).await;
        if deleted.is_err() {
            drop_backup(ctx, &b).await;
        }
        deleted
    }
    .await;
    let _ = ops::delete_temp_ref(&ctx.runner, ctx.wd(), &fetched.refname).await;
    result
}

/// The title and description a new PR starts with: its only commit's
/// message, else the branch's name; and the repository's template.
async fn pr_text(runner: &GitRunner, wd: &std::path::Path, base_ref: &str, head: &str, branch: &str) -> (String, String) {
    let git = async |args: &[&str]| runner.cmd(wd).args(args.iter().copied()).run().await.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).ok();
    let range = format!("{base_ref}..{head}");
    let commits = git(&["log", "-z", "--no-merges", "--max-count=2", "--format=%B", &range]).await.unwrap_or_default();
    let mut messages = commits.split('\0').filter(|m| !m.trim().is_empty());
    let (title, mut body) = match (messages.next(), messages.next()) {
        (Some(only), None) => {
            let (title, body) = only.trim().split_once('\n').unwrap_or((only.trim(), ""));
            (title.trim().to_string(), body.trim().to_string())
        }
        _ => (branch_title(branch), String::new()),
    };
    // Read from the base branch, like GitHub does, not from files on disk.
    for dir in [".github/", "", "docs/"] {
        let mut args = vec!["ls-tree", "-z", "--name-only", base_ref];
        args.extend((!dir.is_empty()).then_some(dir));
        let files = git(&args).await.unwrap_or_default();
        let is_template =
            |f: &&str| f.strip_prefix(dir).is_some_and(|n| ["pull_request_template.md", "pull_request_template.txt"].contains(&n.to_lowercase().as_str()));
        if let Some(path) = files.split('\0').find(is_template) {
            body = git(&["show", &format!("{base_ref}:{path}")]).await.unwrap_or(body);
            break;
        }
    }
    (title, body)
}

/// `feat/add-parser` → `Feat/add parser`, as GitHub names it.
fn branch_title(branch: &str) -> String {
    let words = branch.replace(['-', '_'], " ");
    let mut chars = words.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::{Value, json};

    use super::*;
    use crate::controller::Controller;
    use crate::controller::tests::{controller, on_engine, spawn_mock_oauth_server, test_pr};

    const WAIT: Duration = Duration::from_secs(20);

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").current_dir(dir).args(["-c", "user.name=T", "-c", "user.email=t@example.com"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(dir: &Path, file: &str, text: &str, message: &str) -> String {
        std::fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
        std::fs::write(dir.join(file), text).unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn draft(line: u32, head_oid: &str) -> DraftComment {
        DraftComment { path: "a.txt".into(), side: gh_rustop_github::Side::New, start_line: None, line, body: format!("on {line}"), head_oid: head_oid.into() }
    }

    fn detail(base: &str, head: &str) -> Value {
        let none = json!({ "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } });
        json!({ "data": { "repository": {
            "viewerPermission": "WRITE", "mergeCommitAllowed": true,
            "pullRequest": {
                "id": "PR_1", "number": 7, "title": "T", "body": "B", "state": "OPEN", "headRefName": "feature", "baseRefName": "main",
                "baseRefOid": base, "headRefOid": head, "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                "labels": none, "reviewRequests": none, "comments": none, "reviews": none, "reviewThreads": none
            }
        } } })
    }

    /// PR #7, whose commits are only on the remote, open in a controller that
    /// talks to `answer(body, line, requests so far)`.
    async fn open_pr(
        home: &Path,
        repo: &Path,
        remote: &Path,
        answer: impl Fn(&str, &[Value]) -> Option<(&'static str, Value)> + Send + Sync + 'static,
    ) -> (Controller, Arc<parking_lot::Mutex<Vec<Value>>>, String) {
        git(remote, &["init", "-q", "-b", "main"]);
        let base = commit(remote, "a.txt", "1\n2\n", "base");
        git(repo, &["clone", "-q", remote.to_str().unwrap(), "."]);
        git(remote, &["checkout", "-q", "-b", "feature"]);
        let head = commit(remote, "a.txt", "1\ntwo\n3\n", "change");
        git(remote, &["checkout", "-q", "main"]);

        let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (seen, detail) = (requests.clone(), detail(&base, &head));
        let (api, _server) = spawn_mock_oauth_server(move |_, req| {
            let body: Value = serde_json::from_str(req.split_once("\r\n\r\n").unwrap().1).unwrap();
            let query = body["query"].as_str().unwrap_or_default().to_string();
            if query.contains("reviewThreads") {
                return ("200 OK", detail.to_string());
            }
            let mut seen = seen.lock();
            seen.push(body);
            let (status, reply) = answer(&query, &seen).unwrap_or(("200 OK", json!({ "data": {} })));
            (status, reply.to_string())
        })
        .await;
        let ctrl = controller(home);
        ctrl.set_api_base_for_test(api);
        let (dir, oid) = (repo.to_path_buf(), head.clone());
        on_engine(&ctrl, move |e| {
            let id = e.store.add_repo(&dir, "repo", None, &[]).unwrap();
            let mut r = RepoState::new(id, gh_rustop_git::repo::discover(&dir).unwrap(), "repo".into());
            r.prs.list = Arc::new(vec![test_pr(7, Some(&oid))]);
            r.prs.owner_repo = Some("o/r".into());
            r.prs.base_repo = Some(("o".into(), "r".into()));
            r.prs.base_remote = Some("origin".into());
            // Keeps list refreshes out of the way.
            r.prs.loading = true;
            e.state.selected = Some(id);
            e.state.repo = Some(Box::new(r));
            e.set_token_for_test("t");
            e.open_pull_request(Some(7), true);
        })
        .await;
        assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.diff.is_some())).await, "{:?}", view(&ctrl.snapshot()));
        (ctrl, requests, head)
    }

    fn view(s: &AppState) -> Option<&PrView> {
        s.repo.as_ref()?.prs.view.as_ref()
    }

    /// Waits for the fetch after a merge. On Windows, killing it while it
    /// starts a process can leave that suspended, and the test never ends.
    async fn until_idle(ctrl: &Controller) {
        assert!(ctrl.wait_for(WAIT, |s| s.repo.as_ref().is_some_and(|r| r.busy.is_none())).await);
    }

    #[tokio::test]
    async fn reads_the_diff_without_a_checkout_and_keeps_drafts_until_they_are_posted() {
        let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ctrl, requests, head) = open_pr(home.path(), repo.path(), remote.path(), |_, seen| {
            // The second review, the one on the current version, fails once.
            (seen.len() == 2).then(|| ("200 OK", json!({ "data": null, "errors": [{ "message": "Something broke", "path": ["addPullRequestReview"] }] })))
        })
        .await;
        let s = ctrl.snapshot();
        let v = view(&s).unwrap();
        let files = v.files.as_ref().unwrap();
        assert_eq!((files.entries.len(), &files.counts[..]), (1, &[Some((2, 1))][..]));
        assert_eq!(v.diff.as_ref().unwrap().path, "a.txt");
        assert_eq!(git(repo.path(), &["log", "--format=%s"]), "base");

        let old = "a".repeat(40);
        for d in [draft(1, &old), draft(2, &head), draft(3, &head)] {
            ctrl.send(Action::ChangeReviewDrafts { number: 7, remove: None, add: Some(d) });
        }
        ctrl.send(Action::ChangeReviewDrafts { number: 7, remove: Some(draft(3, &head)), add: None });
        // They're there again when the PR is opened again.
        ctrl.send(Action::OpenPullRequest { number: None, files: false });
        ctrl.send(Action::OpenPullRequest { number: Some(7), files: false });
        ctrl.flush().await;
        assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.detail.is_some())).await);
        assert_eq!(view(&ctrl.snapshot()).unwrap().drafts[..], [draft(1, &old), draft(2, &head)]);

        let review = |head_oid: &str| Action::ChangePullRequest {
            number: 7,
            change: PrChange::Review { head_oid: head_oid.into(), verdict: ReviewVerdict::Approve, body: "ok".into() },
        };
        ctrl.send(review(&head));
        assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.answered == 1)).await);
        let s = ctrl.snapshot();
        assert_eq!(view(&s).unwrap().post_error.as_deref(), Some("Something broke"));
        assert_eq!(view(&s).unwrap().drafts[..], [draft(2, &head)], "only what GitHub accepted is gone");

        ctrl.send(review(&head));
        assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.answered == 2)).await);
        let s = ctrl.snapshot();
        assert_eq!((view(&s).unwrap().post_error.as_deref(), view(&s).unwrap().drafts.len()), (None, 0));
        // One that began before the last push is on the commit it began on.
        ctrl.send(review(&old));
        assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.answered == 3)).await);
        assert_eq!(requests.lock().pop().unwrap()["variables"]["input"]["commitOID"], json!(old));
        let sent: Vec<Value> = requests.lock().iter().map(|r| r["variables"]["input"].clone()).collect();
        let summary: Vec<_> = sent.iter().map(|i| (i["commitOID"].clone(), i["event"].clone(), i["threads"][0]["line"].clone())).collect();
        assert_eq!(summary, [(json!(old), json!("COMMENT"), json!(1)), (json!(head), json!("APPROVE"), json!(2)), (json!(head), json!("APPROVE"), json!(2))]);
    }

    #[tokio::test]
    async fn a_draft_that_cannot_be_saved_stays_on_screen() {
        let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ctrl, _, head) = open_pr(home.path(), repo.path(), remote.path(), |_, _| None).await;
        // Nothing can be stored for a repository that isn't in the database.
        on_engine(&ctrl, |e| e.store.remove_repo(e.state.selected.unwrap()).unwrap()).await;
        for line in [1, 2] {
            ctrl.send(Action::ChangeReviewDrafts { number: 7, remove: None, add: Some(draft(line, &head)) });
        }
        assert!(ctrl.wait_for(WAIT, |s| !s.errors.is_empty()).await);
        ctrl.flush().await;
        assert_eq!(view(&ctrl.snapshot()).unwrap().drafts[..], [draft(1, &head), draft(2, &head)]);
    }

    #[tokio::test]
    async fn merging_keeps_a_forks_branch_of_the_same_name() {
        let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ctrl, _, head) = open_pr(home.path(), repo.path(), remote.path(), |query, _| {
            let count = json!({ "data": { "repository": { "pullRequests": { "totalCount": 0 } } } });
            query.contains("totalCount").then_some(("200 OK", count))
        })
        .await;
        let fork = tempfile::tempdir().unwrap();
        git(fork.path(), &["clone", "-q", "--bare", remote.path().to_str().unwrap(), "."]);
        git(repo.path(), &["remote", "set-url", "--push", "origin", fork.path().to_str().unwrap()]);
        let change = PrChange::Merge { head_oid: head, method: MergeMethod::Merge, delete_branch: true };
        ctrl.send(Action::ChangePullRequest { number: 7, change });
        assert!(ctrl.wait_for(WAIT, |s| !s.errors.is_empty()).await);
        assert!(format!("{:?}", ctrl.snapshot().errors).contains("pushes to another repository"), "{:?}", ctrl.snapshot().errors);
        for dir in [fork.path(), remote.path()] {
            assert!(!git(dir, &["branch", "--list", "feature"]).is_empty());
        }
        until_idle(&ctrl).await;
    }

    #[test]
    fn a_branch_is_only_deleted_from_the_pull_requests_repository() {
        let (ours, ssh, fork) = ("https://github.com/O/r.git", "git@github.com:o/r.git", "https://github.com/me/r.git");
        assert!(pushes_to(ours, ours, "o", "r"));
        assert!(pushes_to(ssh, ours, "o", "r"));
        assert!(!pushes_to(fork, ours, "o", "r"));
        // The remote was changed after the pull requests loaded.
        assert!(!pushes_to(fork, fork, "o", "r"));
        assert!(pushes_to("git@work:o/r.git", "git@work:o/r.git", "o", "r"));
        assert!(!pushes_to("git@work:me/r.git", ours, "o", "r"));
    }

    #[tokio::test]
    async fn picking_a_file_does_not_stop_new_commits_from_loading() {
        let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ctrl, _, _) = open_pr(home.path(), repo.path(), remote.path(), |_, _| None).await;
        git(remote.path(), &["checkout", "-q", "feature"]);
        let newer = commit(remote.path(), "a.txt", "1\n2\n3\n4\n", "more");
        let head = newer.clone();
        on_engine(&ctrl, move |e| {
            let v = e.repo_mut().unwrap().prs.view.as_mut().unwrap();
            Arc::make_mut(v.detail.as_mut().unwrap()).head_oid = head;
            e.load_pr_files();
            e.select_pr_file(0);
        })
        .await;
        let loaded = |s: &AppState| view(s).is_some_and(|v| v.diff.is_some() && v.files.as_ref().is_some_and(|f| f.head_oid == newer));
        assert!(ctrl.wait_for(WAIT, loaded).await, "{:?}", view(&ctrl.snapshot()));
    }

    #[tokio::test]
    async fn an_edit_never_overwrites_one_made_on_github() {
        let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ctrl, requests, _) = open_pr(home.path(), repo.path(), remote.path(), |query, _| {
            query.starts_with("query").then(|| ("200 OK", json!({ "data": { "node": { "title": "T", "body": "newer" } } })))
        })
        .await;
        for (old, sent) in [("B", 1), ("newer", 3)] {
            let change = PrChange::Edit { old: ("T".into(), old.into()), title: "T2".into(), body: "mine".into() };
            ctrl.send(Action::ChangePullRequest { number: 7, change });
            let answers = if old == "B" { 1 } else { 2 };
            assert!(ctrl.wait_for(WAIT, |s| view(s).is_some_and(|v| v.answered == answers)).await);
            assert_eq!(requests.lock().len(), sent);
            assert_eq!(view(&ctrl.snapshot()).unwrap().post_error.is_some(), old == "B");
        }
    }

    #[tokio::test]
    async fn merging_deletes_the_branch_after_backing_it_up() {
        for stacked in [false, true] {
            let (home, repo, remote) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (ctrl, requests, head) = open_pr(home.path(), repo.path(), remote.path(), move |query, _| {
                let count = json!({ "data": { "repository": { "pullRequests": { "totalCount": u32::from(stacked) } } } });
                query.contains("totalCount").then_some(("200 OK", count))
            })
            .await;
            let change = PrChange::Merge { head_oid: head.clone(), method: MergeMethod::Merge, delete_branch: true };
            ctrl.send(Action::ChangePullRequest { number: 7, change });
            let done =
                |s: &AppState| s.toasts.iter().any(|(_, t)| t.starts_with("Deleted feature")) || s.notices.iter().any(|n| n.text.starts_with("Kept feature"));
            assert!(ctrl.wait_for(WAIT, done).await, "{:?}", ctrl.snapshot().errors);
            assert_eq!(requests.lock()[0]["variables"]["input"]["expectedHeadOid"], json!(head));
            assert_eq!(git(remote.path(), &["branch", "--list", "feature"]).is_empty(), !stacked);
            let kept = git(repo.path(), &["for-each-ref", "--format=%(objectname)", "refs/gh-rustop/"]);
            assert_eq!(kept, if stacked { "" } else { &head });
            until_idle(&ctrl).await;
        }
    }

    #[tokio::test]
    async fn a_new_pull_request_starts_with_its_only_commit_or_the_template() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-q", "-b", "main"]);
        commit(d, "a.txt", "1\n", "base");
        git(d, &["checkout", "-q", "-b", "feat/add-parser"]);
        let one = commit(d, "a.txt", "2\n", "Add a parser\n\nIt parses.");
        let runner = GitRunner::new("git");
        let text = async |base: &str, head: &str| pr_text(&runner, d, base, head, "feat/add-parser").await;
        assert_eq!(text("main", &one).await, ("Add a parser".into(), "It parses.".into()));
        let two = commit(d, "a.txt", "3\n", "More");
        assert_eq!(text("main", &two).await, ("Feat/add parser".into(), String::new()));
        git(d, &["checkout", "-q", "main"]);
        commit(d, ".github/Pull_Request_Template.md", "## What\n", "template");
        git(d, &["checkout", "-q", "feat/add-parser"]);
        assert_eq!(text("main", &two).await, ("Feat/add parser".into(), "## What\n".into()));
    }
}
