//! Action → state tests against real Git repos in temp folders.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gh_rustop_state::platform::dirs::AppDirs;
use gh_rustop_state::store::Settings;
use gh_rustop_state::*;

const T: Duration = Duration::from_secs(20);

struct Env {
    _home: tempfile::TempDir,
    repo: PathBuf,
    env: Vec<(String, String)>,
    ctrl: Controller,
    _rt: tokio::runtime::Runtime,
}

fn git(env: &[(String, String)], dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").current_dir(dir).envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str()))).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn helper_script(dir: &Path) -> PathBuf {
    let p = dir.join("fake-gh-rustop");
    std::fs::write(
        &p,
        r#"#!/bin/sh
set -e
case "$1" in
  sequence-editor) cp "$2" "$3" ;;
  editor)
    gd=$(git rev-parse --git-dir)
    oid=$(grep -v '^#' "$gd/rebase-merge/done" | grep -v '^$' | tail -n 1 | awk '{print $2}')
    for f in "$GH_RUSTOP_EDITOR_MESSAGES"/*.txt; do
      b=$(basename "$f" .txt)
      case "$b" in "$oid"*) cp "$f" "$2"; exit 0 ;; esac
    done
    ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

fn setup(settings: Settings) -> Env {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join(".gitconfig");
    std::fs::write(
        &cfg,
        "[user]\n\tname = Test User\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[core]\n\tautocrlf = false\n",
    )
    .unwrap();
    let env: Vec<(String, String)> = vec![
        ("HOME".into(), home.path().to_string_lossy().into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), cfg.to_string_lossy().into()),
    ];
    let repo = home.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&env, &repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    git(&env, &repo, &["add", "-A"]);
    git(&env, &repo, &["commit", "-q", "-m", "first"]);
    let dirs = AppDirs { config: home.path().join("cfg"), data: home.path().join("data"), cache: home.path().join("cache") };
    let exe = helper_script(home.path());
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let ctrl = Controller::start_on(
        rt.handle().clone(),
        ControllerConfig { dirs, exe, settings, settings_error: None, in_memory_db: true, git_env: env.clone(), helpers: false, os_integration: false },
        Arc::new(|| {}),
    );
    Env { _home: home, repo: std::fs::canonicalize(&repo).unwrap(), env, ctrl, _rt: rt }
}

impl Env {
    fn wait(&self, what: &str, pred: impl Fn(&AppState) -> bool) {
        let ok = self._rt.block_on(self.ctrl.wait_for(T, pred));
        if !ok {
            let s = self.ctrl.snapshot();
            let errs: Vec<_> = s.errors.iter().map(|e| format!("{}: {}", e.title, e.message)).collect();
            panic!("timed out waiting for: {what}; errors: {errs:?}; recover: {:?}", s.recover);
        }
    }
    fn git(&self, args: &[&str]) -> String {
        git(&self.env, &self.repo, args)
    }
    fn write(&self, p: &str, c: &str) {
        std::fs::write(self.repo.join(p), c).unwrap();
    }
    fn read(&self, p: &str) -> String {
        std::fs::read_to_string(self.repo.join(p)).unwrap_or_default()
    }
    fn idle(&self) {
        self._rt.block_on(self.ctrl.flush());
        self.wait("idle", |s| s.repo.as_ref().map(|r| r.busy.is_none()).unwrap_or(false));
        // Let the refresh after the op land.
        std::thread::sleep(Duration::from_millis(150));
        self._rt.block_on(self.ctrl.flush());
        std::thread::sleep(Duration::from_millis(150));
    }
    fn open(&self) {
        self.ctrl.send(Action::Startup);
        self.ctrl.send(Action::AddLocalRepo(self.repo.clone()));
        self.wait("repo selected", |s| s.repo.as_ref().map(|r| r.status_loaded && !r.branches.is_empty()).unwrap_or(false));
    }
    fn refresh(&self) {
        self.ctrl.send(Action::RefreshStatus);
        std::thread::sleep(Duration::from_millis(200));
        self._rt.block_on(self.ctrl.flush());
    }
}

#[test]
fn add_and_select_repo() {
    let e = setup(Settings::default());
    e.open();
    let s = e.ctrl.snapshot();
    assert_eq!(s.repos.len(), 1);
    let r = s.repo.as_ref().unwrap();
    assert_eq!(r.current_branch(), Some("main"));
    assert!(r.status.files.is_empty());
}

#[test]
fn partial_commit_and_undo() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ONE\ntwo\nTHREE\n");
    e.refresh();
    e.ctrl.send(Action::SelectFile(Some("a.txt".into())));
    e.wait("diff loaded", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).is_some());
    let s = e.ctrl.snapshot();
    let d = s.repo.as_ref().unwrap().diff.as_ref().unwrap();
    let text = d.diff.text().unwrap();
    // Unselect the change to line 3 (both its - and + lines).
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i) && (text.line_str(i) == "three" || text.line_str(i) == "THREE")).collect();
    assert_eq!(lines.len(), 2);
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines, on: false });
    e.ctrl.send(Action::Commit { summary: "Partial".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["show", "HEAD:a.txt"]), "ONE\ntwo\nthree\n");
    assert_eq!(e.read("a.txt"), "ONE\ntwo\nTHREE\n");
    // The rest stays as an uncommitted change.
    let s = e.ctrl.snapshot();
    assert_eq!(s.repo.as_ref().unwrap().status.files.len(), 1);

    e.ctrl.send(Action::UndoLastCommit);
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).map(|m| m.0 == "Partial").unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["log", "--format=%s"]).trim(), "first");
    // Nothing is left staged after undo.
    assert_eq!(e.git(&["diff", "--cached", "--name-only"]).trim(), "");
}

#[test]
fn switch_leaving_changes_then_restore() {
    let e = setup(Settings::default());
    e.open();
    e.git(&["branch", "other"]);
    e.write("a.txt", "changed\n");
    e.write("new.txt", "untracked\n");
    e.refresh();
    e.ctrl.send(Action::SwitchTo { target: SwitchTarget::Branch("other".into()), bring_changes: false });
    e.wait("switched", |s| s.repo.as_ref().map(|r| r.current_branch() == Some("other")).unwrap_or(false));
    e.idle();
    assert_eq!(e.read("a.txt"), "one\ntwo\nthree\n");
    assert!(!e.repo.join("new.txt").exists());
    let stash = e.git(&["stash", "list", "--format=%gs"]);
    assert!(stash.contains("!!gh-rustop<main>"), "{stash}");

    e.ctrl.send(Action::SwitchBranch("main".into()));
    e.wait("back on main with stash", |s| s.repo.as_ref().map(|r| r.current_branch() == Some("main") && r.branch_stash().is_some()).unwrap_or(false));
    e.idle();
    e.ctrl.send(Action::RestoreBranchStash);
    e.wait("stash restored", |s| s.repo.as_ref().map(|r| r.stashes.is_empty() && r.status.files.len() == 2).unwrap_or(false));
    assert_eq!(e.read("a.txt"), "changed\n");
    assert_eq!(e.read("new.txt"), "untracked\n");
}

#[test]
fn switch_asks_when_setting_is_ask() {
    let mut s = Settings::default();
    s.behaviour.switch_changes = store::settings::SwitchChanges::Ask;
    let e = setup(s);
    e.open();
    e.git(&["branch", "other"]);
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::SwitchBranch("other".into()));
    e.wait("prompt", |s| matches!(s.prompt, Some(Prompt::SwitchWithChanges { .. })));
}

#[test]
fn discard_backs_up_files() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "precious edit\n");
    e.refresh();
    e.ctrl.send(Action::DiscardFiles(vec!["a.txt".into()]));
    e.idle();
    assert_eq!(e.read("a.txt"), "one\ntwo\nthree\n");
    e.ctrl.send(Action::LoadDiscards);
    e.wait("discard recorded", |s| s.recover.len() == 1);
    let s = e.ctrl.snapshot();
    let d = &s.recover[0];
    assert_eq!(std::fs::read_to_string(d.folder.join("a.txt")).unwrap(), "precious edit\n");
    e.ctrl.send(Action::RestoreDiscard(d.id.clone()));
    e.wait("restored", |s| s.recover.is_empty());
    e.idle();
    assert_eq!(e.read("a.txt"), "precious edit\n");
}

#[test]
fn merge_conflict_resolve_and_continue() {
    let e = setup(Settings::default());
    e.open();
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("a.txt", "one\nFEATURE\nthree\n");
    e.git(&["commit", "-q", "-am", "feature"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "one\nMAIN\nthree\n");
    e.git(&["commit", "-q", "-am", "main change"]);
    e.refresh();
    e.ctrl.send(Action::RefreshStatus);
    e.ctrl.send(Action::MergeBranch { branch: "feature".into(), squash: false });
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).map(|c| c.files.len() == 1).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let c = s.repo.as_ref().unwrap().conflicts.as_ref().unwrap();
    assert_eq!(c.sides.ours, "main");
    assert_eq!(c.sides.theirs, "feature");
    e.idle();
    e.ctrl.send(Action::UseSide { path: "a.txt".into(), ours: false });
    e.idle();
    e.ctrl.send(Action::ContinueOperation);
    e.wait("merged", |s| s.repo.as_ref().map(|r| r.conflicts.is_none() && r.busy.is_none()).unwrap_or(false));
    e.idle();
    assert_eq!(e.read("a.txt"), "one\nFEATURE\nthree\n");
    assert_eq!(e.git(&["rev-list", "--parents", "-n1", "HEAD"]).split(' ').count(), 3);
}

#[test]
fn reword_and_undo() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "two commits\n");
    e.git(&["commit", "-q", "-am", "second"]);
    e.refresh();
    let first = e.git(&["rev-parse", "HEAD~1"]).trim().to_string();
    let before = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::RewordCommit { oid: first, message: "#123 first, reworded".into() });
    e.wait("undo offered", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["log", "--format=%s"]), "second\n#123 first, reworded\n");
    let s = e.ctrl.snapshot();
    let Some(UndoBanner::Rewrite { backup_id, .. }) = s.repo.as_ref().unwrap().undo.clone() else { panic!() };
    e.wait("backups loaded", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.id == backup_id)).unwrap_or(false));
    e.ctrl.send(Action::UndoRewrite(backup_id));
    e.wait("undone", |s| s.repo.as_ref().map(|r| r.undo.is_none()).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), before);
}

#[test]
fn rewrite_needs_clean_tree() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "dirty\n");
    e.refresh();
    let head = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::RewordCommit { oid: head, message: "x".into() });
    e.wait("stash offered", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("reworded", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["log", "-1", "--format=%s"]).trim(), "x");
    assert!(e.git(&["stash", "list", "--format=%gs"]).contains("!!gh-rustop<main>"));
}

#[test]
fn stash_pop_conflict_abort_restores_state() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "stashed\n");
    e.write("u.txt", "untracked from stash\n");
    e.ctrl.send(Action::RefreshStatus);
    e.refresh();
    e.ctrl.send(Action::StashAll);
    e.idle();
    e.write("a.txt", "committed meanwhile\n");
    e.git(&["commit", "-q", "-am", "meanwhile"]);
    e.refresh();
    let head = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::RestoreBranchStash);
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    e.ctrl.send(Action::AbortOperation);
    e.wait("aborted", |s| s.repo.as_ref().map(|r| r.conflicts.is_none() && r.busy.is_none()).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), head);
    assert_eq!(e.read("a.txt"), "committed meanwhile\n");
    assert!(!e.repo.join("u.txt").exists());
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "");
    // The stash is still there.
    assert!(e.git(&["stash", "list", "--format=%gs"]).contains("!!gh-rustop<main>"));
}

#[test]
fn link_selects_matching_repo() {
    let e = setup(Settings::default());
    e.git(&["remote", "add", "origin", "https://github.com/Owner/Repo.git"]);
    e.open();
    // A second, unrelated repo becomes selected...
    let other = e._home.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&e.env, &other, &["init", "-q"]);
    e.ctrl.send(Action::AddLocalRepo(other.clone()));
    e.wait("other selected", |s| s.repo.as_ref().map(|r| r.paths.workdir.ends_with("other")).unwrap_or(false));
    // ...and the link switches back to the matching one.
    e.ctrl.send(Action::HandleLaunchArgs { argv: vec!["x-github-client://openRepo/https://github.com/owner/repo".into()], cwd: "/".into() });
    e.wait("repo selected by link", |s| s.repo.as_ref().map(|r| r.paths.workdir == e.repo).unwrap_or(false));
}

#[test]
fn link_for_unknown_repo_opens_clone_dialog_without_cloning() {
    let e = setup(Settings::default());
    e.open();
    e.ctrl.send(Action::HandleLaunchArgs { argv: vec!["x-github-client://openRepo/https://github.com/someone/thing?branch=dev".into()], cwd: "/".into() });
    e.wait("clone dialog", |s| s.clone.is_some());
    let s = e.ctrl.snapshot();
    let c = s.clone.as_ref().unwrap();
    assert!(!c.running);
    assert_eq!(c.url, "https://github.com/someone/thing.git");
    assert_eq!(c.followup.as_ref().unwrap().branch.as_deref(), Some("dev"));
    assert!(!c.dest.exists());
}

#[test]
fn invalid_link_shows_error() {
    let e = setup(Settings::default());
    e.ctrl.send(Action::HandleLaunchArgs { argv: vec!["x-github-client://openRepo/https://evil.example.com/o/r".into()], cwd: "/".into() });
    e.wait("error", |s| s.errors.iter().any(|x| x.title.contains("couldn't be opened")));
}

#[test]
fn history_pages_and_search() {
    let e = setup(Settings::default());
    for i in 0..30 {
        e.write("a.txt", &format!("{i}\n"));
        e.git(&["commit", "-q", "-am", &format!("commit number {i}")]);
    }
    e.open();
    e.ctrl.send(Action::SelectTab(Tab::History));
    e.wait("page 0", |s| s.repo.as_ref().and_then(|r| r.history.as_ref()).map(|h| h.pages.pages.contains_key(&0)).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let h = s.repo.as_ref().unwrap().history.as_ref().unwrap();
    let p = &h.pages.pages[&0];
    assert_eq!(p.rows.len(), 31);
    assert_eq!(p.summary(&p.rows[0]), "commit number 29");
    e.ctrl.send(Action::SearchHistory("number 1".into()));
    e.wait("search done", |s| s.repo.as_ref().and_then(|r| r.history.as_ref()).and_then(|h| h.search.as_ref()).map(|x| x.done).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let r = &s.repo.as_ref().unwrap().history.as_ref().unwrap().search.as_ref().unwrap().results;
    assert_eq!(r.len(), 11); // 1, 10..19
    let first = r[0].1;
    e.ctrl.send(Action::SelectCommit(Some(first)));
    e.wait("detail", |s| s.repo.as_ref().and_then(|r| r.history.as_ref()).and_then(|h| h.detail.as_ref()).map(|d| d.diff.is_some()).unwrap_or(false));
}

// ------------------------------------------------------------------
// Phase 3 review: failing tests that prove confirmed defects. They are
// ignored so the normal suite stays green; run with `-- --ignored`.

impl Env {
    /// A second repo with one commit, not yet added.
    fn other_repo(&self, files: &[(&str, &str)]) -> PathBuf {
        let other = self._home.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&self.env, &other, &["init", "-q", "-b", "main"]);
        for (p, c) in files {
            std::fs::write(other.join(p), c).unwrap();
        }
        git(&self.env, &other, &["add", "-A"]);
        git(&self.env, &other, &["commit", "-q", "--allow-empty", "-m", "other first"]);
        std::fs::canonicalize(&other).unwrap()
    }
    #[cfg(unix)]
    fn select_path(&self, p: &Path) {
        let s = self.ctrl.snapshot();
        let id = s.repos.iter().find(|r| std::fs::canonicalize(&r.record.path).ok().as_deref() == Some(p)).expect("repo listed").record.id;
        self.ctrl.send(Action::SelectRepo(id));
        let p2 = p.to_path_buf();
        self.wait("repo selected", move |s| s.repo.as_ref().map(|r| r.paths.workdir == p2 && r.status_loaded).unwrap_or(false));
    }
    fn add_and_select(&self, p: &Path) {
        self.ctrl.send(Action::AddLocalRepo(p.to_path_buf()));
        let p2 = p.to_path_buf();
        self.wait("repo added and selected", move |s| s.repo.as_ref().map(|r| r.paths.workdir == p2 && r.status_loaded).unwrap_or(false));
    }
    #[cfg(unix)]
    fn slow_pre_commit_hook(&self, secs: u32) {
        let hook = self.repo.join(".git/hooks/pre-commit");
        std::fs::write(&hook, format!("#!/bin/sh\nsleep {secs}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    #[cfg(unix)]
    fn wait_for_commit(&self, summary: &str) {
        let start = std::time::Instant::now();
        while start.elapsed() < T {
            if self.git(&["log", "-1", "--format=%s"]).trim() == summary {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("commit {summary:?} never landed");
    }
}

#[cfg(unix)]
fn files_containing(dir: &Path, needle: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() { files_containing(&p, needle) } else { std::fs::read_to_string(&p).map(|s| s.contains(needle)).unwrap_or(false) }
    })
}

#[cfg(unix)]
#[test]
#[ignore = "review R-2: discarding a file replaced by a directory deletes the untracked files in it, unbacked"]
fn discard_of_file_replaced_by_directory_keeps_untracked_contents() {
    let e = setup(Settings::default());
    e.write("f", "tracked\n");
    e.git(&["add", "f"]);
    e.git(&["commit", "-q", "-m", "add f"]);
    e.open();
    std::fs::remove_file(e.repo.join("f")).unwrap();
    std::fs::create_dir(e.repo.join("f")).unwrap();
    e.write("f/notes.txt", "precious untracked notes\n");
    e.refresh();
    e.ctrl.send(Action::DiscardFiles(vec!["f".into()]));
    e.idle();
    let in_worktree = e.read("f/notes.txt").contains("precious");
    let in_backup = files_containing(&e._home.path().join("data"), "precious untracked notes");
    assert!(in_worktree || in_backup, "f/notes.txt is gone and no backup holds it");
}

#[test]
#[ignore = "review R-5: a failed 'leave changes' switch loses the staged version"]
fn failed_switch_rollback_keeps_staged_content() {
    let e = setup(Settings::default());
    e.open();
    e.git(&["branch", "other"]);
    // `other` is checked out in another worktree, so switching to it fails.
    let wt = e._home.path().join("wt");
    e.git(&["worktree", "add", "-q", wt.to_str().unwrap(), "other"]);
    e.write("a.txt", "staged version\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "worktree version\n");
    e.refresh();
    e.ctrl.send(Action::SwitchTo { target: SwitchTarget::Branch("other".into()), bring_changes: false });
    e.wait("switch failed", |s| s.errors.iter().any(|x| x.title.contains("Couldn't switch")));
    e.idle();
    assert_eq!(e.read("a.txt"), "worktree version\n");
    assert_eq!(e.git(&["show", ":a.txt"]), "staged version\n", "the staged version was lost");
}

#[cfg(unix)]
#[test]
#[ignore = "review R-3: aborting a conflicted stash restore deletes a restored symlink's target"]
fn stash_abort_keeps_symlink_target() {
    let e = setup(Settings::default());
    e.write(".gitignore", "notes.txt\n");
    e.git(&["add", ".gitignore"]);
    e.git(&["commit", "-q", "-m", "ignore notes"]);
    e.open();
    e.write("notes.txt", "my private notes\n");
    std::os::unix::fs::symlink("notes.txt", e.repo.join("link")).unwrap();
    e.write("a.txt", "stashed\n");
    e.refresh();
    e.ctrl.send(Action::StashAll);
    e.idle();
    e.write("a.txt", "committed meanwhile\n");
    e.git(&["commit", "-q", "-am", "meanwhile"]);
    e.refresh();
    e.ctrl.send(Action::RestoreBranchStash);
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    e.ctrl.send(Action::AbortOperation);
    e.wait("aborted", |s| s.repo.as_ref().map(|r| r.conflicts.is_none() && r.busy.is_none()).unwrap_or(false));
    e.idle();
    assert_eq!(e.read("notes.txt"), "my private notes\n", "the symlink's target was deleted");
}

#[cfg(unix)]
#[test]
#[ignore = "review R-8: re-selecting a repo during a commit deletes its temp index and commits an empty tree"]
fn reselecting_repo_during_commit_keeps_temp_index() {
    let e = setup(Settings::default());
    e.write("keep.txt", "keep me\n");
    e.git(&["add", "keep.txt"]);
    e.git(&["commit", "-q", "-m", "add keep"]);
    let other = e.other_repo(&[("o.txt", "o\n")]);
    e.open();
    e.slow_pre_commit_hook(3);
    e.write("a.txt", "one\ntwo\nthree\nfour\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Add four".into(), description: "".into(), amend: false, co_authors: vec![] });
    std::thread::sleep(Duration::from_millis(700)); // inside the hook
    e.add_and_select(&other);
    e.select_path(&e.repo);
    e.wait_for_commit("Add four");
    let tree = e.git(&["ls-tree", "--name-only", "HEAD"]);
    assert!(tree.contains("keep.txt") && tree.contains("a.txt"), "commit dropped tracked files: {tree:?}");
}

#[cfg(unix)]
#[test]
#[ignore = "review R-9: a commit's completion acts on the repo selected when it finishes"]
fn commit_completion_does_not_touch_other_repo() {
    let e = setup(Settings::default());
    let other = e.other_repo(&[("o.txt", "o\n")]);
    e.open();
    e.slow_pre_commit_hook(2);
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "In A".into(), description: "".into(), amend: false, co_authors: vec![] });
    std::thread::sleep(Duration::from_millis(500));
    e.add_and_select(&other);
    e.wait_for_commit("In A");
    std::thread::sleep(Duration::from_millis(300));
    e._rt.block_on(e.ctrl.flush());
    let s = e.ctrl.snapshot();
    let r = s.repo.as_ref().unwrap();
    assert_eq!(r.paths.workdir, other, "still on B");
    assert!(r.undo.is_none(), "A's Undo banner was attached to B: {:?}", r.undo);
}

#[test]
#[ignore = "review R-16: confirming 'discard without backup' after a repo switch discards in the new repo"]
fn discard_prompt_does_not_follow_repo_switch() {
    let e = setup(Settings::default());
    let other = e.other_repo(&[("notes.txt", "B committed\n")]);
    std::fs::write(other.join("notes.txt"), "B precious edit\n").unwrap();
    e.open();
    // A large untracked file in A triggers the no-backup prompt.
    let big = std::fs::File::create(e.repo.join("notes.txt")).unwrap();
    big.set_len(101 * 1024 * 1024).unwrap();
    drop(big);
    e.refresh();
    e.ctrl.send(Action::DiscardFiles(vec!["notes.txt".into()]));
    e.wait("no-backup prompt", |s| matches!(s.prompt, Some(Prompt::DiscardWithoutBackup { .. })));
    e.add_and_select(&other);
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.idle();
    assert_eq!(std::fs::read_to_string(other.join("notes.txt")).unwrap(), "B precious edit\n", "B's file was discarded without backup");
}
