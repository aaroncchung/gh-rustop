//! Interactive rebases driven by a plan (F6).
//!
//! gh-rustop writes the plan to a file and runs
//! `GIT_SEQUENCE_EDITOR="'<exe>' sequence-editor '<plan-file>'" git rebase -i --no-update-refs <base>`.
//! The `sequence-editor` helper replaces Git's todo with the plan. Messages
//! for `reword` and `squash` steps are written to a messages folder keyed by
//! commit; the `editor` helper supplies them so `#` lines are preserved.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::{GitError, GitErrorKind};
use crate::repo::RepoPaths;
use crate::runner::{GitOutput, GitRunner, sh_quote_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepAction {
    Pick,
    Reword,
    Squash,
    Fixup,
    Drop,
}

impl StepAction {
    pub fn keyword(self) -> &'static str {
        match self {
            StepAction::Pick => "pick",
            StepAction::Reword => "reword",
            StepAction::Squash => "squash",
            StepAction::Fixup => "fixup",
            StepAction::Drop => "drop",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub action: StepAction,
    pub oid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebasePlan {
    /// The commit the plan starts after; None means `--root`.
    pub base: Option<String>,
    /// Oldest first, like Git's todo list.
    pub steps: Vec<PlanStep>,
    /// Messages for reword steps and for the last step of each squash chain,
    /// keyed by the commit's OID.
    pub messages: HashMap<String, String>,
}

impl RebasePlan {
    pub fn todo(&self) -> String {
        let mut s = String::new();
        for st in &self.steps {
            s.push_str(st.action.keyword());
            s.push(' ');
            s.push_str(&st.oid);
            s.push('\n');
        }
        s
    }
}

/// Env var naming the folder of prepared messages (`<oid>.txt`).
pub const MESSAGES_ENV: &str = "GH_RUSTOP_EDITOR_MESSAGES";

/// The `sequence-editor` helper: overwrite Git's todo file with the plan.
pub fn sequence_editor_main(plan_file: &Path, todo_file: &Path) -> std::io::Result<()> {
    let plan = std::fs::read(plan_file)?;
    std::fs::write(todo_file, plan)
}

/// Finds the OID of the commit Git is currently asking a message for: the
/// last line of `rebase-merge/done`.
pub fn current_rebase_commit(git_dir: &Path) -> Option<String> {
    let done = std::fs::read_to_string(git_dir.join("rebase-merge").join("done")).ok()?;
    let line = done.lines().rev().find(|l| !l.trim().is_empty() && !l.starts_with('#'))?;
    let mut parts = line.split_whitespace();
    let _action = parts.next()?;
    parts.next().map(str::to_string)
}

/// The `editor` helper's lookup for a prepared message.
pub fn prepared_message(messages_dir: &Path, git_dir: &Path) -> Option<String> {
    let oid = current_rebase_commit(git_dir)?;
    // Plans name full OIDs; Git may shorten them in `done`.
    let rd = std::fs::read_dir(messages_dir).ok()?;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".txt") {
            if stem.starts_with(&oid) || oid.starts_with(stem) {
                return std::fs::read_to_string(e.path()).ok();
            }
        }
    }
    None
}

pub struct PreparedRebase {
    pub dir: tempfile_dir::TempDir,
    pub plan_file: PathBuf,
    pub messages_dir: PathBuf,
}

/// A tiny owned temp dir (removed on drop) so the crate doesn't need
/// `tempfile` at runtime.
pub mod tempfile_dir {
    use std::path::{Path, PathBuf};

    pub struct TempDir(PathBuf);
    impl TempDir {
        pub fn new_in(parent: &Path, prefix: &str) -> std::io::Result<Self> {
            use rand::RngExt;
            let n: u64 = rand::rng().random();
            let p = parent.join(format!("{prefix}{n:016x}"));
            std::fs::create_dir_all(&p)?;
            Ok(Self(p))
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

pub fn prepare(paths: &RepoPaths, plan: &RebasePlan) -> Result<PreparedRebase, GitError> {
    let dir = tempfile_dir::TempDir::new_in(&paths.git_dir, "gh-rustop-rebase-")?;
    let plan_file = dir.path().join("plan");
    std::fs::write(&plan_file, plan.todo())?;
    let messages_dir = dir.path().join("messages");
    std::fs::create_dir_all(&messages_dir)?;
    for (oid, msg) in &plan.messages {
        std::fs::write(messages_dir.join(format!("{oid}.txt")), msg)?;
    }
    Ok(PreparedRebase { dir, plan_file, messages_dir })
}

/// A plan written to disk, ready to run. The folder is NOT removed on drop:
/// when the rebase stops on conflicts, `--continue`/`--skip` need its
/// messages (R-25). Callers record [`PreparedPlan::messages_dir`] before
/// running and call [`cleanup_prepared`] once no rebase is in progress.
#[derive(Debug, Clone)]
pub struct PreparedPlan {
    pub dir: PathBuf,
    pub plan_file: PathBuf,
    pub messages_dir: PathBuf,
    pub base: Option<String>,
}

/// Writes the plan and its messages to a fresh `gh-rustop-rebase-*` folder
/// in the git dir.
pub fn prepare_plan(paths: &RepoPaths, plan: &RebasePlan) -> Result<PreparedPlan, GitError> {
    if plan.steps.is_empty() {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "Nothing to rebase."));
    }
    let prepared = prepare(paths, plan)?;
    let dir = prepared.dir.path().to_path_buf();
    // Keep the folder; the caller owns its cleanup from here.
    std::mem::forget(prepared.dir);
    Ok(PreparedPlan { dir, plan_file: prepared.plan_file, messages_dir: prepared.messages_dir, base: plan.base.clone() })
}

/// Runs a prepared plan. `exe` is gh-rustop's own executable (for the
/// helpers). Conflicts surface as a `MergeConflict` error and go into the
/// F5 flow, keeping the prepared folder; otherwise (success or an error
/// that left no rebase in progress) the folder is removed here.
pub async fn run_prepared(runner: &GitRunner, paths: &RepoPaths, exe: &Path, prepared: &PreparedPlan) -> Result<GitOutput, GitError> {
    let seq = format!("{} sequence-editor {}", sh_quote_path(exe), sh_quote_path(&prepared.plan_file));
    let editor = format!("{} editor", sh_quote_path(exe));
    let mut cmd = runner
        .cmd(&paths.workdir)
        .config("commit.cleanup", "whitespace")
        .config("rebase.autoSquash", "false")
        .config("rebase.missingCommitsCheck", "ignore")
        .env("GIT_SEQUENCE_EDITOR", seq)
        .env("GIT_EDITOR", editor)
        .env(MESSAGES_ENV, prepared.messages_dir.as_os_str())
        .args(["rebase", "-i", "--no-update-refs", "--no-autosquash"]);
    cmd = match &prepared.base {
        Some(b) => cmd.arg(b),
        None => cmd.arg("--root"),
    };
    let result = cmd.run().await;
    if !paths.git_dir.join("rebase-merge").is_dir() {
        let _ = std::fs::remove_dir_all(&prepared.dir);
    }
    result
}

/// Prepares and runs the plan in one go (see [`run_prepared`]).
pub async fn run_plan(runner: &GitRunner, paths: &RepoPaths, exe: &Path, plan: &RebasePlan) -> Result<GitOutput, GitError> {
    let prepared = prepare_plan(paths, plan)?;
    run_prepared(runner, paths, exe, &prepared).await
}

/// Removes leftover prepared folders from earlier rebases.
pub fn cleanup_prepared(git_dir: &Path) {
    if git_dir.join("rebase-merge").is_dir() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(git_dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("gh-rustop-rebase-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

/// Builds the plan for an action on `target` within `commits` (newest
/// first, from HEAD down to and including the oldest commit touched).
pub mod plans {
    use super::*;

    /// `commits` newest first; returns the steps oldest first.
    fn picks(commits: &[String]) -> Vec<PlanStep> {
        commits.iter().rev().map(|c| PlanStep { action: StepAction::Pick, oid: c.clone() }).collect()
    }

    pub fn reword(base: Option<String>, commits: &[String], target: &str, message: &str) -> RebasePlan {
        let mut steps = picks(commits);
        for s in &mut steps {
            if s.oid == target {
                s.action = StepAction::Reword;
            }
        }
        let mut messages = HashMap::new();
        messages.insert(target.to_string(), message.to_string());
        RebasePlan { base, steps, messages }
    }

    /// Moves `target` to just after `after` (None = to the bottom, oldest).
    pub fn reorder(base: Option<String>, commits: &[String], target: &str, new_index_oldest_first: usize) -> RebasePlan {
        let mut steps = picks(commits);
        if let Some(pos) = steps.iter().position(|s| s.oid == target) {
            let s = steps.remove(pos);
            let i = new_index_oldest_first.min(steps.len());
            steps.insert(i, s);
        }
        RebasePlan { base, steps, messages: HashMap::new() }
    }

    /// Squashes `sources` into `target`; the combined commit takes
    /// `target`'s position and `message`.
    pub fn squash(base: Option<String>, commits: &[String], target: &str, sources: &[String], message: &str) -> RebasePlan {
        let all = picks(commits);
        let mut steps = Vec::new();
        for s in &all {
            if sources.contains(&s.oid) {
                continue;
            }
            steps.push(s.clone());
            if s.oid == target {
                // Keep the sources in their original relative order.
                for src in all.iter().filter(|x| sources.contains(&x.oid)) {
                    steps.push(PlanStep { action: StepAction::Squash, oid: src.oid.clone() });
                }
            }
        }
        let mut messages = HashMap::new();
        if let Some(last) = steps.iter().rev().find(|s| s.action == StepAction::Squash) {
            messages.insert(last.oid.clone(), message.to_string());
        }
        RebasePlan { base, steps, messages }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn todo_format() {
        let p = plans::reword(Some("b".into()), &["c3".into(), "c2".into(), "c1".into()], "c2", "#123 fix");
        assert_eq!(p.todo(), "pick c1\nreword c2\npick c3\n");
        assert_eq!(p.messages.get("c2").map(String::as_str), Some("#123 fix"));
    }

    #[test]
    fn squash_plan() {
        let commits: Vec<String> = ["c4", "c3", "c2", "c1"].iter().map(|s| s.to_string()).collect();
        let p = plans::squash(None, &commits, "c2", &["c4".into()], "combined");
        assert_eq!(p.todo(), "pick c1\npick c2\nsquash c4\npick c3\n");
        assert_eq!(p.messages.get("c4").map(String::as_str), Some("combined"));
    }

    #[test]
    fn reorder_plan() {
        let commits: Vec<String> = ["c3", "c2", "c1"].iter().map(|s| s.to_string()).collect();
        let p = plans::reorder(None, &commits, "c3", 0);
        assert_eq!(p.todo(), "pick c3\npick c1\npick c2\n");
    }
}
