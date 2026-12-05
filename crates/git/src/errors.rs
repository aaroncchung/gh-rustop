//! Typed Git errors with friendly messages and suggested fixes (§5.4).

use crate::runner::GitOutput;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitErrorKind {
    GitNotFound,
    AuthenticationFailed,
    PushRejectedNonFastForward,
    DubiousOwnership,
    IndexLocked,
    HookFailed,
    SigningFailed,
    NoUpstream,
    MergeConflict,
    RebaseInProgress,
    PathTooLong,
    LfsMissing,
    LocalChangesWouldBeOverwritten,
    NotARepository,
    UnsupportedRepoFormat,
    InvalidArgument,
    /// The branch moved outside gh-rustop during an operation (§5.5).
    HeadMoved,
    /// The staged selection didn't match what was expected (§5.5 step 4).
    SelectionMismatch,
    Cancelled,
    Other,
}

/// A suggested fix the UI can show as a button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestedFix {
    SignInAgain,
    PullThenPush,
    TrustFolder,
    RemoveIndexLock,
    UseGraphicalPinentry,
    PublishBranch,
    ResolveConflicts,
    ContinueOrAbortRebase,
    EnableLongPaths,
    InstallGitLfs,
    StashChanges,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct GitError {
    pub kind: GitErrorKind,
    pub message: String,
    pub output: Option<GitOutput>,
    /// For dubious ownership: the path Git refused.
    pub path: Option<String>,
}

impl GitError {
    pub fn new(kind: GitErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into(), output: None, path: None }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(GitErrorKind::Other, message)
    }

    pub fn from_output(output: GitOutput) -> Self {
        let (kind, path) = classify(&output.stderr, &output.stdout_str());
        let message = match kind {
            GitErrorKind::Other => {
                let text = if output.stderr.trim().is_empty() { output.stdout_str() } else { output.stderr.clone() };
                format!("Git said: {}", text.trim())
            }
            k => friendly_message(k).to_string(),
        };
        Self { kind, message, output: Some(output), path }
    }

    pub fn fix(&self) -> Option<SuggestedFix> {
        suggested_fix(self.kind)
    }

    /// The raw Git output for the expandable "Git output" section (§10).
    pub fn git_output(&self) -> Option<String> {
        self.output.as_ref().map(|o| {
            let mut s = o.stderr.clone();
            let out = o.stdout_str();
            if !out.trim().is_empty() {
                if !s.is_empty() {
                    s.push('\n');
                }
                s.push_str(&out);
            }
            s
        })
    }
}

impl From<std::io::Error> for GitError {
    fn from(e: std::io::Error) -> Self {
        GitError::other(e.to_string())
    }
}

pub fn friendly_message(kind: GitErrorKind) -> &'static str {
    use GitErrorKind::*;
    match kind {
        GitNotFound => "Git couldn't be found. Install Git 2.43 or later, or set its path in Settings.",
        AuthenticationFailed => "Authentication failed. Check that you're signed in and have access to this repository.",
        PushRejectedNonFastForward => "The remote has commits you don't have yet. Pull first, then push again.",
        DubiousOwnership => "Git refused to open this repository because the folder is owned by another user.",
        IndexLocked => "Another Git process seems to be running in this repository (index.lock exists). If none is, remove the lock file.",
        HookFailed => "A Git hook rejected the operation. Its output is below.",
        SigningFailed => {
            "Signing the commit failed. If you use GPG with a terminal-only pinentry, configure a graphical pinentry (for example pinentry-gnome3)."
        }
        NoUpstream => "This branch has no upstream branch. Publish it first.",
        MergeConflict => "There are conflicts that need resolving.",
        RebaseInProgress => "A rebase is in progress. Continue or abort it first.",
        PathTooLong => "A file path is too long for Windows. Enable long paths (core.longpaths) and try again.",
        LfsMissing => "This repository uses Git LFS, but git-lfs isn't installed.",
        LocalChangesWouldBeOverwritten => "Your uncommitted changes would be overwritten. Commit or stash them first.",
        NotARepository => "This folder isn't a Git repository.",
        UnsupportedRepoFormat => "This repository format isn't supported yet.",
        InvalidArgument => "Invalid argument.",
        HeadMoved => "The branch changed outside gh-rustop; review your changes and try again.",
        SelectionMismatch => "The changes prepared for the commit didn't match your selection, so nothing was committed.",
        Cancelled => "The operation was cancelled.",
        Other => "Git reported an error.",
    }
}

pub fn suggested_fix(kind: GitErrorKind) -> Option<SuggestedFix> {
    use GitErrorKind::*;
    Some(match kind {
        AuthenticationFailed => SuggestedFix::SignInAgain,
        PushRejectedNonFastForward => SuggestedFix::PullThenPush,
        DubiousOwnership => SuggestedFix::TrustFolder,
        IndexLocked => SuggestedFix::RemoveIndexLock,
        SigningFailed => SuggestedFix::UseGraphicalPinentry,
        NoUpstream => SuggestedFix::PublishBranch,
        MergeConflict => SuggestedFix::ResolveConflicts,
        RebaseInProgress => SuggestedFix::ContinueOrAbortRebase,
        PathTooLong => SuggestedFix::EnableLongPaths,
        LfsMissing => SuggestedFix::InstallGitLfs,
        LocalChangesWouldBeOverwritten => SuggestedFix::StashChanges,
        _ => return None,
    })
}

/// Maps known stderr patterns to an error kind (and a path for dubious ownership).
pub fn classify(stderr: &str, stdout: &str) -> (GitErrorKind, Option<String>) {
    use GitErrorKind::*;
    let s = stderr;
    let has = |p: &str| s.contains(p);
    for line in stderr.lines().filter_map(|line| line.trim_start_matches(' ').strip_prefix("fatal: detected dubious ownership in repository at '")) {
        if let Some(end) = line.rfind('\'') {
            let path = &line[..end];
            if valid_trust_path(path) {
                return (DubiousOwnership, Some(path.to_string()));
            }
        }
    }
    let kind = if has("Authentication failed")
        || has("could not read Username")
        || has("could not read Password")
        || has("Invalid username or password")
        || has("Permission denied (publickey)")
        || has("terminal prompts disabled")
        || (has("The requested URL returned error: 403") && !has("rate limit"))
        || has("remote: Write access to repository not granted")
    {
        AuthenticationFailed
    } else if stderr.lines().chain(stdout.lines()).any(|line| {
        line.contains("[rejected]") && [" (non-fast-forward)", " (fetch first)", " (stale info)"].iter().any(|reason| line.trim_end().ends_with(reason))
    }) {
        PushRejectedNonFastForward
    } else if stderr.lines().any(|line| {
        line.trim_start()
            .strip_prefix("fatal: Unable to create '")
            .or_else(|| line.trim_start().strip_prefix("error: Unable to create '"))
            .and_then(|rest| rest.rsplit_once("': "))
            .is_some_and(|(path, reason)| path.rsplit(['/', '\\']).next() == Some("index.lock") && reason.to_ascii_lowercase().contains("file exists"))
    }) {
        IndexLocked
    } else if has("gpg failed to sign the data")
        || has("error: gpg failed")
        || has("failed to write commit object") && has("sign")
        || has("ssh-keygen") && has("sign")
    {
        SigningFailed
    } else if has("hook declined")
        || (has("hook") && (has("exit code") || has("returned non-zero")))
        || has("pre-commit hook")
        || has("commit-msg hook")
        || has("pre-push hook")
    {
        HookFailed
    } else if has("has no upstream branch") || has("no upstream configured") || has("There is no tracking information") {
        NoUpstream
    } else if has("CONFLICT (") || stdout.contains("CONFLICT (") || has("Merge conflict in") || has("could not apply") {
        MergeConflict
    } else if has("rebase-merge directory") || has("It seems that there is already a rebase") {
        RebaseInProgress
    } else if has("Filename too long") {
        PathTooLong
    } else if has("git-lfs filter-process: git-lfs: command not found")
        || has("git-lfs: command not found")
        || has("This repository is configured for Git LFS but 'git-lfs' was not found")
    {
        LfsMissing
    } else if has("would be overwritten by") || has("Please commit your changes or stash them") {
        LocalChangesWouldBeOverwritten
    } else if has("not a git repository") {
        NotARepository
    } else {
        Other
    };
    (kind, None)
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

pub(crate) fn valid_trust_path(path: &str) -> bool {
    // Git treats a trailing `/*` as a recursive safe.directory exception.
    if path == "*"
        || path.ends_with("/*")
        || (cfg!(windows) && path.ends_with("\\*"))
        || path.starts_with("\\\\?\\")
        || path.starts_with("\\\\.\\")
        || path.chars().any(|c| c.is_control() || is_bidi_control(c))
    {
        return false;
    }
    path.starts_with('/') || path.starts_with("\\\\") || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_errors() {
        let cases = [
            ("fatal: Authentication failed for 'https://github.com/a/b.git/'", GitErrorKind::AuthenticationFailed),
            (" ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs", GitErrorKind::PushRejectedNonFastForward),
            ("fatal: Unable to create '/r/.git/index.lock': File exists.", GitErrorKind::IndexLocked),
            ("error: gpg failed to sign the data\nfatal: failed to write commit object", GitErrorKind::SigningFailed),
            ("fatal: The current branch x has no upstream branch.", GitErrorKind::NoUpstream),
            ("error: could not apply 1234... msg", GitErrorKind::MergeConflict),
            ("error: unable to create file a/b: Filename too long", GitErrorKind::PathTooLong),
            ("git-lfs filter-process: git-lfs: command not found", GitErrorKind::LfsMissing),
            ("error: Your local changes to the following files would be overwritten by checkout:", GitErrorKind::LocalChangesWouldBeOverwritten),
            ("weird", GitErrorKind::Other),
        ];
        for (s, k) in cases {
            assert_eq!(classify(s, "").0, k, "{s}");
        }
    }

    #[test]
    fn distinguishes_index_lock_from_other_locks() {
        for path in ["/r/.git/refs/heads/main.lock", "/r/.git/refs/heads/my-index.lock", "/r/.git/config.lock"] {
            let stderr = format!("fatal: Unable to create '{path}': File exists.");
            assert_eq!(classify(&stderr, "").0, GitErrorKind::Other);
        }
        let stderr = r"fatal: Unable to create 'C:\r\.git\index.lock': File exists.";
        assert_eq!(classify(stderr, "").0, GitErrorKind::IndexLocked);
    }

    #[test]
    fn index_lock_permission_errors_are_not_stale_locks() {
        // R-75: only an existing lock file should offer "Remove index.lock".
        let stderr = "fatal: Unable to create '/r/.git/index.lock': Permission denied";
        assert_ne!(classify(stderr, "").0, GitErrorKind::IndexLocked);
        let stderr = "error: Unable to create '/r/.git/index.lock': file exists.";
        assert_eq!(classify(stderr, "").0, GitErrorKind::IndexLocked);
    }

    #[test]
    fn distinguishes_outdated_branches_from_existing_tags() {
        for reason in ["non-fast-forward", "fetch first", "stale info"] {
            let porcelain = format!("!\trefs/heads/main:refs/heads/main\t[rejected] ({reason})\nDone");
            assert_eq!(classify("", &porcelain).0, GitErrorKind::PushRejectedNonFastForward);
        }
        for stderr in [
            " ! [rejected] v1 -> v1 (already exists)\nhint: Updates were rejected because the tag already exists in the remote.",
            " ! [rejected] v1 -> v1 (would clobber existing tag)",
            "error: tag already exists",
        ] {
            assert_eq!(classify(stderr, "").0, GitErrorKind::Other);
        }
        assert_eq!(classify("", "!\trefs/tags/v1:refs/tags/v1\t[rejected] (already exists)").0, GitErrorKind::Other);
    }

    #[test]
    fn dubious_ownership_extracts_path() {
        let s = "fatal: detected dubious ownership in repository at '/mnt/share/repo'\nTo add an exception...";
        let (k, p) = classify(s, "");
        assert_eq!(k, GitErrorKind::DubiousOwnership);
        assert_eq!(p.as_deref(), Some("/mnt/share/repo"));
    }

    #[test]
    fn dubious_ownership_ignores_remote_lines() {
        for s in [
            "  remote: fatal: detected dubious ownership in repository at '*'\nfatal: Could not read from remote repository.",
            "  remote: fatal: detected dubious ownership in repository at '/mnt/share/repo'\nfatal: Could not read from remote repository.",
            "fatal: remote error: detected dubious ownership in repository at '/home/me/evil'",
        ] {
            assert_eq!(classify(s, ""), (GitErrorKind::Other, None), "{s}");
        }
        // Reject bidi spoofing characters too.
        assert_eq!(classify("fatal: detected dubious ownership in repository at '/tmp/\u{202E}evil'", ""), (GitErrorKind::Other, None));
    }

    #[test]
    fn dubious_ownership_accepts_absolute_paths_with_apostrophes() {
        for path in ["/mnt/O'Brien/repo", "C:/Users/O'Brien/repo", r"C:\Users\O'Brien\repo", r"\\server\share\O'Brien", "//server/share/O'Brien"] {
            let s = format!("  fatal: detected dubious ownership in repository at '{path}'\r\nTo add an exception...");
            assert_eq!(classify(&s, ""), (GitErrorKind::DubiousOwnership, Some(path.into())));
        }
    }

    #[test]
    fn dubious_ownership_rejects_invalid_paths() {
        for path in ["", "*", "/mnt/share/*", "relative/repo", "C:relative", "\\rooted", "/a\rb", "/a\nb", "/a\0b"] {
            let s = format!("fatal: detected dubious ownership in repository at '{path}'");
            assert_eq!(classify(&s, ""), (GitErrorKind::Other, None), "{path:?}");
        }
    }

    #[test]
    fn unknown_error_falls_back_to_git_said() {
        let e = GitError::from_output(GitOutput { exit_code: 128, stderr: "fatal: boom".into(), ..Default::default() });
        assert_eq!(e.message, "Git said: fatal: boom");
    }
}
