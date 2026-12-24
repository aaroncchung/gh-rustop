//! Write and network operations through the `git` CLI (§5.4).

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::errors::{GitError, GitErrorKind, valid_trust_path};
use crate::repo::RepoPaths;
use crate::runner::{GitOutput, GitRunner, ProgressFn, literal_pathspec, reject_option_like};
use crate::status::{ChangeKind, FileChange};

// ---------------------------------------------------------------- repo setup

pub async fn init(runner: &GitRunner, dir: &Path, default_branch: &str) -> Result<(), GitError> {
    reject_option_like(default_branch)?;
    std::fs::create_dir_all(dir)?;
    runner.cmd(dir).args(["init", "-q", "-b", default_branch]).run().await?;
    Ok(())
}

/// Clones `url` into `dest`. Never call this without the user confirming (§9.1).
pub async fn clone(runner: &GitRunner, url: &str, dest: &Path, progress: Option<ProgressFn>, config: &[(&str, &str)]) -> Result<(), GitError> {
    reject_option_like(url)?;
    let parent = dest.parent().ok_or_else(|| GitError::other("invalid destination"))?;
    std::fs::create_dir_all(parent)?;
    let mut cmd = runner.cmd(parent);
    for (k, v) in config {
        cmd = cmd.config(k, v);
    }
    cmd = cmd.args(["clone", "--progress", "--recurse-submodules=no", "--"]).arg(url).arg(dest);
    if let Some(p) = progress {
        cmd = cmd.progress(p);
    }
    cmd.run().await?;
    Ok(())
}

/// After our own clones: write a commit-graph and keep it current (§5.7).
pub async fn write_commit_graph(runner: &GitRunner, workdir: &Path) -> Result<(), GitError> {
    runner.cmd(workdir).args(["commit-graph", "write", "--reachable", "--split"]).run().await?;
    runner.cmd(workdir).args(["config", "fetch.writeCommitGraph", "true"]).run().await?;
    Ok(())
}

// ---------------------------------------------------------------- refs

/// `git check-ref-format refs/heads/<b>` and no leading `-` (§7.2).
pub async fn is_valid_branch_name(runner: &GitRunner, name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') {
        return false;
    }
    runner.cmd(std::env::temp_dir()).arg("check-ref-format").arg(format!("refs/heads/{name}")).ok_codes(&[0]).run().await.is_ok()
}

/// Pure-Rust approximation of `check-ref-format` for instant UI feedback.
pub fn branch_name_ok(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') || name.starts_with('/') || name.ends_with('/') {
        return false;
    }
    if name.ends_with('.') || name.ends_with(".lock") || name.contains("..") || name.contains("@{") || name == "@" {
        return false;
    }
    if name.contains("//") {
        return false;
    }
    if name.chars().any(|c| c.is_control() || " ~^:?*[\\".contains(c)) {
        return false;
    }
    !name.split('/').any(|c| c.starts_with('.') || c.ends_with(".lock"))
}

pub async fn create_branch(runner: &GitRunner, wd: &Path, name: &str, start: Option<&str>, checkout: bool) -> Result<(), GitError> {
    reject_option_like(name)?;
    let mut cmd = if checkout { runner.cmd(wd).args(["checkout", "-q", "-b"]).arg(name) } else { runner.cmd(wd).args(["branch", "--no-track"]).arg(name) };
    if let Some(s) = start {
        reject_option_like(s)?;
        cmd = cmd.arg(s);
    }
    cmd.run().await?;
    Ok(())
}

pub async fn rename_branch(runner: &GitRunner, wd: &Path, old: &str, new: &str) -> Result<(), GitError> {
    reject_option_like(old)?;
    reject_option_like(new)?;
    runner.cmd(wd).args(["branch", "-m", "--"]).arg(old).arg(new).run().await?;
    Ok(())
}

pub async fn delete_branch(runner: &GitRunner, wd: &Path, name: &str, force: bool) -> Result<(), GitError> {
    reject_option_like(name)?;
    runner.cmd(wd).args(["branch", if force { "-D" } else { "-d" }, "--"]).arg(name).run().await?;
    Ok(())
}

/// The configured upstream of a local branch: `branch.<name>.remote` and
/// `branch.<name>.merge` with any `refs/heads/` removed. None unless both
/// are set (R-149: pinned before a confirmation, re-checked after). Like
/// Git's `%(upstream)`, the first of several `merge` values counts.
pub async fn branch_upstream(runner: &GitRunner, wd: &Path, branch: &str) -> Result<Option<(String, String)>, GitError> {
    reject_option_like(branch)?;
    let remote = config_get(runner, wd, None, &format!("branch.{branch}.remote")).await?;
    let out = runner.cmd(wd).args(["config", "--get-all"]).arg(format!("branch.{branch}.merge")).ok_codes(&[0, 1]).run().await?;
    let merge = (out.exit_code == 0).then(|| out.stdout_str().lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string)).flatten();
    Ok(match (remote, merge) {
        (Some(r), Some(m)) if !r.is_empty() && !m.is_empty() => Some((r, m.strip_prefix("refs/heads/").map(str::to_string).unwrap_or(m))),
        _ => None,
    })
}

/// True for a full SHA-1 or SHA-256 object ID in hex.
pub fn is_full_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Deletes `refs/heads/<name>` only while it still points at
/// `expected_oid` (compare-and-swap), so a branch another tool replaced
/// after the user confirmed is never deleted (R-149). Refuses while the
/// branch is checked out (or being rebased) in any worktree, and removes
/// its `branch.<name>` config section as `git branch -D` does.
pub async fn delete_branch_cas(runner: &GitRunner, wd: &Path, name: &str, expected_oid: &str) -> Result<(), GitError> {
    reject_option_like(name)?;
    if !branch_name_ok(name) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, format!("'{name}' isn't a valid branch name.")));
    }
    if !is_full_hex_oid(expected_oid) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "expected a full commit hash"));
    }
    let refname = format!("refs/heads/{name}");
    if let Some((path, _)) = worktree_branches(runner, wd).await?.into_iter().find(|(_, b)| *b == refname) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, format!("'{name}' is checked out in '{}'. Switch branches there first.", path.display())));
    }
    runner.cmd(wd).args(["update-ref", "-m", "gh-rustop: delete branch", "-d"]).arg(&refname).arg(expected_oid).run().await.map_err(|e| {
        let out = e.git_output().unwrap_or_default();
        if out.contains("but expected") || out.contains("is at") || out.contains("cannot lock ref") {
            GitError::new(GitErrorKind::HeadMoved, format!("'{name}' changed since you confirmed, so it wasn't deleted."))
        } else {
            e
        }
    })?;
    // Exit 128 when there is no such section.
    runner.cmd(wd).args(["config", "--local", "--remove-section"]).arg(format!("branch.{name}")).ok_codes(&[0, 1, 128]).run().await?;
    Ok(())
}

/// Deletes `refs/heads/<branch>` on `remote`, only while it's still at
/// `expected` (`--force-with-lease`), so commits pushed since are never
/// deleted unseen (R-31).
pub async fn delete_remote_branch(runner: &GitRunner, wd: &Path, remote: &str, branch: &str, expected: &str, config: &[(&str, &str)]) -> Result<(), GitError> {
    reject_option_like(remote)?;
    reject_option_like(branch)?;
    reject_option_like(expected)?;
    let mut cmd = runner.cmd(wd);
    for (k, v) in config {
        cmd = cmd.config(k, v);
    }
    cmd.args(["push"])
        .arg(format!("--force-with-lease=refs/heads/{branch}:{expected}"))
        .arg("--delete")
        .arg(remote)
        .arg(format!("refs/heads/{branch}"))
        .run()
        .await?;
    Ok(())
}

pub async fn checkout_branch(runner: &GitRunner, wd: &Path, name: &str) -> Result<(), GitError> {
    reject_option_like(name)?;
    runner.cmd(wd).args(["checkout", "-q"]).arg(name).arg("--").run().await?;
    Ok(())
}

/// Creates `local` tracking `<remote>/<branch>` and checks it out.
pub async fn checkout_tracking(runner: &GitRunner, wd: &Path, local: &str, remote_ref: &str) -> Result<(), GitError> {
    reject_option_like(local)?;
    reject_option_like(remote_ref)?;
    runner.cmd(wd).args(["checkout", "-q", "--track", "-b"]).arg(local).arg(remote_ref).arg("--").run().await?;
    Ok(())
}

/// `git checkout --no-overwrite-ignore`: switches to `name` (or, with
/// `track_from`, creates `name` tracking it), refusing rather than replacing
/// ignored files in the way. For checkouts nobody is watching (R-157).
pub async fn checkout_keep_ignored(runner: &GitRunner, wd: &Path, name: &str, track_from: Option<&str>) -> Result<(), GitError> {
    reject_option_like(name)?;
    let mut cmd = runner.cmd(wd).args(["checkout", "-q", "--no-overwrite-ignore"]);
    match track_from {
        Some(start) => {
            reject_option_like(start)?;
            cmd = cmd.args(["--track", "-b"]).arg(name).arg(start);
        }
        None => cmd = cmd.arg(name),
    }
    cmd.arg("--").run().await?;
    Ok(())
}

pub async fn checkout_detached(runner: &GitRunner, wd: &Path, oid: &str) -> Result<(), GitError> {
    reject_option_like(oid)?;
    runner.cmd(wd).args(["checkout", "-q", "--detach"]).arg(oid).arg("--").run().await?;
    Ok(())
}

pub async fn set_upstream(runner: &GitRunner, wd: &Path, local: &str, remote: &str, branch: &str) -> Result<(), GitError> {
    runner.cmd(wd).args(["config", &format!("branch.{local}.remote"), remote]).run().await?;
    runner.cmd(wd).args(["config", &format!("branch.{local}.merge"), &format!("refs/heads/{branch}")]).run().await?;
    Ok(())
}

pub async fn create_tag(runner: &GitRunner, wd: &Path, name: &str, target: &str, message: Option<&str>) -> Result<(), GitError> {
    reject_option_like(name)?;
    reject_option_like(target)?;
    let mut cmd = runner.cmd(wd).arg("tag");
    if let Some(m) = message {
        cmd = cmd.args(["-a", "-F", "-"]).stdin(m.as_bytes().to_vec());
    }
    cmd.arg("--").arg(name).arg(target).run().await?;
    Ok(())
}

pub async fn delete_tag(runner: &GitRunner, wd: &Path, name: &str) -> Result<(), GitError> {
    reject_option_like(name)?;
    runner.cmd(wd).args(["tag", "-d", "--"]).arg(name).run().await?;
    Ok(())
}

pub async fn add_remote(runner: &GitRunner, wd: &Path, name: &str, url: &str) -> Result<(), GitError> {
    reject_option_like(name)?;
    reject_option_like(url)?;
    runner.cmd(wd).args(["remote", "add", "--"]).arg(name).arg(url).run().await?;
    Ok(())
}

pub async fn remove_remote(runner: &GitRunner, wd: &Path, name: &str) -> Result<(), GitError> {
    reject_option_like(name)?;
    runner.cmd(wd).args(["remote", "remove"]).arg(name).run().await?;
    Ok(())
}

/// Every worktree's path and the full ref of the branch it holds
/// (`git worktree list --porcelain`). A worktree on an unborn branch
/// (`HEAD 0000…` plus `branch refs/heads/<b>`) holds it too (R-150). A
/// detached worktree in the middle of a rebase holds the branch being
/// rebased (`rebase-*/head-name`), and one being bisected the branch the
/// bisect started from (`BISECT_START`), so they're listed too (R-15,
/// R-149); other detached and bare worktrees are skipped.
pub async fn worktree_branches(runner: &GitRunner, wd: &Path) -> Result<Vec<(PathBuf, String)>, GitError> {
    let out = runner.cmd(wd).args(["worktree", "list", "--porcelain", "-z"]).run().await?;
    let mut v = Vec::new();
    for (path, branch) in parse_worktree_entries(&out.stdout) {
        match branch {
            Some(b) => v.push((path, b)),
            None => {
                if let Ok(p) = crate::repo::open(&path) {
                    for b in [rebase_head_name(&p.git_dir), bisect_start_branch(&p.git_dir)].into_iter().flatten() {
                        v.push((path.clone(), b));
                    }
                }
            }
        }
    }
    Ok(v)
}

/// The branch a rebase in progress in `git_dir` will update, if any.
pub fn rebase_head_name(git_dir: &Path) -> Option<String> {
    ["rebase-merge", "rebase-apply"].iter().find_map(|d| {
        let s = std::fs::read_to_string(git_dir.join(d).join("head-name")).ok()?;
        let s = s.trim();
        s.starts_with("refs/").then(|| s.to_string())
    })
}

/// The branch a bisect in progress in `git_dir` returns to (`BISECT_START`
/// holds its short name, or a commit when it started detached).
pub fn bisect_start_branch(git_dir: &Path) -> Option<String> {
    let s = std::fs::read_to_string(git_dir.join("BISECT_START")).ok()?;
    let s = s.trim();
    (!s.is_empty() && !is_full_hex_oid(s)).then(|| format!("refs/heads/{s}"))
}

/// Parses `git worktree list --porcelain -z` output: each non-bare
/// worktree's path and its branch (None when detached).
pub fn parse_worktree_entries(out: &[u8]) -> Vec<(PathBuf, Option<String>)> {
    let mut v: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut cur: Option<(PathBuf, Option<String>, bool)> = None;
    let flush = |cur: &mut Option<(PathBuf, Option<String>, bool)>, v: &mut Vec<(PathBuf, Option<String>)>| {
        if let Some((p, b, bare)) = cur.take() {
            if !bare {
                v.push((p, b));
            }
        }
    };
    for field in out.split(|b| *b == 0) {
        let line = String::from_utf8_lossy(field);
        if line.is_empty() {
            flush(&mut cur, &mut v);
        } else if let Some(p) = line.strip_prefix("worktree ") {
            flush(&mut cur, &mut v);
            cur = Some((PathBuf::from(p), None, false));
        } else if let Some(b) = line.strip_prefix("branch ") {
            if let Some(c) = cur.as_mut() {
                c.1 = Some(b.to_string());
            }
        } else if line == "bare" {
            if let Some(c) = cur.as_mut() {
                c.2 = true;
            }
        }
    }
    flush(&mut cur, &mut v);
    v
}

/// Parses `git worktree list --porcelain -z` output: the worktrees that
/// have a branch checked out.
pub fn parse_worktree_branches(out: &[u8]) -> Vec<(PathBuf, String)> {
    parse_worktree_entries(out).into_iter().filter_map(|(p, b)| b.map(|b| (p, b))).collect()
}

/// The other worktree (not `wd`) that has `refname` checked out, if any.
pub async fn checked_out_elsewhere(runner: &GitRunner, wd: &Path, refname: &str) -> Result<Option<PathBuf>, GitError> {
    let here = std::fs::canonicalize(wd).unwrap_or_else(|_| wd.to_path_buf());
    for (p, b) in worktree_branches(runner, wd).await? {
        if b == refname && std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone()) != here {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Moves a ref with an expected old value in one transaction.
pub async fn update_refs(runner: &GitRunner, wd: &Path, updates: &[RefUpdate]) -> Result<(), GitError> {
    let mut script = String::from("start\n");
    for u in updates {
        match (&u.new, &u.old) {
            (Some(n), Some(o)) => script.push_str(&format!("update {} {} {}\n", u.name, n, o)),
            (Some(n), None) => script.push_str(&format!("create {} {}\n", u.name, n)),
            (None, Some(o)) => script.push_str(&format!("delete {} {}\n", u.name, o)),
            (None, None) => script.push_str(&format!("delete {}\n", u.name)),
        }
    }
    script.push_str("prepare\ncommit\n");
    runner.cmd(wd).args(["update-ref", "--stdin"]).stdin(script.into_bytes()).run().await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RefUpdate {
    pub name: String,
    /// None deletes.
    pub new: Option<String>,
    /// Expected current value; None means "must not exist" for creates.
    pub old: Option<String>,
}

// ---------------------------------------------------------------- network

/// `git remote get-url --push --all <remote>`: every URL a push to
/// `remote` goes to (`pushurl`s, else `url`s, with `insteadOf` rewrites), in
/// order and without repeats. Empty when there is no such remote. Pin them
/// before a confirmation and compare after (R-148).
pub async fn remote_push_urls(runner: &GitRunner, wd: &Path, remote: &str) -> Result<Vec<String>, GitError> {
    reject_option_like(remote)?;
    let out = runner.cmd(wd).args(["remote", "get-url", "--push", "--all", "--"]).arg(remote).ok_codes(&[0, 2]).run().await?;
    let mut urls: Vec<String> = Vec::new();
    if out.exit_code == 0 {
        for l in out.stdout_str().lines().map(str::trim).filter(|l| !l.is_empty()) {
            if !urls.iter().any(|u| u == l) {
                urls.push(l.to_string());
            }
        }
    }
    Ok(urls)
}

/// `-c` options that add gh-rustop's credential helper for github.com while
/// signed in (§8.3). The empty value clears the list first.
pub fn credential_config(exe: &Path) -> Vec<(String, String)> {
    vec![
        ("credential.https://github.com.helper".into(), String::new()),
        ("credential.https://github.com.helper".into(), format!("!{} credential", crate::runner::sh_quote_path(exe))),
    ]
}

fn with_config(mut cmd: crate::runner::GitCommand, config: &[(String, String)]) -> crate::runner::GitCommand {
    for (k, v) in config {
        cmd = cmd.config(k, v);
    }
    cmd
}

pub async fn fetch(runner: &GitRunner, wd: &Path, remote: Option<&str>, progress: Option<ProgressFn>, config: &[(String, String)]) -> Result<(), GitError> {
    let mut cmd = with_config(runner.cmd(wd), config).args(["fetch", "--progress", "--prune"]);
    match remote {
        Some(r) => {
            reject_option_like(r)?;
            cmd = cmd.arg(r);
        }
        None => cmd = cmd.arg("--all"),
    }
    if let Some(p) = progress {
        cmd = cmd.progress(p);
    }
    cmd.run().await?;
    Ok(())
}

/// Where [`fetch_ref_isolated`] puts what it fetches.
pub const TEMP_FETCH_PREFIX: &str = "refs/gh-rustop/tmp/";

/// One remote ref fetched by [`fetch_ref_isolated`]; delete `refname` with
/// [`delete_temp_ref`] once `oid` is referenced elsewhere (or not needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedRef {
    pub oid: String,
    pub refname: String,
}

/// Fetches exactly one remote ref (`src`, e.g. `refs/pull/<n>/head`) into a
/// fresh private ref under [`TEMP_FETCH_PREFIX`]. `--refmap=` stops the
/// configured `remote.<name>.fetch` mappings from updating anything else
/// (a `+refs/pull/*/head:refs/heads/pr/*` mapping would otherwise overwrite
/// a local `pr/<n>` before any check, R-13), `--no-tags` fetches no tags and
/// `--no-write-fetch-head` leaves `FETCH_HEAD` alone, so concurrent fetches
/// can't swap the result. Returns None when the remote has no such ref.
pub async fn fetch_ref_isolated(
    runner: &GitRunner,
    wd: &Path,
    remote: &str,
    src: &str,
    purpose: &str,
    config: &[(String, String)],
) -> Result<Option<FetchedRef>, GitError> {
    use rand::RngExt;
    reject_option_like(remote)?;
    reject_option_like(src)?;
    let suffix: u64 = rand::rng().random();
    let refname = format!("{TEMP_FETCH_PREFIX}{purpose}-{suffix:016x}");
    let r = with_config(runner.cmd(wd), config)
        .args(["fetch", "--no-tags", "--refmap=", "--no-write-fetch-head", "--no-recurse-submodules", "--no-prune", remote])
        .arg(format!("+{src}:{refname}"))
        .run()
        .await;
    if let Err(e) = r {
        let _ = delete_temp_ref(runner, wd, &refname).await;
        let out = format!("{} {}", e.message, e.git_output().unwrap_or_default());
        if out.contains("couldn't find remote ref") {
            return Ok(None);
        }
        return Err(e);
    }
    match crate::commit::rev_parse_opt(runner, wd, &format!("{refname}^{{commit}}")).await? {
        Some(oid) => Ok(Some(FetchedRef { oid, refname })),
        None => {
            let _ = delete_temp_ref(runner, wd, &refname).await;
            Ok(None)
        }
    }
}

/// Deletes a temporary ref made by [`fetch_ref_isolated`].
pub async fn delete_temp_ref(runner: &GitRunner, wd: &Path, refname: &str) -> Result<(), GitError> {
    if !refname.starts_with(TEMP_FETCH_PREFIX) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "not a temporary ref"));
    }
    runner.cmd(wd).args(["update-ref", "-d", refname]).run().await?;
    Ok(())
}

/// Where commit `head` branched off `base`. When either isn't here, both are
/// fetched from `remote` by ID first, which changes no ref, tag or
/// `FETCH_HEAD`.
pub async fn merge_base_fetching(runner: &GitRunner, wd: &Path, remote: &str, base: &str, head: &str, config: &[(String, String)]) -> Result<String, GitError> {
    reject_option_like(remote)?;
    if !is_full_hex_oid(base) || !is_full_hex_oid(head) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "not a commit ID"));
    }
    // 1: no common commit; 128: one of them is missing.
    let merge_base = || runner.cmd(wd).args(["merge-base", base, head]).ok_codes(&[0, 1, 128]).run();
    let mut out = merge_base().await?;
    if out.exit_code != 0 {
        with_config(runner.cmd(wd), config)
            .args(["fetch", "--no-tags", "--refmap=", "--no-write-fetch-head", "--no-recurse-submodules", "--no-prune", remote, base, head])
            .run()
            .await?;
        out = merge_base().await?;
    }
    if out.exit_code != 0 {
        return Err(GitError::other("These branches have no commit in common here. If this is a shallow clone, fetch its full history first."));
    }
    Ok(out.stdout_trimmed())
}

/// Fetches one refspec (fork PR heads, `refs/pull/<n>/head`).
pub async fn fetch_refspec(runner: &GitRunner, wd: &Path, remote: &str, refspec: &str, config: &[(String, String)]) -> Result<(), GitError> {
    reject_option_like(remote)?;
    reject_option_like(refspec)?;
    with_config(runner.cmd(wd), config).args(["fetch", "--progress", remote]).arg(refspec).run().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullMode {
    Merge,
    Rebase,
    /// `--rebase=merges` (`pull.rebase=merges`): keeps local merge commits
    /// instead of flattening them (R-34).
    RebaseMerges,
    /// Fast-forward only (no divergence).
    FastForward,
}

impl PullMode {
    pub fn is_rebase(self) -> bool {
        matches!(self, PullMode::Rebase | PullMode::RebaseMerges)
    }
}

pub async fn pull(
    runner: &GitRunner,
    wd: &Path,
    remote: &str,
    branch: &str,
    mode: PullMode,
    progress: Option<ProgressFn>,
    config: &[(String, String)],
) -> Result<(), GitError> {
    reject_option_like(remote)?;
    reject_option_like(branch)?;
    let mut cmd = with_config(runner.cmd(wd), config);
    if mode.is_rebase() {
        cmd = cmd.config("rebase.updateRefs", "false");
    }
    cmd = cmd.args(["pull", "--progress"]);
    cmd = match mode {
        PullMode::Merge => cmd.arg("--no-rebase"),
        PullMode::Rebase => cmd.arg("--rebase"),
        PullMode::RebaseMerges => cmd.arg("--rebase=merges"),
        PullMode::FastForward => cmd.arg("--ff-only"),
    };
    cmd = cmd.arg(remote).arg(format!("refs/heads/{branch}"));
    if let Some(p) = progress {
        cmd = cmd.progress(p);
    }
    cmd.run().await?;
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    pub set_upstream: bool,
    /// `--force-with-lease=refs/heads/<upstream-branch>:<expected-oid>` (F4).
    pub force_with_lease: Option<String>,
    /// Push this exact commit instead of `refs/heads/<local>`, so a
    /// confirmation can't push a branch that moved since (R-30).
    pub source_oid: Option<String>,
}

/// Push always names the remote and both branches in full (F4).
pub async fn push(
    runner: &GitRunner,
    wd: &Path,
    remote: &str,
    local: &str,
    remote_branch: &str,
    opts: &PushOptions,
    progress: Option<ProgressFn>,
    config: &[(String, String)],
) -> Result<GitOutput, GitError> {
    reject_option_like(remote)?;
    reject_option_like(local)?;
    reject_option_like(remote_branch)?;
    let mut cmd = with_config(runner.cmd(wd), config).args(["push", "--progress"]);
    if opts.set_upstream {
        cmd = cmd.arg("--set-upstream");
    }
    if let Some(expected) = &opts.force_with_lease {
        cmd = cmd.arg(format!("--force-with-lease=refs/heads/{remote_branch}:{expected}"));
    }
    let src = match &opts.source_oid {
        // `<oid>^{commit}` can't name a ref, so a local branch called like
        // the hash isn't pushed instead (R-147).
        Some(oid) => {
            if !is_full_hex_oid(oid) {
                return Err(GitError::new(GitErrorKind::InvalidArgument, "expected a full commit hash to push"));
            }
            format!("{oid}^{{commit}}")
        }
        None => format!("refs/heads/{local}"),
    };
    cmd = cmd.arg(remote).arg(format!("{src}:refs/heads/{remote_branch}"));
    if let Some(p) = progress {
        cmd = cmd.progress(p);
    }
    cmd.run().await
}

pub async fn push_tag(runner: &GitRunner, wd: &Path, remote: &str, tag: &str, config: &[(String, String)]) -> Result<(), GitError> {
    with_config(runner.cmd(wd), config).args(["push", remote]).arg(format!("refs/tags/{tag}")).run().await?;
    Ok(())
}

// ---------------------------------------------------------------- stash

/// Desktop-compatible automatic stash marker (F4): `!!gh-rustop<branch>`.
pub fn stash_marker(branch: &str) -> String {
    format!("!!gh-rustop<{branch}>")
}

/// The branch an automatic stash belongs to, for gh-rustop's and GitHub
/// Desktop's markers.
pub fn parse_stash_marker(message: &str) -> Option<String> {
    for prefix in ["!!gh-rustop<", "!!GitHub_Desktop<"] {
        if let Some(i) = message.find(prefix) {
            let rest = &message[i + prefix.len()..];
            let end = rest.rfind('>')?;
            return Some(rest[..end].to_string());
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StashEntry {
    pub oid: String,
    /// `stash@{n}`
    pub name: String,
    pub index: usize,
    pub message: String,
    pub time: i64,
    /// Set for automatic stashes made when switching branches.
    pub branch_marker: Option<String>,
    /// The branch it was made on, if any.
    pub branch: Option<String>,
}

impl StashEntry {
    /// The message without Git's `On <branch>: ` prefix.
    pub fn title(&self) -> &str {
        split_stash_message(&self.message).map_or(self.message.as_str(), |(_, title)| title)
    }
}

/// Splits `On <branch>: <name>` or `WIP on <branch>: <commit>`. A branch
/// name never holds a colon.
fn split_stash_message(message: &str) -> Option<(&str, &str)> {
    message.strip_prefix("On ").or_else(|| message.strip_prefix("WIP on "))?.split_once(": ")
}

pub async fn stash_list(runner: &GitRunner, wd: &Path) -> Result<Vec<StashEntry>, GitError> {
    let out =
        runner.cmd(wd).args(["log", "-g", "--no-show-signature", "--format=%H%x1f%gd%x1f%gs%x1f%ct%x1e", "refs/stash", "--"]).ok_codes(&[0, 128]).run().await?;
    if out.exit_code != 0 {
        return Ok(Vec::new());
    }
    let mut v = Vec::new();
    for (i, rec) in out.stdout_str().split('\x1e').enumerate() {
        let rec = rec.trim_start_matches('\n');
        if rec.is_empty() {
            continue;
        }
        let f: Vec<&str> = rec.split('\x1f').collect();
        if f.len() < 4 {
            continue;
        }
        let branch_marker = parse_stash_marker(f[2]);
        let made_on = split_stash_message(f[2]).map(|(b, _)| b.to_string()).filter(|b| b != "(no branch)");
        v.push(StashEntry {
            oid: f[0].to_string(),
            name: f[1].to_string(),
            index: i,
            message: f[2].to_string(),
            time: f[3].trim().parse().unwrap_or(0),
            branch: branch_marker.clone().or(made_on),
            branch_marker,
        });
    }
    Ok(v)
}

/// Stashes all changes including untracked files (`-u`).
pub async fn stash_push(runner: &GitRunner, wd: &Path, message: &str) -> Result<Option<String>, GitError> {
    let before = crate::commit::rev_parse_opt(runner, wd, "refs/stash").await?;
    runner.cmd(wd).args(["stash", "push", "-u", "-m"]).arg(message).run().await?;
    let after = crate::commit::rev_parse_opt(runner, wd, "refs/stash").await?;
    Ok(if after != before { after } else { None })
}

/// Applies a stash by OID (positions can shift, F5).
pub async fn stash_apply(runner: &GitRunner, wd: &Path, oid: &str) -> Result<(), GitError> {
    reject_option_like(oid)?;
    runner.cmd(wd).args(["stash", "apply", oid]).run().await?;
    Ok(())
}

/// Applies the stash and restores its staged changes.
pub async fn stash_apply_index(runner: &GitRunner, workdir: &Path, oid: &str) -> Result<GitOutput, GitError> {
    reject_option_like(oid)?;
    runner.cmd(workdir).args(["stash", "apply", "--index", oid]).run().await
}

/// Drops the entry whose commit is `oid`.
pub async fn stash_drop(runner: &GitRunner, wd: &Path, oid: &str) -> Result<(), GitError> {
    let list = stash_list(runner, wd).await?;
    let entry = list.iter().find(|e| e.oid == oid).ok_or_else(|| GitError::other("That stash entry no longer exists."))?;
    runner.cmd(wd).args(["stash", "drop", "-q"]).arg(&entry.name).run().await?;
    Ok(())
}

/// Puts a dropped stash back (backup restore, §9.3).
pub async fn stash_store(runner: &GitRunner, wd: &Path, oid: &str, message: &str) -> Result<(), GitError> {
    runner.cmd(wd).args(["stash", "store", "-m"]).arg(message).arg(oid).run().await?;
    Ok(())
}

/// Untracked files a `-u` stash would restore (its third parent's tree).
pub async fn stash_untracked_files(runner: &GitRunner, wd: &Path, oid: &str) -> Result<Vec<String>, GitError> {
    let out = runner.cmd(wd).args(["ls-tree", "-r", "-z", "--name-only", "--full-tree"]).arg(format!("{oid}^3")).ok_codes(&[0, 128]).run().await?;
    if out.exit_code != 0 {
        return Ok(Vec::new());
    }
    Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

/// Paths a stash changes (tracked part, relative to its base).
pub async fn stash_paths(runner: &GitRunner, wd: &Path, oid: &str) -> Result<Vec<String>, GitError> {
    let out = runner.cmd(wd).args(["diff", "--name-only", "-z", "--no-renames"]).arg(format!("{oid}^1")).arg(oid).run().await?;
    let mut v: Vec<String> = out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    v.extend(stash_untracked_files(runner, wd, oid).await?);
    Ok(v)
}

// ---------------------------------------------------------------- merge & co

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePreview {
    pub conflicted_files: Vec<String>,
    pub tree: Option<String>,
    has_conflicts: bool,
}

impl MergePreview {
    pub fn is_clean(&self) -> bool {
        !self.has_conflicts
    }

    /// One-line description for the compare banner.
    pub fn summary(&self) -> String {
        if self.is_clean() {
            "Merges cleanly.".to_string()
        } else if self.conflicted_files.is_empty() {
            // Structural conflicts can leave the file list empty (R-89).
            "This merge would have conflicts.".to_string()
        } else {
            format!("{} file(s) would conflict.", self.conflicted_files.len())
        }
    }
}

/// `git merge-tree --write-tree --name-only --messages -z HEAD <branch>` (§5.4).
pub async fn merge_preview(runner: &GitRunner, wd: &Path, branch: &str) -> Result<MergePreview, GitError> {
    reject_option_like(branch)?;
    merge_tree(runner, wd, "HEAD", branch).await
}

/// Like [`merge_preview`] for two exact commits, so the preview matches the
/// ahead/behind counts computed for the same OIDs even if a branch moves
/// meanwhile (R-162).
pub async fn merge_preview_commits(runner: &GitRunner, wd: &Path, base_oid: &str, other_oid: &str) -> Result<MergePreview, GitError> {
    if !is_full_hex_oid(base_oid) || !is_full_hex_oid(other_oid) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "expected full commit hashes"));
    }
    merge_tree(runner, wd, &format!("{base_oid}^{{commit}}"), &format!("{other_oid}^{{commit}}")).await
}

pub(crate) async fn merge_tree(runner: &GitRunner, wd: &Path, ours: &str, theirs: &str) -> Result<MergePreview, GitError> {
    let out = runner.cmd(wd).args(["merge-tree", "--write-tree", "--name-only", "--messages", "-z"]).arg(ours).arg(theirs).ok_codes(&[0, 1]).run().await?;
    let mut fields = out.stdout.split(|b| *b == 0).map(|s| String::from_utf8_lossy(s).into_owned());
    let tree = fields.next();
    let mut conflicted = Vec::new();
    // Structural conflicts can leave the conflicted-file section empty.
    let has_conflicts = out.exit_code == 1;
    if has_conflicts {
        for f in fields {
            if f.is_empty() {
                break; // the informational messages section follows
            }
            if !conflicted.contains(&f) {
                conflicted.push(f);
            }
        }
    }
    Ok(MergePreview { conflicted_files: conflicted, tree, has_conflicts })
}

pub async fn merge(runner: &GitRunner, wd: &Path, branch: &str, squash: bool) -> Result<GitOutput, GitError> {
    reject_option_like(branch)?;
    let mut cmd = runner.cmd(wd).args(["merge", "--no-edit"]);
    if squash {
        cmd = cmd.arg("--squash");
    }
    cmd.arg(branch).run().await
}

pub async fn rebase_onto(runner: &GitRunner, wd: &Path, base: &str, progress: Option<ProgressFn>) -> Result<GitOutput, GitError> {
    reject_option_like(base)?;
    let mut cmd = runner.cmd(wd).args(["rebase", "--no-update-refs"]).arg(base);
    if let Some(p) = progress {
        cmd = cmd.progress(p);
    }
    cmd.run().await
}

pub async fn cherry_pick(runner: &GitRunner, wd: &Path, oids: &[String]) -> Result<GitOutput, GitError> {
    let mut cmd = runner.cmd(wd).args(["cherry-pick", "--allow-empty"]);
    for o in oids {
        reject_option_like(o)?;
        cmd = cmd.arg(o);
    }
    cmd.run().await
}

pub async fn revert(runner: &GitRunner, wd: &Path, oid: &str) -> Result<GitOutput, GitError> {
    reject_option_like(oid)?;
    runner.cmd(wd).args(["revert", "--no-edit"]).arg(oid).run().await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetMode {
    Soft,
    Mixed,
    Keep,
    Merge,
}

pub async fn reset(runner: &GitRunner, wd: &Path, mode: ResetMode, target: &str) -> Result<(), GitError> {
    reject_option_like(target)?;
    let m = match mode {
        ResetMode::Soft => "--soft",
        ResetMode::Mixed => "--mixed",
        ResetMode::Keep => "--keep",
        ResetMode::Merge => "--merge",
    };
    runner.cmd(wd).args(["reset", "-q", m]).arg(target).arg("--").run().await?;
    Ok(())
}

// ---------------------------------------------------------------- changes

/// Stages (in the real index) the given paths: used by conflict resolution.
pub async fn stage_paths(runner: &GitRunner, wd: &Path, paths: &[String]) -> Result<(), GitError> {
    if paths.is_empty() {
        return Ok(());
    }
    runner.cmd(wd).args(["add", "--all"]).pathspecs_stdin(paths).run().await?;
    Ok(())
}

pub async fn unstage_paths(runner: &GitRunner, wd: &Path, paths: &[String]) -> Result<(), GitError> {
    crate::commit::sync_index(runner, wd, paths).await
}

fn validate_local_relpath(p: &str) -> Option<String> {
    if p.is_empty() || p.contains('\0') || p.starts_with('/') {
        return None;
    }
    #[cfg(windows)]
    {
        if p.starts_with('\\') {
            return None;
        }
        let bytes = p.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' {
            return None;
        }
    }
    let seps: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let mut out = Vec::new();
    for comp in p.split(seps) {
        if comp.is_empty() || comp == "." || comp == ".." {
            return None;
        }
        #[cfg(windows)]
        if comp.contains(':') || comp.ends_with(['.', ' ']) {
            return None;
        }
        if comp.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git") {
            return None;
        }
        out.push(comp);
    }
    Some(out.join("/"))
}

pub(crate) fn join_lexical_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = validate_local_relpath(rel)?;
    let rel = Path::new(&rel);
    let mut parent = root.to_path_buf();
    for part in rel.parent()?.components() {
        parent.push(part);
        match std::fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            _ => return None,
        }
    }
    Some(root.join(rel))
}

/// Describes files or folders that would block restoring a tracked path.
pub fn checkout_obstacle(wd: &Path, rel: &str) -> Option<String> {
    checkout_obstacle_inner(wd, rel, false, &BTreeSet::new())
}

/// `deleting` holds the paths the same discard deletes first: a file or
/// link there doesn't block, and a folder whose every file and link is in
/// it doesn't either (R-151: a staged rename `old` -> `old/new`).
fn checkout_obstacle_inner(wd: &Path, rel: &str, is_submodule: bool, deleting: &BTreeSet<&str>) -> Option<String> {
    let Some(norm) = validate_local_relpath(rel) else {
        return Some(format!("'{rel}' is not a valid repository path."));
    };
    let path = Path::new(&norm);
    let mut parent = wd.to_path_buf();
    let mut parent_rel = String::new();
    for part in path.parent()?.components() {
        parent.push(part);
        if !parent_rel.is_empty() {
            parent_rel.push('/');
        }
        parent_rel.push_str(&part.as_os_str().to_string_lossy());
        match std::fs::symlink_metadata(&parent) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            // Deleted first, so nothing below it exists by then.
            Ok(_) if deleting.contains(parent_rel.as_str()) => return None,
            Ok(_) => return Some(format!("A file or link at '{}' blocks restoring '{rel}'. Move or discard it first.", parent.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => return None,
            Err(err) => return Some(format!("Couldn't check '{}' before restoring '{rel}': {err}", parent.display())),
        }
    }
    if is_submodule {
        return None;
    }
    let full = wd.join(path);
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => match std::fs::read_dir(&full) {
            Ok(mut entries) => match entries.next() {
                None => None,
                Some(_) if folder_cleared_by(&full, &norm, deleting) => None,
                Some(_) => Some(format!("'{rel}' is now a folder with files in it. Move or discard those first.")),
            },
            Err(err) => Some(format!("Couldn't check the folder '{rel}' before restoring it: {err}")),
        },
        Ok(_) => None,
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => Some(format!("Couldn't check '{rel}' before restoring it: {err}")),
    }
}

/// True when deleting `deleting` leaves the folder `dir` (repo path `rel`)
/// gone: every file and link below it is deleted, and every folder below
/// it holds at least one of them, so pruning empty folders removes it all.
/// Links are never followed.
fn folder_cleared_by(dir: &Path, rel: &str, deleting: &BTreeSet<&str>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    let mut any = false;
    for e in entries {
        let Ok(e) = e else { return false };
        let Some(name) = e.file_name().to_str().map(str::to_string) else { return false };
        let child_rel = format!("{rel}/{name}");
        let Ok(meta) = std::fs::symlink_metadata(e.path()) else { return false };
        let ok = if meta.is_dir() && !meta.file_type().is_symlink() {
            folder_cleared_by(&e.path(), &child_rel, deleting)
        } else {
            deleting.contains(child_rel.as_str())
        };
        if !ok {
            return false;
        }
        any = true;
    }
    any
}

#[derive(Default)]
struct DiscardPaths<'a> {
    restore: Vec<(&'a str, bool)>,
    remove_from_index: Vec<&'a str>,
    delete: Vec<&'a str>,
}

impl<'a> DiscardPaths<'a> {
    fn new(files: &'a [FileChange], has_head: bool) -> Self {
        let mut paths = Self::default();
        for f in files {
            let path = f.path.as_str();
            match f.kind {
                ChangeKind::Untracked => paths.delete.push(path.strip_suffix('/').unwrap_or(path)),
                ChangeKind::Added | ChangeKind::Copied | ChangeKind::IndexOnly => {
                    paths.remove_from_index.push(path);
                    paths.delete.push(path);
                }
                ChangeKind::Renamed => {
                    paths.remove_from_index.push(path);
                    paths.delete.push(path);
                    if let Some(old) = &f.old_path {
                        paths.restore.push((old, f.submodule));
                    }
                }
                ChangeKind::Conflicted => {}
                _ if !has_head => {
                    paths.remove_from_index.push(path);
                    paths.delete.push(path);
                }
                _ => paths.restore.push((path, f.submodule)),
            }
        }
        paths
    }

    fn check(&self, wd: &Path) -> Result<(), GitError> {
        let deleting: BTreeSet<&str> = self.delete.iter().copied().collect();
        for &(path, is_submodule) in &self.restore {
            if let Some(msg) = checkout_obstacle_inner(wd, path, is_submodule, &deleting) {
                return Err(GitError::new(GitErrorKind::InvalidArgument, msg));
            }
        }
        for path in &self.delete {
            discard_target(wd, path)?;
        }
        Ok(())
    }
}

fn discard_target(wd: &Path, path: &str) -> Result<String, GitError> {
    let unsafe_path = || GitError::new(GitErrorKind::InvalidArgument, format!("Couldn't safely discard '{path}'. Check its parent folders."));
    let norm = validate_local_relpath(path).ok_or_else(unsafe_path)?;
    let full = join_lexical_inside(wd, &norm).ok_or_else(unsafe_path)?;
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            Err(GitError::new(GitErrorKind::InvalidArgument, format!("'{path}' is a folder. Move it or discard individual files inside it.")))
        }
        Ok(_) => Ok(norm),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(norm),
        Err(err) => Err(err.into()),
    }
}

/// Checks whether a discard can proceed before the caller makes a backup.
pub fn check_discard_files(wd: &Path, files: &[FileChange], has_head: bool) -> Result<(), GitError> {
    DiscardPaths::new(files, has_head).check(wd)
}

/// Discards working-tree changes of whole files (back to HEAD). The caller
/// backs the files up first (§9.3).
///
/// Deletes come before restores, so a restored path can take the place of
/// folders the deletes empty (R-151). Deletes never follow a link in the
/// path, even one swapped in after the check (R-152).
pub async fn discard_files(runner: &GitRunner, wd: &Path, files: &[FileChange], has_head: bool) -> Result<(), GitError> {
    let paths = DiscardPaths::new(files, has_head);
    paths.check(wd)?;
    let DiscardPaths { restore, remove_from_index, delete } = paths;
    if !remove_from_index.is_empty() {
        runner.cmd(wd).args(["rm", "--cached", "-q", "-r", "--ignore-unmatch", "-f"]).pathspecs_stdin(&remove_from_index).run().await?;
    }
    for p in delete {
        let rel = discard_target(wd, p)?;
        crate::fs_safe::remove_file_and_prune(wd, &rel).map_err(|e| match e.kind() {
            ErrorKind::InvalidInput => GitError::new(GitErrorKind::InvalidArgument, format!("Couldn't safely discard '{p}'. Check its parent folders.")),
            _ => GitError::from(e),
        })?;
    }
    if !restore.is_empty() {
        let restore_paths: Vec<&str> = restore.into_iter().map(|(p, _)| p).collect();
        runner.cmd(wd).args(["checkout", "-q", "HEAD"]).pathspecs_stdin(&restore_paths).run().await?;
    }
    Ok(())
}

pub fn remove_empty_parents(root: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// Applies a reverse patch to the working tree (discard selected lines).
pub async fn apply_reverse(runner: &GitRunner, wd: &Path, patch: Vec<u8>) -> Result<(), GitError> {
    runner.cmd(wd).args(["apply", "-R", "--unidiff-zero", "--whitespace=nowarn", "-"]).stdin(patch).run().await?;
    Ok(())
}

/// Appends a pattern to the repo's `.gitignore` (F2 "ignore file").
pub fn append_gitignore(wd: &Path, pattern: &str) -> std::io::Result<()> {
    let path = wd.join(".gitignore");
    let mut content = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(err) if err.kind() == ErrorKind::NotFound => String::new(),
        Err(err) if err.kind() == ErrorKind::InvalidData => {
            return Err(std::io::Error::new(ErrorKind::InvalidData, ".gitignore isn't UTF-8; edit it directly so its contents aren't lost."));
        }
        Err(err) => return Err(err),
    };
    if content.lines().any(|l| l.trim() == pattern) {
        return Ok(());
    }
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(pattern);
    content.push('\n');
    std::fs::write(path, content)
}

/// Escapes a path so `.gitignore` matches exactly it, anchored at the root.
pub fn gitignore_pattern_for_path(path: &str) -> String {
    let mut s = String::from("/");
    for c in path.chars() {
        if "*?[]\\!#".contains(c) {
            s.push('\\');
        }
        s.push(c);
    }
    if s.ends_with(' ') {
        s.pop();
        s.push_str("\\ ");
    }
    s
}

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    Global,
    Local,
}

pub async fn config_get(runner: &GitRunner, wd: &Path, scope: Option<ConfigScope>, key: &str) -> Result<Option<String>, GitError> {
    let mut cmd = runner.cmd(wd).arg("config");
    match scope {
        Some(ConfigScope::Global) => cmd = cmd.arg("--global"),
        Some(ConfigScope::Local) => cmd = cmd.arg("--local"),
        None => {}
    }
    let out = cmd.arg("--get").arg(key).ok_codes(&[0, 1]).run().await?;
    Ok((out.exit_code == 0).then(|| out.stdout_trimmed()))
}

pub async fn config_set(runner: &GitRunner, wd: &Path, scope: ConfigScope, key: &str, value: &str) -> Result<(), GitError> {
    let s = if scope == ConfigScope::Global { "--global" } else { "--local" };
    runner.cmd(wd).args(["config", s, key]).arg(value).run().await?;
    Ok(())
}

/// "Trust this folder" for dubious-ownership errors (§9.1), after confirming.
pub async fn trust_folder(runner: &GitRunner, path: &Path) -> Result<(), GitError> {
    let path = path
        .to_str()
        .filter(|path| valid_trust_path(path))
        .ok_or_else(|| GitError::new(GitErrorKind::InvalidArgument, "Only a specific absolute folder can be added to Git's safe.directory."))?;
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    runner.cmd(std::env::temp_dir()).args(["config", "--global", "--add", "safe.directory"]).arg(path).run().await?;
    Ok(())
}

pub fn index_lock_path(paths: &RepoPaths) -> std::path::PathBuf {
    paths.git_dir.join("index.lock")
}

/// Checks out one side of a conflicted file.
pub async fn checkout_side(runner: &GitRunner, wd: &Path, path: &str, ours: bool) -> Result<(), GitError> {
    runner.cmd(wd).args(["checkout", if ours { "--ours" } else { "--theirs" }, "--"]).arg(literal_pathspec(path)).run().await?;
    Ok(())
}

pub async fn remove_path(runner: &GitRunner, wd: &Path, path: &str) -> Result<(), GitError> {
    runner.cmd(wd).args(["rm", "-q", "--"]).arg(literal_pathspec(path)).run().await?;
    Ok(())
}

pub fn not_supported(msg: &str) -> GitError {
    GitError::new(GitErrorKind::InvalidArgument, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_preview_summary_handles_structural_conflicts() {
        let preview =
            |files: &[&str], has_conflicts| MergePreview { conflicted_files: files.iter().map(|f| f.to_string()).collect(), tree: None, has_conflicts };
        assert_eq!(preview(&[], false).summary(), "Merges cleanly.");
        // R-89: a conflict with no file list must not say "0 file(s)".
        assert_eq!(preview(&[], true).summary(), "This merge would have conflicts.");
        assert_eq!(preview(&["a", "b"], true).summary(), "2 file(s) would conflict.");
    }

    #[tokio::test]
    async fn trust_folder_rejects_invalid_paths_before_running_git() {
        let runner = GitRunner::new("missing-test-git");
        for path in ["", "*", "/mnt/share/*", "relative/repo", "/a\rb", "/a\nb", "/a\0b"] {
            let err = trust_folder(&runner, Path::new(path)).await.unwrap_err();
            assert_eq!(err.kind, GitErrorKind::InvalidArgument, "{path:?}");
        }
    }

    #[test]
    fn stash_markers() {
        assert_eq!(stash_marker("main"), "!!gh-rustop<main>");
        assert_eq!(parse_stash_marker("On main: !!gh-rustop<main>").as_deref(), Some("main"));
        assert_eq!(parse_stash_marker("On x: !!GitHub_Desktop<feature/x>").as_deref(), Some("feature/x"));
        assert_eq!(parse_stash_marker("WIP on main"), None);
    }

    #[test]
    fn branch_names() {
        for ok in ["main", "feature/x", "pr/12", "a.b"] {
            assert!(branch_name_ok(ok), "{ok}");
        }
        for bad in ["", "-x", "a..b", "a b", "a:b", "x.lock", ".hidden", "a/", "@", "a@{1}", "a~1"] {
            assert!(!branch_name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn worktree_porcelain() {
        let out = b"worktree /r/main\0HEAD abc\0branch refs/heads/main\0\0worktree /r/wt\0HEAD def\0detached\0\0worktree /r/other dir\0HEAD 123\0branch refs/heads/feature\0\0";
        assert_eq!(
            parse_worktree_branches(out),
            vec![(PathBuf::from("/r/main"), "refs/heads/main".to_string()), (PathBuf::from("/r/other dir"), "refs/heads/feature".to_string())]
        );
        let bare = b"worktree /r/bare\0bare\0\0worktree /r/wt\0HEAD def\0detached\0\0";
        assert_eq!(parse_worktree_entries(bare), vec![(PathBuf::from("/r/wt"), None)]);
    }

    #[test]
    fn gitignore_escaping() {
        assert_eq!(gitignore_pattern_for_path("a[1].txt"), "/a\\[1\\].txt");
        assert_eq!(gitignore_pattern_for_path("dir/#x"), "/dir/\\#x");
    }

    // V2-13: a non-UTF-8 `.gitignore` (e.g. PowerShell UTF-16) must not be
    // treated as empty and overwritten.
    #[test]
    fn append_gitignore_preserves_non_utf8_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".gitignore");
        let utf16_bom: Vec<u8> = vec![0xFF, 0xFE, b't', 0, b'm', 0, b'p', 0, b'\n', 0];
        std::fs::write(&path, &utf16_bom).unwrap();
        let err = append_gitignore(dir.path(), "/secret.env").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&path).unwrap(), utf16_bom);
    }
}
