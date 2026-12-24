//! Plain state the UI renders. Large collections are `Arc`-shared so taking
//! a snapshot is cheap (§5.1).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gh_rustop_git::backup::Backup;
use gh_rustop_git::conflict::{OperationKind, Resolution, SideNames};
use gh_rustop_git::diff::{DiffText, FileDiff, RawEntry};
use gh_rustop_git::graph::{GRAPH_CHUNK, GraphChunk, GraphRow, GraphWalk};
use gh_rustop_git::history::{HistoryPage, HistoryWalk, SignatureCheck};
use gh_rustop_git::ops::{MergePreview, StashEntry};
use gh_rustop_git::progress::Progress;
use gh_rustop_git::refs::{Branch, Head, RefLabels, Remote, Tag};
use gh_rustop_git::stash::StashContents;
use gh_rustop_git::status::{ChangeKind, FileChange, WorkingStatus};
use gh_rustop_git::{ObjectId, RepoPaths};
use gh_rustop_github::{DraftComment, NewPullRequest, PrChoices, PrDetail, PullRequest, Repository, User};
use gh_rustop_platform::url::{self, OpenRepoRequest};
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
#[derive(Debug, Clone, PartialEq)]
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

/// Replaces `*slot` only when `new` differs. Refreshes usually read back what
/// is already shown, and the UI's caches (rows, syntax colours, images) are
/// keyed on the allocation, so keeping it keeps them.
pub(crate) fn set_if_changed<T: PartialEq>(slot: &mut Arc<T>, new: T) {
    if **slot != new {
        *slot = Arc::new(new);
    }
}

/// Identifies the exact lines of a diff, context included: equal values
/// mean line indices into one index the same lines of the other. Actions
/// built from line indices carry it so they only ever run against the diff
/// the user picked the lines from (R-44).
pub fn diff_lines_fingerprint(text: &DiffText) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.lines.len().hash(&mut h);
    for (i, l) in text.lines.iter().enumerate() {
        (l.kind as u8, l.old_no, l.new_no, l.no_newline).hash(&mut h);
        text.line_bytes(i).hash(&mut h);
    }
    h.finish()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    /// A signed commit's signature, once Git has checked it.
    pub signature: Option<SignatureCheck>,
}

/// What the stash on screen holds.
#[derive(Debug, Clone, Default)]
pub struct StashView {
    pub oid: String,
    /// None while loading.
    pub contents: Option<Arc<StashContents>>,
    pub selected_file: Option<usize>,
    pub diff: Option<LoadedDiff>,
    pub error: Option<String>,
}

/// The ticked files and lines "Stash selected" takes.
pub type StashPicks = Vec<(FileChange, FileSel)>;

/// `3 lines in a.rs`, `a.rs`, or `a.rs and 2 more`.
pub fn default_stash_name(picks: &StashPicks) -> String {
    let Some((first, sel)) = picks.first() else { return String::new() };
    let file = first.path.rsplit('/').next().unwrap_or(&first.path);
    match (picks.len(), sel) {
        (1, FileSel::Lines { selected, .. }) => {
            let n = selected.iter().filter(|s| **s).count();
            format!("{n} line{} in {file}", if n == 1 { "" } else { "s" })
        }
        (1, _) => file.to_string(),
        (n, _) => format!("{file} and {} more", n - 1),
    }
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
pub struct FileRead {
    pub generation: u64,
    pub query: gh_rustop_git::file_history::FileQuery,
    pub result: Option<Result<Arc<gh_rustop_git::file_history::FileResult>, String>>,
}

#[derive(Clone)]
pub struct HistoryState {
    pub walk: Arc<HistoryWalk>,
    pub generation: u64,
    pub pages: PageCache,
    /// Pages requested but not yet loaded.
    pub loading: HashSet<usize>,
    /// Commits walked so far; only ever grows for one walk (R-86).
    pub known: usize,
    /// The walk reached the root; never goes back to `false` (R-86).
    pub done: bool,
    /// A full walk (`End`, [`crate::Action::WalkAllHistory`]) is running.
    pub walking_all: bool,
    pub labels: Arc<RefLabels>,
    /// Commits not on the branch's upstream (the ↑ marker, F3).
    pub unpushed: Arc<HashSet<ObjectId>>,
    /// Without an upstream: commits not on any remote-tracking branch. The
    /// list doesn't mark these.
    pub unpublished: Arc<HashSet<ObjectId>>,
    pub search: Option<SearchState>,
    pub selected: Option<ObjectId>,
    pub detail: Option<CommitDetail>,
    /// Multi-selection (for squash).
    pub multi: Vec<ObjectId>,
}

/// Which refs the Graph panel walks from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphOptions {
    /// Only HEAD's branch, its upstream and the default branch.
    pub current_only: bool,
    pub remotes: bool,
    pub tags: bool,
}

impl Default for GraphOptions {
    fn default() -> Self {
        Self { current_only: false, remotes: true, tags: true }
    }
}

/// The Graph panel's rows, laid out a chunk at a time.
#[derive(Clone)]
pub struct GraphState {
    pub walk: Arc<GraphWalk>,
    pub generation: u64,
    pub options: GraphOptions,
    /// Every chunk but the last holds [`GRAPH_CHUNK`] rows.
    pub chunks: Arc<Vec<Arc<GraphChunk>>>,
    pub rows: usize,
    /// The most lanes any row laid out so far uses.
    pub lanes: u16,
    pub loading: bool,
    pub done: bool,
    /// Refs or HEAD changed since this was built: the next `LoadGraph`
    /// rebuilds it, and this one stays on screen meanwhile.
    pub stale: bool,
    /// The refs the graph was built from, for the row labels.
    pub labels: Arc<RefLabels>,
    /// The default branch when this was built, for its colour.
    pub default_branch: Option<String>,
    pub search: Option<SearchState>,
}

impl GraphState {
    pub fn row(&self, i: usize) -> Option<(&Arc<GraphChunk>, &GraphRow)> {
        let c = self.chunks.get(i / GRAPH_CHUNK)?;
        Some((c, c.rows.get(i - c.start)?))
    }

    /// Appends rows from [`GraphWalk::next_chunk`].
    pub(crate) fn add_chunk(&mut self, chunk: Option<GraphChunk>, done: bool) {
        self.done |= done;
        if let Some(c) = chunk.filter(|c| c.start == self.rows) {
            self.rows += c.rows.len();
            self.lanes = self.lanes.max(c.lanes);
            Arc::make_mut(&mut self.chunks).push(Arc::new(c));
        }
    }

    /// The row of a commit, if it's laid out yet.
    pub fn find(&self, id: &ObjectId) -> Option<usize> {
        self.chunks.iter().find_map(|c| c.rows.iter().position(|r| r.id == *id).map(|i| c.start + i))
    }
}

#[derive(Clone, Debug)]
pub struct SearchState {
    pub query: String,
    pub results: SearchResults,
    pub done: bool,
}

/// History search matches (walk index, commit): an append-only buffer
/// shared by every snapshot of one search, plus how many of its entries
/// this snapshot shows. Appending a batch never copies earlier matches
/// (R-29), and a snapshot's view never changes after it's taken.
#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    buf: Arc<parking_lot::RwLock<Vec<(usize, ObjectId)>>>,
    len: usize,
}

impl SearchResults {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> Option<(usize, ObjectId)> {
        if i >= self.len {
            return None;
        }
        self.buf.read().get(i).copied()
    }

    /// Whether the commit at walk index `i` matches. Matches are found, and
    /// so kept, in walk order.
    pub fn contains(&self, i: usize) -> bool {
        self.buf.read()[..self.len].binary_search_by_key(&i, |m| m.0).is_ok()
    }

    /// The first match at or after walk index `from` that `want` accepts.
    pub fn find_from(&self, from: usize, want: impl Fn(&ObjectId) -> bool) -> Option<ObjectId> {
        let buf = self.buf.read();
        let found = &buf[..self.len];
        found[found.partition_point(|m| m.0 < from)..].iter().map(|m| m.1).find(want)
    }

    pub fn to_vec(&self) -> Vec<(usize, ObjectId)> {
        self.buf.read()[..self.len].to_vec()
    }

    /// Appends a batch (engine task only; one search owns one buffer).
    pub(crate) fn extend(&mut self, batch: Vec<(usize, ObjectId)>) {
        let mut b = self.buf.write();
        // Only this state ever appends, so the buffer ends where it does.
        b.truncate(self.len);
        b.extend(batch);
        self.len = b.len();
    }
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
    /// Commits on `branch` that HEAD doesn't have (what a merge brings in).
    pub ahead: Arc<Vec<ObjectId>>,
    /// Commits on HEAD that `branch` doesn't have.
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
    /// Lower-case `owner/repo` that `list` was loaded from (R-39). `None`
    /// until a list has loaded; a PR number means nothing without it.
    pub owner_repo: Option<String>,
    /// The per-repo base remote override (F7, R-42), if one is set.
    pub base_override: Option<String>,
    /// PR numbers whose failed checks GitHub refused to re-run (R-108).
    pub rerun_denied: HashSet<u64>,
    /// List `closed` instead of `list`.
    pub show_closed: bool,
    /// The closed and merged PRs that changed last; `None` until asked for.
    pub closed: Option<Arc<Vec<PullRequest>>>,
    pub closed_loading: bool,
    pub closed_error: Option<String>,
    /// The PR on screen.
    pub view: Option<PrView>,
    /// The PR last created here.
    pub created: Option<u64>,
}

/// One PR's conversation, diff and unsent review.
#[derive(Debug, Clone)]
pub struct PrView {
    /// Tells results for this view from ones for a view before it.
    pub id: u64,
    pub pr: Arc<PullRequest>,
    pub detail: Option<Arc<PrDetail>>,
    /// The load in flight.
    pub loading: Option<u64>,
    pub error: Option<String>,
    pub(crate) mergeable_polls: u8,
    /// The diff was asked for: read it once `detail` says what it's of.
    pub(crate) want_files: bool,
    pub files: Option<Arc<PrFiles>>,
    pub files_error: Option<String>,
    pub selected_file: Option<usize>,
    pub diff: Option<LoadedDiff>,
    /// Review comments that aren't on GitHub yet, kept in the database.
    pub drafts: Arc<Vec<DraftComment>>,
    pub choices: Option<Result<Arc<PrChoices>, String>>,
    /// A change is on its way to GitHub.
    pub posting: bool,
    /// How many changes were answered, and why the last one failed.
    pub answered: u64,
    pub post_error: Option<String>,
}

impl PrView {
    pub(crate) fn new(id: u64, pr: PullRequest, want_files: bool, drafts: Vec<DraftComment>) -> Self {
        Self {
            id,
            pr: Arc::new(pr),
            detail: None,
            loading: None,
            error: None,
            mergeable_polls: 0,
            want_files,
            files: None,
            files_error: None,
            selected_file: None,
            diff: None,
            drafts: Arc::new(drafts),
            choices: None,
            posting: false,
            answered: 0,
            post_error: None,
        }
    }
}

/// The files a PR changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFiles {
    pub base_oid: String,
    pub head_oid: String,
    /// What the diff is against: where the PR left its base branch.
    pub merge_base: String,
    pub entries: Vec<RawEntry>,
    /// Lines added and deleted per entry; `None` for binary files.
    pub counts: Vec<Option<(u32, u32)>>,
}

/// The Create pull request dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrForm {
    pub owner: String,
    pub name: String,
    /// `branch`, or `owner:branch` from a fork.
    pub head: String,
    /// Branches it can merge into, the default one first.
    pub bases: Vec<String>,
    /// Commits that aren't pushed, so wouldn't be part of it.
    pub unpushed: u32,
    /// What the fields start with, then what the user sent.
    pub draft: NewPullRequest,
    pub busy: bool,
    pub error: Option<String>,
}

impl PrForm {
    /// GitHub's own page for it, merging into `base`.
    pub fn compare_url(&self, base: &str) -> String {
        let (owner, branch) = self.head.split_once(':').map_or((None, &*self.head), |(o, b)| (Some(o), b));
        url::compare_url(&self.owner, &self.name, base, owner, branch)
    }
}

impl PrState {
    /// PR `number` of either list. The one on screen goes first: the other
    /// may be from before the PR was closed or reopened.
    pub fn find(&self, number: u64) -> Option<&PullRequest> {
        let (open, closed) = (&self.list[..], self.closed.as_ref().map_or(&[][..], |l| &l[..]));
        let (first, then) = if self.show_closed { (closed, open) } else { (open, closed) };
        first.iter().chain(then).find(|p| p.number == number)
    }
}

impl Default for PrState {
    fn default() -> Self {
        Self {
            list: Arc::new(Vec::new()),
            fetched_at: None,
            loading: false,
            error: None,
            base_repo: None,
            base_remote: None,
            owner_repo: None,
            base_override: None,
            rerun_denied: HashSet::new(),
            show_closed: false,
            closed: None,
            closed_loading: false,
            closed_error: None,
            view: None,
            created: None,
        }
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
    /// Resolved default branch (`<remote>/HEAD`, configured default, or
    /// `main`/`master`) used by New Branch (R-47).
    pub default_branch: Option<String>,
    pub branches: Arc<Vec<Branch>>,
    pub tags: Arc<Vec<Tag>>,
    pub remotes: Arc<Vec<Remote>>,
    pub stashes: Arc<Vec<StashEntry>>,
    /// Shared so publishing a snapshot doesn't deep-copy one entry per
    /// changed file (R-97); mutate through `Arc::make_mut`.
    pub selection: Arc<HashMap<String, FileSel>>,
    pub selected_file: Option<String>,
    pub diff: Option<LoadedDiff>,
    pub history: Option<HistoryState>,
    pub file_read: Option<FileRead>,
    pub graph: Option<GraphState>,
    pub graph_options: GraphOptions,
    /// Why the graph couldn't be built; cleared when the refs change.
    pub graph_error: Option<String>,
    /// The graph build in flight.
    pub graph_build: Option<GraphBuild>,
    /// The stash the Stashes panel shows; None while the panel is closed.
    pub stash_view: Option<StashView>,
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

    /// Every stash made on the current branch, newest first.
    pub fn branch_stashes(&self) -> impl Iterator<Item = &StashEntry> {
        let b = self.current_branch();
        self.stashes.iter().filter(move |s| b.is_some() && s.branch.as_deref() == b)
    }

    /// Whether the working tree itself has uncommitted changes (F5).
    pub fn has_local_edits(&self) -> bool {
        self.status.files.iter().any(|f| f.kind != ChangeKind::IndexOnly)
    }

    /// What "Stash selected" takes: like a commit, whatever is ticked. Only
    /// `path` when given.
    pub fn stash_picks(&self, path: Option<&str>) -> StashPicks {
        self.status
            .files
            .iter()
            .filter(|f| path.is_none_or(|p| p == f.path) && f.conflict.is_none() && f.kind != ChangeKind::IndexOnly)
            .map(|f| (f, self.file_sel(&f.path)))
            .filter(|(_, sel)| !matches!(sel, FileSel::None))
            .map(|(f, sel)| (f.clone(), sel))
            .collect()
    }

    /// Lower-case `owner/repo` of a remote on GitHub.
    pub fn remote_owner_repo(&self, remote: &str) -> Option<String> {
        self.remotes.iter().find(|x| x.name == remote).and_then(|x| x.fetch_url.as_deref()).and_then(url::owner_repo_of).map(|(o, n)| format!("{o}/{n}"))
    }

    /// Remotes that point at a GitHub repository (F7's base remote picker).
    pub fn github_remotes(&self) -> Vec<&gh_rustop_git::refs::Remote> {
        self.remotes.iter().filter(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of).is_some()).collect()
    }

    /// The PR the current branch belongs to (R-41): `pr/<n>` names PR `n`
    /// of the loaded list (unless it tracks another PR's head); otherwise
    /// the PR whose head is exactly the branch's upstream, in the same repo
    /// as the upstream's remote. A same-named branch in another fork never
    /// matches.
    pub fn pr_for_current_branch(&self) -> Option<&PullRequest> {
        let info = self.current_branch_info()?;
        let base = self.prs.owner_repo.as_deref()?;
        let tracked_repo = info.upstream_remote.as_deref().and_then(|r| self.remote_owner_repo(r));
        let tracked = tracked_repo.as_deref().zip(info.upstream_branch.as_deref());
        let head_matches = |p: &PullRequest, (repo, branch): (&str, &str)| {
            // Same-repo PRs may come without a head repo; theirs is the base.
            let head_repo = p.head_repo.as_deref().map(str::to_ascii_lowercase).or_else(|| (!p.is_cross_repository).then(|| base.to_string()));
            p.head_ref == branch && head_repo.as_deref() == Some(repo)
        };
        if let Some(n) = info.name.strip_prefix("pr/").and_then(|n| n.parse::<u64>().ok()) {
            if let Some(p) = self.prs.list.iter().find(|p| p.number == n) {
                let is_this_pr = match tracked {
                    // A `pr/<n>` tracking something else isn't this PR.
                    Some(t) => head_matches(p, t),
                    // An untracked `pr/<n>` (fetched from a pull ref) may be
                    // PR n of another GitHub remote's repo. With more than one,
                    // it's this PR only if it isn't known to be at another
                    // commit (R-41/R-42).
                    None => self.github_remotes().len() <= 1 || p.head_oid.as_deref().is_none_or(|h| h == info.oid),
                };
                if is_this_pr {
                    return Some(p);
                }
            }
        }
        let (repo, branch) = tracked?;
        self.prs.list.iter().find(|p| head_matches(p, (repo, branch)))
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
    /// Uncommitted changes while switching (F4). `link` is the link whose
    /// checkout this is, if any (R-105).
    SwitchWithChanges { target: SwitchTarget, link: Option<u64> },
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
    /// `link` is the link whose checkout this is, if any (R-105).
    PrBranchName { number: u64, suggestion: String, link: Option<u64> },
    /// Another app owns the URL scheme (§7.3).
    SchemeOwnedByOther { owner: String },
    /// Operation needs a clean tree: offer to stash first (F5).
    /// `pushed_confirmed`: the user already accepted the rewrite-pushed
    /// warning for `then`, so it isn't asked again after the stash (R-82).
    StashBeforeOperation { label: String, then: Box<crate::Action>, pushed_confirmed: bool },
    /// Editor helper: Git needs a commit message (F5/F6).
    EditMessage { request_id: u64, initial: String },
    /// Askpass helper (§8.3).
    Askpass { request_id: u64, prompt: String },
    /// Cloning a fork: add the parent as `upstream`?
    AddUpstream { repo_id: RepoId, url: String },
    /// Rewriting pushed commits needs a force push later (F6).
    /// `branch` is the branch checked out when it was asked; the rewrite
    /// is refused if another one is checked out by the time it's confirmed
    /// (R-83).
    RewritePushed { then: Box<crate::Action>, branch: Option<String> },
    /// Discard would back up more than 100 MB (§9.3).
    DiscardWithoutBackup { paths: Vec<String>, bytes: u64 },
    /// The details of a new PR (F7).
    CreatePullRequest(Box<PrForm>),
}

/// How a branch switch or PR checkout request went right away, so a
/// link's `filepath` can wait for it (R-105).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutStart {
    /// Already on that branch: nothing to wait for.
    AlreadyOn,
    /// Queued, or waiting on a question to the user.
    Queued,
    /// Refused (an error was shown).
    Refused,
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
    /// Device Flow (browser sign-in) is running.
    pub signing_in: bool,
    pub error: Option<String>,
    /// A personal access token is being checked; the Sign in dialog stays
    /// open meanwhile (R-111).
    pub sign_in_busy: bool,
    /// Why the last token wasn't accepted, shown in the Sign in dialog.
    pub sign_in_error: Option<String>,
    /// Bumped by every completed sign-in, so the dialog closes on success
    /// even when replacing an account that was already signed in (R-111).
    pub signed_in_gen: u64,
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

/// Metadata for an available GitHub release discovered by the updater.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateRelease {
    pub version: String,
    pub tag: String,
    pub name: Option<String>,
    pub release_notes: String,
    pub html_url: String,
    pub published_at: Option<String>,
    /// Selected package asset for this platform/install kind, if self-install is available.
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    /// Corresponding `SHA256SUMS-*.txt` asset URL on the same release.
    pub checksums_url: Option<String>,
}

impl UpdateRelease {
    /// Whether this release includes both a matching package asset and checksums
    /// for in-app download and installation.
    pub fn can_self_install(&self) -> bool {
        self.asset_name.is_some() && self.asset_url.is_some() && self.checksums_url.is_some()
    }
}

/// A downloaded and SHA-256-verified update package staged on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub path: PathBuf,
    pub sha256: String,
    pub asset_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// Installed via the configured Ubuntu apt repository; apt manages updates.
    ManagedByApt,
    Available,
    Downloading {
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying,
    ReadyToInstall(StagedUpdate),
    Installing,
    /// The installer or relaunched binary has started; the UI should quit now.
    Restarting,
    Error(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateState {
    pub install_kind: gh_rustop_platform::updater::InstallKind,
    pub status: UpdateStatus,
    pub release: Option<UpdateRelease>,
    pub last_checked: Option<i64>,
}

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    pub settings_error: Option<String>,
    /// The on-disk database couldn't be opened, so this session uses a
    /// temporary one and nothing it records is kept (R-35). Shown as a
    /// banner that can't be dismissed.
    pub db_error: Option<String>,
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
    /// Repo that owns the current prompt, or `None` for global/link/helper
    /// prompts (V2-7).
    pub prompt_repo: Option<RepoId>,
    pub clone: Option<CloneState>,
    pub focused: bool,
    pub update: UpdateState,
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
            db_error: None,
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
            prompt_repo: None,
            clone: None,
            focused: true,
            update: UpdateState::default(),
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

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use gh_rustop_git::refs::Remote;

    pub(crate) fn pr(number: u64, head_repo: Option<&str>, head_ref: &str, cross: bool) -> PullRequest {
        PullRequest {
            number,
            title: format!("PR {number}"),
            url: String::new(),
            status: gh_rustop_github::PrStatus::Open,
            is_draft: false,
            author: None,
            author_avatar: None,
            created_at: String::new(),
            updated_at: String::new(),
            review_decision: None,
            head_ref: head_ref.into(),
            base_ref: "main".into(),
            head_repo: head_repo.map(String::from),
            head_repo_clone_url: None,
            head_repo_ssh_url: None,
            head_owner: head_repo.and_then(|r| r.split('/').next()).map(String::from),
            is_cross_repository: cross,
            maintainer_can_modify: false,
            head_oid: None,
            checks_state: None,
            checks: Vec::new(),
        }
    }

    /// A repo on `branch` (tracking `upstream` as `remote/branch` if given),
    /// with `remotes` and the PR list of `owner_repo`.
    pub(crate) fn repo(remotes: &[(&str, &str)], branch: &str, upstream: Option<(&str, &str)>, owner_repo: &str, prs: Vec<PullRequest>) -> RepoState {
        let paths = RepoPaths {
            workdir: PathBuf::from("/nonexistent/wd"),
            git_dir: PathBuf::from("/nonexistent/wd/.git"),
            common_dir: PathBuf::from("/nonexistent/wd/.git"),
        };
        let mut r = RepoState::new(1, paths, "repo".into());
        r.remotes = Arc::new(remotes.iter().map(|(n, u)| Remote { name: (*n).into(), fetch_url: Some((*u).into()), push_url: None }).collect());
        r.head = Some(Head::Branch { name: branch.into(), oid: Some("a".repeat(40)) });
        r.branches = Arc::new(vec![Branch {
            name: branch.into(),
            full_name: format!("refs/heads/{branch}"),
            oid: "a".repeat(40),
            is_remote: false,
            upstream: upstream.map(|(rm, b)| format!("refs/remotes/{rm}/{b}")),
            upstream_remote: upstream.map(|(rm, _)| rm.into()),
            upstream_branch: upstream.map(|(_, b)| b.into()),
            ahead: 0,
            behind: 0,
            tip_time: 0,
            tip_summary: String::new(),
        }]);
        r.prs.list = Arc::new(prs);
        r.prs.owner_repo = Some(owner_repo.into());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{pr, repo};

    const REMOTES: &[(&str, &str)] = &[
        ("origin", "https://github.com/alice/tool.git"),
        ("upstream", "https://github.com/Parent/Tool.git"),
        ("gh-rustop-fork-bob", "https://github.com/bob/tool.git"),
    ];

    #[test]
    fn a_pull_request_in_both_lists_is_the_one_on_screen() {
        use gh_rustop_github::PrStatus;
        let mut prs = super::PrState { list: vec![pr(1, None, "fix", false)].into(), ..Default::default() };
        let mut merged = pr(1, None, "fix", false);
        merged.status = PrStatus::Merged;
        prs.closed = Some(vec![merged].into());
        assert_eq!(prs.find(1).unwrap().status, PrStatus::Open);
        prs.show_closed = true;
        assert_eq!(prs.find(1).unwrap().status, PrStatus::Merged);
    }

    // R-41: two forks with a `fix` branch each; the header shows the PR
    // from the fork the branch tracks, never the other one.
    #[test]
    fn pr_for_branch_matches_head_repo_and_branch() {
        let prs = vec![pr(1, Some("bob/tool"), "fix", true), pr(2, Some("Alice/Tool"), "fix", true), pr(3, Some("parent/tool"), "feature", false)];
        let r = repo(REMOTES, "fix", Some(("origin", "fix")), "parent/tool", prs.clone());
        assert_eq!(r.pr_for_current_branch().map(|p| p.number), Some(2));
        let r = repo(REMOTES, "bobs-fix", Some(("gh-rustop-fork-bob", "fix")), "parent/tool", prs.clone());
        assert_eq!(r.pr_for_current_branch().map(|p| p.number), Some(1));
        // Same-repo PR: its head repo is the base, even when GitHub omits it.
        let mut same = prs.clone();
        same[2].head_repo = None;
        let r = repo(REMOTES, "feature", Some(("upstream", "feature")), "parent/tool", same);
        assert_eq!(r.pr_for_current_branch().map(|p| p.number), Some(3));
        // A fork nobody opened a PR from, and a branch with no upstream.
        let other = &[("origin", "https://github.com/carol/tool.git")];
        assert_eq!(repo(other, "fix", Some(("origin", "fix")), "parent/tool", prs.clone()).pr_for_current_branch(), None);
        assert_eq!(repo(REMOTES, "fix", None, "parent/tool", prs).pr_for_current_branch(), None);
    }

    // R-41: `pr/<n>` names PR n, before any same-named head branch matches,
    // unless it tracks some other PR's head.
    #[test]
    fn pr_branch_name_wins() {
        let prs = vec![pr(1, Some("bob/tool"), "fix", true), pr(42, Some("dave/tool"), "fix", true)];
        // Fetched from refs/pull/42/head: no upstream.
        assert_eq!(repo(REMOTES, "pr/42", None, "parent/tool", prs.clone()).pr_for_current_branch().map(|p| p.number), Some(42));
        // Tracking bob's `fix` but named pr/42: that's bob's PR, not 42.
        let r = repo(REMOTES, "pr/42", Some(("gh-rustop-fork-bob", "fix")), "parent/tool", prs.clone());
        assert_eq!(r.pr_for_current_branch().map(|p| p.number), Some(1));
        // No list loaded yet: nothing.
        let mut r = repo(REMOTES, "pr/42", None, "parent/tool", prs.clone());
        r.prs.owner_repo = None;
        assert_eq!(r.pr_for_current_branch(), None);
    }

    // R-41/R-42: an untracked `pr/42` fetched from another GitHub remote's
    // PR 42 isn't this base's PR 42 when its commit is known to differ.
    #[test]
    fn untracked_pr_branch_must_be_at_the_pr_head_with_several_remotes() {
        let mut prs = vec![pr(42, Some("dave/tool"), "fix", true)];
        prs[0].head_oid = Some("b".repeat(40));
        assert_eq!(repo(REMOTES, "pr/42", None, "parent/tool", prs.clone()).pr_for_current_branch(), None);
        prs[0].head_oid = Some("a".repeat(40));
        assert_eq!(repo(REMOTES, "pr/42", None, "parent/tool", prs.clone()).pr_for_current_branch().map(|p| p.number), Some(42));
        // A single GitHub remote: there's no other repo it could be from.
        prs[0].head_oid = Some("b".repeat(40));
        let one = &[("origin", "https://github.com/parent/tool.git")];
        assert_eq!(repo(one, "pr/42", None, "parent/tool", prs).pr_for_current_branch().map(|p| p.number), Some(42));
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    use gh_rustop_git::diff::parse_hunks;

    // R-44: unlike the change fingerprint, line identity depends on context,
    // since more context moves every index.
    #[test]
    fn line_fingerprint_tracks_indices() {
        let small = parse_hunks(b"@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n");
        let big = parse_hunks(b"@@ -1,4 +1,4 @@\n z\n a\n-b\n+B\n c\n");
        let same = parse_hunks(b"@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n");
        let edited = parse_hunks(b"@@ -1,3 +1,3 @@\n a\n-b\n+X\n c\n");
        assert_eq!(diff_lines_fingerprint(&small), diff_lines_fingerprint(&same));
        assert_ne!(diff_lines_fingerprint(&small), diff_lines_fingerprint(&big));
        assert_ne!(diff_lines_fingerprint(&small), diff_lines_fingerprint(&edited));
    }
}

#[derive(Debug, Clone)]
pub struct GraphBuild {
    pub generation: u64,
    /// The latest refs read since it started, which it may have missed.
    pub refs: Option<Arc<RefLabels>>,
}

impl RepoState {
    /// Whether the Graph panel should ask for a (re)build: there's no graph
    /// or it's out of date, no build is running, and the last one didn't fail.
    pub fn graph_wanted(&self) -> bool {
        self.graph_build.is_none()
            && self.format_problem.is_none()
            && match &self.graph {
                None => self.graph_error.is_none(),
                Some(g) => g.stale || g.options != self.graph_options,
            }
    }
}
