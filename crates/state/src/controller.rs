//! The controller: owns `AppState`, turns actions into Git work and
//! publishes snapshots. All state changes happen on one task, so handlers
//! never race; background work sends its results back as closures.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gh_rustop_git::errors::{GitError, GitErrorKind, SuggestedFix};
use gh_rustop_git::runner::{GitRunner, HelperConfig};
use gh_rustop_github::GitHub;
use gh_rustop_platform::dirs::AppDirs;
use gh_rustop_platform::ipc::{HelperPermissions, HelperRequest, HelperResponse, HelperServer, TokenGuard};
use gh_rustop_store::{RepoId, Settings, Store};
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::Action;
use crate::model::*;

/// How long error banners and notices stay before they dismiss themselves.
const BANNER_SECS: u64 = 10;

pub(crate) type Apply = Box<dyn FnOnce(&mut Engine) + Send>;
pub(crate) type OnRepoOpen = Box<dyn FnOnce(&mut Engine, RepoId) + Send>;
/// A step [`Engine::run_op`] runs first, inside the same queued job (R-157).
pub(crate) type PreOp = Box<dyn FnOnce(OpCtx) -> Pin<Box<dyn Future<Output = Result<(), GitError>> + Send>> + Send>;

/// A queued write: runs to completion, then hands back its result handler.
type Job = Pin<Box<dyn Future<Output = Apply> + Send>>;

/// Which write queue a job runs on (§5.3). Repos are keyed by their common
/// Git dir, so linked worktrees share one queue.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum QueueKey {
    Repo(PathBuf),
    /// `git config --global` writes.
    GlobalConfig,
}

/// One queued or running write. The front entry is the running one.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub seq: u64,
    pub repo_id: Option<RepoId>,
    /// `None` for silent maintenance writes (no busy indicator).
    pub label: Option<String>,
    pub started: Instant,
    pub progress: Option<gh_rustop_git::progress::Progress>,
}

/// A FIFO write queue: a worker task runs jobs one at a time, in the order
/// they were enqueued on the engine task.
pub(crate) struct WriteQueue {
    tx: mpsc::UnboundedSender<(u64, Job)>,
    pending: VecDeque<Pending>,
}

pub(crate) enum Msg {
    Action(Action),
    Apply(Apply),
    Tick,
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
    pub(crate) tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<RwLock<Arc<AppState>>>,
    published: tokio::sync::watch::Receiver<u64>,
    runtime: tokio::runtime::Handle,
    next_helper_id: Arc<AtomicU64>,
    _rt: Option<Arc<OwnedRuntime>>,
}

/// The controller's own runtime. Dropped (with the last `Controller`, on
/// the UI thread) without waiting for its tasks: the engine, its database
/// and any running Git work wind down on the runtime's own threads, so
/// closing the window never blocks on them (R-131).
struct OwnedRuntime(Option<tokio::runtime::Runtime>);

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

/// Per-repo background fetch bookkeeping (§5.6, R-95). Kept by the engine
/// across repo switches, so switching away and back neither forgets a
/// failure back-off nor fetches again straight away.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FetchSchedule {
    pub last: Option<Instant>,
    pub failures: u32,
}

impl FetchSchedule {
    /// Whether a background fetch is due, `base` apart, doubling the wait
    /// after each consecutive failure (up to 16×).
    pub fn due(&self, base: Duration) -> bool {
        let backoff = 1u32 << self.failures.min(4);
        self.last.is_none_or(|t| t.elapsed() >= base.saturating_mul(backoff))
    }
}

/// Opens the on-disk database, or says why it couldn't be opened and falls
/// back to a temporary one (R-35). Blocking: runs off the UI thread.
fn open_store(in_memory: bool, dirs: &AppDirs) -> (Store, Option<String>) {
    if in_memory {
        return (Store::open_in_memory().expect("in-memory database"), None);
    }
    if let Err(e) = dirs.ensure() {
        tracing::warn!(error = %e, "couldn't create gh-rustop's folders");
    }
    let path = dirs.database();
    match Store::open(&path) {
        Ok(s) => (s, None),
        Err(e) => {
            tracing::error!(path = %path.display(), error = %e, "couldn't open the database; using a temporary one");
            let msg = format!(
                "gh-rustop couldn't open its database at {} because {} ({e}). This session uses a temporary database, so repositories added, backups, drafts and other changes won't be kept. Quit gh-rustop, fix the problem and start it again.",
                path.display(),
                e.open_reason(),
            );
            (Store::open_in_memory().expect("in-memory database"), Some(msg))
        }
    }
}

impl Controller {
    /// Starts the controller on its own 2-worker tokio runtime (§5.3).
    /// `notify` is called (from a background thread) after each change.
    pub fn start(cfg: ControllerConfig, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_keep_alive(Duration::from_secs(2))
            .thread_name("gh-rustop-io")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let handle = rt.handle().clone();
        let mut c = Self::start_on(handle, cfg, notify);
        c._rt = Some(Arc::new(OwnedRuntime(Some(rt))));
        c
    }

    pub fn start_on(runtime: tokio::runtime::Handle, cfg: ControllerConfig, notify: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut state = AppState::new(cfg.settings.clone());
        state.settings_error = cfg.settings_error.clone();
        let shared = Arc::new(RwLock::new(Arc::new(state.clone())));
        let (pub_tx, pub_rx) = tokio::sync::watch::channel(0u64);
        let ctrl = Self { tx: tx.clone(), shared: shared.clone(), published: pub_rx, runtime: runtime.clone(), next_helper_id: Arc::default(), _rt: None };
        let helper_ctrl = cfg.helpers.then(|| ctrl.clone());
        // R-131: opening the database, the helper endpoint and finding Git
        // are file I/O, so they happen on the runtime, never on the UI
        // thread that calls this. Actions sent meanwhile wait in the channel.
        runtime.spawn(async move {
            let in_memory = cfg.in_memory_db;
            let dirs = cfg.dirs.clone();
            // R-94: the configured `git.path` is used from the very first
            // Git call, not only once `check_git` has finished.
            let configured_git = cfg.settings.git.path.clone();
            let exe_for_init = cfg.exe.clone();
            let os_int = cfg.os_integration;
            let init = tokio::task::spawn_blocking(move || {
                let (store, db_error) = open_store(in_memory, &dirs);
                let runner = GitRunner::find(configured_git.as_deref()).unwrap_or_else(|| GitRunner::new(configured_git.unwrap_or_else(|| "git".into())));
                let helper = helper_ctrl.and_then(|h| HelperServer::start(Arc::new(move |req| h.helper_request(req))).ok());
                let install_kind = gh_rustop_platform::updater::detect_install_kind(&exe_for_init);
                if os_int {
                    gh_rustop_platform::updater::cleanup_old_exe_backups(&exe_for_init);
                }
                (store, db_error, runner, helper, install_kind)
            })
            .await;
            let Ok((store, db_error, mut runner, helper, install_kind)) = init else { return };
            for (k, v) in &cfg.git_env {
                runner = runner.with_env(k, v);
            }
            state.db_error = db_error;
            state.update.install_kind = install_kind;
            if install_kind == gh_rustop_platform::updater::InstallKind::LinuxAptRepo {
                state.update.status = UpdateStatus::ManagedByApt;
            }
            let mut engine = Engine {
                state,
                store: Arc::new(store),
                runner,
                git_env: cfg.git_env.clone(),
                tx,
                shared,
                published: pub_tx,
                notify,
                queues: HashMap::new(),
                repo_common_dirs: HashMap::new(),
                cleaned_git_dirs: HashSet::new(),
                next_seq: 0,
                status_task: None,
                refs_task: None,
                diff_task: None,
                history_diff_task: None,
                stash_task: None,
                pr_files_task: None,
                pr_diff_task: None,
                file_read_task: None,
                signature_task: None,
                graph_search_cancel: None,
                search_task: None,
                search_cancel: None,
                walk_all_cancel: None,
                open_gen: 0,
                opening_repo: None,
                pending_open_callbacks: Vec::new(),
                refs_gen: 0,
                status_gen: 0,
                diff_gen: 0,
                history_diff_gen: 0,
                backups_gen: 0,
                search_gen: 0,
                identity_gen: 0,
                co_authors_gen: 0,
                compare_gen: 0,
                github: GitHub::new(None),
                token: None,
                auth: None,
                refresh_in_flight: false,
                refresh_waiters: Vec::new(),
                refresh_retry_after: None,
                verify_in_flight: false,
                user_profile_verified: false,
                helper,
                exe: cfg.exe,
                dirs: cfg.dirs,
                next_id: 1,
                pending_helpers: HashMap::new(),
                prompt_queue: VecDeque::new(),
                watcher: None,
                refresh_scheduled: false,
                tick_task: None,
                summary_refreshed: HashMap::new(),
                device_task: None,
                auth_gen: 0,
                auth_gen_live: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                keychain_lock: Arc::new(parking_lot::Mutex::new(())),
                rate_limited_until: None,
                fork_parents: HashMap::new(),
                fork_checks_running: HashSet::new(),
                fork_check_failed: HashMap::new(),
                pending_link_file: None,
                link_ctx: None,
                api_base: None,
                last_pr_refresh: None,
                confirmed: false,
                pushed_confirmed: false,
                os_integration: cfg.os_integration,
                followup_attempts: HashMap::new(),
                repo_list_gen: 0,
                removing_paths: Arc::default(),
                removed_ids: HashSet::new(),
                pre_op: None,
                startup_pending: false,
                deferred_launch: Vec::new(),
                fetch_schedule: HashMap::new(),
                pull_all: None,
                fetch_after_refs: None,
                update_task: None,
                update_gen: 0,
                update_part_path: None,
                update_cancel: None,
                update_stage_lock: Arc::new(parking_lot::Mutex::new(())),
                active_init_repos: 0,
                last_update_check: None,
                dirty: false,
            };
            engine.publish();
            engine.run(rx).await;
        });
        ctrl
    }

    #[cfg(test)]
    pub(crate) fn set_api_base_for_test(&self, base: String) {
        let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
            e.api_base = Some(base);
        })));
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
        let id = self.next_helper_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| e.on_helper_request(id, req, rtx))));
        match rrx.recv_timeout(Duration::from_secs(600)) {
            Ok(response) => response,
            Err(err) => {
                if err == std::sync::mpsc::RecvTimeoutError::Timeout {
                    let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| e.answer_helper(id, HelperResponse::Cancelled))));
                }
                HelperResponse::Cancelled
            }
        }
    }

    /// Waits until the controller has processed everything sent so far
    /// (tests).
    pub async fn flush(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
            if e.dirty {
                e.publish();
            }
            let _ = tx.send(());
        })));
        let _ = rx.await;
    }

    /// Waits until in-flight status, ref, and diff reads have finished and
    /// applied their results to the published state (tests).
    pub async fn wait_reads(&self, timeout: Duration) -> bool {
        let mut rx = self.published.clone();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let _ = rx.borrow_and_update();
            self.flush().await;
            let (tx, done_rx) = tokio::sync::oneshot::channel();
            let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                let done = e.status_task.as_ref().is_none_or(|t| t.is_finished())
                    && e.refs_task.as_ref().is_none_or(|t| t.is_finished())
                    && e.diff_task.as_ref().is_none_or(|t| t.is_finished());
                let _ = tx.send(done);
            })));
            if done_rx.await.unwrap_or(false) {
                self.flush().await;
                let (tx2, rx2) = tokio::sync::oneshot::channel();
                let _ = self.tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                    let still_done = e.status_task.as_ref().is_none_or(|t| t.is_finished())
                        && e.refs_task.as_ref().is_none_or(|t| t.is_finished())
                        && e.diff_task.as_ref().is_none_or(|t| t.is_finished());
                    let _ = tx2.send(still_done);
                })));
                if rx2.await.unwrap_or(false) {
                    return true;
                }
            }
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                return false;
            };
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(10)), rx.changed()).await;
        }
    }

    /// Waits until `pred` holds for the published state (tests).
    pub async fn wait_for(&self, timeout: Duration, pred: impl Fn(&AppState) -> bool) -> bool {
        let mut rx = self.published.clone();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let _ = rx.borrow_and_update();
            if pred(&self.snapshot()) {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
                return pred(&self.snapshot());
            };
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(50)), rx.changed()).await;
        }
    }
}

pub(crate) struct Engine {
    pub state: AppState,
    pub store: Arc<Store>,
    pub runner: GitRunner,
    pub git_env: Vec<(String, String)>,
    pub tx: mpsc::UnboundedSender<Msg>,
    shared: Arc<RwLock<Arc<AppState>>>,
    published: tokio::sync::watch::Sender<u64>,
    notify: Arc<dyn Fn() + Send + Sync>,
    queues: HashMap<QueueKey, WriteQueue>,
    /// Cached `common_dir` of each repo, for queueing writes to repos that
    /// aren't selected.
    pub repo_common_dirs: HashMap<RepoId, PathBuf>,
    /// Git dirs whose stale temp indexes were cleaned this session.
    pub cleaned_git_dirs: HashSet<PathBuf>,
    next_seq: u64,
    pub status_task: Option<AbortHandle>,
    pub refs_task: Option<AbortHandle>,
    pub diff_task: Option<AbortHandle>,
    pub history_diff_task: Option<AbortHandle>,
    /// Reads the open stash's files or one file's diff.
    pub stash_task: Option<AbortHandle>,
    /// Reads the open PR's files.
    pub pr_files_task: Option<AbortHandle>,
    /// Reads one file's diff. Separate, so picking a file doesn't stop new
    /// commits from loading.
    pub pr_diff_task: Option<AbortHandle>,
    pub file_read_task: Option<AbortHandle>,
    pub signature_task: Option<AbortHandle>,
    /// Stops the graph search, and tells its results from another's.
    pub graph_search_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub search_task: Option<AbortHandle>,
    pub search_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Stops a running full history walk (R-140).
    pub walk_all_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub open_gen: u64,
    pub opening_repo: Option<RepoId>,
    pub pending_open_callbacks: Vec<OnRepoOpen>,
    pub refs_gen: u64,
    pub status_gen: u64,
    pub diff_gen: u64,
    pub history_diff_gen: u64,
    pub backups_gen: u64,
    pub search_gen: u64,
    pub identity_gen: u64,
    pub co_authors_gen: u64,
    pub compare_gen: u64,
    pub github: GitHub,
    pub token: Option<String>,
    pub(crate) auth: Option<crate::github::StoredAuth>,
    pub(crate) refresh_in_flight: bool,
    pub(crate) refresh_waiters: Vec<crate::github::RefreshWaiter>,
    pub(crate) refresh_retry_after: Option<Instant>,
    pub(crate) verify_in_flight: bool,
    pub(crate) user_profile_verified: bool,
    pub helper: Option<HelperServer>,
    pub exe: PathBuf,
    pub dirs: AppDirs,
    pub next_id: u64,
    pending_helpers: HashMap<u64, std::sync::mpsc::Sender<HelperResponse>>,
    pub prompt_queue: VecDeque<(Prompt, Option<RepoId>)>,
    pub watcher: Option<crate::watch::RepoWatcher>,
    pub refresh_scheduled: bool,
    pub tick_task: Option<AbortHandle>,
    pub summary_refreshed: HashMap<i64, Instant>,
    pub device_task: Option<AbortHandle>,
    /// Bumped by every sign-in, sign-out and Device Flow start or cancel, so
    /// a sign-in result that finishes after it was superseded is dropped
    /// (R-40).
    pub auth_gen: u64,
    /// `auth_gen` for blocking keyring writes, which re-check it while
    /// holding `keychain_lock` (R-109). Only changed by `bump_auth_gen`.
    pub(crate) auth_gen_live: Arc<std::sync::atomic::AtomicU64>,
    /// Serializes keyring writes, so a superseded sign-in's save can't land
    /// after a newer one for the same login (R-109).
    pub(crate) keychain_lock: Arc<parking_lot::Mutex<()>>,
    /// GitHub said to back off until then (R-107): background polls are
    /// skipped and a manual refresh says why.
    pub rate_limited_until: Option<Instant>,
    /// `origin`'s owner/repo → its fork parent's (`None`: not a fork), as
    /// GitHub reported it (R-42). Lower case.
    pub fork_parents: HashMap<String, Option<String>>,
    pub(crate) fork_checks_running: HashSet<String>,
    /// When a fork-parent lookup last failed, so it's retried later rather
    /// than on every refresh.
    pub(crate) fork_check_failed: HashMap<String, Instant>,
    /// A link's `filepath` to open once its branch/PR checkout succeeds
    /// (R-105).
    /// `(link id, repo, filepath)`: the id ties the file to its own link's
    /// checkout, so an overlapping link never opens another's file.
    pub(crate) pending_link_file: Option<(u64, RepoId, String)>,
    /// The link whose checkout is being started right now (R-105). Only set
    /// for the duration of a synchronous call; see `Engine::with_link`.
    pub(crate) link_ctx: Option<u64>,
    /// GitHub API base override (tests point it at a local server).
    pub(crate) api_base: Option<String>,
    pub last_pr_refresh: Option<Instant>,
    /// Set while re-running an action after the user confirmed "Stash and
    /// continue" (the clean-tree check, F5).
    pub confirmed: bool,
    /// Set while re-running an action after the user accepted the
    /// rewrite-pushed warning (F6). Separate from `confirmed`, so one
    /// confirmation never skips the other question (R-82).
    pub pushed_confirmed: bool,
    pub os_integration: bool,
    pub followup_attempts: HashMap<i64, u32>,
    /// Bumped by every change to the repo list, so a list read that started
    /// before one can't put back what it removed (R-155).
    pub repo_list_gen: u64,
    /// Folders of repos whose removal is still queued (R-155), keyed by
    /// [`crate::repos::canonical_or_raw`]. Shared with the add-repo workers,
    /// which hold the lock across their check and their database write.
    pub removing_paths: Arc<parking_lot::Mutex<HashSet<PathBuf>>>,
    /// Repos removed in this session (R-155): an add that read one of these
    /// rows before it was deleted is dropped. Ids are never reused.
    pub removed_ids: HashSet<RepoId>,
    /// Consumed by the next [`Engine::run_op`]: runs before its job, in the
    /// same queued write and on the same repo (R-157).
    pub pre_op: Option<PreOp>,
    /// `Startup` is still loading the repo list (R-93).
    pub startup_pending: bool,
    /// Launch arguments and links that arrived before the repo list loaded,
    /// handled once it has (R-93).
    pub deferred_launch: Vec<Action>,
    /// Background fetch state per repo (R-95).
    pub(crate) fetch_schedule: HashMap<RepoId, FetchSchedule>,
    /// The running "Pull all repositories", if any.
    pub(crate) pull_all: Option<crate::sync::PullAllTally>,
    /// A repo just selected whose scheduled fetch waits for its refs (and so
    /// its remotes) to load (R-95).
    pub fetch_after_refs: Option<RepoId>,
    /// Active update check or download task.
    pub update_task: Option<AbortHandle>,
    /// Bumped whenever an update check, download, cancel or install starts so
    /// stale progress or completion messages are ignored.
    pub update_gen: u64,
    /// Temporary `.part` download file currently being written, cleaned up on cancel.
    pub update_part_path: Option<PathBuf>,
    /// Cancellation flag shared with the active update download/promotion task.
    pub update_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Serializes cancellation with staging-file promotion so a cancelled
    /// finalizer can never race with a retry.
    pub update_stage_lock: Arc<parking_lot::Mutex<()>>,
    /// Number of in-flight `init_repo` operations (which run outside `WriteQueue`).
    pub active_init_repos: usize,
    /// Last automatic update check attempt (for the daily 24-hour check, §11.3).
    pub last_update_check: Option<Instant>,
    dirty: bool,
}

impl Drop for Engine {
    fn drop(&mut self) {
        for (_, reply) in self.pending_helpers.drain() {
            let _ = reply.send(HelperResponse::Cancelled);
        }
        // Dropping any waiters waiting on a token refresh closes their reply
        // channels so blocked helper threads wake up immediately.
        self.refresh_waiters.clear();
    }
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
        match msg {
            Msg::Action(a) => {
                self.dirty = true;
                self.handle(a);
            }
            Msg::Apply(f) => {
                self.dirty = true;
                f(self);
            }
            Msg::Tick => self.tick(),
        }
    }

    pub fn publish(&mut self) {
        self.dirty = false;
        *self.shared.write() = Arc::new(self.state.clone());
        self.published.send_modify(|n| *n = n.wrapping_add(1));
        (self.notify)();
    }

    pub fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Runs `fut` on the runtime and applies its result on the engine task.
    pub fn spawn<T: Send + 'static>(&self, fut: impl Future<Output = T> + Send + 'static, apply: impl FnOnce(&mut Engine, T) + Send + 'static) -> AbortHandle {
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

    /// Queues a write on `key` (§5.3). Jobs on one key run strictly in the
    /// order they're enqueued; `apply` then runs on the engine task. A
    /// labelled job shows as the repo's busy indicator while queued/running.
    pub fn enqueue_write<T: Send + 'static>(
        &mut self,
        key: QueueKey,
        repo_id: Option<RepoId>,
        label: Option<&str>,
        fut: impl Future<Output = T> + Send + 'static,
        apply: impl FnOnce(&mut Engine, T) + Send + 'static,
    ) {
        if self.is_installing_update() {
            if label.is_some() {
                self.toast("An update is being installed; wait for it to finish");
            }
            return;
        }
        self.next_seq += 1;
        let seq = self.next_seq;
        let job: Job = Box::pin(async move {
            let t = fut.await;
            Box::new(move |e: &mut Engine| apply(e, t)) as Apply
        });
        let etx = self.tx.clone();
        let q = self.queues.entry(key.clone()).or_insert_with(|| WriteQueue { tx: spawn_queue_worker(key, etx), pending: VecDeque::new() });
        q.pending.push_back(Pending { seq, repo_id, label: label.map(String::from), started: Instant::now(), progress: None });
        if q.tx.send((seq, job)).is_err() {
            // The worker is gone (runtime shutting down): forget the job.
            q.pending.retain(|p| p.seq != seq);
        }
        self.sync_busy();
    }

    /// A queued job finished (or panicked): drop its entry, and the queue
    /// itself once empty so its worker exits.
    pub(crate) fn finish_write(&mut self, key: &QueueKey, seq: u64) {
        if let Some(q) = self.queues.get_mut(key) {
            q.pending.retain(|p| p.seq != seq);
            if q.pending.is_empty() {
                self.queues.remove(key);
            }
        }
        self.sync_busy();
    }

    /// Whether any write is queued or running on `key`.
    pub(crate) fn has_queued_write(&self, key: &QueueKey) -> bool {
        self.queues.get(key).is_some_and(|q| !q.pending.is_empty())
    }

    /// Whether any Git write, repo creation or clone is currently running.
    pub(crate) fn has_active_git_work(&self) -> bool {
        self.queues.values().any(|q| !q.pending.is_empty()) || self.active_init_repos > 0 || self.state.clone.as_ref().is_some_and(|c| c.running)
    }

    /// Whether an update installation or app restart is in progress, during
    /// which new Git writes and background network work must not start.
    pub(crate) fn is_installing_update(&self) -> bool {
        matches!(self.state.update.status, UpdateStatus::Installing | UpdateStatus::Restarting)
    }

    /// Derives the selected repo's busy indicator from its write queue.
    pub(crate) fn sync_busy(&mut self) {
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        let key = QueueKey::Repo(r.paths.common_dir.clone());
        r.busy = self.queues.get(&key).and_then(|q| q.pending.iter().find(|p| p.label.is_some())).map(|p| Busy {
            label: p.label.clone().unwrap_or_default(),
            progress: p.progress.clone(),
            started: p.started,
        });
    }

    /// The repo's common Git dir (its queue key), cached.
    pub fn common_dir_of(&mut self, id: RepoId) -> Option<PathBuf> {
        if let Some(d) = self.repo_common_dirs.get(&id) {
            return Some(d.clone());
        }
        let d = match self.state.repo.as_ref().filter(|r| r.id == id) {
            Some(r) => r.paths.common_dir.clone(),
            None => {
                let entry = self.state.repo_entry(id)?;
                gh_rustop_git::repo::open(&entry.record.path).ok()?.common_dir
            }
        };
        self.repo_common_dirs.insert(id, d.clone());
        Some(d)
    }

    /// Runs blocking work on `key`'s queue when known, else off-queue.
    pub fn write_blocking<T: Send + 'static>(
        &mut self,
        key: Option<QueueKey>,
        repo_id: Option<RepoId>,
        label: Option<&str>,
        f: impl FnOnce() -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Engine, Result<T, String>) + Send + 'static,
    ) {
        match key {
            Some(key) => {
                self.enqueue_write(key, repo_id, label, async move { tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(e.to_string())) }, apply)
            }
            None => {
                self.spawn_blocking(f, apply);
            }
        }
    }

    pub fn op_ctx(&self) -> Option<OpCtx> {
        let r = self.state.repo.as_ref()?;
        Some(OpCtx { runner: self.runner.clone(), paths: r.paths.clone(), store: self.store.clone(), repo_id: r.id, exe: self.exe.clone() })
    }

    /// `-c` options for network calls: our credential helper, only while
    /// signed in (§8.3).
    pub fn network_config(&self) -> Vec<(String, String)> {
        if self.token.is_some() && self.helper.is_some() { gh_rustop_git::ops::credential_config(&self.exe) } else { Vec::new() }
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
        done: impl FnOnce(&mut Engine, RepoId, Result<T, GitError>) + Send + 'static,
    ) where
        F: FnOnce(OpCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, GitError>> + Send + 'static,
    {
        let pre = self.pre_op.take();
        let Some(mut ctx) = self.op_ctx() else { return };
        let refresh_runner = self.runner.clone();
        let wd = ctx.paths.workdir.clone();
        let (runner, guard) = self.helper_runner(perms);
        ctx.runner = runner;
        let common_dir = ctx.paths.common_dir.clone();
        let repo_id = ctx.repo_id;
        self.repo_common_dirs.insert(repo_id, common_dir.clone());
        let label = label.to_string();
        let label2 = label.clone();
        self.enqueue_write(
            QueueKey::Repo(common_dir),
            Some(repo_id),
            Some(&label),
            async move {
                let r = match pre {
                    Some(pre) => match pre(ctx.clone()).await {
                        Ok(()) => f(ctx).await,
                        Err(e) => Err(e),
                    },
                    None => f(ctx).await,
                };
                drop(guard);
                // Inside the queue, so it can't race the next write's index.lock.
                gh_rustop_git::commit::refresh_index(&refresh_runner, &wd).await;
                r
            },
            move |e, r| {
                if let Err(err) = &r {
                    tracing::info!(op = %label2, error = %err.message, "operation failed");
                }
                done(e, repo_id, r);
                if e.is_current(repo_id) {
                    e.refresh_status();
                    e.refresh_refs();
                }
            },
        );
    }

    /// Progress for the running (front) labelled write of `repo_id`.
    pub fn set_progress(&mut self, repo_id: i64, p: gh_rustop_git::progress::Progress) {
        let Some(cd) = self.repo_common_dirs.get(&repo_id).cloned() else { return };
        if let Some(front) = self.queues.get_mut(&QueueKey::Repo(cd)).and_then(|q| q.pending.front_mut()) {
            if front.repo_id == Some(repo_id) && front.label.is_some() {
                front.progress = Some(p);
            }
        }
        self.sync_busy();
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
        self.git_error(title, err, true, true);
    }

    pub fn repo_error(&mut self, repo_id: RepoId, title: &str, err: &GitError) {
        self.git_error(title, err, self.is_current(repo_id), true);
    }

    /// Errors from remote network calls never offer `TrustFolder` (M1 / R-17):
    /// an SSH or HTTP server can emit `fatal: detected dubious ownership...`
    /// lines naming an attacker-chosen local directory.
    pub(crate) fn remote_repo_error(&mut self, repo_id: RepoId, title: &str, err: &GitError) {
        self.git_error(title, err, self.is_current(repo_id), false);
    }

    fn git_error(&mut self, title: &str, err: &GitError, allow_repo_fix: bool, allow_trust: bool) {
        let fix = err
            .fix()
            .filter(|f| allow_trust || !matches!(f, SuggestedFix::TrustFolder))
            .map(|f| ErrorFix::Git(f, err.path.as_ref().map(PathBuf::from)))
            .filter(|f| allow_repo_fix || !Self::fix_uses_selected_repo(f));
        let id = self.id();
        let output = err.git_output().map(|s| gh_rustop_platform::redact::redact(&s));
        self.push_error(ErrorBanner { id, title: title.to_string(), message: gh_rustop_platform::redact::redact(&err.message), git_output: output, fix });
    }

    fn fix_uses_selected_repo(fix: &ErrorFix) -> bool {
        matches!(
            fix,
            ErrorFix::RetrySync
                | ErrorFix::Git(
                    SuggestedFix::RemoveIndexLock
                        | SuggestedFix::PullThenPush
                        | SuggestedFix::PublishBranch
                        | SuggestedFix::ResolveConflicts
                        | SuggestedFix::ContinueOrAbortRebase
                        | SuggestedFix::StashChanges,
                    _
                )
        )
    }

    pub fn clear_repo_feedback(&mut self) {
        self.state.errors.retain(|error| !error.fix.as_ref().is_some_and(Self::fix_uses_selected_repo));
        self.state.notices.retain(|notice| !notice.actions.iter().any(|(_, action)| matches!(action, Action::UndoLastCommit { .. } | Action::UndoRewrite(_))));
    }

    pub fn error_text(&mut self, title: &str, message: &str, fix: Option<ErrorFix>) {
        let id = self.id();
        self.push_error(ErrorBanner { id, title: title.to_string(), message: gh_rustop_platform::redact::redact(message), git_output: None, fix });
    }

    /// Shows an error banner, which goes away by itself after [`BANNER_SECS`].
    pub fn push_error(&mut self, banner: ErrorBanner) {
        self.dismiss_after(Duration::from_secs(BANNER_SECS), Action::DismissError(banner.id));
        self.state.errors.push(banner);
    }

    fn dismiss_after(&self, after: Duration, action: Action) {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx.send(Msg::Action(action));
        });
    }

    pub fn toast(&mut self, text: impl Into<String>) {
        let id = self.id();
        self.state.toasts.push((id, text.into()));
        if self.state.toasts.len() > 4 {
            self.state.toasts.remove(0);
        }
        self.dismiss_after(Duration::from_secs(5), Action::DismissToast(id));
    }

    pub fn notice(&mut self, text: impl Into<String>, actions: Vec<(String, Action)>) {
        let id = self.id();
        self.state.notices.push(Notice { id, text: text.into(), actions });
        self.dismiss_after(Duration::from_secs(BANNER_SECS), Action::DismissNotice(id));
    }

    pub fn repo_mut(&mut self) -> Option<&mut RepoState> {
        self.state.repo.as_deref_mut()
    }

    pub fn repo(&self) -> Option<&RepoState> {
        self.state.repo.as_deref()
    }

    pub fn repo_if(&self, id: RepoId) -> Option<&RepoState> {
        self.repo().filter(|r| r.id == id)
    }

    pub fn repo_mut_if(&mut self, id: RepoId) -> Option<&mut RepoState> {
        self.repo_mut().filter(|r| r.id == id)
    }

    pub fn is_current(&self, repo_id: RepoId) -> bool {
        self.repo_if(repo_id).is_some()
    }

    pub(crate) fn handle(&mut self, a: Action) {
        use Action::*;
        match a {
            Startup => self.startup(),
            WindowFocus(f) => self.window_focus(f),
            // R-93: a link or path from the launch is handled once the repo
            // list has loaded, so a known repo isn't taken for a new one.
            a @ (HandleLaunchArgs { .. } | OpenLink(_)) if self.startup_pending => self.deferred_launch.push(a),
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
            DownloadUpdate => self.download_update(true),
            CancelUpdateDownload => self.cancel_update_download(),
            InstallUpdate => self.install_update(),
            ShowCrashReport { report, all } => self.show_crash_report(report, all),
            AcknowledgeCrashReports(all) => self.acknowledge_crash_reports(all),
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
            ShowRepoInFileManager(id) => self.show_repo_in_file_manager(id),
            ViewOnGitHub => self.view_on_github(),
            WriteCommitGraph => self.write_commit_graph(),

            RefreshStatus => self.refresh_status(),
            SelectFile(p) => self.select_file(p),
            SetFileChecked { path, checked } => self.set_file_checked(&path, checked),
            SetAllChecked(c) => self.set_all_checked(c),
            SetFilesChecked { paths, checked } => {
                for p in &paths {
                    self.set_file_checked(p, checked);
                }
            }
            SetLinesSelected { path, lines, on, fingerprint } => self.set_lines_selected(&path, &lines, on, fingerprint),
            LoadLargeDiff => self.load_large_diff(),
            DiscardFiles(p) => self.discard_files(p, true),
            DiscardFilesNoBackup(p) => self.discard_files(p, false),
            DiscardSelectedLines { path, lines, fingerprint } => self.discard_lines(path, lines, fingerprint),
            IgnorePath(p) => self.ignore(gh_rustop_git::ops::gitignore_pattern_for_path(&p)),
            IgnoreExtension(ext) => self.ignore(format!("*.{}", ext.trim_start_matches('.'))),
            Commit { summary, description, amend, co_authors } => self.commit(summary, description, amend, co_authors),
            UndoLastCommit { expected, branch } => self.undo_last_commit(expected, branch),
            UndoRewrite(id) => self.undo_backup(id, false),
            RestoreBackup(id) => self.undo_backup(id, true),
            DismissUndo => {
                if let Some(r) = self.repo_mut() {
                    r.undo = None;
                }
            }
            SaveDraft { summary, description, branch } => self.save_draft(summary, description, branch),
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
            ReadFileHistory(query) => self.read_file_history(query),
            OpenFileCommit { id, path } => {
                self.select_tab(Tab::History);
                self.select_commit_at(Some(id), Some(path));
            }
            LoadGraph(anchor) => self.load_graph(anchor),
            LoadGraphMore => self.load_graph_more(),
            SearchGraph(q) => self.search_graph(q),
            SetGraphOptions(o) => self.set_graph_options(o),
            CreateBranchFrom { name, oid, checkout } => self.create_branch_from(name, oid, checkout),
            CreateTag { name, oid } => self.create_tag(name, oid),
            DeleteTag(n) => self.delete_tag(n),
            CheckoutCommit(oid) => {
                self.switch_to(SwitchTarget::Detached(oid), None);
            }
            RevertCommit(oid) => self.revert_commit(oid),
            ResetToCommit(oid) => self.reset_to_commit(oid),
            RewordCommit { oid, message } => self.reword(oid, message),
            SquashCommits { target, sources, message } => self.squash(target, sources, message),
            MoveCommit { oid, to } => self.move_commit(oid, to),
            CherryPickOnto { branch, oids } => {
                self.switch_to(SwitchTarget::CherryPickOnto { branch, oids }, None);
            }

            SwitchBranch(b) => {
                self.switch_to(SwitchTarget::Branch(b), None);
            }
            SwitchTo { target, bring_changes } => {
                if self.discard_stale_prompt() {
                    return;
                }
                let link = match &self.state.prompt {
                    Some(Prompt::SwitchWithChanges { link, .. }) => *link,
                    _ => None,
                };
                self.clear_prompt_if(|p| matches!(p, Prompt::SwitchWithChanges { .. }));
                let repo_id = self.repo().map(|r| r.id);
                let start = self.with_link(link, |e| e.switch_to(target, Some(bring_changes)));
                if let Some(id) = repo_id.filter(|_| link.is_some()) {
                    self.after_link_switch_started(id, link, start);
                }
            }
            CreateBranch { name, from_current } => self.create_branch(name, from_current),
            RenameBranch { old, new } => self.rename_branch(old, new),
            DeleteBranch { name, delete_remote, force } => self.delete_branch(name, delete_remote, force),
            MergeBranch { branch, squash } => self.merge_branch(branch, squash),
            RebaseOnto(b) => self.rebase_onto(b),
            Compare(b) => self.compare(b),
            PreviewMerge(b) => self.preview_merge(b, self.compare_gen),

            Fetch => self.fetch(true),
            Pull => self.pull(None),
            PullAll => self.pull_all(),
            PullWith { rebase, remember } => {
                if self.discard_stale_prompt() {
                    return;
                }
                self.clear_prompt_if(|p| matches!(p, Prompt::PullDiverged));
                if remember {
                    if let Some(r) = self.repo() {
                        let _ = self.store.set_answer(r.id, "pull", Some(if rebase { "rebase" } else { "merge" }));
                    }
                }
                self.pull(Some(rebase))
            }
            PullRebaseMerges => self.pull_mode(Some(gh_rustop_git::ops::PullMode::RebaseMerges)),
            Push => self.push(),
            ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls } => {
                if self.discard_stale_prompt() {
                    return;
                }
                self.clear_prompt_if(|p| matches!(p, Prompt::ForcePush { .. }));
                self.force_push(ForcePushTarget { branch, local_oid, remote, remote_branch, upstream_oid, push_urls })
            }
            PublishBranch => self.publish_branch(None),

            StashSelected { picks, name } => self.stash_selected(picks, name),
            OpenStash(oid) => self.open_stash(oid),
            SelectStashFile(i) => self.select_stash_file(i),
            RestoreStashFile(entry) => self.restore_stash_file(*entry),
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
            CancelSignIn => self.cancel_sign_in(),
            ClearSignInError => {
                if !self.state.account.sign_in_busy {
                    self.state.account.sign_in_error = None;
                    if !self.state.account.signing_in {
                        self.state.account.error = None;
                    }
                }
            }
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
            CheckoutPullRequest(n) => {
                self.checkout_pr(n, None);
            }
            CheckoutPullRequestAs { number, branch } => {
                if self.discard_stale_prompt() {
                    return;
                }
                let link = match &self.state.prompt {
                    Some(Prompt::PrBranchName { link, .. }) => *link,
                    _ => None,
                };
                self.clear_prompt_if(|p| matches!(p, Prompt::PrBranchName { .. }));
                let repo_id = self.repo().map(|r| r.id);
                let start = self.with_link(link, |e| e.checkout_pr(number, Some(branch)));
                if let Some(id) = repo_id.filter(|_| link.is_some()) {
                    self.after_link_switch_started(id, link, start);
                }
            }
            RerunFailedChecks(n) => self.rerun_failed_checks(n),
            SetPrBaseRemote { repo_id, remote } => self.set_pr_base_remote(repo_id, remote),
            CreatePullRequest => self.create_pull_request(),
            SubmitNewPullRequest(new) => self.submit_new_pull_request(new),
            ShowClosedPullRequests(closed) => self.show_closed_pull_requests(closed),
            OpenPullRequest { number, files } => self.open_pull_request(number, files),
            SelectPrFile(i) => self.select_pr_file(i),
            ChangeReviewDrafts { number, remove, add } => self.change_review_drafts(number, remove, add),
            LoadPrChoices => self.load_pr_choices(),
            ChangePullRequest { number, change } => self.change_pull_request(number, change),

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

            ForPrompt { prompt_id, repo_id, action } => {
                // V2-7: check the prompt's own repo scope rather than assuming
                // `state.selected` is currently open (global/link prompts must
                // remain answerable while a missing repo is selected).
                let repo_ok =
                    repo_id == self.state.prompt_repo && self.state.prompt_repo.is_none_or(|id| self.state.selected == Some(id) && self.is_current(id));
                if self.state.prompt_id == prompt_id && repo_ok {
                    self.handle(*action);
                } else {
                    tracing::info!(prompt_id, "dropped an answer to a prompt that is no longer shown");
                }
            }
            ForRepo { repo_id, action } => {
                if self.state.selected == Some(repo_id) && self.repo().map(|r| r.id) == Some(repo_id) {
                    self.handle(*action);
                } else {
                    tracing::info!(repo_id, "dropped an action for a repo that is no longer selected");
                }
            }
        }
    }

    fn helper_prompt_id(p: &Prompt) -> Option<u64> {
        match p {
            Prompt::EditMessage { request_id, .. } | Prompt::Askpass { request_id, .. } => Some(*request_id),
            _ => None,
        }
    }

    fn is_helper_prompt(p: &Prompt) -> bool {
        Self::helper_prompt_id(p).is_some()
    }

    pub fn set_prompt(&mut self, prompt: Prompt, repo_id: Option<RepoId>) {
        let incoming_helper = Self::is_helper_prompt(&prompt);
        let current_helper = self.state.prompt.as_ref().is_some_and(Self::is_helper_prompt);
        if current_helper {
            self.prompt_queue.push_back((prompt, repo_id));
            return;
        } else if incoming_helper {
            if let Some(prev) = self.state.prompt.take() {
                let prev_repo = self.state.prompt_repo.take();
                self.prompt_queue.push_front((prev, prev_repo));
            }
            self.state.prompt = Some(prompt);
            self.state.prompt_repo = repo_id;
        } else {
            self.state.prompt = Some(prompt);
            self.state.prompt_repo = repo_id;
        }
        self.state.prompt_id = self.id();
    }

    pub fn clear_prompt_if(&mut self, pred: impl FnOnce(&Prompt) -> bool) {
        if self.state.prompt.as_ref().is_some_and(pred) {
            self.take_prompt();
        }
    }

    pub fn take_prompt(&mut self) -> Option<(Prompt, Option<RepoId>)> {
        let prompt = self.state.prompt.take()?;
        let repo_id = self.state.prompt_repo.take();
        self.promote_queued_prompt();
        // Whatever shows next (or nothing) is a new prompt (R-159).
        self.state.prompt_id = self.id();
        Some((prompt, repo_id))
    }

    fn promote_queued_prompt(&mut self) {
        if let Some(idx) = self.prompt_queue.iter().position(|(p, _)| Self::is_helper_prompt(p)) {
            if let Some((prompt, repo_id)) = self.prompt_queue.remove(idx) {
                self.state.prompt = Some(prompt);
                self.state.prompt_repo = repo_id;
            }
            return;
        }
        while let Some((prompt, repo_id)) = self.prompt_queue.pop_front() {
            if repo_id.is_none() || repo_id == self.state.selected {
                self.state.prompt = Some(prompt);
                self.state.prompt_repo = repo_id;
                break;
            }
        }
    }

    pub fn discard_stale_prompt(&mut self) -> bool {
        if self.state.prompt_repo.is_some_and(|id| !self.is_current(id)) {
            self.take_prompt();
            return true;
        }
        false
    }

    fn dismiss_prompt(&mut self) {
        if let Some(id) = self.state.prompt.as_ref().and_then(Self::helper_prompt_id) {
            self.answer_helper(id, HelperResponse::Cancelled);
        } else {
            // R-105: the checkout a link was waiting on won't happen.
            if let Some(Prompt::SwitchWithChanges { link: Some(link), .. } | Prompt::PrBranchName { link: Some(link), .. }) = &self.state.prompt
                && self.pending_link_file.as_ref().is_some_and(|(t, ..)| t == link)
            {
                self.pending_link_file = None;
            }
            self.take_prompt();
        }
    }

    pub fn update_settings(&mut self, s: Settings) {
        let path = self.dirs.settings_file();
        if let Err(e) = s.save(&path) {
            self.error_text("Couldn't save settings", &e.to_string(), None);
        }
        let links_changed = s.advanced.handle_links != self.state.settings.advanced.handle_links;
        let auto_dl_enabled = !self.state.settings.advanced.auto_download_updates && s.advanced.auto_download_updates;
        self.state.settings = Arc::new(s);
        let def_branch = self.default_branch();
        if let Some(r) = self.state.repo.as_deref_mut() {
            r.default_branch = def_branch;
        }
        if links_changed && !self.state.settings.advanced.handle_links {
            let _ = gh_rustop_platform::scheme::unregister(&self.exe);
        }
        if auto_dl_enabled
            && self.state.update.status == UpdateStatus::Available
            && self.state.update.release.as_ref().is_some_and(UpdateRelease::can_self_install)
        {
            self.download_update(false);
        }
        self.schedule_tick();
    }

    // -------------------------------------------------------- helpers IPC

    fn on_helper_request(&mut self, id: u64, req: HelperRequest, reply: std::sync::mpsc::Sender<HelperResponse>) {
        match req {
            HelperRequest::Credential { action, input } => {
                if self.should_refresh_before_credential(&action, &input) {
                    let auth_gen = self.auth_gen;
                    self.refresh_auth(move |e, _| {
                        let resp = if e.auth_gen == auth_gen { e.credential_answer(&action, &input) } else { HelperResponse::Text(String::new()) };
                        let _ = reply.send(resp);
                    });
                } else {
                    let _ = reply.send(self.credential_answer(&action, &input));
                }
            }
            HelperRequest::Askpass { prompt } => {
                self.pending_helpers.insert(id, reply);
                self.set_prompt(Prompt::Askpass { request_id: id, prompt }, None);
            }
            HelperRequest::Editor { initial, .. } => {
                self.pending_helpers.insert(id, reply);
                self.set_prompt(Prompt::EditMessage { request_id: id, initial }, None);
            }
        }
    }

    fn answer_helper(&mut self, id: u64, resp: HelperResponse) {
        if let Some(tx) = self.pending_helpers.remove(&id) {
            let _ = tx.send(resp);
        }
        self.prompt_queue.retain(|(p, _)| Self::helper_prompt_id(p) != Some(id));
        self.clear_prompt_if(|p| Self::helper_prompt_id(p) == Some(id));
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
            self.maybe_refresh_token();
            self.refresh_status();
            self.refresh_refs();
            self.refresh_other_summaries();
            // §5.6: on focus, fetch if the last one was over 10 minutes ago
            // (longer after failures).
            self.background_fetch_if_due(Duration::from_secs(600));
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
                    if tx.send(Msg::Tick).is_err() {
                        break;
                    }
                }
            })
            .abort_handle(),
        );
    }

    fn tick(&mut self) {
        if !self.state.focused || self.is_installing_update() {
            return;
        }
        let prev_fetch = self.repo().and_then(|r| r.busy.as_ref()).map(|b| b.started);
        let prev_pr = self.repo().map(|r| r.prs.loading);
        let prev_upd = self.state.update.status.clone();
        self.maybe_refresh_token();
        let interval = Duration::from_secs(u64::from(self.state.settings.behaviour.fetch_interval_minutes) * 60);
        self.background_fetch_if_due(interval);
        if self.state.tab == Tab::PullRequests && self.last_pr_refresh.map(|t| t.elapsed() > Duration::from_secs(300)).unwrap_or(true) {
            self.refresh_pull_requests(false);
        }
        if self.os_integration
            && self.state.settings.advanced.check_for_updates
            && self.last_update_check.is_some_and(|t| t.elapsed() >= Duration::from_secs(86_400))
        {
            self.check_updates(false);
        }
        let changed = self.repo().and_then(|r| r.busy.as_ref()).map(|b| b.started) != prev_fetch
            || self.repo().map(|r| r.prs.loading) != prev_pr
            || self.state.update.status != prev_upd
            || self.repo().is_some_and(|r| r.last_fetch.is_some());
        if changed {
            self.dirty = true;
        }
    }

    /// Starts a background fetch of the selected repo if one is due (§5.6):
    /// background fetching is on, the last fetch of this repo is at least
    /// `base` ago (with exponential back-off after failures, R-95), nothing
    /// else is running, and its remotes are known.
    pub fn background_fetch_if_due(&mut self, base: Duration) {
        if self.state.settings.behaviour.fetch_interval_minutes == 0 || self.is_installing_update() {
            return;
        }
        let Some(r) = self.repo() else { return };
        if r.busy.is_some() || !self.fetch_schedule.get(&r.id).copied().unwrap_or_default().due(base) {
            return;
        }
        self.fetch(false);
    }

    /// Records a finished fetch of `repo_id` (R-95).
    pub(crate) fn record_fetch(&mut self, repo_id: RepoId, ok: bool) {
        let sched = self.fetch_schedule.entry(repo_id).or_default();
        sched.last = Some(Instant::now());
        sched.failures = if ok { 0 } else { sched.failures.saturating_add(1) };
        let sched = *sched;
        if let Some(rs) = self.repo_mut_if(repo_id) {
            rs.last_fetch = sched.last;
            rs.fetch_failures = sched.failures;
        }
    }

    pub fn scheduled_refresh(&mut self, repo_id: RepoId, open_gen: u64) {
        if self.refresh_scheduled || self.open_gen != open_gen || !self.is_current(repo_id) {
            return;
        }
        self.refresh_scheduled = true;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                if e.open_gen != open_gen || !e.is_current(repo_id) {
                    return;
                }
                e.refresh_scheduled = false;
                if !e.state.focused {
                    return;
                }
                e.refresh_status();
                e.refresh_refs();
            })));
        });
    }
}

/// The worker behind one `WriteQueue`. Each job runs in its own task so a
/// panic still reports completion and doesn't wedge the queue. It exits
/// once the engine drops the queue (no sender left).
fn spawn_queue_worker(key: QueueKey, engine: mpsc::UnboundedSender<Msg>) -> mpsc::UnboundedSender<(u64, Job)> {
    let (tx, mut rx) = mpsc::unbounded_channel::<(u64, Job)>();
    tokio::spawn(async move {
        while let Some((seq, job)) = rx.recv().await {
            let apply = match tokio::spawn(job).await {
                Ok(a) => Some(a),
                Err(err) => {
                    tracing::error!(error = %err, "queued write panicked");
                    None
                }
            };
            let key = key.clone();
            let msg = Msg::Apply(Box::new(move |e: &mut Engine| {
                e.finish_write(&key, seq);
                if let Some(a) = apply {
                    a(e);
                }
            }));
            if engine.send(msg).is_err() {
                break;
            }
        }
    });
    tx
}

/// Converts any error into a `GitError` for display.
pub(crate) fn other(e: impl std::fmt::Display) -> GitError {
    GitError::new(GitErrorKind::Other, e.to_string())
}

pub(crate) fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    pub(crate) fn controller(dir: &Path) -> Controller {
        let dirs = AppDirs { config: dir.join("config"), data: dir.join("data"), cache: dir.join("cache") };
        Controller::start_on(
            tokio::runtime::Handle::current(),
            ControllerConfig {
                dirs,
                exe: PathBuf::new(),
                settings: Settings::default(),
                settings_error: None,
                in_memory_db: true,
                git_env: Vec::new(),
                helpers: false,
                os_integration: false,
            },
            Arc::new(|| {}),
        )
    }

    fn select_test_repo(ctrl: &Controller, dir: &Path, prs: Vec<gh_rustop_github::PullRequest>, base_url: &str) {
        let paths = gh_rustop_git::RepoPaths { workdir: dir.to_path_buf(), git_dir: dir.join(".git"), common_dir: dir.join(".git") };
        let mut repo = RepoState::new(1, paths, "repo".into());
        repo.prs.list = Arc::new(prs);
        repo.prs.base_remote = Some("origin".into());
        repo.remotes = Arc::new(vec![gh_rustop_git::refs::Remote { name: "origin".into(), fetch_url: Some(base_url.into()), push_url: None }]);
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    e.runner = GitRunner::new("missing-test-git");
                    e.state.selected = Some(repo.id);
                    e.state.repo = Some(Box::new(repo));
                })))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn checkout_pr_rejects_invalid_api_head_and_fork_data() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let fork = gh_rustop_github::PullRequest {
            number: 1,
            title: "Fork PR".into(),
            url: "https://github.com/o/r/pull/1".into(),
            status: gh_rustop_github::PrStatus::Open,
            is_draft: false,
            author: None,
            author_avatar: None,
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            head_ref: "feature/one".into(),
            base_ref: "main".into(),
            head_repo: Some("fork/r".into()),
            head_repo_clone_url: Some("https://github.com/fork/r.git".into()),
            head_repo_ssh_url: Some("git@github.com:fork/r.git".into()),
            head_owner: Some("fork".into()),
            is_cross_repository: true,
            maintainer_can_modify: false,
            head_oid: None,
            checks_state: None,
            checks: Vec::new(),
        };
        let prs = vec![
            gh_rustop_github::PullRequest { is_cross_repository: false, head_ref: "feature:main".into(), ..fork.clone() },
            gh_rustop_github::PullRequest { number: 2, head_owner: Some("fork/owner".into()), ..fork.clone() },
            gh_rustop_github::PullRequest { number: 3, head_repo_ssh_url: Some("git@other.example:fork/r.git".into()), ..fork },
        ];
        select_test_repo(&ctrl, dir.path(), prs, "git@github.com:o/r.git");
        for number in 1..=3 {
            ctrl.send(Action::CheckoutPullRequest(number));
        }
        assert!(ctrl.wait_for(Duration::from_secs(2), |s| s.errors.len() == 3).await);
        let s = ctrl.snapshot();
        let messages: Vec<_> = s.errors.iter().map(|banner| banner.message.as_str()).collect();
        for expected in ["invalid branch name", "invalid repository owner", "invalid clone URL"] {
            assert!(messages.iter().any(|m| m.contains(expected)), "{messages:?}");
        }
        assert!(s.repo.as_ref().unwrap().busy.is_none());
    }

    /// Runs `f` on the engine and returns its result.
    pub(crate) async fn on_engine<T: Send + 'static>(ctrl: &Controller, f: impl FnOnce(&mut Engine) -> T + Send + 'static) -> T {
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    let _ = tx.send(f(e));
                })))
                .is_ok()
        );
        rx.await.expect("engine ran the closure")
    }

    #[tokio::test]
    async fn refs_that_change_during_a_graph_build_leave_it_stale() {
        use crate::repos::RefsSnapshot;
        use gh_rustop_git::refs::{self, RefLabel, RefLabelKind};

        let (home, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for args in
            [&["init", "-q", "-b", "main"][..], &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "first"]]
        {
            assert!(std::process::Command::new("git").current_dir(dir.path()).args(args).status().unwrap().success());
        }
        let paths = gh_rustop_git::repo::discover(dir.path()).unwrap();
        let ctrl = controller(home.path());
        let snapshot = {
            let paths = paths.clone();
            move || {
                let r = refs::read_all(&paths).unwrap();
                RefsSnapshot { head: r.head, branches: r.branches, tags: r.tags, remotes: r.remotes, labels: r.labels }
            }
        };
        on_engine(&ctrl, move |e| {
            e.state.selected = Some(1);
            e.state.repo = Some(Box::new(RepoState::new(1, paths, "repo".into())));
            e.apply_refs(snapshot(), Vec::new());
            e.load_graph(None);
            // The build finishes after this, and never sees the new branch.
            let mut late = snapshot();
            late.labels.by_commit.values_mut().next().unwrap().push(RefLabel { name: "late".into(), kind: RefLabelKind::Local });
            e.apply_refs(late, Vec::new());
        })
        .await;
        for stale in [true, false] {
            let built = async {
                while on_engine(&ctrl, |e| e.repo().unwrap().graph_build.is_some()).await {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), built).await.unwrap();
            assert_eq!(on_engine(&ctrl, |e| e.repo().unwrap().graph.as_ref().unwrap().stale).await, stale);
            // Nothing changes during the next build.
            on_engine(&ctrl, |e| e.load_graph(None)).await;
        }
    }

    // R-159: an answer reaches only the prompt it was given for, and only
    // while its repo is still selected.
    #[tokio::test]
    async fn prompt_answers_only_reach_the_prompt_they_were_for() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_test_repo(&ctrl, dir.path(), Vec::new(), "https://github.com/o/r.git");
        let first = on_engine(&ctrl, |e| {
            e.set_prompt(Prompt::PullDiverged, Some(1));
            e.state.prompt_id
        })
        .await;
        let second = on_engine(&ctrl, |e| {
            e.take_prompt();
            e.set_prompt(Prompt::PullDiverged, Some(1));
            e.state.prompt_id
        })
        .await;
        assert_ne!(first, second);
        ctrl.send(Action::ForPrompt { prompt_id: first, repo_id: Some(1), action: Box::new(Action::DismissPrompt) });
        ctrl.send(Action::ForPrompt { prompt_id: second, repo_id: Some(2), action: Box::new(Action::DismissPrompt) });
        let (shown, id) = on_engine(&ctrl, |e| (e.state.prompt.is_some(), e.state.prompt_id)).await;
        assert!(shown, "a stale answer dismissed the new prompt");
        assert_eq!(id, second);
        ctrl.send(Action::ForPrompt { prompt_id: second, repo_id: Some(1), action: Box::new(Action::DismissPrompt) });
        let (shown, id) = on_engine(&ctrl, |e| (e.state.prompt.is_some(), e.state.prompt_id)).await;
        assert!(!shown);
        assert_ne!(id, second, "clearing the prompt changes its id");
    }

    // R-153: files marked resolved are remembered only within the same
    // operation instance.
    #[tokio::test]
    async fn marked_resolved_is_kept_only_within_one_operation_instance() {
        use gh_rustop_git::conflict::{OperationKind, Resolution, SideNames};
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_test_repo(&ctrl, dir.path(), Vec::new(), "https://github.com/o/r.git");
        let marks = on_engine(&ctrl, |e| {
            let op = OperationKind::Merge { merge_head: "a".repeat(40) };
            let scans = vec![("f".to_string(), Resolution::Unresolved, false)];
            let marked = |e: &Engine| e.repo().and_then(|r| r.conflicts.as_ref()).map(|c| c.files[0].marked_resolved);
            e.repo_mut().unwrap().conflicts = Some(ConflictState {
                op: op.clone(),
                files: vec![ConflictFile { path: "f".into(), resolution: Resolution::Unresolved, marked_resolved: true, delete_modify: false }],
                sides: SideNames { ours: "main".into(), theirs: "side".into() },
                fingerprint: Some("merge:a".into()),
            });
            e.apply_status(Default::default(), Some((op.clone(), Some("merge:a".into()))), scans.clone(), None, None);
            let same = marked(e);
            e.apply_status(Default::default(), Some((op, Some("merge:b".into()))), scans, None, None);
            (same, marked(e))
        })
        .await;
        assert_eq!(marks, (Some(true), Some(false)));
    }

    // R-162: deleting a local branch named like a remote one closes the
    // comparison instead of retargeting it to the remote branch.
    #[tokio::test]
    async fn compare_never_retargets_to_a_remote_branch_of_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_test_repo(&ctrl, dir.path(), Vec::new(), "https://github.com/o/r.git");
        let still_open = on_engine(&ctrl, |e| {
            let branch = |is_remote: bool, oid: &str| gh_rustop_git::refs::Branch {
                name: "origin/topic".into(),
                full_name: if is_remote { "refs/remotes/origin/topic".into() } else { "refs/heads/origin/topic".into() },
                oid: oid.into(),
                is_remote,
                upstream: None,
                upstream_remote: None,
                upstream_branch: None,
                ahead: 0,
                behind: 0,
                tip_time: 0,
                tip_summary: String::new(),
            };
            let r = e.repo_mut().unwrap();
            r.compare = Some(CompareState { branch: "origin/topic".into(), other_is_remote: false, other_oid: "a".repeat(40), ..Default::default() });
            r.branches = Arc::new(vec![branch(true, &"b".repeat(40))]);
            e.refresh_compare_if_moved();
            e.repo().unwrap().compare.is_some()
        })
        .await;
        assert!(!still_open, "the comparison moved to the remote branch");
    }

    // R-155: an add that read a row removed meanwhile is dropped.
    #[tokio::test]
    async fn add_completing_for_a_removed_repo_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r");
        std::fs::create_dir_all(&repo).unwrap();
        let out = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .output()
            .unwrap();
        assert!(out.status.success());
        let ctrl = controller(dir.path());
        let repo2 = repo.clone();
        let id = on_engine(&ctrl, move |e| {
            let paths = gh_rustop_git::repo::discover(&repo2).unwrap();
            let id = e.store.add_repo(&paths.workdir, "r", None, &[]).unwrap();
            // Removed after the add's read (the row is still there for it).
            e.removed_ids.insert(id);
            e.add_local_repo(repo2, true);
            id
        })
        .await;
        ctrl.flush().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        ctrl.flush().await;
        let s = ctrl.snapshot();
        assert!(!s.repos.iter().any(|r| r.record.id == id), "the removed repo came back");
        assert_ne!(s.selected, Some(id));
    }

    #[tokio::test]
    async fn add_upstream_remote_rejects_invalid_api_clone_url() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_test_repo(&ctrl, dir.path(), Vec::new(), "https://github.com/fork/r.git");
        ctrl.send(Action::AddUpstreamRemote { repo_id: 1, url: "https://github.com/o/r?unexpected=1".into() });
        assert!(ctrl.wait_for(Duration::from_secs(2), |s| s.errors.iter().any(|banner| banner.message.contains("invalid upstream clone URL"))).await);
        assert!(ctrl.snapshot().repo.as_ref().unwrap().busy.is_none());
    }

    #[tokio::test]
    async fn helper_prompt_survives_incoming_prompts_and_unblocks_requests() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let (answer_tx, answer_rx) = std::sync::mpsc::channel();
        let (dismiss_tx, dismiss_rx) = std::sync::mpsc::channel();
        let (queued_tx, queued_rx) = std::sync::mpsc::channel();
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    e.on_helper_request(1, HelperRequest::Askpass { prompt: "First question".into() }, answer_tx);
                    e.set_prompt(Prompt::SchemeOwnedByOther { owner: "Other app".into() }, None);
                    e.on_helper_request(2, HelperRequest::Editor { initial: "Draft".into(), file_name: "MERGE_MSG".into() }, dismiss_tx);
                    e.on_helper_request(3, HelperRequest::Askpass { prompt: "Queued question".into() }, queued_tx);
                    e.answer_helper(3, HelperResponse::Cancelled);
                })))
                .is_ok()
        );
        ctrl.send(Action::ConfirmAddFoundRepo);
        ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
        ctrl.flush().await;
        let timeout = Duration::from_secs(2);
        assert!(matches!(ctrl.snapshot().prompt, Some(Prompt::Askpass { request_id: 1, .. })));
        assert_eq!(queued_rx.try_recv().unwrap(), HelperResponse::Cancelled);

        ctrl.send(Action::AnswerAskpass { request_id: 1, answer: Some("answer".into()) });
        // Helper prompts take priority over non-helper prompts so Git isn't blocked behind an unrelated modal.
        assert!(ctrl.wait_for(timeout, |s| matches!(s.prompt, Some(Prompt::EditMessage { request_id: 2, .. }))).await);
        assert_eq!(answer_rx.try_recv().unwrap(), HelperResponse::Text("answer".into()));
        ctrl.send(Action::DismissPrompt);
        assert!(ctrl.wait_for(timeout, |s| matches!(s.prompt, Some(Prompt::SchemeOwnedByOther { .. }))).await);
        assert_eq!(dismiss_rx.try_recv().unwrap(), HelperResponse::Cancelled);
        ctrl.send(Action::DismissPrompt);
        assert!(ctrl.wait_for(timeout, |s| s.prompt.is_none()).await);
    }

    #[tokio::test]
    async fn helper_prompt_preempts_and_restores_normal_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    e.set_prompt(Prompt::SchemeOwnedByOther { owner: "Other app".into() }, None);
                    e.on_helper_request(1, HelperRequest::Askpass { prompt: "Passphrase".into() }, tx);
                })))
                .is_ok()
        );
        ctrl.flush().await;
        assert!(matches!(ctrl.snapshot().prompt, Some(Prompt::Askpass { request_id: 1, .. })));
        ctrl.send(Action::AnswerAskpass { request_id: 1, answer: Some("secret".into()) });
        let timeout = Duration::from_secs(2);
        assert!(ctrl.wait_for(timeout, |s| matches!(s.prompt, Some(Prompt::SchemeOwnedByOther { .. }))).await);
        assert_eq!(rx.try_recv().unwrap(), HelperResponse::Text("secret".into()));
    }

    #[tokio::test]
    async fn deselecting_repo_cancels_refs_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let refs = tokio::spawn(std::future::pending::<()>());
        let search = tokio::spawn(std::future::pending::<()>());
        let refs_abort = refs.abort_handle();
        let search_abort = search.abort_handle();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_flag = cancel.clone();
        let path = dir.path().join("other");
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    let id = e.store.add_repo(&path, "other", None, &[]).unwrap();
                    let record = e.store.repo_by_path(&path).unwrap().unwrap();
                    e.state.repos = Arc::new(vec![RepoEntry { record, missing: false, summary: Default::default() }]);
                    e.state.selected = Some(id + 1);
                    e.refs_task = Some(refs_abort);
                    e.search_task = Some(search_abort);
                    e.search_cancel = Some(cancel_flag);
                    e.select_repo(id);
                    let _ = tx.send((e.refs_task.is_none(), e.search_task.is_none(), e.search_cancel.is_none()));
                })))
                .is_ok()
        );
        assert_eq!(rx.await.unwrap(), (true, true, true));
        assert!(cancel.load(Ordering::Relaxed));
        assert!(tokio::time::timeout(Duration::from_secs(2), refs).await.unwrap().unwrap_err().is_cancelled());
        assert!(tokio::time::timeout(Duration::from_secs(2), search).await.unwrap().unwrap_err().is_cancelled());
    }

    // R-155: a repo-list read that started before a removal can't put the
    // removed repo back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_repo_list_read_cannot_resurrect_removed_repo() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let path = dir.path().join("gone");
        std::fs::create_dir_all(&path).unwrap();
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    let id = e.store.add_repo(&path, "gone", None, &[]).unwrap();
                    let record = e.store.repo_by_path(&path).unwrap().unwrap();
                    e.state.repos = Arc::new(vec![RepoEntry { record, missing: false, summary: Default::default() }]);
                    e.reload_repo_list();
                    // Let the read finish (it still sees the row) before removing.
                    std::thread::sleep(Duration::from_millis(300));
                    e.remove_repo(id, false);
                })))
                .is_ok()
        );
        ctrl.flush().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        ctrl.flush().await;
        assert!(ctrl.snapshot().repos.is_empty(), "a stale list read resurrected the removed repo");
    }

    fn git_env() -> Vec<(String, String)> {
        [
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_AUTHOR_NAME", "T"),
            ("GIT_AUTHOR_EMAIL", "t@example.com"),
            ("GIT_COMMITTER_NAME", "T"),
            ("GIT_COMMITTER_EMAIL", "t@example.com"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").current_dir(dir).envs(git_env()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // R-157: a pull request fetched for repo A is still checked out in A
    // after the user switched to repo B, and B is left alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetched_pull_request_is_checked_out_in_its_repo_after_switching() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = AppDirs { config: dir.path().join("config"), data: dir.path().join("data"), cache: dir.path().join("cache") };
        let ctrl = Controller::start_on(
            tokio::runtime::Handle::current(),
            ControllerConfig {
                dirs,
                exe: PathBuf::new(),
                settings: Settings::default(),
                settings_error: None,
                in_memory_db: true,
                git_env: git_env(),
                helpers: false,
                os_integration: false,
            },
            Arc::new(|| {}),
        );
        let remote = dir.path().join("remote.git");
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for d in [&a, &b] {
            std::fs::create_dir_all(d).unwrap();
            git(d, &["init", "-q", "-b", "main"]);
            git(d, &["commit", "-q", "--allow-empty", "-m", "first"]);
        }
        git(dir.path(), &["init", "-q", "--bare", remote.to_str().unwrap()]);
        git(&a, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(&a, &["checkout", "-q", "-b", "feature"]);
        git(&a, &["commit", "-q", "--allow-empty", "-m", "pr work"]);
        let pr_head = git(&a, &["rev-parse", "HEAD"]);
        git(&a, &["push", "-q", "origin", "feature", "main"]);
        git(&a, &["checkout", "-q", "main"]);
        git(&a, &["branch", "-q", "-D", "feature"]);
        let b_head = git(&b, &["rev-parse", "HEAD"]);
        let pr = gh_rustop_github::PullRequest {
            number: 1,
            title: "PR".into(),
            url: "https://github.com/o/r/pull/1".into(),
            status: gh_rustop_github::PrStatus::Open,
            is_draft: false,
            author: None,
            author_avatar: None,
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            head_ref: "feature".into(),
            base_ref: "main".into(),
            head_repo: Some("o/r".into()),
            head_repo_clone_url: None,
            head_repo_ssh_url: None,
            head_owner: Some("o".into()),
            is_cross_repository: false,
            maintainer_can_modify: false,
            head_oid: None,
            checks_state: None,
            checks: Vec::new(),
        };
        let (a2, b2, remote2) = (a.clone(), b.clone(), remote.clone());
        assert!(
            ctrl.tx
                .send(Msg::Apply(Box::new(move |e| {
                    let mut entries = Vec::new();
                    let mut states = Vec::new();
                    for (p, name) in [(&a2, "a"), (&b2, "b")] {
                        let id = e.store.add_repo(p, name, None, &[]).unwrap();
                        entries.push(RepoEntry { record: e.store.repo_by_path(p).unwrap().unwrap(), missing: false, summary: Default::default() });
                        states.push(RepoState::new(id, gh_rustop_git::repo::open(p).unwrap(), name.into()));
                    }
                    e.state.repos = Arc::new(entries);
                    let mut rb = states.pop().unwrap();
                    let mut ra = states.pop().unwrap();
                    ra.prs.list = Arc::new(vec![pr]);
                    ra.prs.base_remote = Some("origin".into());
                    ra.remotes = Arc::new(vec![gh_rustop_git::refs::Remote {
                        name: "origin".into(),
                        fetch_url: Some(remote2.to_string_lossy().into()),
                        push_url: None,
                    }]);
                    rb.status_loaded = true;
                    e.state.selected = Some(ra.id);
                    e.state.repo = Some(Box::new(ra));
                    e.checkout_pr(1, None);
                    // The user switches to B while the fetch is queued.
                    e.state.selected = Some(rb.id);
                    e.state.repo = Some(Box::new(rb));
                })))
                .is_ok()
        );
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(15) {
            let out = std::process::Command::new("git").current_dir(&a).envs(git_env()).args(["symbolic-ref", "-q", "HEAD"]).output().unwrap();
            if String::from_utf8_lossy(&out.stdout).trim() == "refs/heads/feature" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let errors: Vec<_> = ctrl.snapshot().errors.iter().map(|x| x.message.clone()).collect();
        assert_eq!(git(&a, &["symbolic-ref", "HEAD"]), "refs/heads/feature", "errors: {errors:?}");
        assert_eq!(git(&a, &["rev-parse", "HEAD"]), pr_head);
        assert_eq!(git(&b, &["rev-parse", "HEAD"]), b_head);
        assert_eq!(git(&b, &["symbolic-ref", "HEAD"]), "refs/heads/main");
        ctrl.flush().await;
        assert!(ctrl.wait_for(Duration::from_secs(2), |s| s.toasts.iter().any(|(_, t)| t.contains("Checked out pull request #1 in a"))).await);
    }

    /// A GitHub API base nothing listens on, so requests fail at once.
    fn closed_api_base() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    }

    /// Selects a repo (with a database row) whose remotes are `remotes`.
    async fn select_github_repo(ctrl: &Controller, dir: &Path, remotes: &[(&str, &str)]) -> RepoId {
        let remotes: Vec<gh_rustop_git::refs::Remote> =
            remotes.iter().map(|(n, u)| gh_rustop_git::refs::Remote { name: (*n).into(), fetch_url: Some((*u).into()), push_url: None }).collect();
        let dir = dir.to_path_buf();
        on_engine(ctrl, move |e| {
            let id = e.store.add_repo(&dir, "repo", None, &[]).unwrap();
            let paths = gh_rustop_git::RepoPaths { workdir: dir.clone(), git_dir: dir.join(".git"), common_dir: dir.join(".git") };
            let mut repo = RepoState::new(id, paths, "repo".into());
            repo.remotes = Arc::new(remotes);
            e.runner = GitRunner::new("missing-test-git");
            e.state.selected = Some(id);
            e.state.repo = Some(Box::new(repo));
            id
        })
        .await
    }

    fn test_user(login: &str) -> gh_rustop_github::User {
        gh_rustop_github::User { login: login.into(), id: 1, name: None, avatar_url: String::new() }
    }

    // R-40 / R-111: a token sign-in cancels a waiting browser sign-in (whose
    // late result is then dropped) and keeps its own error for the dialog.
    #[tokio::test]
    async fn token_sign_in_supersedes_device_flow_and_reports_in_the_dialog() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let base = closed_api_base();
        let stale = on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.device_task = Some(tokio::spawn(std::future::pending::<()>()).abort_handle());
            e.state.account.signing_in = true;
            e.state.account.device_code = Some(gh_rustop_github::DeviceCode {
                device_code: "d".into(),
                user_code: "U".into(),
                verification_uri: "https://github.com/login/device".into(),
                expires_in: 900,
                interval: 5,
            });
            let stale = e.auth_gen;
            e.sign_in_with_token("  ghp_test  ".into());
            assert!(e.device_task.is_none(), "the device flow task was cancelled");
            assert!(!e.state.account.signing_in);
            assert!(e.state.account.device_code.is_none());
            assert!(e.state.account.sign_in_busy);
            assert_ne!(e.auth_gen, stale);
            stale
        })
        .await;
        // What the cancelled flow would have reported is dropped.
        let user = on_engine(&ctrl, move |e| {
            crate::github::unless_superseded(stale, |e| e.state.account.user = Some(test_user("late")))(e);
            e.state.account.user.clone()
        })
        .await;
        assert_eq!(user, None);
        assert!(ctrl.wait_for(Duration::from_secs(10), |s| !s.account.sign_in_busy).await);
        let s = ctrl.snapshot();
        assert!(s.account.sign_in_error.is_some(), "the token's error stays for the dialog");
        assert_eq!(s.account.user, None);
        assert_eq!(s.account.signed_in_gen, 0);
        // Reopening the dialog forgets it.
        ctrl.send(Action::ClearSignInError);
        assert!(ctrl.wait_for(Duration::from_secs(2), |s| s.account.sign_in_error.is_none()).await);
    }

    // R-40: signing out drops a browser sign-in that was still running.
    #[tokio::test]
    async fn sign_out_drops_a_pending_device_flow() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let (user, task_gone) = on_engine(&ctrl, |e| {
            e.device_task = Some(tokio::spawn(std::future::pending::<()>()).abort_handle());
            let stale = e.auth_gen;
            e.sign_out();
            crate::github::unless_superseded(stale, |e| e.state.account.user = Some(test_user("late")))(e);
            (e.state.account.user.clone(), e.device_task.is_none())
        })
        .await;
        assert_eq!(user, None);
        assert!(task_gone);
    }

    // R-110: a session-only sign-in forgets the account saved before it, so
    // a restart doesn't sign that one back in.
    #[tokio::test]
    async fn memory_only_sign_in_clears_the_saved_account() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let (saved, memory_only, user, signed_in_gen) = on_engine(&ctrl, |e| {
            e.api_base = Some(closed_api_base());
            e.store.set_ui("account", &serde_json::json!({ "endpoint": "github.com", "login": "old" })).unwrap();
            e.apply_sign_in(test_user("new"), crate::github::StoredAuth::plain("tok".into()), false);
            let saved = e.store.ui::<serde_json::Value>("account").ok().flatten().filter(|v| !v.is_null());
            (saved, e.state.account.memory_only, e.state.account.user.clone(), e.state.account.signed_in_gen)
        })
        .await;
        assert_eq!(saved, None);
        assert!(memory_only);
        assert_eq!(user.map(|u| u.login), Some("new".into()));
        assert_eq!(signed_in_gen, 1);
    }

    // R-107: after a rate limit, background refreshes don't call GitHub and
    // a manual one says how long to wait.
    #[tokio::test]
    async fn rate_limit_backoff_skips_background_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/o/r.git")]).await;
        let (bg_loading, manual_loading, toasts, until) = on_engine(&ctrl, |e| {
            e.api_base = Some(closed_api_base());
            e.set_token_for_test("t");
            let err = gh_rustop_github::ApiError::RateLimited { reset_at: now() + 600 };
            e.api_error("Couldn't load pull requests", &err);
            let until = e.rate_limited_until;
            e.state.toasts.clear();
            e.refresh_pull_requests(false);
            let bg = e.repo().unwrap().prs.loading;
            let bg_toasts = e.state.toasts.len();
            e.refresh_pull_requests(true);
            (bg || bg_toasts > 0, e.repo().unwrap().prs.loading, e.state.toasts.clone(), until)
        })
        .await;
        assert!(!bg_loading, "a background refresh ran while rate limited");
        assert!(!manual_loading);
        assert!(toasts.iter().any(|(_, t)| t.contains("rate limit") && t.contains("minutes")), "{toasts:?}");
        let wait = until.unwrap().saturating_duration_since(Instant::now());
        assert!(wait > Duration::from_secs(500) && wait <= Duration::from_secs(600), "{wait:?}");
    }

    // R-108: refusals are recorded by PR number (what the Checks dialog
    // reads) and the toast says what actually happened.
    #[tokio::test]
    async fn rerun_refusals_are_keyed_by_pr_number() {
        use crate::github::RerunOutcome;
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let id = select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/o/r.git")]).await;
        let toasts = on_engine(&ctrl, move |e| {
            let mut out = Vec::new();
            e.finish_rerun(id, 5, RerunOutcome { started: 1, denied: 1, err: None });
            out.push((e.repo().unwrap().prs.rerun_denied.contains(&5), e.state.toasts.last().unwrap().1.clone()));
            e.finish_rerun(id, 5, RerunOutcome { started: 0, denied: 2, err: None });
            out.push((e.repo().unwrap().prs.rerun_denied.contains(&5), e.state.toasts.last().unwrap().1.clone()));
            e.finish_rerun(id, 5, RerunOutcome { started: 2, denied: 0, err: None });
            out.push((e.repo().unwrap().prs.rerun_denied.contains(&5), e.state.toasts.last().unwrap().1.clone()));
            out
        })
        .await;
        // R-108: a partial success keeps re-runs available for the PR.
        assert_eq!(toasts[0], (false, "Re-running 1 failed check of #5; GitHub didn't allow re-running 1".into()));
        assert_eq!(toasts[1], (true, "GitHub didn't allow re-running the failed checks of #5".into()));
        assert_eq!(toasts[2], (false, "Re-running 2 failed checks of #5".into()));
    }

    // R-42: with `origin` and `upstream` on GitHub, PRs come from `upstream`
    // only once GitHub confirms `origin` is its fork; the override wins.
    #[tokio::test]
    async fn pr_base_checks_the_fork_parent_and_honours_the_override() {
        use crate::github::{PR_BASE_KEY, PrBase};
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let id = select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/me/r.git"), ("upstream", "https://github.com/parent/r.git")]).await;
        // Unknown and the lookup fails (offline): origin, never a guess.
        on_engine(&ctrl, |e| {
            e.api_base = Some(closed_api_base());
            e.set_token_for_test("t");
            e.refresh_pull_requests(true);
            assert!(e.fork_checks_running.contains("me/r"));
            assert!(!e.repo().unwrap().prs.loading, "the list waits for the fork lookup");
        })
        .await;
        assert!(ctrl.wait_for(Duration::from_secs(10), |s| s.repo.as_ref().unwrap().prs.base_repo == Some(("me".into(), "r".into()))).await);
        let choices = on_engine(&ctrl, move |e| {
            let mut v = Vec::new();
            e.fork_parents.insert("me/r".into(), Some("parent/r".into()));
            v.push(e.pr_base_choice_for_test(id));
            e.fork_parents.insert("me/r".into(), None);
            v.push(e.pr_base_choice_for_test(id));
            e.store.set_answer(id, PR_BASE_KEY, Some("upstream")).unwrap();
            v.push(e.pr_base_choice_for_test(id));
            e.set_pr_base_remote(id, Some("nowhere".into()));
            v.push(e.pr_base_choice_for_test(id));
            e.set_pr_base_remote(id, None);
            v.push(e.pr_base_choice_for_test(id));
            v
        })
        .await;
        let b = |o: &str, r: &str| Some(PrBase::Use(o.into(), "r".into(), r.into()));
        assert_eq!(choices, vec![b("parent", "upstream"), b("me", "origin"), b("parent", "upstream"), b("parent", "upstream"), b("me", "origin")]);
        let s = ctrl.snapshot();
        assert!(s.errors.iter().any(|x| x.message.contains("nowhere isn't a GitHub remote")));
        assert_eq!(s.repo.as_ref().unwrap().prs.base_override, None);
    }

    pub(crate) fn test_pr(number: u64, head_oid: Option<&str>) -> gh_rustop_github::PullRequest {
        gh_rustop_github::PullRequest {
            number,
            title: format!("PR {number}"),
            url: format!("https://github.com/o/r/pull/{number}"),
            status: gh_rustop_github::PrStatus::Open,
            is_draft: false,
            author: None,
            author_avatar: None,
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            head_ref: "fix".into(),
            base_ref: "main".into(),
            head_repo: Some("fork/r".into()),
            head_repo_clone_url: Some("https://github.com/fork/r.git".into()),
            head_repo_ssh_url: Some("git@github.com:fork/r.git".into()),
            head_owner: Some("fork".into()),
            is_cross_repository: true,
            maintainer_can_modify: false,
            head_oid: head_oid.map(String::from),
            checks_state: None,
            checks: Vec::new(),
        }
    }

    // R-40: a PR list fetched with the previous account's token never shows
    // for the account signed in since.
    #[tokio::test]
    async fn pr_list_from_a_previous_account_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let id = select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/o/r.git")]).await;
        let (stale, fresh) = on_engine(&ctrl, move |e| {
            let base = ("o".to_string(), "r".to_string());
            let r = e.repo_mut().unwrap();
            r.prs.base_repo = Some(base.clone());
            r.prs.loading = true;
            let old_gen = e.auth_gen;
            e.bump_auth_gen();
            e.finish_pr_refresh(id, old_gen, base.clone(), false, false, Ok(vec![test_pr(1, None)]));
            let r = e.repo().unwrap();
            let stale = (r.prs.list.len(), r.prs.owner_repo.clone(), r.prs.loading);
            e.finish_pr_refresh(id, e.auth_gen, base, false, false, Ok(vec![test_pr(1, None)]));
            (stale, e.repo().unwrap().prs.list.len())
        })
        .await;
        assert_eq!(stale, (0, None, false), "the old account's list was applied");
        assert_eq!(fresh, 1);
    }

    // R-108: a new push (new head commit) makes re-running worth trying again.
    #[tokio::test]
    async fn new_pr_head_clears_rerun_refusal() {
        use crate::github::RerunOutcome;
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let id = select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/o/r.git")]).await;
        let denied = on_engine(&ctrl, move |e| {
            let base = ("o".to_string(), "r".to_string());
            e.repo_mut().unwrap().prs.base_repo = Some(base.clone());
            e.finish_pr_refresh(id, e.auth_gen, base.clone(), false, false, Ok(vec![test_pr(5, Some("old")), test_pr(6, Some("same"))]));
            e.finish_rerun(id, 5, RerunOutcome { started: 0, denied: 1, err: None });
            e.finish_rerun(id, 6, RerunOutcome { started: 0, denied: 1, err: None });
            let before = e.repo().unwrap().prs.rerun_denied.clone();
            e.finish_pr_refresh(id, e.auth_gen, base, false, false, Ok(vec![test_pr(5, Some("new")), test_pr(6, Some("same"))]));
            (before, e.repo().unwrap().prs.rerun_denied.clone())
        })
        .await;
        assert_eq!(denied.0, [5, 6].into_iter().collect());
        assert_eq!(denied.1, [6].into_iter().collect(), "#5 got a new push; #6 didn't");
    }

    // R-109: a keyring write from a superseded sign-in never runs, and
    // writes are serialized.
    #[test]
    fn keychain_writes_from_superseded_sign_ins_are_skipped() {
        use crate::github::keychain_write_if_current;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        let lock = Arc::new(parking_lot::Mutex::new(()));
        let live = Arc::new(AtomicU64::new(1));
        let writes = AtomicUsize::new(0);
        assert_eq!(keychain_write_if_current(&lock, &live, 1, || writes.fetch_add(1, Ordering::SeqCst)), Some(0));
        // A newer sign-in started: the older one's save is dropped.
        live.store(2, Ordering::SeqCst);
        assert_eq!(keychain_write_if_current(&lock, &live, 1, || writes.fetch_add(1, Ordering::SeqCst)), None);
        assert_eq!(writes.load(Ordering::SeqCst), 1);
        // A write waits for one in progress, then sees it was superseded.
        let guard = lock.lock();
        let (lock2, live2) = (lock.clone(), live.clone());
        let t = std::thread::spawn(move || keychain_write_if_current(&lock2, &live2, 2, || "wrote"));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!t.is_finished(), "the write didn't wait for the lock");
        live.store(3, Ordering::SeqCst);
        drop(guard);
        assert_eq!(t.join().unwrap(), None);
    }

    // R-109: every auth change reaches the keyring workers' copy.
    #[tokio::test]
    async fn auth_changes_update_the_keyring_generation() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let ok = on_engine(&ctrl, |e| {
            let live = |e: &Engine| e.auth_gen_live.load(std::sync::atomic::Ordering::SeqCst);
            let mut ok = live(e) == e.auth_gen;
            e.api_base = Some(closed_api_base());
            e.sign_in_with_token("tok".into());
            ok &= live(e) == e.auth_gen;
            e.cancel_sign_in();
            ok &= live(e) == e.auth_gen;
            e.sign_out();
            ok && live(e) == e.auth_gen
        })
        .await;
        assert!(ok);
    }

    // R-111: closing the Sign in dialog cancels a token check, whose late
    // result is then dropped.
    #[tokio::test]
    async fn cancel_sign_in_drops_a_running_token_check() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let base = closed_api_base();
        let stale = on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.sign_in_with_token("ghp_test".into());
            let stale = e.auth_gen;
            e.state.account.sign_in_error = Some("old".into());
            stale
        })
        .await;
        ctrl.send(Action::CancelSignIn);
        let (busy, error, user, gen_changed) = on_engine(&ctrl, move |e| {
            let changed = e.auth_gen != stale;
            crate::github::unless_superseded(stale, |e| e.state.account.user = Some(test_user("late")))(e);
            (e.state.account.sign_in_busy, e.state.account.sign_in_error.clone(), e.state.account.user.clone(), changed)
        })
        .await;
        assert!(!busy);
        assert_eq!(error, None);
        assert_eq!(user, None);
        assert!(gen_changed);
        // The token check's own (failed) answer is dropped too.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ctrl.snapshot().account.sign_in_error, None);
    }

    // R-39/R-41/R-42: an existing `pr/<n>` with no upstream (e.g. fetched
    // from another base repo's pull ref) isn't silently reused for this PR.
    #[tokio::test]
    async fn checkout_pr_asks_before_reusing_an_untracked_branch() {
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let branch = |upstream: Option<&str>| gh_rustop_git::refs::Branch {
            name: "pr/7".into(),
            full_name: "refs/heads/pr/7".into(),
            oid: "a".repeat(40),
            is_remote: false,
            upstream: upstream.map(String::from),
            upstream_remote: None,
            upstream_branch: None,
            ahead: 0,
            behind: 0,
            tip_time: 0,
            tip_summary: String::new(),
        };
        select_test_repo(&ctrl, dir.path(), vec![test_pr(7, Some(&"b".repeat(40)))], "https://github.com/o/r.git");
        let prompts = on_engine(&ctrl, move |e| {
            let mut out = Vec::new();
            for (b, head) in [(branch(None), "b"), (branch(None), "a"), (branch(Some("refs/remotes/gh-rustop-fork-fork/fix")), "b")] {
                let r = e.repo_mut().unwrap();
                r.branches = Arc::new(vec![b]);
                r.prs.list = Arc::new(vec![test_pr(7, Some(&head.repeat(40)))]);
                e.state.prompt = None;
                e.checkout_pr(7, None);
                out.push(matches!(e.state.prompt, Some(Prompt::PrBranchName { number: 7, .. })));
            }
            out
        })
        .await;
        // Untracked at another commit: ask. At the PR's head, or tracking the
        // PR's head branch: reuse.
        assert_eq!(prompts, vec![true, false, false]);
    }

    pub(crate) async fn spawn_mock_oauth_server(
        handler: impl Fn(String, String) -> (&'static str, String) + Send + Sync + 'static,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("").to_string();
                    let (status, body) = handler(first_line, req);
                    let resp =
                        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn oauth_refresh_coalesces_concurrent_callers_and_rotates_token() {
        use crate::github::StoredAuth;
        use std::sync::atomic::AtomicUsize;

        let refresh_calls = Arc::new(AtomicUsize::new(0));
        let calls = refresh_calls.clone();
        let (base, server) = spawn_mock_oauth_server(move |line, req| {
            assert!(line.starts_with("POST /login/oauth/access_token "), "{line}");
            let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            // Device Flow refreshes send no client_secret.
            assert_eq!(body, serde_json::json!({ "client_id": "Ov23test", "grant_type": "refresh_token", "refresh_token": "ghr_old_token" }));
            calls.fetch_add(1, Ordering::SeqCst);
            ("200 OK", r#"{"access_token":"gho_new_token","expires_in":28800,"refresh_token":"ghr_new_token","refresh_token_expires_in":15897600}"#.into())
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let outcomes = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let o1 = outcomes.clone();
        let o2 = outcomes.clone();
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.state.account.user = Some(test_user("octocat"));
            e.set_auth_for_test(StoredAuth {
                access_token: "gho_expired".into(),
                refresh_token: Some("ghr_old_token".into()),
                expires_at: Some(now() - 60),
                refresh_token_expires_at: Some(now() + 3600),
                client_id: Some("Ov23test".into()),
            });
            e.refresh_auth(move |_, refreshed| o1.lock().push(refreshed));
            e.refresh_auth(move |_, refreshed| o2.lock().push(refreshed));
        })
        .await;

        let deadline = Instant::now() + Duration::from_secs(5);
        while outcomes.lock().len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*outcomes.lock(), vec![true, true]);
        assert_eq!(refresh_calls.load(Ordering::SeqCst), 1, "concurrent refreshes must coalesce into a single exchange");
        let (tok, ref_tok) = on_engine(&ctrl, |e| (e.token.clone(), e.auth.as_ref().and_then(|a| a.refresh_token.clone()))).await;
        assert_eq!(tok.as_deref(), Some("gho_new_token"));
        assert_eq!(ref_tok.as_deref(), Some("ghr_new_token"));
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_sign_in_keeps_a_refresh_already_in_flight() {
        use crate::github::StoredAuth;

        let (base, server) = spawn_mock_oauth_server(move |_, _| {
            ("200 OK", r#"{"access_token":"gho_rotated","expires_in":28800,"refresh_token":"ghr_rotated","refresh_token_expires_in":15897600}"#.into())
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.state.account.user = Some(test_user("octocat"));
            e.set_auth_for_test(StoredAuth {
                access_token: "gho_expired".into(),
                refresh_token: Some("ghr_spent".into()),
                expires_at: Some(now() - 60),
                refresh_token_expires_at: Some(now() + 86_400),
                client_id: Some("Ov23test".into()),
            });
            e.refresh_auth(|_, _| {});
            // Opening and cancelling the sign-in dialog bumps `auth_gen`.
            e.cancel_sign_in();
        })
        .await;

        let deadline = Instant::now() + Duration::from_secs(5);
        while on_engine(&ctrl, |e| e.refresh_in_flight).await {
            assert!(Instant::now() < deadline, "refresh never finished");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (tok, ref_tok) = on_engine(&ctrl, |e| (e.token.clone(), e.auth.as_ref().and_then(|a| a.refresh_token.clone()))).await;
        assert_eq!(tok.as_deref(), Some("gho_rotated"));
        assert_eq!(ref_tok.as_deref(), Some("ghr_rotated"), "the rotated refresh token must replace the spent one");
        server.abort();
    }

    #[tokio::test]
    async fn pr_refresh_recovers_from_401_by_refreshing_token_once() {
        use crate::github::StoredAuth;
        use std::sync::atomic::AtomicUsize;

        let graphql_calls = Arc::new(AtomicUsize::new(0));
        let gc = graphql_calls.clone();
        let (base, server) = spawn_mock_oauth_server(move |line, req| {
            if line.starts_with("POST /login/oauth/access_token ") {
                ("200 OK", r#"{"access_token":"gho_fresh","expires_in":28800,"refresh_token":"ghr_fresh","refresh_token_expires_in":15897600}"#.into())
            } else if line.starts_with("POST /graphql ") {
                let n = gc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert!(req.contains("Bearer gho_stale"), "{req}");
                    ("401 Unauthorized", r#"{"message":"Bad credentials"}"#.into())
                } else {
                    assert!(req.contains("Bearer gho_fresh"), "{req}");
                    ("200 OK", r#"{"data":{"repository":{"pullRequests":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}"#.into())
                }
            } else {
                panic!("unexpected request: {line}");
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        select_github_repo(&ctrl, dir.path(), &[("origin", "https://github.com/o/r.git")]).await;
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.state.account.user = Some(test_user("octocat"));
            e.set_auth_for_test(StoredAuth {
                access_token: "gho_stale".into(),
                refresh_token: Some("ghr_old".into()),
                // Not locally expired yet, so the request hits 401 reactively.
                expires_at: Some(now() + 3600),
                refresh_token_expires_at: Some(now() + 86_400),
                client_id: Some("Ov23test".into()),
            });
            e.refresh_pull_requests(true);
        })
        .await;

        assert!(ctrl.wait_for(Duration::from_secs(5), |s| s.repo.as_ref().is_some_and(|r| r.prs.fetched_at.is_some())).await);
        let s = ctrl.snapshot();
        assert_eq!(s.account.user.as_ref().map(|u| u.login.as_str()), Some("octocat"));
        assert!(s.errors.is_empty(), "{:?}", s.errors);
        assert!(s.notices.is_empty(), "{:?}", s.notices);
        assert_eq!(graphql_calls.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn credential_helper_refreshes_expired_token_before_replying() {
        use crate::github::StoredAuth;

        let (base, server) = spawn_mock_oauth_server(move |line, _| {
            assert!(line.starts_with("POST /login/oauth/access_token "), "{line}");
            ("200 OK", r#"{"access_token":"gho_git_fresh","expires_in":28800,"refresh_token":"ghr_git_fresh","refresh_token_expires_in":15897600}"#.into())
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.state.account.user = Some(test_user("octocat"));
            e.set_auth_for_test(StoredAuth {
                access_token: "gho_expired".into(),
                refresh_token: Some("ghr_old".into()),
                expires_at: Some(now() - 10),
                refresh_token_expires_at: Some(now() + 86_400),
                client_id: Some("Ov23test".into()),
            });
            e.on_helper_request(1, HelperRequest::Credential { action: "get".into(), input: "protocol=https\nhost=github.com\n".into() }, reply_tx);
        })
        .await;

        let resp = tokio::task::spawn_blocking(move || reply_rx.recv_timeout(Duration::from_secs(5)).unwrap()).await.unwrap();
        assert_eq!(resp, HelperResponse::Text("username=octocat\npassword=gho_git_fresh\n".into()));
        server.abort();
    }

    #[tokio::test]
    async fn transient_refresh_or_startup_error_keeps_user_signed_in() {
        use crate::github::StoredAuth;

        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        let base = closed_api_base();
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            // Simulate restoring an expired OAuth token while offline.
            e.apply_restored_account(
                test_user("octocat"),
                StoredAuth {
                    access_token: "gho_expired".into(),
                    refresh_token: Some("ghr_valid".into()),
                    expires_at: Some(now() - 60),
                    refresh_token_expires_at: Some(now() + 86_400),
                    client_id: Some("Ov23test".into()),
                },
            );
        })
        .await;

        // Wait for the failed refresh attempt to finish.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !on_engine(&ctrl, |e| !e.refresh_in_flight && e.refresh_retry_after.is_some()).await {
            assert!(Instant::now() < deadline, "refresh never finished");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (user, has_token, has_refresh, notices) = on_engine(&ctrl, |e| {
            (
                e.state.account.user.as_ref().map(|u| u.login.clone()),
                e.token.is_some(),
                e.auth.as_ref().and_then(|a| a.refresh_token.clone()).is_some(),
                e.state.notices.len(),
            )
        })
        .await;
        assert_eq!(user.as_deref(), Some("octocat"));
        assert!(has_token);
        assert!(has_refresh);
        assert_eq!(notices, 0, "transient offline errors must not sign out or warn as expired");
    }

    #[tokio::test]
    async fn bad_refresh_token_expires_session_once() {
        use crate::github::StoredAuth;

        let (base, server) = spawn_mock_oauth_server(move |_, _| {
            ("400 Bad Request", r#"{"error":"bad_refresh_token","error_description":"The refresh token passed is incorrect or expired."}"#.into())
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        on_engine(&ctrl, move |e| {
            e.api_base = Some(base);
            e.store.set_ui("account", &serde_json::json!({ "endpoint": "github.com", "login": "octocat" })).unwrap();
            e.apply_restored_account(
                test_user("octocat"),
                StoredAuth {
                    access_token: "gho_expired".into(),
                    refresh_token: Some("ghr_dead".into()),
                    expires_at: Some(now() - 60),
                    refresh_token_expires_at: Some(now() + 86_400),
                    client_id: Some("Ov23test".into()),
                },
            );
        })
        .await;

        assert!(ctrl.wait_for(Duration::from_secs(5), |s| s.account.user.is_none() && !s.notices.is_empty()).await);
        let (tok, saved, notice_count) =
            on_engine(&ctrl, |e| (e.token.clone(), e.store.ui::<serde_json::Value>("account").ok().flatten().filter(|v| !v.is_null()), e.state.notices.len()))
                .await;
        assert_eq!(tok, None);
        assert_eq!(saved, None);
        assert_eq!(notice_count, 1);
        server.abort();
    }

    // M-24: with `os_integration: false` (`GH_RUSTOP_NO_OS_INTEGRATION=1`),
    // sign-in stays memory-only without touching the OS keychain or showing
    // the "No keyring is available" warning, and restore/sign-out skip it too.
    #[tokio::test]
    async fn sign_in_and_out_skip_keychain_when_os_integration_is_disabled() {
        let (base, server) = spawn_mock_oauth_server(|_, _| ("200 OK", r#"{"id":1,"login":"isolated-test-user","name":"Test","avatar_url":""}"#.into())).await;
        let dir = tempfile::tempdir().unwrap();
        let ctrl = controller(dir.path());
        on_engine(&ctrl, move |e| {
            assert!(!e.os_integration);
            e.api_base = Some(base);
        })
        .await;

        ctrl.send(Action::SignInWithToken("ghp_isolated_test_token".into()));
        assert!(ctrl.wait_for(Duration::from_secs(5), |s| s.account.user.as_ref().is_some_and(|u| u.login == "isolated-test-user")).await);
        let snap = ctrl.snapshot();
        assert!(snap.account.memory_only, "isolated sign-in must stay memory-only");
        assert!(snap.notices.is_empty(), "isolated sign-in must not show a missing-keyring notice: {:?}", snap.notices);

        ctrl.send(Action::SignOut);
        assert!(ctrl.wait_for(Duration::from_secs(5), |s| s.account.user.is_none()).await);
        server.abort();
    }
}
