//! Write and network operations through the `git` CLI (§5.4).

use std::path::Path;

use crate::errors::{GitError, GitErrorKind};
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
pub async fn clone(
    runner: &GitRunner,
    url: &str,
    dest: &Path,
    progress: Option<ProgressFn>,
    config: &[(&str, &str)],
) -> Result<(), GitError> {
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
    runner
        .cmd(std::env::temp_dir())
        .arg("check-ref-format")
        .arg(format!("refs/heads/{name}"))
        .ok_codes(&[0])
        .run()
        .await
        .is_ok()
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
    let mut cmd = if checkout {
        runner.cmd(wd).args(["checkout", "-q", "-b"]).arg(name)
    } else {
        runner.cmd(wd).args(["branch", "--no-track"]).arg(name)
    };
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

pub async fn delete_remote_branch(runner: &GitRunner, wd: &Path, remote: &str, branch: &str, config: &[(&str, &str)]) -> Result<(), GitError> {
    reject_option_like(remote)?;
    let mut cmd = runner.cmd(wd);
    for (k, v) in config {
        cmd = cmd.config(k, v);
    }
    cmd.args(["push", remote, "--delete"]).arg(format!("refs/heads/{branch}")).run().await?;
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

pub async fn fetch(
    runner: &GitRunner,
    wd: &Path,
    remote: Option<&str>,
    progress: Option<ProgressFn>,
    config: &[(String, String)],
) -> Result<(), GitError> {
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
    /// Fast-forward only (no divergence).
    FastForward,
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
    if mode == PullMode::Rebase {
        cmd = cmd.config("rebase.updateRefs", "false");
    }
    cmd = cmd.args(["pull", "--progress"]);
    cmd = match mode {
        PullMode::Merge => cmd.arg("--no-rebase"),
        PullMode::Rebase => cmd.arg("--rebase"),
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
    cmd = cmd.arg(remote).arg(format!("refs/heads/{local}:refs/heads/{remote_branch}"));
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
}

pub async fn stash_list(runner: &GitRunner, wd: &Path) -> Result<Vec<StashEntry>, GitError> {
    let out = runner
        .cmd(wd)
        .args(["log", "-g", "--format=%H%x1f%gd%x1f%gs%x1f%ct%x1e", "refs/stash", "--"])
        .ok_codes(&[0, 128])
        .run()
        .await?;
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
        v.push(StashEntry {
            oid: f[0].to_string(),
            name: f[1].to_string(),
            index: i,
            message: f[2].to_string(),
            time: f[3].trim().parse().unwrap_or(0),
            branch_marker: parse_stash_marker(f[2]),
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

/// Drops the entry whose commit is `oid`.
pub async fn stash_drop(runner: &GitRunner, wd: &Path, oid: &str) -> Result<(), GitError> {
    let list = stash_list(runner, wd).await?;
    let entry = list
        .iter()
        .find(|e| e.oid == oid)
        .ok_or_else(|| GitError::other("That stash entry no longer exists."))?;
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
    let out = runner
        .cmd(wd)
        .args(["ls-tree", "-r", "-z", "--name-only", "--full-tree"])
        .arg(format!("{oid}^3"))
        .ok_codes(&[0, 128])
        .run()
        .await?;
    if out.exit_code != 0 {
        return Ok(Vec::new());
    }
    Ok(out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
}

/// Paths a stash changes (tracked part, relative to its base).
pub async fn stash_paths(runner: &GitRunner, wd: &Path, oid: &str) -> Result<Vec<String>, GitError> {
    let out = runner.cmd(wd).args(["diff", "--name-only", "-z", "--no-renames"]).arg(format!("{oid}^1")).arg(oid).run().await?;
    let mut v: Vec<String> =
        out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    v.extend(stash_untracked_files(runner, wd, oid).await?);
    Ok(v)
}

// ---------------------------------------------------------------- merge & co

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergePreview {
    pub conflicted_files: Vec<String>,
    pub tree: Option<String>,
}

impl MergePreview {
    pub fn is_clean(&self) -> bool {
        self.conflicted_files.is_empty()
    }
}

/// `git merge-tree --write-tree --name-only --messages -z HEAD <branch>` (§5.4).
pub async fn merge_preview(runner: &GitRunner, wd: &Path, branch: &str) -> Result<MergePreview, GitError> {
    reject_option_like(branch)?;
    let out = runner
        .cmd(wd)
        .args(["merge-tree", "--write-tree", "--name-only", "--messages", "-z", "HEAD"])
        .arg(branch)
        .ok_codes(&[0, 1])
        .run()
        .await?;
    let mut fields = out.stdout.split(|b| *b == 0).map(|s| String::from_utf8_lossy(s).into_owned());
    let tree = fields.next();
    let mut conflicted = Vec::new();
    if out.exit_code == 1 {
        for f in fields {
            if f.is_empty() {
                break; // the informational messages section follows
            }
            if !conflicted.contains(&f) {
                conflicted.push(f);
            }
        }
    }
    Ok(MergePreview { conflicted_files: conflicted, tree })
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

/// Discards working-tree changes of whole files (back to HEAD). The caller
/// backs the files up first (§9.3).
pub async fn discard_files(runner: &GitRunner, wd: &Path, files: &[FileChange], has_head: bool) -> Result<(), GitError> {
    let mut restore = Vec::new();
    let mut remove_from_index = Vec::new();
    let mut delete = Vec::new();
    for f in files {
        match f.kind {
            ChangeKind::Untracked => delete.push(f.path.clone()),
            ChangeKind::Added | ChangeKind::Copied => {
                remove_from_index.push(f.path.clone());
                delete.push(f.path.clone());
            }
            ChangeKind::Renamed => {
                remove_from_index.push(f.path.clone());
                delete.push(f.path.clone());
                if let Some(op) = &f.old_path {
                    restore.push(op.clone());
                }
            }
            ChangeKind::Conflicted => {}
            _ if !has_head => {
                remove_from_index.push(f.path.clone());
                delete.push(f.path.clone());
            }
            _ => restore.push(f.path.clone()),
        }
    }
    if !remove_from_index.is_empty() {
        runner
            .cmd(wd)
            .args(["rm", "--cached", "-q", "-r", "--ignore-unmatch", "-f"])
            .pathspecs_stdin(&remove_from_index)
            .run()
            .await?;
    }
    if !restore.is_empty() {
        runner.cmd(wd).args(["checkout", "-q", "HEAD"]).pathspecs_stdin(&restore).run().await?;
    }
    for p in delete {
        let full = wd.join(&p);
        if full.is_dir() {
            let _ = std::fs::remove_dir_all(&full);
        } else {
            let _ = std::fs::remove_file(&full);
        }
        remove_empty_parents(wd, &full);
    }
    Ok(())
}

fn remove_empty_parents(root: &Path, file: &Path) {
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
    let mut content = std::fs::read_to_string(&path).unwrap_or_default();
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
    runner
        .cmd(std::env::temp_dir())
        .args(["config", "--global", "--add", "safe.directory"])
        .arg(path.to_string_lossy().replace('\\', "/"))
        .run()
        .await?;
    Ok(())
}

pub fn index_lock_path(paths: &RepoPaths) -> std::path::PathBuf {
    paths.git_dir.join("index.lock")
}

/// Checks out one side of a conflicted file.
pub async fn checkout_side(runner: &GitRunner, wd: &Path, path: &str, ours: bool) -> Result<(), GitError> {
    runner
        .cmd(wd)
        .args(["checkout", if ours { "--ours" } else { "--theirs" }, "--"])
        .arg(literal_pathspec(path))
        .run()
        .await?;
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
    fn gitignore_escaping() {
        assert_eq!(gitignore_pattern_for_path("a[1].txt"), "/a\\[1\\].txt");
        assert_eq!(gitignore_pattern_for_path("dir/#x"), "/dir/\\#x");
    }
}
