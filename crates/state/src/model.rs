//! Plain state the UI renders. Large collections are `Arc`-shared so taking
//! a snapshot is cheap (§5.1).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gh_rustop_git::backup::Backup;
use gh_rustop_git::conflict::{OperationKind, Resolution, SideNames};
use gh_rustop_git::diff::{DiffText, FileDiff, RawEntry};
use gh_rustop_git::history::{HistoryPage, HistoryWalk};
use gh_rustop_git::ops::{MergePreview, StashEntry};
use gh_rustop_git::progress::Progress;
use gh_rustop_git::refs::{Branch, Head, RefLabels, Remote, Tag};
use gh_rustop_git::status::WorkingStatus;
use gh_rustop_git::{ObjectId, RepoPaths};
use gh_rustop_github::{PullRequest, Repository, User};
use gh_rustop_platform::url::OpenRepoRequest;
use gh_rustop_store::{RepoId, RepoRecord, RepoSummary, Settings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
pub enum Tab {
    #[default]
    Changes,
    History,
    PullRequests,
}

#[derive(Debug, Clone)]
pub struct RepoEntry {
    pub record: RepoRecord,
    pub summary: RepoSummary,
    /// The folder is gone or isn't a repository any more.
    pub missing: bool,
}

impl RepoEntry {
    pub fn group_label(&self) -> &str {
        self.record.group.as_deref().unwrap_or("Other")
    }
}

/// What's checked for one file (§5.5, F2).
#[derive(Debug, Clone)]
pub enum FileSel {
    All,
    None,
    /// Some lines, remembered while the diff is unchanged.
    Lines {
        diff: Arc<FileDiff>,
        text: Arc<DiffText>,
        selected: Arc<Vec<bool>>,
        fingerprint: u64,
    },
}

impl FileSel {
    pub fn is_checked(&self) -> Option<bool> {
        match self {
            FileSel::All => Some(true),
            FileSel::None => Some(false),
            FileSel::Lines { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LoadedDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub diff: Arc<FileDiff>,
    pub fingerprint: u64,
    /// Image previews (before/after bytes) for supported image types.
    pub images: Option<Arc<ImagePair>>,
    /// The diff is empty because the file only differs in the index.
    pub index_only: bool,
    /// Loaded with whitespace hidden: not the worktree's real diff, so no
    /// lines can be picked or discarded from it (R-71).
    pub ignore_whitespace: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ImagePair {
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
    pub ext: String,
}

#[derive(Debug, Clone)]
pub struct CommitDetail {
    pub info: gh_rustop_git::history::CommitInfo,
    pub files: Arc<Vec<RawEntry>>,
    pub selected_file: Option<usize>,
    pub diff: Option<LoadedDiff>,
}

/// History pages kept in a small LRU (8 pages per repo, §5.7).
#[derive(Clone, Default)]
pub struct PageCache {
    pub pages: HashMap<usize, Arc<HistoryPage>>,
    pub order: VecDeque<usize>,
}

pub const MAX_PAGES: usize = 8;

impl PageCache {
    pub fn insert(&mut self, page: Arc<HistoryPage>) {
        let k = page.index;
        self.order.retain(|x| *x != k);
        self.order.push_back(k);
        self.pages.insert(k, page);
        while self.order.len() > MAX_PAGES {
            if let Some(old) = self.order.pop_front() {
                self.pages.remove(&old);
            }
        }
    }
    pub fn touch(&mut self, k: usize) {
        if self.pages.contains_key(&k) {
            self.order.retain(|x| *x != k);
            self.order.push_back(k);
        }
    }
}

#[derive(Clone)]
pub struct HistoryState {
    pub walk: Arc<HistoryWalk>,
    pub generation: u64,
    pub pages: PageCache,
    /// Pages requested but not yet loaded.
    pub loading: HashSet<usize>,
    pub known: usize,
    pub done: bool,
    pub labels: Arc<RefLabels>,
    pub unpushed: Arc<HashSet<ObjectId>>,
    pub search: Option<SearchState>,
    pub selected: Option<ObjectId>,
    pub detail: Option<CommitDetail>,
    /// Multi-selection (for squash).
    pub multi: Vec<ObjectId>,
}

#[derive(Clone, Debug)]
pub struct SearchState {
    pub query: String,
    pub results: Arc<Vec<(usize, ObjectId)>>,
    pub done: bool,
}

#[derive(Debug, Clone)]
pub struct Busy {
    pub label: String,
    pub progress: Option<Progress>,
    pub started: Instant,
}

#[derive(Debug, Clone)]
pub enum UndoBanner {
    /// After a new commit: "Undo" runs "Undo last commit" for `oid` on
    /// `branch` (the full ref HEAD pointed at, None when detached), and
    /// refuses if HEAD has moved since (R-23). `moved` is set once the loaded
    /// HEAD is no longer `oid` or no longer on `branch`, disabling the
    /// button (R-87).
    Commit { summary: String, oid: String, branch: Option<String>, moved: bool },
    /// After a history rewrite: Undo restores from the backup. `moved_ref`
    /// names a backed-up ref that has moved since, disabling Undo (R-87).
    Rewrite { backup_id: String, label: String, moved_ref: Option<String> },
}

#[derive(Debug, Clone)]
pub struct ConflictFile {
    pub path: String,
    pub resolution: Resolution,
    pub marked_resolved: bool,
    pub delete_modify: bool,
}

#[derive(Debug, Clone)]
pub struct ConflictState {
    pub op: OperationKind,
    pub files: Vec<ConflictFile>,
    pub sides: SideNames,
    /// Which instance of `op` this is ([`gh_rustop_git::conflict::operation_fingerprint`]),
    /// read with the status. Continue/Skip/Abort refuse once it changed, and
    /// files marked resolved are only remembered within one instance (R-153).
    pub fingerprint: Option<String>,
}

impl ConflictState {
    pub fn unresolved(&self) -> Vec<&str> {
        self.files.iter().filter(|f| !f.marked_resolved && f.resolution != Resolution::MarkersGone).map(|f| f.path.as_str()).collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct CompareState {
    pub branch: String,
    /// Whether `branch` is a remote-tracking branch: a local branch can be
    /// named like one (`origin/topic`), and deleting it must not silently
    /// retarget the comparison to the remote one (R-162).
    pub other_is_remote: bool,
    /// HEAD and the compared branch's tip the counts and the merge preview
    /// were computed for, so both describe the same pair (R-162).
    pub head_oid: String,
    pub other_oid: String,
    pub ahead: Arc<Vec<ObjectId>>,
    pub behind: Arc<Vec<ObjectId>>,
    pub preview: Option<MergePreview>,
}

#[derive(Debug, Clone)]
pub struct PrState {
    pub list: Arc<Vec<PullRequest>>,
    pub fetched_at: Option<Instant>,
    pub loading: bool,
    pub error: Option<String>,
    /// owner/repo the PRs belong to (§F7 "which GitHub repo").
    pub base_repo: Option<(String, String)>,
    pub base_remote: Option<String>,
    /// Providers that refused a check-suite re-request.
    pub rerun_denied: HashSet<u64>,
}

impl Default for PrState {
    fn default() -> Self {
        Self { list: Arc::new(Vec::new()), fetched_at: None, loading: false, error: None, base_repo: None, base_remote: None, rerun_denied: HashSet::new() }
    }
}

/// Everything about the selected repository.
#[derive(Clone)]
pub struct RepoState {
    pub id: RepoId,
    pub paths: RepoPaths,
    pub name: String,
    pub status: Arc<WorkingStatus>,
    pub status_loaded: bool,
    pub head: Option<Head>,
    pub branches: Arc<Vec<Branch>>,
    pub tags: Arc<Vec<Tag>>,
    pub remotes: Arc<Vec<Remote>>,
    pub stashes: Arc<Vec<StashEntry>>,
    pub selection: HashMap<String, FileSel>,
    pub selected_file: Option<String>,
    pub diff: Option<LoadedDiff>,
    pub history: Option<HistoryState>,
    pub conflicts: Option<ConflictState>,
    pub compare: Option<CompareState>,
    pub prs: PrState,
    pub backups: Arc<Vec<Backup>>,
    pub undo: Option<UndoBanner>,
    pub busy: Option<Busy>,
    pub co_author_candidates: Arc<Vec<gh_rustop_git::history::Author>>,
    /// Restored into the commit box (Undo last commit, squash merge).
    pub message_restore: Option<(String, String, u64)>,
    pub draft: (String, String),
    pub last_fetch: Option<Instant>,
    pub fetch_failures: u32,
    /// "gh-rustop commits what's checked" was shown for this repo.
    pub staged_notice_shown: bool,
    pub protected_branch: Option<bool>,
    pub is_github: bool,
    pub format_problem: Option<String>,
    /// Context lines in the Changes diff ("expand context", F2).
    pub diff_context: u32,
}

impl RepoState {
    pub fn current_branch(&self) -> Option<&str> {
        self.head.as_ref().and_then(|h| h.branch())
    }

    pub fn current_branch_info(&self) -> Option<&Branch> {
        let b = self.current_branch()?;
        self.branches.iter().find(|x| !x.is_remote && x.name == b)
    }

    pub fn file_sel(&self, path: &str) -> FileSel {
        self.selection.get(path).cloned().unwrap_or(FileSel::All)
    }

    /// Automatic stash belonging to the current branch (F4).
    pub fn branch_stash(&self) -> Option<&StashEntry> {
        let b = self.current_branch()?;
        self.stashes.iter().find(|s| s.branch_marker.as_deref() == Some(b))
    }

    pub fn pr_for_current_branch(&self) -> Option<&PullRequest> {
        let info = self.current_branch_info()?;
        let up_branch = info.upstream_branch.as_deref().unwrap_or(&info.name);
        self.prs.list.iter().find(|p| p.head_ref == up_branch || (info.name.starts_with("pr/") && info.name == format!("pr/{}", p.number)))
    }
}

#[derive(Debug, Clone)]
pub struct ErrorBanner {
    pub id: u64,
    pub title: String,
    pub message: String,
    pub git_output: Option<String>,
    pub fix: Option<ErrorFix>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ErrorFix {
    Git(gh_rustop_git::errors::SuggestedFix, Option<PathBuf>),
    SignInAgain,
    OpenUrl(String),
    RetrySync,
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub id: u64,
    pub text: String,
    pub actions: Vec<(String, crate::Action)>,
}

/// Questions the controller needs the user to answer.
/// What a confirmed force push pushes, pinned when the confirmation was
/// built (R-30).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForcePushTarget {
    pub branch: String,
    pub local_oid: String,
    pub remote: String,
    pub remote_branch: String,
    pub upstream_oid: String,
    /// Where pushes to `remote` went when the confirmation was built
    /// (`git remote get-url --push --all`), re-checked before pushing; more
    /// than one is refused (R-148).
    pub push_urls: Vec<String>,
}

/// What a confirmed `git branch -D` deletes, pinned when `-d` refused
/// (R-149): the exact local tip and, when the remote branch goes too, the
/// upstream and where pushes to its remote went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForceDeleteTarget {
    pub name: String,
    pub expected_oid: String,
    pub delete_remote: bool,
    /// `(remote, branch)` from `branch.<name>.remote`/`.merge`.
    pub expected_upstream: Option<(String, String)>,
    /// Where pushes to that remote went (`git remote get-url --push --all`).
    pub push_urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum Prompt {
    /// Uncommitted changes while switching (F4).
    SwitchWithChanges { target: SwitchTarget },
    /// Diverged pull without `pull.rebase` (F4).
    PullDiverged,
    /// Force push confirmation with the commits that will be overwritten.
    /// `branch`, `local_oid` and the upstream (`remote`, `remote_branch`)
    /// pin exactly what the confirmation was built for (R-30).
    /// `push_urls` pins where the push goes (R-148).
    ForcePush {
        branch: String,
        local_oid: String,
        remote: String,
        remote_branch: String,
        upstream_oid: String,
        push_urls: Vec<String>,
        overwritten: Vec<(String, String)>,
    },
    /// `git branch -d` refused an unmerged branch: force delete it? (R-90)
    /// Pinned to the branch tip and upstream `-d` saw (R-149).
    ForceDeleteBranch(ForceDeleteTarget),
    /// `openRepo` for a repo found on disk but not in the list.
    AddFoundRepo { path: PathBuf, request: OpenRepoRequest },
    /// `openRepo` for a repo not on disk: fill the Clone dialog.
    CloneForLink { request: OpenRepoRequest, dest: PathBuf },
    /// Ask which name to use when `pr/<n>` exists and tracks something else.
    PrBranchName { number: u64, suggestion: String },
    /// Another app owns the URL scheme (§7.3).
    SchemeOwnedByOther { owner: String },
    /// Operation needs a clean tree: offer to stash first (F5).
    StashBeforeOperation { label: String, then: Box<crate::Action> },
    /// Editor helper: Git needs a commit message (F5/F6).
    EditMessage { request_id: u64, initial: String },
    /// Askpass helper (§8.3).
    Askpass { request_id: u64, prompt: String },
    /// Cloning a fork: add the parent as `upstream`?
    AddUpstream { repo_id: RepoId, url: String },
    /// Rewriting pushed commits needs a force push later (F6).
    RewritePushed { then: Box<crate::Action> },
    /// Discard would back up more than 100 MB (§9.3).
    DiscardWithoutBackup { paths: Vec<String>, bytes: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchTarget {
    Branch(String),
    /// A remote branch to track: (local name, remote ref).
    Track(String, String),
    Detached(String),
    /// Cherry-pick onto another branch after switching.
    CherryPickOnto {
        branch: String,
        oids: Vec<String>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct Account {
    pub user: Option<User>,
    pub memory_only: bool,
    pub device_code: Option<gh_rustop_github::DeviceCode>,
    pub signing_in: bool,
    pub error: Option<String>,
    pub repos: Arc<Vec<Repository>>,
    pub repos_loading: bool,
}

#[derive(Debug, Clone)]
pub struct CloneState {
    pub url: String,
    pub dest: PathBuf,
    pub running: bool,
    pub progress: Option<Progress>,
    pub error: Option<String>,
    /// Follow-up from an `openRepo` link.
    pub followup: Option<OpenRepoRequest>,
}

#[derive(Debug, Clone, Default)]
pub struct GitInfo {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    pub ok: bool,
    pub checked: bool,
}

/// `user.name` / `user.email` for Settings › Git (F9).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitIdentity {
    pub global_name: Option<String>,
    pub global_email: Option<String>,
    pub repo_name: Option<String>,
    pub repo_email: Option<String>,
}

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    pub settings_error: Option<String>,
    pub git: GitInfo,
    pub repos: Arc<Vec<RepoEntry>>,
    pub selected: Option<RepoId>,
    pub repo: Option<Box<RepoState>>,
    pub tab: Tab,
    pub account: Account,
    pub errors: Vec<ErrorBanner>,
    pub notices: Vec<Notice>,
    pub prompt: Option<Prompt>,
    /// Changes whenever `prompt` is shown, replaced or cleared, so an answer
    /// meant for one prompt never reaches the next (R-159).
    pub prompt_id: u64,
    pub clone: Option<CloneState>,
    pub focused: bool,
    pub update_available: Option<(String, String)>,
    pub links_disabled_notice: bool,
    /// Messages for the status line / toasts.
    pub toasts: Vec<(u64, String)>,
    pub editors: Arc<Vec<gh_rustop_platform::launch::Tool>>,
    pub terminals: Arc<Vec<gh_rustop_platform::launch::Tool>>,
    pub recover: Arc<Vec<gh_rustop_store::db::DiscardRecord>>,
    pub ready: bool,
    pub identity: Option<GitIdentity>,
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings: Arc::new(settings),
            settings_error: None,
            git: GitInfo::default(),
            repos: Arc::new(Vec::new()),
            selected: None,
            repo: None,
            tab: Tab::Changes,
            account: Account::default(),
            errors: Vec::new(),
            notices: Vec::new(),
            prompt: None,
            prompt_id: 0,
            clone: None,
            focused: true,
            update_available: None,
            links_disabled_notice: false,
            toasts: Vec::new(),
            editors: Arc::new(Vec::new()),
            terminals: Arc::new(Vec::new()),
            recover: Arc::new(Vec::new()),
            ready: false,
            identity: None,
        }
    }

    pub fn repo_entry(&self, id: RepoId) -> Option<&RepoEntry> {
        self.repos.iter().find(|r| r.record.id == id)
    }
}
