//! Everything the UI can ask for. The UI only reads snapshots and sends
//! actions (§5.1).

use std::path::PathBuf;

use gh_rustop_git::ObjectId;
use gh_rustop_git::diff::RawEntry;
use gh_rustop_store::RepoId;

use crate::model::{StashPicks, SwitchTarget, Tab};

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    // ------------------------------------------------------------ app
    Startup,
    WindowFocus(bool),
    /// argv from this launch or a forwarded one (§7.4).
    HandleLaunchArgs {
        argv: Vec<String>,
        cwd: PathBuf,
    },
    DismissError(u64),
    DismissNotice(u64),
    DismissToast(u64),
    DismissPrompt,
    /// Accepts the current prompt (stash first, rewrite pushed commits…).
    ConfirmPrompt {
        dont_ask_again: bool,
    },
    UpdateSettings(Box<gh_rustop_store::Settings>),
    SetGitPath(Option<PathBuf>),
    RecheckGit,
    CheckForUpdates,
    DownloadUpdate,
    CancelUpdateDownload,
    InstallUpdate,
    OpenLogsFolder,
    /// Shows a crash report (§10) in the file manager and marks every listed
    /// report as seen (R-114).
    ShowCrashReport {
        report: PathBuf,
        all: Vec<PathBuf>,
    },
    /// Marks crash reports as seen, so they aren't offered again (R-114).
    AcknowledgeCrashReports(Vec<PathBuf>),
    /// Reads `user.name`/`user.email` (global and, with a repo open, local).
    LoadGitIdentity,
    SetGitIdentity {
        name: String,
        email: String,
        repo: bool,
    },
    SaveUiState {
        key: String,
        json: String,
    },

    // ---------------------------------------------------------- repos
    AddLocalRepo(PathBuf),
    AddReposInFolder(PathBuf),
    RemoveRepo {
        id: RepoId,
        move_to_trash: bool,
    },
    SelectRepo(RepoId),
    SelectTab(Tab),
    InitRepo {
        path: PathBuf,
        readme: bool,
        gitignore: Option<String>,
        license: Option<String>,
        publish: Option<PublishOptions>,
    },
    PublishRepo(PublishOptions),
    TrustFolder(PathBuf),
    RemoveIndexLock,
    OpenInEditor(Option<String>),
    OpenInTerminal,
    ShowInFileManager(Option<String>),
    /// Show a listed repo's folder, whichever repo is selected (R-119).
    ShowRepoInFileManager(RepoId),
    ViewOnGitHub,
    WriteCommitGraph,

    // -------------------------------------------------------- changes
    RefreshStatus,
    SelectFile(Option<String>),
    SetFileChecked {
        path: String,
        checked: bool,
    },
    SetAllChecked(bool),
    /// Ticks or unticks several files at once (a folder in the tree).
    SetFilesChecked {
        paths: Vec<String>,
        checked: bool,
    },
    /// Toggle lines (indices into the loaded diff's lines) to `on`, only while
    /// the loaded diff still has `fingerprint` ([`crate::diff_lines_fingerprint`],
    /// R-123).
    SetLinesSelected {
        path: String,
        lines: Vec<usize>,
        on: bool,
        fingerprint: u64,
    },
    LoadLargeDiff,
    DiscardFiles(Vec<String>),
    DiscardFilesNoBackup(Vec<String>),
    /// Discard `lines` (indices into the loaded diff) of `path`, only while
    /// the loaded diff is still the one they were picked from
    /// ([`crate::diff_lines_fingerprint`]) and the working tree still makes
    /// those changes (R-44).
    DiscardSelectedLines {
        path: String,
        lines: Vec<usize>,
        fingerprint: u64,
    },
    IgnorePath(String),
    IgnoreExtension(String),
    Commit {
        summary: String,
        description: String,
        amend: bool,
        co_authors: Vec<(String, String)>,
    },
    /// Undo the commit `expected`, only while it's still HEAD and HEAD
    /// still points at `branch` (the full ref; None when detached) (R-23).
    UndoLastCommit {
        expected: String,
        branch: Option<String>,
    },
    UndoRewrite(String),
    RestoreBackup(String),
    DismissUndo,
    SaveDraft {
        summary: String,
        description: String,
        /// The branch whose draft this is; dropped if HEAD has moved since.
        branch: String,
    },
    RetryPendingSync,
    StashAll,
    RestoreBranchStash,
    DiscardBranchStash,
    LoadCoAuthors,
    ContextExpand {
        lines: u32,
    },

    // -------------------------------------------------------- history
    LoadHistoryPage(usize),
    WalkAllHistory,
    SearchHistory(String),
    SelectCommit(Option<ObjectId>),
    ToggleCommitMulti(ObjectId),
    SelectCommitFile(usize),
    ReadFileHistory(Option<gh_rustop_git::file_history::FileQuery>),
    OpenFileCommit {
        id: ObjectId,
        path: String,
    },

    // ------------------------------------------------------------ graph
    /// Builds the graph, or rebuilds an outdated one at least as far as the
    /// commit given (the top one on screen), so the view can stay in place.
    LoadGraph(Option<ObjectId>),
    LoadGraphMore,
    SearchGraph(String),
    SetGraphOptions(crate::model::GraphOptions),
    CreateBranchFrom {
        name: String,
        oid: String,
        checkout: bool,
    },
    CreateTag {
        name: String,
        oid: String,
    },
    DeleteTag(String),
    CheckoutCommit(String),
    RevertCommit(String),
    ResetToCommit(String),
    RewordCommit {
        oid: String,
        message: String,
    },
    SquashCommits {
        target: String,
        sources: Vec<String>,
        message: String,
    },
    /// Moves `oid` to the position `to` has in the list now (F6 reorder).
    MoveCommit {
        oid: String,
        to: String,
    },
    CherryPickOnto {
        branch: String,
        oids: Vec<String>,
    },

    // -------------------------------------------------------- branches
    SwitchBranch(String),
    SwitchTo {
        target: SwitchTarget,
        bring_changes: bool,
    },
    CreateBranch {
        name: String,
        from_current: bool,
    },
    RenameBranch {
        old: String,
        new: String,
    },
    DeleteBranch {
        name: String,
        delete_remote: bool,
        /// `-D` instead of `-d` (after the unmerged-branch prompt, R-90).
        force: bool,
    },
    MergeBranch {
        branch: String,
        squash: bool,
    },
    RebaseOnto(String),
    Compare(Option<String>),
    PreviewMerge(String),

    // ----------------------------------------------------------- sync
    Fetch,
    Pull,
    PullWith {
        rebase: bool,
        remember: bool,
    },
    /// Pull with `--rebase=merges` (from `pull.rebase=merges`), replayed
    /// after "Stash and continue" (R-34).
    PullRebaseMerges,
    /// Fast-forwards every listed repo's checked-out branch from its upstream.
    PullAll,
    Push,
    /// R-30: everything pinned when the confirmation was built.
    ForcePush {
        /// The local branch the confirmation was for.
        branch: String,
        /// The commit to push.
        local_oid: String,
        /// The upstream it pushes to.
        remote: String,
        remote_branch: String,
        /// The lease: the remote branch's expected tip.
        upstream_oid: String,
        /// Where pushes to `remote` went when confirming (R-148).
        push_urls: Vec<String>,
    },
    PublishBranch,

    // ---------------------------------------------------------- stash
    /// Stash these files and lines. An empty name gets a default one.
    StashSelected {
        picks: StashPicks,
        name: String,
    },
    /// Load what a stash holds, or free it (None).
    OpenStash(Option<String>),
    SelectStashFile(usize),
    /// Put one file of a stash back; the stash is kept.
    RestoreStashFile(Box<RawEntry>),
    StashApply {
        oid: String,
        pop: bool,
    },
    StashDrop(String),

    // ------------------------------------------------------- conflicts
    UseSide {
        path: String,
        ours: bool,
    },
    KeepFile(String),
    DeleteFile(String),
    MarkResolved {
        path: String,
        resolved: bool,
    },
    ContinueOperation,
    AbortOperation,
    SkipOperation,
    OpenMergeTool(String),

    // --------------------------------------------------------- account
    SignInWithToken(String),
    StartDeviceFlow,
    CancelDeviceFlow,
    /// The Sign in dialog was closed while a sign-in was running: cancel
    /// it (token check or Device Flow), so it can't replace the account
    /// later (R-111).
    CancelSignIn,
    /// The Sign in dialog opened: forget the last attempt's error (R-111).
    ClearSignInError,
    SignOut,
    LoadGitHubRepos,

    // ----------------------------------------------------------- clone
    OpenCloneDialog {
        url: String,
    },
    SetCloneDest(PathBuf),
    StartClone {
        url: String,
        dest: PathBuf,
    },
    CloseCloneDialog,
    AddUpstreamRemote {
        repo_id: RepoId,
        url: String,
    },

    // ------------------------------------------------------------- PRs
    RefreshPullRequests,
    CheckoutPullRequest(u64),
    CheckoutPullRequestAs {
        number: u64,
        branch: String,
    },
    RerunFailedChecks(u64),
    /// F7: which remote's GitHub repo PRs belong to for `repo_id`; `None`
    /// goes back to the automatic choice (R-42).
    SetPrBaseRemote {
        repo_id: RepoId,
        remote: Option<String>,
    },
    /// Asks for a new PR's details.
    CreatePullRequest,
    /// Opens the PR described in the dialog.
    SubmitNewPullRequest(gh_rustop_github::NewPullRequest),
    /// Lists closed and merged PRs instead of open ones.
    ShowClosedPullRequests(bool),
    /// The PR on screen; `files` also reads its diff.
    OpenPullRequest {
        number: Option<u64>,
        files: bool,
    },
    SelectPrFile(usize),
    /// Adds a comment to the review being written on PR `number`, or
    /// replaces or removes one.
    ChangeReviewDrafts {
        number: u64,
        remove: Option<gh_rustop_github::DraftComment>,
        add: Option<gh_rustop_github::DraftComment>,
    },
    /// Loads what the PR on screen's labels and reviewers can be set to.
    LoadPrChoices,
    /// Sends a change to PR `number`, while it's on screen.
    ChangePullRequest {
        number: u64,
        change: crate::PrChange,
    },

    // ----------------------------------------------------------- links
    OpenLink(String),
    ConfirmAddFoundRepo,
    UseSchemeAnyway,
    KeepOtherSchemeOwner,
    EnableLinks,

    // ------------------------------------------------------- helpers
    AnswerEditor {
        request_id: u64,
        message: Option<String>,
    },
    AnswerAskpass {
        request_id: u64,
        answer: Option<String>,
    },

    // ------------------------------------------------------- recover
    LoadDiscards,
    RestoreDiscard(String),

    /// The answer to a prompt: `action`, only while the prompt the user saw
    /// (`AppState::prompt_id`) is still the one shown and, when `repo_id` is
    /// set, that repo is still selected (R-159). The prompt dialog wraps
    /// every button in this.
    ForPrompt {
        prompt_id: u64,
        repo_id: Option<RepoId>,
        action: Box<Action>,
    },
    /// `action`, only while `repo_id` is still the selected repo (R-159).
    /// Dialogs the UI handles itself wrap their actions in this, so a repo
    /// switch while one is open (a deep link, say) can't make them act on
    /// the newly selected repo.
    ForRepo {
        repo_id: RepoId,
        action: Box<Action>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOptions {
    pub name: String,
    pub description: String,
    pub private: bool,
    pub org: Option<String>,
}
