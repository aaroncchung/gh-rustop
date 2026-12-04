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
    setup_with(settings, false, |_, _| {})
}

fn setup_with(mut settings: Settings, helpers: bool, configure: impl FnOnce(&mut Settings, &Path)) -> Env {
    let home = tempfile::tempdir().unwrap();
    configure(&mut settings, home.path());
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
        ControllerConfig { dirs, exe, settings, settings_error: None, in_memory_db: true, git_env: env.clone(), helpers, os_integration: false },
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

    let Some(UndoBanner::Commit { oid, branch, .. }) = s.repo.as_ref().unwrap().undo.clone() else { panic!("no commit banner") };
    assert_eq!(oid, e.git(&["rev-parse", "HEAD"]).trim());
    e.ctrl.send(Action::UndoLastCommit { expected: oid, branch });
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

#[test]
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
    e.wait("discard refused", |s| s.errors.iter().any(|err| err.message.contains("folder with files")));
    e.idle();
    assert_eq!(e.read("f/notes.txt"), "precious untracked notes\n");
    assert!(!e._home.path().join("data/discarded").exists());
}

#[test]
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
    assert_eq!(std::fs::read_link(e.repo.join("link")).unwrap(), Path::new("notes.txt"));
    e.ctrl.send(Action::AbortOperation);
    e.wait("aborted", |s| s.repo.as_ref().map(|r| r.conflicts.is_none() && r.busy.is_none()).unwrap_or(false));
    e.idle();
    assert_eq!(e.read("notes.txt"), "my private notes\n", "the symlink's target was deleted");
    assert!(std::fs::symlink_metadata(e.repo.join("link")).is_err());
}

#[test]
fn stash_abort_keeps_preexisting_ignored_file() {
    let e = setup(Settings::default());
    e.write("a.txt", "stashed edit\n");
    e.write("u1", "stashed u1\n");
    std::fs::create_dir(e.repo.join("restored")).unwrap();
    e.write("restored/u2", "stashed u2\n");
    e.git(&["stash", "push", "-qu"]);
    let oid = e.git(&["rev-parse", "refs/stash"]).trim().to_owned();
    e.write("a.txt", "committed edit\n");
    e.write(".gitignore", "u1\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-qm", "change a and ignore u1"]);
    e.write("u1", "my existing file\n");
    e.open();

    e.ctrl.send(Action::StashApply { oid, pop: false });
    e.wait("stash conflicted", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| !c.files.is_empty()));
    e.idle();
    assert_eq!(e.read("restored/u2"), "stashed u2\n");
    e.ctrl.send(Action::AbortOperation);
    e.wait("stash aborted", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert_eq!(e.read("u1"), "my existing file\n");
    assert!(!e.repo.join("restored").exists());
}

#[test]
fn stash_apply_refuses_to_overwrite_index_only_entry() {
    let e = setup(Settings::default());
    e.write("a.txt", "stashed edit\n");
    e.git(&["stash", "push", "-q"]);
    let oid = e.git(&["rev-parse", "refs/stash"]).trim().to_owned();
    e.write("index-only", "staged contents\n");
    e.git(&["add", "index-only"]);
    std::fs::remove_file(e.repo.join("index-only")).unwrap();
    e.open();
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().status.files[0].kind, git::status::ChangeKind::IndexOnly);

    e.ctrl.send(Action::StashApply { oid, pop: true });
    e.wait("stash refused", |s| s.errors.iter().any(|err| err.message.contains("requires nothing staged")));
    e.idle();
    assert_eq!(e.git(&["show", ":index-only"]), "staged contents\n");
    assert_eq!(e.read("a.txt"), "one\ntwo\nthree\n");
    assert!(!e.git(&["stash", "list"]).is_empty());
}

#[cfg(unix)]
#[test]
fn discard_backup_keeps_symlinks_and_both_versions_of_staged_edits() {
    use std::os::unix::fs::symlink;

    let e = setup(Settings::default());
    symlink("old-target", e.repo.join("link")).unwrap();
    e.git(&["add", "link"]);
    e.git(&["commit", "-qm", "track link"]);
    std::fs::remove_file(e.repo.join("link")).unwrap();
    symlink("missing-target", e.repo.join("link")).unwrap();
    e.write("a.txt", "staged edit\n");
    e.write("index-only", "only in the index\n");
    e.git(&["add", "a.txt", "index-only"]);
    e.write("a.txt", "worktree edit\n");
    std::fs::remove_file(e.repo.join("index-only")).unwrap();
    e.open();

    e.ctrl.send(Action::DiscardFiles(vec!["link".into(), "a.txt".into(), "index-only".into()]));
    e.idle();
    e.ctrl.send(Action::LoadDiscards);
    e.wait("discard recorded", |s| s.recover.len() == 1);
    let rec = &e.ctrl.snapshot().recover[0];
    assert_eq!(rec.files.len(), 4);
    assert_eq!(std::fs::read_link(rec.folder.join("link")).unwrap(), Path::new("missing-target"));
    assert_eq!(std::fs::read_to_string(rec.folder.join("a.txt")).unwrap(), "worktree edit\n");
    assert_eq!(std::fs::read_to_string(rec.folder.join("a.txt.staged")).unwrap(), "staged edit\n");
    assert_eq!(std::fs::read_to_string(rec.folder.join("index-only")).unwrap(), "only in the index\n");
    assert_eq!(e.git(&["ls-files", "index-only"]), "");
    assert_eq!(std::fs::read_link(e.repo.join("link")).unwrap(), Path::new("old-target"));

    e.ctrl.send(Action::RestoreDiscard(rec.id.clone()));
    e.wait("restored", |s| s.recover.is_empty());
    e.idle();
    assert_eq!(std::fs::read_link(e.repo.join("link")).unwrap(), Path::new("missing-target"));
    assert_eq!(std::fs::read_link(e.repo.join("link.before-restore")).unwrap(), Path::new("old-target"));
    assert!(!e.repo.join("missing-target").exists());
    assert_eq!(e.read("a.txt"), "worktree edit\n");
    assert_eq!(e.read("a.txt.staged"), "staged edit\n");
    assert_eq!(e.read("index-only"), "only in the index\n");
}

#[test]
fn continue_stash_apply_handles_deleted_paths() {
    let e = setup(Settings::default());
    e.write("delete.txt", "tracked\n");
    e.git(&["add", "delete.txt"]);
    e.git(&["commit", "-qm", "track delete.txt"]);
    std::fs::remove_file(e.repo.join("delete.txt")).unwrap();
    e.write("a.txt", "stashed edit\n");
    e.git(&["stash", "push", "-q"]);
    let oid = e.git(&["rev-parse", "refs/stash"]).trim().to_owned();
    e.write("a.txt", "committed edit\n");
    e.git(&["commit", "-qam", "change a"]);
    e.open();

    e.ctrl.send(Action::StashApply { oid, pop: true });
    e.wait("stash conflicted", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.files.len() == 1));
    e.idle();
    e.write("a.txt", "resolved edit\n");
    e.refresh();
    e.ctrl.send(Action::ContinueOperation);
    e.wait("stash continued", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert_eq!(e.read("a.txt"), "resolved edit\n");
    assert!(!e.repo.join("delete.txt").exists());
    assert_eq!(e.git(&["diff", "--cached", "--name-only"]), "");
    assert_eq!(e.git(&["stash", "list"]), "");
}

#[test]
fn discard_refuses_a_file_blocking_a_tracked_parent() {
    let e = setup(Settings::default());
    std::fs::create_dir(e.repo.join("d")).unwrap();
    e.write("d/x", "tracked\n");
    e.git(&["add", "d/x"]);
    e.git(&["commit", "-qm", "track d/x"]);
    std::fs::remove_file(e.repo.join("d/x")).unwrap();
    std::fs::remove_dir(e.repo.join("d")).unwrap();
    e.write("d", "my untracked file\n");
    e.write("a.txt", "other edit\n");
    e.open();

    e.ctrl.send(Action::DiscardFiles(vec!["d/x".into(), "d".into(), "a.txt".into()]));
    e.wait("discard refused", |s| s.errors.iter().any(|err| err.message.contains("blocks restoring 'd/x'")));
    e.idle();
    assert_eq!(e.read("d"), "my untracked file\n");
    assert_eq!(e.read("a.txt"), "other edit\n");
    assert!(!e._home.path().join("data/discarded").exists());
}

#[test]
fn discard_refuses_untracked_nested_repository_without_discarding_other_files() {
    let e = setup(Settings::default());
    e.git(&["init", "-q", "nested"]);
    e.write("nested/notes.txt", "nested edits\n");
    e.write("a.txt", "other edit\n");
    e.open();
    let nested = e.ctrl.snapshot().repo.as_ref().unwrap().status.files.iter().find(|f| f.path.starts_with("nested")).unwrap().path.clone();

    e.ctrl.send(Action::DiscardFiles(vec![nested, "a.txt".into()]));
    e.wait("discard refused", |s| s.errors.iter().any(|err| err.message.contains("'nested' is a folder")));
    e.idle();
    assert!(e.repo.join("nested/.git/HEAD").is_file());
    assert_eq!(e.read("nested/notes.txt"), "nested edits\n");
    assert_eq!(e.read("a.txt"), "other edit\n");
    assert!(!e._home.path().join("data/discarded").exists());
}

#[test]
fn stash_apply_non_conflict_failure_clears_the_operation() {
    let e = setup(Settings::default());
    e.open();

    let oid = e.git(&["rev-parse", "HEAD"]).trim().to_owned();
    e.ctrl.send(Action::StashApply { oid, pop: false });
    e.wait("stash apply failed", |s| s.errors.iter().any(|err| err.title == "Couldn't restore the stash"));
    e.idle();
    assert!(e.ctrl.snapshot().repo.as_ref().unwrap().conflicts.is_none());
}

#[cfg(unix)]
#[test]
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
    e.ctrl.send(Action::SaveDraft { summary: "Draft in B".into(), description: "Keep this".into() });
    e.wait_for_commit("In A");
    std::thread::sleep(Duration::from_millis(300));
    e._rt.block_on(e.ctrl.flush());
    let s = e.ctrl.snapshot();
    let r = s.repo.as_ref().unwrap();
    assert_eq!(r.paths.workdir, other, "still on B");
    assert!(r.undo.is_none(), "A's Undo banner was attached to B: {:?}", r.undo);
    assert_eq!(r.draft, ("Draft in B".into(), "Keep this".into()));
    assert!(r.message_restore.is_none());
    e.select_path(&e.repo);
    e.select_path(&other);
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().draft, ("Draft in B".into(), "Keep this".into()));
}

#[test]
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

// ------------------------------------------------------------------
// Phase 1A: per-repo FIFO write queue.

impl Env {
    fn busy_label(&self) -> Option<String> {
        self._rt.block_on(self.ctrl.flush());
        self.ctrl.snapshot().repo.as_ref().and_then(|r| r.busy.as_ref().map(|b| b.label.clone()))
    }
}

#[cfg(unix)]
#[test]
fn back_to_back_ops_run_in_order_and_stay_busy() {
    let e = setup(Settings::default());
    e.open();
    e.slow_pre_commit_hook(2);
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "c1".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.ctrl.send(Action::Commit { summary: "c2".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait_for_commit("c1");
    // c1's completion must not clear the indicator while c2 still runs.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.busy_label().as_deref(), Some("Amending"), "busy cleared while the amend is still running");
    e.wait_for_commit("c2");
    e.idle();
    // FIFO: the amend rewrote c1, not "first".
    assert_eq!(e.git(&["log", "--format=%s"]), "c2\nfirst\n");
}

#[cfg(unix)]
#[test]
fn reselecting_repo_during_op_keeps_busy() {
    let e = setup(Settings::default());
    let other = e.other_repo(&[("o.txt", "o\n")]);
    e.open();
    e.slow_pre_commit_hook(3);
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "slow".into(), description: "".into(), amend: false, co_authors: vec![] });
    std::thread::sleep(Duration::from_millis(500));
    e.add_and_select(&other);
    assert_eq!(e.busy_label(), None, "A's op shows on B");
    e.select_path(&e.repo);
    assert_eq!(e.busy_label().as_deref(), Some("Committing"), "busy lost on reselect");
    e.wait_for_commit("slow");
    e.idle();
}

#[cfg(unix)]
#[test]
fn remove_repo_waits_for_running_commit_and_deletes_discards() {
    let e = setup(Settings::default());
    e.open();
    let id = e.ctrl.snapshot().repos[0].record.id;
    e.write("a.txt", "precious edit\n");
    e.refresh();
    e.ctrl.send(Action::DiscardFiles(vec!["a.txt".into()]));
    e.idle();
    let discards = e._home.path().join("data").join("discarded").join(id.to_string());
    assert!(discards.is_dir(), "no discard backup at {}", discards.display());

    e.slow_pre_commit_hook(2);
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "in flight".into(), description: "".into(), amend: false, co_authors: vec![] });
    std::thread::sleep(Duration::from_millis(500));
    e.ctrl.send(Action::RemoveRepo { id, move_to_trash: false });
    std::thread::sleep(Duration::from_millis(500));
    e._rt.block_on(e.ctrl.flush());
    assert!(e.ctrl.snapshot().repos.is_empty());
    assert!(discards.is_dir(), "removal ran before the commit finished");
    e.wait_for_commit("in flight");
    let start = std::time::Instant::now();
    while discards.exists() && start.elapsed() < T {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!discards.exists(), "discard backups left behind");
}

// ------------------------------------------------------------------
// Phase 1B: repo-scoped completions and prompts.

#[cfg(unix)]
fn write_executable(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
fn wait_for_path(path: &Path) {
    let start = std::time::Instant::now();
    while !path.exists() && start.elapsed() < T {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(path.exists(), "{} never appeared", path.display());
}

#[cfg(unix)]
fn with_git_wrapper(script: &str) -> Env {
    let e = setup_with(Settings::default(), false, |settings, home| {
        let wrapper = home.join("git-wrapper");
        write_executable(&wrapper, script);
        settings.git.path = Some(wrapper);
    });
    e.open();
    e.wait("Git wrapper configured", |s| s.git.path.as_ref().is_some_and(|path| path.ends_with("git-wrapper")));
    e
}

#[cfg(unix)]
#[test]
fn stash_and_continue_stays_with_its_repo() {
    let e = with_git_wrapper(
        r#"#!/bin/sh
case " $* " in
  *" stash push "*)
    if [ -f .git/pause-stash ]; then
      touch .git/stash-started
      while [ ! -f .git/resume-stash ]; do sleep 0.01; done
      git "$@"
      rc=$?
      touch .git/stash-done
      exit "$rc"
    fi
    ;;
esac
exec git "$@"
"#,
    );
    let other = e.other_repo(&[]);
    git(&e.env, &other, &["switch", "-c", "feature"]);
    git(&e.env, &other, &["commit", "-q", "--allow-empty", "-m", "feature"]);
    git(&e.env, &other, &["switch", "main"]);
    let other_head = git(&e.env, &other, &["rev-parse", "HEAD"]);
    e.add_and_select(&other);
    e.select_path(&e.repo);
    e.git(&["branch", "feature"]);
    e.write(".git/pause-stash", "");
    e.write("a.txt", "dirty\n");
    e.ctrl.send(Action::RefreshStatus);
    e.wait("dirty repo", |s| s.repo.as_ref().is_some_and(|r| r.status.is_dirty()));
    e.ctrl.send(Action::MergeBranch { branch: "feature".into(), squash: false });
    e.wait("stash offered", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    wait_for_path(&e.repo.join(".git/stash-started"));
    e.select_path(&other);
    e.write(".git/resume-stash", "");
    wait_for_path(&e.repo.join(".git/stash-done"));
    assert!(e.git(&["stash", "list"]).contains("!!gh-rustop<main>"));
    // Stay on `other` while A's completion runs, then confirm `other` wasn't merged.
    e.idle();
    assert_eq!(git(&e.env, &other, &["rev-parse", "HEAD"]), other_head);
}

#[cfg(unix)]
#[test]
fn helper_ipc_answer_promotes_queued_repo_prompt() {
    use gh_rustop_state::platform::ipc::{HelperRequest, HelperResponse, read_msg, write_msg};
    use std::os::unix::net::UnixStream;

    let e = setup_with(Settings::default(), true, |settings, _| {
        settings.behaviour.switch_changes = store::settings::SwitchChanges::Ask;
    });
    e.git(&["branch", "feature"]);
    e.open();
    write_executable(
        &e.repo.join(".git/hooks/pre-commit"),
        r#"#!/bin/sh
printf '%s\n%s\n' "$GH_RUSTOP_HELPER_ENDPOINT" "$GH_RUSTOP_HELPER_TOKEN" > .git/helper-env.tmp
mv .git/helper-env.tmp .git/helper-env
attempts=0
while [ ! -f .git/resume-commit ] && [ "$attempts" -lt 1000 ]; do
  sleep 0.01
  attempts=$((attempts + 1))
done
"#,
    );
    e.write("a.txt", "change\n");
    e.ctrl.send(Action::RefreshStatus);
    e.wait("dirty repo", |s| s.repo.as_ref().is_some_and(|r| r.status.is_dirty()));
    e.ctrl.send(Action::Commit { summary: "helper test".into(), description: String::new(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/helper-env"));
    let credentials = e.read(".git/helper-env");
    let mut lines = credentials.lines();
    let mut stream = UnixStream::connect(lines.next().unwrap()).unwrap();
    stream.set_read_timeout(Some(T)).unwrap();
    let request = HelperRequest::Askpass { prompt: "Git question".into() };
    write_msg(&mut stream, &serde_json::json!({ "token": lines.next().unwrap(), "request": request })).unwrap();
    e.wait("helper prompt", |s| matches!(s.prompt, Some(Prompt::Askpass { .. })));
    let Some(Prompt::Askpass { request_id, .. }) = e.ctrl.snapshot().prompt else { panic!("helper prompt missing") };
    e.ctrl.send(Action::SwitchBranch("feature".into()));
    e.ctrl.send(Action::AnswerAskpass { request_id, answer: Some("answer".into()) });
    assert_eq!(read_msg::<_, HelperResponse>(&mut stream).unwrap(), HelperResponse::Text("answer".into()));
    e.wait("queued switch prompt", |s| matches!(s.prompt, Some(Prompt::SwitchWithChanges { .. })));
    e.write(".git/resume-commit", "");
    e.wait_for_commit("helper test");
}

#[test]
fn init_repo_runs_publish_after_opening() {
    let e = setup(Settings::default());
    let path = e._home.path().join("new-repo");
    e.ctrl.send(Action::InitRepo {
        path: path.clone(),
        readme: true,
        gitignore: None,
        license: None,
        publish: Some(PublishOptions { name: "new-repo".into(), description: String::new(), private: true, org: None }),
    });
    // Reaching the publish path on the opened repo gives the sign-in error without making a network call.
    e.wait("publish requested after open", |s| {
        s.repo.as_ref().is_some_and(|r| r.paths.workdir.ends_with("new-repo"))
            && s.errors.iter().any(|e| e.title == "Couldn't publish" && e.fix == Some(ErrorFix::SignInAgain))
    });
    assert_eq!(git(&e.env, &path, &["log", "-1", "--format=%s"]).trim(), "Initial commit");
}

#[cfg(unix)]
#[test]
fn closing_compare_during_preview_does_not_reopen_it() {
    let e = with_git_wrapper(
        r#"#!/bin/sh
case " $* " in
  *" merge-tree "*)
    touch .git/preview-started
    while [ ! -f .git/resume-preview ]; do sleep 0.01; done
    git "$@"
    result=$?
    touch .git/preview-completed
    exit "$result"
    ;;
esac
exec git "$@"
"#,
    );
    e.ctrl.send(Action::CreateBranchFrom { name: "feature".into(), oid: e.git(&["rev-parse", "HEAD"]).trim().into(), checkout: false });
    e.wait("feature loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature")));
    e.ctrl.send(Action::Compare(Some("feature".into())));
    wait_for_path(&e.repo.join(".git/preview-started"));
    e.ctrl.send(Action::Compare(None));
    e.wait("compare closed", |s| s.repo.as_ref().is_some_and(|r| r.compare.is_none()));
    e.write(".git/resume-preview", "");
    wait_for_path(&e.repo.join(".git/preview-completed"));
    e.idle();
    assert!(e.ctrl.snapshot().repo.as_ref().unwrap().compare.is_none());
}

#[cfg(unix)]
#[test]
fn switching_repos_rejects_the_previous_refs_snapshot() {
    let e = with_git_wrapper(
        r#"#!/bin/sh
case " $* " in
  *" log -g "*" refs/stash "*)
    if mv .git/pause-refs .git/refs-started 2>/dev/null; then
      attempts=0
      while [ ! -f .git/resume-refs ] && [ "$attempts" -lt 500 ]; do
        sleep 0.01
        attempts=$((attempts + 1))
      done
    fi
    ;;
esac
exec git "$@"
"#,
    );
    let other = e.other_repo(&[]);
    e.add_and_select(&other);
    e.select_path(&e.repo);
    e.wait("refs loaded", |s| s.repo.as_ref().is_some_and(|r| !r.branches.is_empty()));
    e.write(".git/pause-refs", "");
    e.ctrl.send(Action::CreateTag { name: "refresh-refs".into(), oid: e.git(&["rev-parse", "HEAD"]).trim().into() });
    wait_for_path(&e.repo.join(".git/refs-started"));
    e.select_path(&other);
    e.git(&["branch", "new-ref"]);
    e.select_path(&e.repo);
    let has_new_ref = |s: &AppState| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "new-ref"));
    e.wait("new refs snapshot", has_new_ref);
    e.write(".git/resume-refs", "");
    e.idle();
    assert!(has_new_ref(&e.ctrl.snapshot()));
}

// ------------------------------------------------------------------
// Phase 2 Track 2A: undo safety.

// R-23: the Undo banner undoes the commit it was shown for; if another tool
// committed since, Undo refuses instead of dropping that commit.
#[test]
fn undo_commit_refuses_after_external_commit() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ours\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Ours".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))).unwrap_or(false));
    e.idle();
    let s = e.ctrl.snapshot();
    let Some(UndoBanner::Commit { oid, branch, .. }) = s.repo.as_ref().unwrap().undo.clone() else { panic!() };
    std::fs::write(e.repo.join("b.txt"), "theirs\n").unwrap();
    e.git(&["add", "b.txt"]);
    e.git(&["commit", "-q", "-m", "Theirs"]);
    let theirs = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::UndoLastCommit { expected: oid, branch });
    e.wait("undo refused", |s| s.errors.iter().any(|x| x.title == "Couldn't undo the commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), theirs);
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "");
}

// R-60 + A3: undoing the first commit deletes the branch ref; it's backed up,
// and undoing that backup brings back the branch, the commit and a clean
// index.
#[test]
fn undo_first_commit_is_backed_up_and_restorable() {
    let e = setup(Settings::default());
    e.open();
    let root = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::UndoLastCommit { expected: root.clone(), branch: Some("refs/heads/main".into()) });
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).map(|m| m.0 == "first").unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["for-each-ref", "refs/heads/"]).trim(), "", "branch main should be unborn");
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.action == "Undo commit")).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let b = s.repo.as_ref().unwrap().backups.iter().find(|b| b.action == "Undo commit").cloned().unwrap();
    assert_eq!(b.refs[0].name, "refs/heads/main");
    assert_eq!(b.refs[0].old.as_deref(), Some(root.as_str()));
    assert_eq!(b.refs[0].new, None);

    e.ctrl.send(Action::UndoRewrite(b.id.clone()));
    e.wait("restored", |s| s.toasts.iter().any(|(_, t)| t == "Undid undo commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), root);
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "", "index should match the restored commit");
    let s = e.ctrl.snapshot();
    assert!(s.errors.is_empty(), "{:?}", s.errors.iter().map(|x| &x.message).collect::<Vec<_>>());
}

/// A `git` wrapper that, once `marker` exists, commits on top of HEAD right
/// before `git commit --amend` runs and writes that commit to `marker.done`:
/// another tool committing mid-amend.
#[cfg(unix)]
fn racing_git(dir: &Path, marker: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let real = String::from_utf8(std::process::Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
    let p = dir.join("racing-git");
    let m = marker.display();
    std::fs::write(
        &p,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" commit "*"--amend"*)
    if [ -f "{m}" ]; then
      rm -f "{m}"
      t=$(env -u GIT_INDEX_FILE "{real}" rev-parse "HEAD^{{tree}}")
      h=$(env -u GIT_INDEX_FILE "{real}" rev-parse HEAD)
      c=$(env -u GIT_INDEX_FILE "{real}" commit-tree -p "$h" -m external "$t" </dev/null)
      env -u GIT_INDEX_FILE "{real}" update-ref -m external HEAD "$c" "$h"
      echo "$c" > "{m}.done"
    fi
    ;;
esac
exec "{real}" "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

// R-48: an amend that raced another tool's commit replaced that commit. Undo
// must bring it back (a backup at the replaced commit), and "Undo last
// commit" — which would drop it — isn't offered.
#[cfg(unix)]
#[test]
fn amend_race_backs_up_the_replaced_commit() {
    let mut fake = PathBuf::new();
    let mut marker = PathBuf::new();
    let e = setup_with(Settings::default(), false, |settings, home| {
        marker = home.join("race");
        fake = racing_git(home, &marker);
        settings.git.path = Some(fake.clone());
    });
    e.write("a.txt", "second\n");
    e.git(&["commit", "-q", "-am", "second"]);
    let second = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    let fake2 = fake.clone();
    e.wait("racing git in use", move |s| s.git.path.as_deref() == Some(fake2.as_path()));
    e.write("b.txt", "b\n");
    e.refresh();
    std::fs::write(&marker, "").unwrap();
    e.ctrl.send(Action::Commit { summary: "Second amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("race notice", |s| s.notices.iter().any(|n| n.text.contains("while gh-rustop was amending")));
    e.idle();
    let external = std::fs::read_to_string(marker.with_extension("done")).unwrap().trim().to_string();
    assert_ne!(external, second);
    let s = e.ctrl.snapshot();
    let n = s.notices.iter().find(|n| n.text.contains("while gh-rustop was amending")).unwrap();
    assert!(!n.actions.iter().any(|(_, a)| matches!(a, Action::UndoLastCommit { .. })), "Undo last commit must not be offered");
    let Some((_, Action::UndoRewrite(nid))) = n.actions.first().cloned() else { panic!("no Undo amend action: {:?}", n.actions) };
    let Some(UndoBanner::Rewrite { backup_id, .. }) = s.repo.as_ref().unwrap().undo.clone() else { panic!("no rewrite banner") };
    assert_eq!(nid, backup_id);
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.id == backup_id)).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let b = s.repo.as_ref().unwrap().backups.iter().find(|b| b.id == backup_id).cloned().unwrap();
    assert_eq!(b.refs[0].old.as_deref(), Some(external.as_str()), "backup must point at the replaced external commit");

    e.ctrl.send(Action::UndoRewrite(backup_id));
    e.wait("undone", |s| s.toasts.iter().any(|(_, t)| t == "Undid amend"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), external, "undo should restore the external commit, not drop it");
}

// R-60: an ordinary "Undo last commit" is backed up too, and undoing that
// backup re-creates the commit (new and modified files) with a clean index.
#[test]
fn undo_commit_backup_restores_commit() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "changed\n");
    e.write("c.txt", "new\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Second".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))).unwrap_or(false));
    e.idle();
    let s = e.ctrl.snapshot();
    let Some(UndoBanner::Commit { oid, branch, .. }) = s.repo.as_ref().unwrap().undo.clone() else { panic!() };
    e.ctrl.send(Action::UndoLastCommit { expected: oid.clone(), branch });
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).map(|m| m.0 == "Second").unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["log", "--format=%s"]).trim(), "first");
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.action == "Undo commit")).unwrap_or(false));
    let s = e.ctrl.snapshot();
    let b = s.repo.as_ref().unwrap().backups.iter().find(|b| b.action == "Undo commit").cloned().unwrap();
    e.ctrl.send(Action::UndoRewrite(b.id));
    e.wait("restored", |s| s.toasts.iter().any(|(_, t)| t == "Undid undo commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), oid);
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "");
}

fn prepared_rebase_dirs(repo: &Path) -> Vec<String> {
    std::fs::read_dir(repo.join(".git"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("gh-rustop-rebase-"))
        .collect()
}

fn undo_banner(e: &Env) -> Option<UndoBanner> {
    e.ctrl.snapshot().repo.as_ref().and_then(|r| r.undo.clone())
}

fn backups_with(e: &Env, action: &str) -> Vec<gh_rustop_state::git::backup::Backup> {
    e.ctrl.snapshot().repo.as_ref().map(|r| r.backups.iter().filter(|b| b.action == action).cloned().collect()).unwrap_or_default()
}

// R-25 + R-26: a squash that stops on a conflict keeps the user's message
// through Continue, cleans up its prepared folder, completes the backup and
// offers a working Undo.
#[test]
fn conflicting_squash_keeps_message_and_offers_undo() {
    let e = setup(Settings::default());
    let lines = |l2: &str, l8: &str| format!("1\n{l2}\n3\n4\n5\n6\n7\n{l8}\n9\n10\n");
    e.write("b.txt", &lines("a", "p"));
    e.git(&["add", "b.txt"]);
    e.git(&["commit", "-q", "-m", "c1"]);
    let c1 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("b.txt", &lines("b", "p"));
    e.git(&["commit", "-q", "-am", "c2"]);
    e.write("b.txt", &lines("c", "q"));
    e.git(&["commit", "-q", "-am", "c3"]);
    let c3 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    let before = c3.clone();
    e.open();
    e.ctrl.send(Action::SquashCommits { target: c1, sources: vec![c3], message: "#7 combined\n\nkept body".into() });
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    assert_eq!(prepared_rebase_dirs(&e.repo).len(), 1, "messages must outlive the paused rebase");
    e.write("b.txt", &lines("a", "q"));
    e.refresh();
    e.wait("resolved", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.unresolved().is_empty()));
    e.ctrl.send(Action::ContinueOperation);
    e.wait("undo offered", |s| s.repo.as_ref().map(|r| r.conflicts.is_none() && matches!(r.undo, Some(UndoBanner::Rewrite { .. }))).unwrap_or(false));
    e.idle();
    assert_eq!(e.git(&["log", "--format=%B", "-1", "HEAD~1"]).trim(), "#7 combined\n\nkept body");
    assert_eq!(e.git(&["log", "--format=%s"]).trim(), "c2\n#7 combined\nfirst");
    assert!(prepared_rebase_dirs(&e.repo).is_empty(), "{:?}", prepared_rebase_dirs(&e.repo));
    let Some(UndoBanner::Rewrite { backup_id, moved_ref, .. }) = undo_banner(&e) else { panic!() };
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.id == backup_id)).unwrap_or(false));
    let b = backups_with(&e, "Squash").into_iter().find(|b| b.id == backup_id).unwrap();
    assert_eq!(b.refs[0].new.as_deref(), Some(e.git(&["rev-parse", "HEAD"]).trim()));
    assert_eq!(moved_ref, None);
    e.ctrl.send(Action::UndoRewrite(backup_id));
    e.wait("undone", |s| s.toasts.iter().any(|(_, t)| t == "Undid squash"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), before);
}

// R-26: aborting a paused rewrite leaves no do-nothing backup behind.
#[test]
fn aborted_rewrite_drops_its_noop_backup() {
    let e = setup(Settings::default());
    e.write("a.txt", "2\n");
    e.git(&["commit", "-q", "-am", "two"]);
    let c2 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("a.txt", "3\n");
    e.git(&["commit", "-q", "-am", "three"]);
    let c3 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    // Moving "three" below "two" conflicts.
    e.ctrl.send(Action::MoveCommit { oid: c3.clone(), to: c2 });
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    e.ctrl.send(Action::AbortOperation);
    e.wait("aborted", |s| s.toasts.iter().any(|(_, t)| t == "Aborted"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), c3);
    assert!(prepared_rebase_dirs(&e.repo).is_empty());
    assert!(e.git(&["for-each-ref", "refs/gh-rustop/backup/"]).trim().is_empty(), "no backup refs should remain");
    assert!(backups_with(&e, "Reorder").is_empty());
}

// R-15: Restore never moves a branch checked out in another worktree.
#[test]
fn restore_refuses_branch_checked_out_in_other_worktree() {
    let e = setup(Settings::default());
    let first = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["branch", "feature"]);
    e.open();
    e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: false, force: false });
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.action == "Delete branch")).unwrap_or(false));
    e.idle();
    let b = backups_with(&e, "Delete branch").remove(0);
    e.write("a.txt", "second\n");
    e.git(&["commit", "-q", "-am", "second"]);
    let second = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    let wt = e._home.path().join("wt");
    e.git(&["worktree", "add", "-q", "-b", "feature", wt.to_str().unwrap(), "HEAD"]);
    e.refresh();
    e.ctrl.send(Action::RestoreBackup(b.id));
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't restore the backup" && x.message.contains("another worktree")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/feature"]).trim(), second);
    assert_ne!(first, second);
}

// R-27: restoring an Amend backup after another commit re-syncs that
// commit's paths too, leaving nothing staged.
#[test]
fn restore_amend_after_later_commit_unstages_its_paths() {
    let e = setup(Settings::default());
    e.open();
    let first = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("b.txt", "b\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "first amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("amended", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))).unwrap_or(false));
    e.idle();
    let Some(UndoBanner::Rewrite { backup_id, .. }) = undo_banner(&e) else { panic!() };
    e.write("c.txt", "c\n");
    e.git(&["add", "c.txt"]);
    e.git(&["commit", "-q", "-m", "later"]);
    e.refresh();
    e.wait("backup listed", |s| s.repo.as_ref().map(|r| r.backups.iter().any(|b| b.id == backup_id)).unwrap_or(false));
    e.ctrl.send(Action::RestoreBackup(backup_id));
    e.wait("restored", |s| s.toasts.iter().any(|(_, t)| t == "Restored the backup from amend"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), first);
    assert_eq!(e.git(&["diff", "--cached", "--name-only"]).trim(), "", "nothing should stay staged");
    assert_eq!(e.read("c.txt"), "c\n");
}

// R-87: the Undo banner notices when its ref moved.
#[test]
fn undo_banner_disables_when_ref_moves() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ours\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Ours".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))).unwrap_or(false));
    e.idle();
    assert!(matches!(undo_banner(&e), Some(UndoBanner::Commit { moved: false, .. })));
    e.write("b.txt", "theirs\n");
    e.git(&["add", "b.txt"]);
    e.git(&["commit", "-q", "-m", "Theirs"]);
    e.refresh();
    e.wait("commit banner moved", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { moved: true, .. }))));

    let target = e.git(&["rev-parse", "HEAD~1"]).trim().to_string();
    e.ctrl.send(Action::RewordCommit { oid: target, message: "Ours, reworded".into() });
    e.wait("rewrite banner", |s| s.repo.as_ref().map(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))).unwrap_or(false));
    e.idle();
    e.refresh();
    e.wait("not moved", |s| s.repo.as_ref().is_some_and(|r| matches!(&r.undo, Some(UndoBanner::Rewrite { moved_ref: None, .. })) && !r.backups.is_empty()));
    e.write("c.txt", "later\n");
    e.git(&["add", "c.txt"]);
    e.git(&["commit", "-q", "-m", "Later"]);
    e.refresh();
    e.wait("rewrite banner moved", |s| s.repo.as_ref().is_some_and(|r| matches!(&r.undo, Some(UndoBanner::Rewrite { moved_ref: Some(m), .. }) if m == "main")));
}

// R-30: a force-push confirmation for one branch never pushes another.
#[test]
fn force_push_refuses_after_switching_branch() {
    let e = setup(Settings::default());
    e.open();
    let head = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "-b", "other"]);
    e.refresh();
    e.wait("on other", |s| s.repo.as_ref().and_then(|r| r.current_branch()) == Some("other"));
    e.ctrl.send(Action::ForcePush {
        branch: "main".into(),
        local_oid: head.clone(),
        remote: "origin".into(),
        remote_branch: "main".into(),
        upstream_oid: head,
    });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't force push" && x.message.contains("main")));
    e.idle();
    assert!(backups_with(&e, "Force push").is_empty());
}

fn add_bare_remote(e: &Env) -> PathBuf {
    let bare = e._home.path().join("remote.git");
    git(&e.env, e._home.path(), &["init", "-q", "--bare", bare.to_str().unwrap()]);
    e.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    bare
}

// R-31 + R-90: deleting an unmerged branch asks first (`-d`), leaves no
// junk backup, and the confirmed `-D` backs up the remote-tracking ref too.
#[test]
fn delete_unmerged_branch_asks_then_backs_up_remote() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "pushed\n");
    e.git(&["add", "f.txt"]);
    e.git(&["commit", "-q", "-m", "pushed"]);
    e.git(&["push", "-q", "-u", "origin", "feature"]);
    let pushed = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("f.txt", "local only\n");
    e.git(&["commit", "-q", "-am", "local only"]);
    let local = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature" && b.upstream_remote.is_some())));
    e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: true, force: false });
    e.wait("force prompt", |s| matches!(&s.prompt, Some(Prompt::ForceDeleteBranch { name, delete_remote: true }) if name == "feature"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/feature"]).trim(), local);
    assert!(e.git(&["for-each-ref", "refs/gh-rustop/backup/"]).trim().is_empty(), "the refused -d must not leave a backup");
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("deleted", |s| s.toasts.iter().any(|(_, t)| t.starts_with("Branch deleted")));
    e.idle();
    assert_eq!(e.git(&["branch", "--list", "feature"]).trim(), "");
    assert!(!git(&e.env, &bare, &["for-each-ref", "refs/heads/"]).contains("feature"));
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Delete branch")));
    let bs = backups_with(&e, "Delete branch");
    assert_eq!(bs.len(), 1);
    let refs: Vec<(String, Option<String>)> = bs[0].refs.iter().map(|r| (r.name.clone(), r.old.clone())).collect();
    assert_eq!(refs, vec![("refs/heads/feature".into(), Some(local)), ("refs/remotes/origin/feature".into(), Some(pushed))]);
}

// R-91: a refused squash merge leaves no operation record (no phantom
// conflict banner).
#[test]
fn refused_squash_merge_clears_operation() {
    let e = setup(Settings::default());
    e.open();
    e.ctrl.send(Action::MergeBranch { branch: "no-such-branch".into(), squash: true });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't merge"));
    e.idle();
    e.refresh();
    e.idle();
    let s = e.ctrl.snapshot();
    assert!(s.repo.as_ref().unwrap().conflicts.is_none(), "phantom conflict state: {:?}", s.repo.as_ref().unwrap().conflicts.as_ref().map(|c| c.op.clone()));
}

// ------------------------------------------------------------------
// Phase 2 cross-model review (Tracks 2A/2C).

// A3: restoring the "Undo commit" backup of a first commit re-syncs only that
// commit's paths; a file staged on the unborn branch stays staged.
#[test]
fn unborn_restore_keeps_unrelated_staged_file() {
    let e = setup(Settings::default());
    e.open();
    let root = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::UndoLastCommit { expected: root.clone(), branch: Some("refs/heads/main".into()) });
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).is_some_and(|m| m.0 == "first"));
    e.idle();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Undo commit")));
    let b = backups_with(&e, "Undo commit").remove(0);
    // Staged, then deleted from the working tree: `AD`.
    e.write("x.txt", "staged only\n");
    e.git(&["add", "x.txt"]);
    std::fs::remove_file(e.repo.join("x.txt")).unwrap();
    e.refresh();
    e.ctrl.send(Action::UndoRewrite(b.id));
    e.wait("restored", |s| s.toasts.iter().any(|(_, t)| t == "Undid undo commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), root);
    assert_eq!(e.git(&["status", "--porcelain"]).trim_end(), "AD x.txt", "the unrelated staged file must stay staged");
}

// R-23/R-87: switching to another branch at the same commit disables the
// Undo banner, and Undo refuses without moving either branch.
#[test]
fn undo_commit_refuses_after_switch_at_same_oid() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ours\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Ours".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))));
    e.idle();
    let Some(UndoBanner::Commit { oid, branch, moved: false, .. }) = undo_banner(&e) else { panic!("no commit banner") };
    assert_eq!(branch.as_deref(), Some("refs/heads/main"));
    e.git(&["checkout", "-q", "-b", "other"]);
    e.refresh();
    e.wait("banner moved", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { moved: true, .. }))));
    e.ctrl.send(Action::UndoLastCommit { expected: oid.clone(), branch });
    e.wait("undo refused", |s| s.errors.iter().any(|x| x.title == "Couldn't undo the commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/other"]).trim(), oid);
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), oid);
}

// R-60: a backup of a detached HEAD never resets the branch HEAD is on now.
#[test]
fn detached_head_backup_refuses_restore_onto_branch() {
    let e = setup(Settings::default());
    let first = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "--detach"]);
    e.write("a.txt", "detached\n");
    e.git(&["commit", "-q", "-am", "detached"]);
    let detached = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    e.ctrl.send(Action::UndoLastCommit { expected: detached.clone(), branch: None });
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).is_some_and(|m| m.0 == "detached"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), first);
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Undo commit")));
    let b = backups_with(&e, "Undo commit").remove(0);
    assert_eq!(b.refs[0].name, "HEAD");
    e.git(&["checkout", "-q", "main"]);
    e.refresh();
    e.ctrl.send(Action::RestoreBackup(b.id));
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't restore the backup" && x.message.contains("detached HEAD")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), first, "main must not be reset to the detached commit");
}

// R-15: a linked worktree that is mid-rebase (detached) still holds its
// branch; Restore must not move it.
#[test]
fn restore_refuses_branch_being_rebased_in_other_worktree() {
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "side"]);
    e.write("a.txt", "side\n");
    e.git(&["commit", "-q", "-am", "side1"]);
    let side1 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("b.txt", "b\n");
    e.git(&["add", "b.txt"]);
    e.git(&["commit", "-q", "-m", "side2"]);
    e.open();
    e.ctrl.send(Action::ResetToCommit(side1.clone()));
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Reset to here")));
    e.idle();
    let b = backups_with(&e, "Reset to here").remove(0);
    e.git(&["stash", "-u", "-q"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "main\n");
    e.git(&["commit", "-q", "-am", "main2"]);
    let wt = e._home.path().join("rebasing-wt");
    e.git(&["worktree", "add", "-q", wt.to_str().unwrap(), "side"]);
    let out =
        std::process::Command::new("git").current_dir(&wt).envs(e.env.iter().map(|(k, v)| (k.as_str(), v.as_str()))).args(["rebase", "main"]).output().unwrap();
    assert!(!out.status.success(), "expected a rebase conflict");
    e.refresh();
    e.ctrl.send(Action::RestoreBackup(b.id));
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't restore the backup" && x.message.contains("another worktree")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/side"]).trim(), side1);
}

// R-30: a confirmation pins the local commit; new local commits since mean
// nothing is pushed.
#[test]
fn force_push_refuses_changed_local_oid() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["push", "-q", "-u", "origin", "main"]);
    let confirmed = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.current_branch_info().is_some_and(|b| b.upstream_remote.is_some())));
    e.write("a.txt", "newer\n");
    e.git(&["commit", "-q", "-am", "newer"]);
    e.refresh();
    e.ctrl.send(Action::ForcePush {
        branch: "main".into(),
        local_oid: "0".repeat(40),
        remote: "origin".into(),
        remote_branch: "main".into(),
        upstream_oid: confirmed.clone(),
    });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't force push" && x.message.contains("new commits")));
    e.idle();
    assert_eq!(git(&e.env, &bare, &["rev-parse", "refs/heads/main"]).trim(), confirmed);
    assert!(backups_with(&e, "Force push").is_empty());
    // A different upstream than confirmed is refused too.
    e.ctrl.send(Action::ForcePush {
        branch: "main".into(),
        local_oid: e.git(&["rev-parse", "HEAD"]).trim().to_string(),
        remote: "origin".into(),
        remote_branch: "elsewhere".into(),
        upstream_oid: confirmed.clone(),
    });
    e.wait("refused upstream", |s| s.errors.iter().any(|x| x.title == "Couldn't force push" && x.message.contains("upstream")));
    e.idle();
    assert_eq!(git(&e.env, &bare, &["rev-parse", "refs/heads/main"]).trim(), confirmed);
}

// R-31: deleting the remote branch backs up the server's actual tip (even
// when the tracking ref is stale) and leases the delete on it.
#[test]
fn delete_remote_branch_backs_up_server_tip() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "pushed\n");
    e.git(&["add", "f.txt"]);
    e.git(&["commit", "-q", "-m", "pushed"]);
    e.git(&["push", "-q", "-u", "origin", "feature"]);
    let pushed = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    // Someone else pushes a commit we've never fetched.
    let tree = git(&e.env, &bare, &["rev-parse", &format!("{pushed}^{{tree}}")]).trim().to_string();
    let server = git(&e.env, &bare, &["-c", "user.name=O", "-c", "user.email=o@example.com", "commit-tree", "-p", &pushed, "-m", "server only", &tree])
        .trim()
        .to_string();
    git(&e.env, &bare, &["update-ref", "refs/heads/feature", &server]);
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature" && b.upstream_remote.is_some())));
    e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: true, force: true });
    e.wait("deleted", |s| s.toasts.iter().any(|(_, t)| t.starts_with("Branch deleted")));
    e.idle();
    assert!(!git(&e.env, &bare, &["for-each-ref", "refs/heads/"]).contains("feature"));
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Delete branch")));
    let b = backups_with(&e, "Delete branch").remove(0);
    let refs: Vec<(String, Option<String>)> = b.refs.iter().map(|r| (r.name.clone(), r.old.clone())).collect();
    assert_eq!(refs, vec![("refs/heads/feature".into(), Some(pushed)), ("refs/remotes/origin/feature".into(), Some(server.clone()))]);
    let kept = e.git(&["rev-parse", &format!("refs/gh-rustop/backup/{}/refs/remotes/origin/feature", b.id)]);
    assert_eq!(kept.trim(), server, "the server's commit must be kept locally");
    assert_eq!(e.git(&["for-each-ref", "refs/gh-rustop/tmp/"]).trim(), "", "temporary fetch refs must be removed");
}

// R-31: a remote branch that's already gone is skipped cleanly.
#[test]
fn delete_branch_skips_remote_already_gone() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["branch", "feature"]);
    e.git(&["push", "-q", "-u", "origin", "feature"]);
    git(&e.env, &bare, &["update-ref", "-d", "refs/heads/feature"]);
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature" && b.upstream_remote.is_some())));
    e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: true, force: false });
    e.wait("deleted", |s| s.toasts.iter().any(|(_, t)| t.starts_with("Branch deleted")));
    e.idle();
    assert_eq!(e.git(&["branch", "--list", "feature"]).trim(), "");
    let b = backups_with(&e, "Delete branch").remove(0);
    assert_eq!(b.refs.len(), 1, "{:?}", b.refs);
    assert!(e.ctrl.snapshot().errors.is_empty());
}

// R-26: an already up-to-date rebase leaves no backup and no Undo banner.
#[test]
fn noop_rebase_leaves_no_backup() {
    let e = setup(Settings::default());
    e.git(&["branch", "base"]);
    e.open();
    e.ctrl.send(Action::RebaseOnto("base".into()));
    e.wait("nothing changed", |s| s.toasts.iter().any(|(_, t)| t == "Nothing changed"));
    e.idle();
    assert!(undo_banner(&e).is_none());
    assert!(backups_with(&e, "Rebase").is_empty());
    assert_eq!(e.git(&["for-each-ref", "refs/gh-rustop/backup/"]).trim(), "");
}

// R-25/R-26: a rebase paused by gh-rustop and aborted in a terminal leaves
// no stale pending backup: it's reconciled (and, as a no-op, dropped).
#[test]
fn external_abort_reconciles_pending_backup() {
    let e = setup(Settings::default());
    e.write("a.txt", "2\n");
    e.git(&["commit", "-q", "-am", "two"]);
    let c2 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("a.txt", "3\n");
    e.git(&["commit", "-q", "-am", "three"]);
    let c3 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    e.ctrl.send(Action::MoveCommit { oid: c3.clone(), to: c2 });
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Reorder")));
    e.git(&["rebase", "--abort"]);
    e.refresh();
    e.wait("reconciled", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none() && !r.backups.iter().any(|b| b.action == "Reorder")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), c3);
    assert!(prepared_rebase_dirs(&e.repo).is_empty());
    assert_eq!(e.git(&["for-each-ref", "refs/gh-rustop/backup/"]).trim(), "");
}
