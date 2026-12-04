//! The controller: owns `AppState`, turns actions into Git work and
//! publishes snapshots. All state changes happen on one task, so handlers
//! never race; background work sends its results back as closures.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::runner::{GitRunner, HelperConfig};
use gh_rustop_github::GitHub;
use gh_rustop_platform::dirs::AppDirs;
use gh_rustop_platform::ipc::{HelperPermissions, HelperRequest, HelperResponse, HelperServer, TokenGuard};
use gh_rustop_store::{Settings, Store};
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::Action;
use crate::model::*;

pub(crate) type Apply = Box<dyn FnOnce(&mut Engine) + Send>;

pub(crate) enum Msg {
    Action(Action),
    Apply(Apply),
}

pub struct ControllerConfig {
    pub dirs: AppDirs,
    /// gh-rustop's own executable, for the Git helpers (§8.3).
    pub exe: PathBuf,
    pub settings: Settings,
    pub settings_error: Option<String>,
    /// Use an in-memory database (tests).
    pub in_memory_db: bool,
    /// Extra environment for every git call (tests isolate config).
    pub git_env: Vec<(String, String)>,
    /// Start the helper endpoint (off in tests).
    pub helpers: bool,
    /// Touch the OS: URL scheme, keychain, update check (off in tests).
    pub os_integration: bool,
}

/// The UI's handle.
#[derive(Clone)]
pub struct Controller {
    tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<RwLock<Arc<AppState>>>,
    runtime: tokio::runtime::Handle,
    _rt: Option<Arc<tokio::runtime::Runtime>>,
}

impl Controller {
    /// Starts the controller on its own 2-worker tokio runtime (§5.3).
    /// `notify` is called (from a background thread) after each change.
    pub fn start(cfg: ControllerConfig, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("gh-rustop-io")
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let handle = rt.handle().clone();
        let mut c = Self::start_on(handle, cfg, notify);
        c._rt = Some(rt);
        c
    }

    pub fn start_on(runtime: tokio::runtime::Handle, cfg: ControllerConfig, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(cfg.settings.clone());
        state.settings_error = cfg.settings_error.clone();
        let shared = Arc::new(RwLock::new(Arc::new(state.clone())));
        let store = if cfg.in_memory_db {
            Store::open_in_memory().expect("in-memory db")
        } else {
            let _ = cfg.dirs.ensure();
            Store::open(&cfg.dirs.database()).or_else(|_| Store::open_in_memory()).expect("database")
        };
        let ctrl = Self { tx: tx.clone(), shared: shared.clone(), runtime: runtime.clone(), _rt: None };
        let helper = if cfg.helpers {
            let h = ctrl.clone();
            HelperServer::start(Arc::new(move |req| h.helper_request(req))).ok()
        } else {
            None
        };
        let mut runner = GitRunner::new("git");
        for (k, v) in &cfg.git_env {
            runner = runner.with_env(k, v);
        }
        let engine = Engine {
            state,
            store: Arc::new(store),
            runner,
            git_env: cfg.git_env.clone(),
            tx: tx.clone(),
            shared,
            notify,
            queues: HashMap::new(),
            status_task: None,
            diff_task: None,
            search_task: None,
            search_cancel: None,
            github: GitHub::new(None),
            token: None,
            helper,
            exe: cfg.exe,
            dirs: cfg.dirs,
            next_id: 1,
            pending_helpers: HashMap::new(),
            watcher: None,
            refresh_scheduled: false,
            tick_task: None,
            summary_refreshed: HashMap::new(),
            device_task: None,
            last_pr_refresh: None,
            confirmed: false,
            os_integration: cfg.os_integration,
            followup_attempts: HashMap::new(),
            dirty: false,
        };
        runtime.spawn(engine.run(rx));
        ctrl
    }

    pub fn send(&self, a: Action) {
        let _ = self.tx.send(Msg::Action(a));
    }

    pub fn snapshot(&self) -> Arc<AppState> {
        self.shared.read().clone()
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// Called on the helper endpoint's thread; blocks until the user answers.
    fn helper_request(&self, req: HelperRequest) -> HelperResponse {
        let (rtx, rrx) = std::sync::mpsc::channel();
        let req2 = req.clone();
        let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| e.on_helper_request(req2, rtx))));
        rrx.recv_timeout(Duration::from_secs(600)).unwrap_or(HelperResponse::Cancelled)
    }

    /// Waits until the controller has processed everything sent so far
    /// (tests).
    pub async fn flush(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(Msg::Apply(Box::new(move |_| {
            let _ = tx.send(());
        })));
        let _ = rx.await;
    }

    /// Waits until `pred` holds for the published state (tests).
    pub async fn wait_for(&self, timeout: Duration, pred: impl Fn(&AppState) -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred(&self.snapshot()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pred(&self.snapshot())
    }
}

pub(crate) struct Engine {
    pub state: AppState,
    pub store: Arc<Store>,
    pub runner: GitRunner,
    pub git_env: Vec<(String, String)>,
    pub tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<RwLock<Arc<AppState>>>,
    notify: Arc<dyn Fn() + Send + Sync>,
    queues: HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
    pub status_task: Option<AbortHandle>,
    pub diff_task: Option<AbortHandle>,
    pub search_task: Option<AbortHandle>,
    pub search_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub github: GitHub,
    pub token: Option<String>,
    pub helper: Option<HelperServer>,
    pub exe: PathBuf,
    pub dirs: AppDirs,
    pub next_id: u64,
    pub pending_helpers: HashMap<u64, std::sync::mpsc::Sender<HelperResponse>>,
    pub watcher: Option<crate::watch::RepoWatcher>,
    pub refresh_scheduled: bool,
    pub tick_task: Option<AbortHandle>,
    pub summary_refreshed: HashMap<i64, Instant>,
    pub device_task: Option<AbortHandle>,
    pub last_pr_refresh: Option<Instant>,
    /// Set while re-running an action the user just confirmed.
    pub confirmed: bool,
    pub os_integration: bool,
    pub followup_attempts: HashMap<i64, u32>,
    dirty: bool,
}

/// Everything a background Git operation needs, cheap to clone.
#[derive(Clone)]
pub(crate) struct OpCtx {
    pub runner: GitRunner,
    pub paths: gh_rustop_git::RepoPaths,
    pub store: Arc<Store>,
    pub repo_id: i64,
    pub exe: PathBuf,
}

impl OpCtx {
    pub fn wd(&self) -> &Path {
        &self.paths.workdir
    }
}

impl Engine {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        while let Some(msg) = rx.recv().await {
            self.dispatch(msg);
            // Drain whatever else is queued before publishing once.
            while let Ok(m) = rx.try_recv() {
                self.dispatch(m);
            }
            if self.dirty {
                self.publish();
            }
        }
    }

    fn dispatch(&mut self, msg: Msg) {
        self.dirty = true;
        match msg {
            Msg::Action(a) => self.handle(a),
            Msg::Apply(f) => f(self),
        }
    }

    pub fn publish(&mut self) {
        self.dirty = false;
        *self.shared.write() = Arc::new(self.state.clone());
        (self.notify)();
    }

    pub fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Runs `fut` on the runtime and applies its result on the engine task.
    pub fn spawn<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
        apply: impl FnOnce(&mut Engine, T) + Send + 'static,
    ) -> AbortHandle {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let t = fut.await;
            let _ = tx.send(Msg::Apply(Box::new(move |e| apply(e, t))));
        })
        .abort_handle()
    }

    /// Runs blocking work (gix reads, file I/O) off the async workers.
    pub fn spawn_blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
        apply: impl FnOnce(&mut Engine, T) + Send + 'static,
    ) -> AbortHandle {
        self.spawn(async move { tokio::task::spawn_blocking(f).await.expect("blocking task") }, apply)
    }

    pub fn queue_for(&mut self, common_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
        self.queues.entry(common_dir.to_path_buf()).or_default().clone()
    }

    pub fn op_ctx(&self) -> Option<OpCtx> {
        let r = self.state.repo.as_ref()?;
        Some(OpCtx {
            runner: self.runner.clone(),
            paths: r.paths.clone(),
            store: self.store.clone(),
            repo_id: r.id,
            exe: self.exe.clone(),
        })
    }

    /// `-c` options for network calls: our credential helper, only while
    /// signed in (§8.3).
    pub fn network_config(&self) -> Vec<(String, String)> {
        if self.token.is_some() && self.helper.is_some() {
            gh_rustop_git::ops::credential_config(&self.exe)
        } else {
            Vec::new()
        }
    }

    /// A runner whose calls can reach the helpers with a fresh token.
    pub fn helper_runner(&self, perms: HelperPermissions) -> (GitRunner, Option<TokenGuard>) {
        match &self.helper {
            Some(h) => {
                let guard = h.tokens.issue(perms);
                let mut r = self.runner.clone().with_helper(HelperConfig { exe: self.exe.clone() });
                for (k, v) in h.env_for(&guard) {
                    r = r.with_env(k, v);
                }
                (r, Some(guard))
            }
            None => (self.runner.clone(), None),
        }
    }

    /// Runs a write operation through the repo's queue (§5.3) with a busy
    /// indicator, then refreshes.
    pub fn run_op<T: Send + 'static, F, Fut>(
        &mut self,
        label: &str,
        perms: HelperPermissions,
        f: F,
        done: impl FnOnce(&mut Engine, Result<T, GitError>) + Send + 'static,
    ) where
        F: FnOnce(OpCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, GitError>> + Send + 'static,
    {
        let Some(mut ctx) = self.op_ctx() else { return };
        let (runner, guard) = self.helper_runner(perms);
        ctx.runner = runner;
        let queue = self.queue_for(&ctx.paths.common_dir.clone());
        let repo_id = ctx.repo_id;
        if let Some(r) = self.state.repo.as_mut() {
            r.busy = Some(Busy { label: label.to_string(), progress: None, started: Instant::now() });
        }
        let label = label.to_string();
        self.spawn(
            async move {
                let _lock = queue.lock().await;
                let r = f(ctx).await;
                drop(guard);
                r
            },
            move |e, r| {
                if let Some(repo) = e.state.repo.as_mut() {
                    if repo.id == repo_id {
                        repo.busy = None;
                    }
                }
                if let Err(err) = &r {
                    tracing::info!(op = %label, error = %err.message, "operation failed");
                }
                done(e, r);
                if e.state.repo.as_ref().map(|r| r.id) == Some(repo_id) {
                    e.refresh_after_write();
                }
            },
        );
    }

    pub fn set_progress(&mut self, repo_id: i64, p: gh_rustop_git::progress::Progress) {
        if let Some(r) = self.state.repo.as_mut() {
            if r.id == repo_id {
                if let Some(b) = r.busy.as_mut() {
                    b.progress = Some(p);
                }
            }
        }
    }

    /// A progress callback that forwards Git's progress to the busy state.
    pub fn progress_fn(&self) -> Option<gh_rustop_git::runner::ProgressFn> {
        let repo_id = self.state.repo.as_ref()?.id;
        let tx = self.tx.clone();
        let last = Arc::new(parking_lot::Mutex::new(Instant::now() - Duration::from_secs(1)));
        Some(Arc::new(move |p| {
            // Throttle to ~20 updates a second.
            let mut l = last.lock();
            if l.elapsed() < Duration::from_millis(50) {
                return;
            }
            *l = Instant::now();
            let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| e.set_progress(repo_id, p))));
        }))
    }

    pub fn error(&mut self, title: &str, err: &GitError) {
        let fix = err.fix().map(|f| ErrorFix::Git(f, err.path.as_ref().map(PathBuf::from)));
        let id = self.id();
        let output = err.git_output().map(|s| gh_rustop_platform::redact::redact(&s));
        self.state.errors.push(ErrorBanner {
            id,
            title: title.to_string(),
            message: gh_rustop_platform::redact::redact(&err.message),
            git_output: output,
            fix,
        });
    }

    pub fn error_text(&mut self, title: &str, message: &str, fix: Option<ErrorFix>) {
        let id = self.id();
        self.state.errors.push(ErrorBanner {
            id,
            title: title.to_string(),
            message: gh_rustop_platform::redact::redact(message),
            git_output: None,
            fix,
        });
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        let id = self.id();
        self.state.toasts.push((id, text.into()));
        if self.state.toasts.len() > 4 {
            self.state.toasts.remove(0);
        }
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = tx.send(Msg::Action(Action::DismissToast(id)));
        });
    }

    pub fn notice(&mut self, text: impl Into<String>, actions: Vec<(String, Action)>) {
        let id = self.id();
        self.state.notices.push(Notice { id, text: text.into(), actions });
    }

    pub fn repo_mut(&mut self) -> Option<&mut RepoState> {
        self.state.repo.as_deref_mut()
    }

    pub fn repo(&self) -> Option<&RepoState> {
        self.state.repo.as_deref()
    }

    pub fn is_current(&self, repo_id: i64) -> bool {
        self.state.repo.as_ref().map(|r| r.id) == Some(repo_id)
    }

    pub(crate) fn handle(&mut self, a: Action) {
        use Action::*;
        match a {
            Startup => self.startup(),
            WindowFocus(f) => self.window_focus(f),
            HandleLaunchArgs { argv, cwd } => self.handle_launch_args(argv, cwd),
            DismissError(id) => self.state.errors.retain(|e| e.id != id),
            DismissNotice(id) => self.state.notices.retain(|n| n.id != id),
            DismissToast(id) => self.state.toasts.retain(|t| t.0 != id),
            DismissPrompt => self.dismiss_prompt(),
            ConfirmPrompt { dont_ask_again } => self.confirm_prompt(dont_ask_again),
            UpdateSettings(s) => self.update_settings(*s),
            SetGitPath(p) => {
                let mut s = (*self.state.settings).clone();
                s.git.path = p;
                self.update_settings(s);
                self.check_git();
            }
            RecheckGit => self.check_git(),
            CheckForUpdates => self.check_updates(true),
            OpenLogsFolder => {
                let logs = self.dirs.logs();
                let _ = std::fs::create_dir_all(&logs);
                if let Err(e) = gh_rustop_platform::launch::show_in_file_manager(&logs) {
                    self.error_text("Couldn't open the logs folder", &e.to_string(), None);
                }
            }
            LoadGitIdentity => self.load_git_identity(),
            SetGitIdentity { name, email, repo } => self.set_git_identity(name, email, repo),
            SaveUiState { key, json } => {
                let store = self.store.clone();
                tokio::task::spawn_blocking(move || {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json) {
                        let _ = store.set_ui(&key, &v);
                    }
                });
            }

            AddLocalRepo(p) => self.add_local_repo(p, true),
            AddReposInFolder(p) => self.add_repos_in_folder(p),
            RemoveRepo { id, move_to_trash } => self.remove_repo(id, move_to_trash),
            SelectRepo(id) => self.select_repo(id),
            SelectTab(t) => self.select_tab(t),
            InitRepo { path, readme, gitignore, license, publish } => self.init_repo(path, readme, gitignore, license, publish),
            PublishRepo(o) => self.publish_repo(o),
            TrustFolder(p) => self.trust_folder(p),
            RemoveIndexLock => self.remove_index_lock(),
            OpenInEditor(p) => self.open_in_editor(p),
            OpenInTerminal => self.open_in_terminal(),
            ShowInFileManager(p) => self.show_in_file_manager(p),
            ViewOnGitHub => self.view_on_github(),
            WriteCommitGraph => self.write_commit_graph(),

            RefreshStatus => self.refresh_status(),
            SelectFile(p) => self.select_file(p),
            SetFileChecked { path, checked } => self.set_file_checked(&path, checked),
            SetAllChecked(c) => self.set_all_checked(c),
            SetLinesSelected { path, lines, on } => self.set_lines_selected(&path, &lines, on),
            LoadLargeDiff => self.load_large_diff(),
            DiscardFiles(p) => self.discard_files(p, true),
            DiscardFilesNoBackup(p) => self.discard_files(p, false),
            DiscardSelectedLines { path, lines } => self.discard_lines(path, lines),
            IgnorePath(p) => self.ignore(gh_rustop_git::ops::gitignore_pattern_for_path(&p)),
            IgnoreExtension(ext) => self.ignore(format!("*.{}", ext.trim_start_matches('.'))),
            Commit { summary, description, amend, co_authors } => self.commit(summary, description, amend, co_authors),
            UndoLastCommit => self.undo_last_commit(),
            UndoRewrite(id) => self.undo_backup(id, false),
            RestoreBackup(id) => self.undo_backup(id, true),
            DismissUndo => {
                if let Some(r) = self.repo_mut() {
                    r.undo = None;
                }
            }
            SaveDraft { summary, description } => self.save_draft(summary, description),
            RetryPendingSync => self.retry_pending_sync(true),
            StashAll => self.stash_all(),
            RestoreBranchStash => self.restore_branch_stash(),
            DiscardBranchStash => self.discard_branch_stash(),
            LoadCoAuthors => self.load_co_authors(),
            ContextExpand { lines } => self.expand_context(lines),

            LoadHistoryPage(k) => self.load_history_page(k),
            WalkAllHistory => self.walk_all_history(),
            SearchHistory(q) => self.search_history(q),
            SelectCommit(c) => self.select_commit(c),
            ToggleCommitMulti(c) => self.toggle_commit_multi(c),
            SelectCommitFile(i) => self.select_commit_file(i),
            CreateBranchFrom { name, oid, checkout } => self.create_branch_from(name, oid, checkout),
            CreateTag { name, oid } => self.create_tag(name, oid),
            DeleteTag(n) => self.delete_tag(n),
            CheckoutCommit(oid) => self.switch_to(SwitchTarget::Detached(oid), None),
            RevertCommit(oid) => self.revert_commit(oid),
            ResetToCommit(oid) => self.reset_to_commit(oid),
            RewordCommit { oid, message } => self.reword(oid, message),
            SquashCommits { target, sources, message } => self.squash(target, sources, message),
            MoveCommit { oid, to } => self.move_commit(oid, to),
            CherryPickOnto { branch, oids } => self.switch_to(SwitchTarget::CherryPickOnto { branch, oids }, None),

            SwitchBranch(b) => self.switch_to(SwitchTarget::Branch(b), None),
            SwitchTo { target, bring_changes } => {
                self.state.prompt = None;
                self.switch_to(target, Some(bring_changes))
            }
            CreateBranch { name, from_current } => self.create_branch(name, from_current),
            RenameBranch { old, new } => self.rename_branch(old, new),
            DeleteBranch { name, delete_remote } => self.delete_branch(name, delete_remote),
            MergeBranch { branch, squash } => self.merge_branch(branch, squash),
            RebaseOnto(b) => self.rebase_onto(b),
            Compare(b) => self.compare(b),
            PreviewMerge(b) => self.preview_merge(b),

            Fetch => self.fetch(true),
            Pull => self.pull(None),
            PullWith { rebase, remember } => {
                self.state.prompt = None;
                if remember {
                    if let Some(r) = self.repo() {
                        let _ = self.store.set_answer(r.id, "pull", Some(if rebase { "rebase" } else { "merge" }));
                    }
                }
                self.pull(Some(rebase))
            }
            Push => self.push(),
            ForcePush { upstream_oid } => {
                self.state.prompt = None;
                self.force_push(upstream_oid)
            }
            PublishBranch => self.publish_branch(None),

            StashApply { oid, pop } => self.stash_apply(oid, pop),
            StashDrop(oid) => self.stash_drop(oid),

            UseSide { path, ours } => self.use_side(path, ours),
            KeepFile(p) => self.keep_or_delete(p, true),
            DeleteFile(p) => self.keep_or_delete(p, false),
            MarkResolved { path, resolved } => self.mark_resolved(path, resolved),
            ContinueOperation => self.continue_operation(),
            AbortOperation => self.abort_operation(),
            SkipOperation => self.skip_operation(),
            OpenMergeTool(p) => self.open_merge_tool(p),

            SignInWithToken(t) => self.sign_in_with_token(t),
            StartDeviceFlow => self.start_device_flow(),
            CancelDeviceFlow => self.cancel_device_flow(),
            SignOut => self.sign_out(),
            LoadGitHubRepos => self.load_github_repos(),

            OpenCloneDialog { url } => self.open_clone_dialog(url, None),
            SetCloneDest(p) => {
                if let Some(c) = self.state.clone.as_mut() {
                    c.dest = p;
                }
            }
            StartClone { url, dest } => self.start_clone(url, dest),
            CloseCloneDialog => {
                if !self.state.clone.as_ref().map(|c| c.running).unwrap_or(false) {
                    self.state.clone = None;
                }
            }
            AddUpstreamRemote { repo_id, url } => self.add_upstream_remote(repo_id, url),

            RefreshPullRequests => self.refresh_pull_requests(true),
            CheckoutPullRequest(n) => self.checkout_pr(n, None),
            CheckoutPullRequestAs { number, branch } => {
                self.state.prompt = None;
                self.checkout_pr(number, Some(branch))
            }
            RerunFailedChecks(n) => self.rerun_failed_checks(n),
            CreatePullRequest => self.create_pull_request(),

            OpenLink(u) => self.open_link(u),
            ConfirmAddFoundRepo => self.confirm_add_found_repo(),
            UseSchemeAnyway => self.use_scheme_anyway(),
            KeepOtherSchemeOwner => self.keep_other_scheme_owner(),
            EnableLinks => {
                let mut s = (*self.state.settings).clone();
                s.advanced.handle_links = true;
                self.update_settings(s);
                self.state.links_disabled_notice = false;
                self.check_scheme(true);
            }

            AnswerEditor { request_id, message } => self.answer_helper(
                request_id,
                match message {
                    Some(m) => HelperResponse::Text(m),
                    None => HelperResponse::Cancelled,
                },
            ),
            AnswerAskpass { request_id, answer } => self.answer_helper(
                request_id,
                match answer {
                    Some(a) => HelperResponse::Text(a),
                    None => HelperResponse::Cancelled,
                },
            ),

            LoadDiscards => self.load_discards(),
            RestoreDiscard(id) => self.restore_discard(id),
        }
    }

    fn dismiss_prompt(&mut self) {
        if let Some(p) = self.state.prompt.take() {
            match p {
                Prompt::EditMessage { request_id, .. } | Prompt::Askpass { request_id, .. } => {
                    self.answer_helper(request_id, HelperResponse::Cancelled)
                }
                Prompt::SchemeOwnedByOther { .. } => {}
                _ => {}
            }
        }
    }

    pub fn update_settings(&mut self, s: Settings) {
        let path = self.dirs.settings_file();
        if let Err(e) = s.save(&path) {
            self.error_text("Couldn't save settings", &e.to_string(), None);
        }
        let links_changed = s.advanced.handle_links != self.state.settings.advanced.handle_links;
        self.state.settings = Arc::new(s);
        if links_changed && !self.state.settings.advanced.handle_links {
            let _ = gh_rustop_platform::scheme::unregister();
        }
        self.schedule_tick();
    }

    // -------------------------------------------------------- helpers IPC

    pub fn on_helper_request(&mut self, req: HelperRequest, reply: std::sync::mpsc::Sender<HelperResponse>) {
        match req {
            HelperRequest::Credential { action, input } => {
                let _ = reply.send(self.credential_answer(&action, &input));
            }
            HelperRequest::Askpass { prompt } => {
                let id = self.id();
                self.pending_helpers.insert(id, reply);
                self.state.prompt = Some(Prompt::Askpass { request_id: id, prompt });
            }
            HelperRequest::Editor { initial, .. } => {
                let id = self.id();
                self.pending_helpers.insert(id, reply);
                self.state.prompt = Some(Prompt::EditMessage { request_id: id, initial });
            }
        }
    }

    fn answer_helper(&mut self, id: u64, resp: HelperResponse) {
        if matches!(&self.state.prompt, Some(Prompt::EditMessage { request_id, .. } | Prompt::Askpass { request_id, .. }) if *request_id == id) {
            self.state.prompt = None;
        }
        if let Some(tx) = self.pending_helpers.remove(&id) {
            let _ = tx.send(resp);
        }
    }

    /// `git credential` protocol: supply the token for github.com only.
    fn credential_answer(&self, action: &str, input: &str) -> HelperResponse {
        if action != "get" {
            return HelperResponse::Text(String::new());
        }
        let mut host = "";
        let mut protocol = "";
        for line in input.lines() {
            if let Some(v) = line.strip_prefix("host=") {
                host = v;
            } else if let Some(v) = line.strip_prefix("protocol=") {
                protocol = v;
            }
        }
        match (&self.token, protocol, host) {
            (Some(t), "https", "github.com") => {
                let user = self.state.account.user.as_ref().map(|u| u.login.clone()).unwrap_or_else(|| "x-access-token".into());
                HelperResponse::Text(format!("username={user}\npassword={t}\n"))
            }
            _ => HelperResponse::Text(String::new()),
        }
    }

    // ----------------------------------------------------------- timers

    fn window_focus(&mut self, focused: bool) {
        self.state.focused = focused;
        if focused {
            self.refresh_status();
            self.refresh_refs();
            self.refresh_other_summaries();
            if let Some(r) = self.repo() {
                let stale = r.last_fetch.map(|t| t.elapsed() > Duration::from_secs(600)).unwrap_or(true);
                if stale && self.state.settings.behaviour.fetch_interval_minutes > 0 {
                    self.fetch(false);
                }
            }
            if self.state.tab == Tab::PullRequests {
                self.refresh_pull_requests(false);
            }
            self.start_watching();
        } else {
            self.watcher = None;
        }
        self.schedule_tick();
    }

    /// One timer, only while focused: background fetch and PR refresh (P12).
    pub fn schedule_tick(&mut self) {
        if let Some(t) = self.tick_task.take() {
            t.abort();
        }
        if !self.state.focused {
            return;
        }
        let tx = self.tx.clone();
        self.tick_task = Some(
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    if tx.send(Msg::Apply(Box::new(|e: &mut Engine| e.tick()))).is_err() {
                        break;
                    }
                }
            })
            .abort_handle(),
        );
    }

    fn tick(&mut self) {
        if !self.state.focused {
            return;
        }
        let interval = self.state.settings.behaviour.fetch_interval_minutes as u64;
        if let Some(r) = self.repo() {
            if interval > 0 {
                // Exponential back-off after failures.
                let backoff = 1u64 << r.fetch_failures.min(4);
                let due = r.last_fetch.map(|t| t.elapsed() > Duration::from_secs(interval * 60 * backoff)).unwrap_or(true);
                if due && r.busy.is_none() {
                    self.fetch(false);
                }
            }
        }
        if self.state.tab == Tab::PullRequests
            && self.last_pr_refresh.map(|t| t.elapsed() > Duration::from_secs(300)).unwrap_or(true)
        {
            self.refresh_pull_requests(false);
        }
        self.dirty = true;
    }

    pub fn scheduled_refresh(&mut self) {
        if self.refresh_scheduled {
            return;
        }
        self.refresh_scheduled = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(Msg::Apply(Box::new(|e: &mut Engine| {
                e.refresh_scheduled = false;
                e.refresh_status();
                e.refresh_refs();
            })));
        });
    }
}

/// Converts any error into a `GitError` for display.
pub(crate) fn other(e: impl std::fmt::Display) -> GitError {
    GitError::new(GitErrorKind::Other, e.to_string())
}

pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
