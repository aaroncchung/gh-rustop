//! Action → state tests against real Git repos in temp folders.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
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

struct RepoTemplate {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

fn collect_tree(base: &Path, dir: &Path, dirs: &mut Vec<PathBuf>, files: &mut Vec<(PathBuf, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap().to_path_buf();
        if path.is_dir() {
            dirs.push(rel);
            collect_tree(base, &path, dirs, files);
        } else {
            if path.extension().is_some_and(|e| e == "sample") && path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "hooks") {
                continue;
            }
            files.push((rel, std::fs::read(&path).unwrap()));
        }
    }
}

fn materialize_template(tpl: &RepoTemplate, dest: &Path) {
    std::fs::create_dir_all(dest).unwrap();
    for d in &tpl.dirs {
        std::fs::create_dir_all(dest.join(d)).unwrap();
    }
    for (rel, bytes) in &tpl.files {
        std::fs::write(dest.join(rel), bytes).unwrap();
    }
}

fn empty_repo_template() -> &'static RepoTemplate {
    static TEMPLATE: OnceLock<RepoTemplate> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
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
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect_tree(&repo, &repo, &mut dirs, &mut files);
        RepoTemplate { dirs, files }
    })
}

fn base_repo_template() -> &'static RepoTemplate {
    static TEMPLATE: OnceLock<RepoTemplate> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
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
        materialize_template(empty_repo_template(), &repo);
        std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        git(&env, &repo, &["add", "-A"]);
        git(&env, &repo, &["commit", "-q", "-m", "first"]);
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect_tree(&repo, &repo, &mut dirs, &mut files);
        RepoTemplate { dirs, files }
    })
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
    materialize_template(base_repo_template(), &repo);
    let dirs = AppDirs { config: home.path().join("cfg"), data: home.path().join("data"), cache: home.path().join("cache") };
    let exe = helper_script(home.path());
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let ctrl = Controller::start_on(
        rt.handle().clone(),
        ControllerConfig { dirs, exe, settings, settings_error: None, in_memory_db: true, git_env: env.clone(), helpers, os_integration: false },
        Arc::new(|| {}),
    );
    Env { _home: home, repo: git::repo::dunce_canonicalize(&repo), env, ctrl, _rt: rt }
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
        assert!(self._rt.block_on(self.ctrl.wait_reads(T)), "timed out waiting for reads after op");
    }
    fn open(&self) {
        self.ctrl.send(Action::Startup);
        self.ctrl.send(Action::AddLocalRepo(self.repo.clone()));
        self.wait("repo selected", |s| s.repo.as_ref().map(|r| r.status_loaded && !r.branches.is_empty()).unwrap_or(false));
    }
    fn refresh(&self) {
        self.ctrl.send(Action::RefreshStatus);
        assert!(self._rt.block_on(self.ctrl.wait_reads(T)), "timed out waiting for status refresh");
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

// The UI's rows, colours and images are cached per allocation: reading the
// same thing again must not replace it.
#[test]
fn refresh_keeps_what_did_not_change() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ONE\ntwo\nthree\n");
    e.refresh();
    e.ctrl.send(Action::SelectFile(Some("a.txt".into())));
    e.wait("diff loaded", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).is_some());
    let shown = || {
        let r = e.ctrl.snapshot().repo.clone().unwrap();
        (r.status.clone(), r.diff.as_ref().unwrap().diff.clone())
    };
    let (status, diff) = shown();
    e.refresh();
    let same = shown();
    assert!(Arc::ptr_eq(&status, &same.0) && Arc::ptr_eq(&diff, &same.1));
    e.write("a.txt", "ONE\nTWO\nthree\n");
    e.refresh();
    e.wait("new diff", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).is_some_and(|d| *d.diff != *diff));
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
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines, on: false, fingerprint: diff_lines_fingerprint(text) });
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
    let first = r.get(0).unwrap().1;
    e.ctrl.send(Action::SelectCommit(Some(first)));
    e.wait("detail", |s| s.repo.as_ref().and_then(|r| r.history.as_ref()).and_then(|h| h.detail.as_ref()).map(|d| d.diff.is_some()).unwrap_or(false));
}

#[test]
fn file_history_opens_the_requested_file_in_a_multi_file_commit() {
    use git::file_history::{FileQuery, FileResult};
    let e = setup(Settings::default());
    e.write("a.txt", "changed\n");
    e.write("z.txt", "target\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-qm", "multiple files"]);
    e.open();
    let id = git::ObjectId::from_hex(e.git(&["rev-parse", "HEAD"]).trim().as_bytes()).unwrap();
    let path = "z.txt".to_string();
    e.ctrl.send(Action::ReadFileHistory(Some(FileQuery::Files(id))));
    e.ctrl.send(Action::ReadFileHistory(Some(FileQuery::Blame { revision: id, path: path.clone() })));
    e.wait("blame replaces file list", |s| {
        let result = s.repo.as_ref().and_then(|r| r.file_read.as_ref()).and_then(|read| read.result.as_ref());
        matches!(result.map(Result::as_deref), Some(Ok(FileResult::Blame { lines, .. })) if lines[0].commit.id == id)
    });
    e.ctrl.send(Action::OpenFileCommit { id, path });
    e.ctrl.send(Action::ReadFileHistory(None));
    e.wait("target diff", |s| {
        let Some(r) = s.repo.as_ref() else { return false };
        let diff = r.history.as_ref().and_then(|h| h.detail.as_ref()?.diff.as_ref());
        s.tab == Tab::History && r.file_read.is_none() && diff.is_some_and(|d| d.path == "z.txt")
    });
}

#[test]
fn graph_follows_options_and_ref_changes() {
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("b.txt", "b\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-q", "-m", "feature work"]);
    e.git(&["checkout", "-q", "main"]);
    e.git(&["tag", "v1"]);
    e.write("a.txt", "main\n");
    e.git(&["commit", "-q", "-am", "main work"]);
    // Add a remote-tracking ref on main so we can check the Remotes toggle too.
    let head_oid = e.git(&["rev-parse", "HEAD"]);
    e.git(&["update-ref", "refs/remotes/origin/main", head_oid.trim()]);
    e.open();
    let graph = |s: &AppState| s.repo.as_ref().and_then(|r| r.graph.clone());
    let rows = |s: &AppState| graph(s).map(|g| (0..g.rows).filter_map(|i| g.row(i).map(|(c, r)| c.summary(r).to_string())).collect::<Vec<_>>());
    let has_label = |s: &AppState, name: &str| graph(s).is_some_and(|g| g.labels.by_commit.values().flatten().any(|l| l.name == name));

    e.ctrl.send(Action::LoadGraph(None));
    e.wait("graph", |s| graph(s).is_some_and(|g| g.done));
    let s = e.ctrl.snapshot();
    let mut all = rows(&s).unwrap();
    all.sort();
    assert_eq!(all, ["feature work", "first", "main work"]);
    let g = graph(&s).unwrap();
    assert!(g.lanes >= 2);
    assert!(has_label(&s, "v1"));
    assert!(has_label(&s, "origin/main"));
    assert!(!s.repo.as_ref().unwrap().graph_wanted());

    // Turning off Remotes and Tags hides their badges on commits that stay in the graph.
    e.ctrl.send(Action::SetGraphOptions(GraphOptions { current_only: false, remotes: false, tags: false }));
    e.wait("no remotes/tags", |s| graph(s).is_some_and(|g| !g.options.remotes && !g.options.tags && g.done));
    let s = e.ctrl.snapshot();
    assert!(!has_label(&s, "v1"));
    assert!(!has_label(&s, "origin/main"));
    assert!(has_label(&s, "main"));

    // Current only: the feature branch drops out of both the graph and the local sidebar scope.
    e.ctrl.send(Action::SetGraphOptions(GraphOptions { current_only: true, ..GraphOptions::default() }));
    e.wait("current only", |s| graph(s).is_some_and(|g| g.options.current_only && g.done));
    let s = e.ctrl.snapshot();
    assert_eq!(rows(&s).unwrap(), ["main work", "first"]);
    assert!(!has_label(&s, "v1"));
    assert!(!has_label(&s, "feature"));
    let r = s.repo.as_ref().unwrap();
    let shown_locals: Vec<&str> = r.branches.iter().filter(|b| r.graph_includes_local(b)).map(|b| b.name.as_str()).collect();
    assert_eq!(shown_locals, ["main"]);

    // A new branch made outside gh-rustop marks the graph stale; the
    // rebuild shows it.
    e.ctrl.send(Action::SetGraphOptions(GraphOptions::default()));
    e.wait("all again", |s| graph(s).is_some_and(|g| !g.options.current_only && g.done));
    e.git(&["checkout", "-q", "-b", "later", "feature"]);
    e.write("c.txt", "c\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-q", "-m", "later work"]);
    e.ctrl.send(Action::WindowFocus(true));
    e.wait("stale", |s| s.repo.as_ref().is_some_and(|r| r.graph_wanted()));
    e.ctrl.send(Action::LoadGraph(None));
    e.wait("rebuilt", |s| rows(s).is_some_and(|r| r.iter().any(|x| x == "later work")));
}

/// `n` commits on main, `c1` first, plus whatever `extra` adds to the stream.
fn import_commits(e: &Env, n: usize) {
    let mut script = String::new();
    for i in 1..=n {
        script.push_str(&format!("commit refs/heads/main\nmark :{i}\ncommitter T <t@e> {} +0000\ndata <<E\nc{i}\nE\n", 1_600_000_000 + i));
        if i > 1 {
            script.push_str(&format!("from :{}\n", i - 1));
        }
        script.push('\n');
    }
    std::fs::write(e.repo.join(".git/import"), script).unwrap();
    let input = std::fs::File::open(e.repo.join(".git/import")).unwrap();
    let ok = std::process::Command::new("git").current_dir(&e.repo).args(["fast-import", "--quiet", "--force"]).stdin(input).status().unwrap().success();
    assert!(ok);
    e.git(&["reset", "-q", "--hard", "main"]);
}

#[test]
fn a_rebuilt_graph_reaches_the_commit_on_screen_and_keeps_its_search() {
    let e = setup(Settings::default());
    import_commits(&e, 1200);
    e.open();
    let graph = |s: &AppState| s.repo.as_ref().and_then(|r| r.graph.clone());
    e.ctrl.send(Action::LoadGraph(None));
    e.wait("graph", |s| graph(s).is_some());
    assert_eq!(graph(&e.ctrl.snapshot()).unwrap().rows, 500, "only what's scrolled to is laid out");
    e.ctrl.send(Action::LoadGraphMore);
    e.wait("more", |s| graph(s).is_some_and(|g| g.rows == 1000));
    let anchor = graph(&e.ctrl.snapshot()).unwrap().row(900).unwrap().1.id;

    // The search covers rows that aren't laid out, and no others match.
    e.ctrl.send(Action::SearchGraph("c12".into()));
    e.wait("searched", |s| graph(s).and_then(|g| g.search).is_some_and(|s| s.done));
    let g = graph(&e.ctrl.snapshot()).unwrap();
    let hits = g.search.clone().unwrap().results;
    assert_eq!(hits.len(), 1 + 10 + 1); // c12, c120..c129, c1200
    let shown: Vec<String> =
        (0..g.rows).filter_map(|i| g.row(i)).filter(|(_, r)| hits.contains(r.walk_index as usize)).map(|(c, r)| c.summary(r).to_string()).collect();
    assert_eq!(shown, ["c1200"]);
    assert!(hits.find_from(g.rows, |id| g.find(id).is_none()).is_some());

    e.git(&["commit", "-q", "--allow-empty", "-m", "c12 again"]);
    e.ctrl.send(Action::WindowFocus(true));
    e.wait("stale", |s| s.repo.as_ref().is_some_and(|r| r.graph_wanted()));
    e.ctrl.send(Action::LoadGraph(Some(anchor)));
    e.wait("rebuilt and searched again", |s| {
        graph(s).is_some_and(|new| new.generation != g.generation && new.search.is_some_and(|s| s.done && s.results.len() == hits.len() + 1))
    });
    let g = graph(&e.ctrl.snapshot()).unwrap();
    assert_eq!(g.find(&anchor), Some(901));
    assert!(g.rows > 901);

    e.ctrl.send(Action::SearchGraph(" ".into()));
    e.wait("search ended", |s| graph(s).is_some_and(|g| g.search.is_none()));
}

// ------------------------------------------------------------------
// Phase 3 review: failing tests that prove confirmed defects. They are
// ignored so the normal suite stays green; run with `-- --ignored`.

impl Env {
    /// A second repo with one commit, not yet added.
    fn other_repo(&self, files: &[(&str, &str)]) -> PathBuf {
        let other = self._home.path().join("other");
        materialize_template(empty_repo_template(), &other);
        for (p, c) in files {
            std::fs::write(other.join(p), c).unwrap();
        }
        if !files.is_empty() {
            git(&self.env, &other, &["add", "-A"]);
        }
        git(&self.env, &other, &["commit", "-q", "--allow-empty", "-m", "other first"]);
        git::repo::dunce_canonicalize(&other)
    }
    #[cfg(unix)]
    fn select_path(&self, p: &Path) {
        let s = self.ctrl.snapshot();
        let id = s.repos.iter().find(|r| git::repo::dunce_canonicalize(&r.record.path) == p).expect("repo listed").record.id;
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
    fn gated_pre_commit_hook(&self) {
        let hook = self.repo.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\ntouch .git/hook-started\nwhile [ ! -f .git/resume-hook ]; do sleep 0.01; done\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(unix)]
    fn gated_pre_commit_hook_seq(&self) {
        let hook = self.repo.join(".git/hooks/pre-commit");
        std::fs::write(
            &hook,
            "#!/bin/sh\nif [ ! -f .git/hook-1-started ]; then\n  touch .git/hook-1-started\n  while [ ! -f .git/resume-1 ]; do sleep 0.01; done\nelse\n  touch .git/hook-2-started\n  while [ ! -f .git/resume-2 ]; do sleep 0.01; done\nfi\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(unix)]
    fn wait_for_commit(&self, summary: &str) {
        let start = std::time::Instant::now();
        while start.elapsed() < T {
            if self.git(&["log", "-1", "--format=%s"]).trim() == summary {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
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

    e.ctrl.send(Action::DiscardFiles(vec!["d/x".into(), "a.txt".into()]));
    e.wait("discard refused", |s| s.errors.iter().any(|err| err.message.contains("blocks restoring 'd/x'")));
    e.idle();
    assert_eq!(e.read("d"), "my untracked file\n");
    assert_eq!(e.read("a.txt"), "other edit\n");
    assert!(!e._home.path().join("data/discarded").exists());
}

// R-151/R-152: discarding the blocking file together with the path it blocks
// works; the backup skips `d/x` (nothing is there through a real folder) and
// keeps `d` itself.
#[test]
fn discard_of_blocking_file_and_tracked_child_backs_up_the_file() {
    let e = setup(Settings::default());
    std::fs::create_dir(e.repo.join("d")).unwrap();
    e.write("d/x", "tracked\n");
    e.git(&["add", "d/x"]);
    e.git(&["commit", "-qm", "track d/x"]);
    std::fs::remove_file(e.repo.join("d/x")).unwrap();
    std::fs::remove_dir(e.repo.join("d")).unwrap();
    e.write("d", "my untracked file\n");
    e.open();
    e.ctrl.send(Action::DiscardFiles(vec!["d/x".into(), "d".into()]));
    e.idle();
    let s = e.ctrl.snapshot();
    assert!(s.errors.is_empty(), "{:?}", s.errors.iter().map(|x| &x.message).collect::<Vec<_>>());
    assert_eq!(e.read("d/x"), "tracked\n");
    let id = s.repos[0].record.id;
    let folder = std::fs::read_dir(e._home.path().join("data/discarded").join(id.to_string())).unwrap().next().unwrap().unwrap().path();
    assert_eq!(std::fs::read_to_string(folder.join("d")).unwrap(), "my untracked file\n");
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
    e.gated_pre_commit_hook();
    e.write("a.txt", "one\ntwo\nthree\nfour\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "Add four".into(), description: "".into(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-started"));
    e.add_and_select(&other);
    e.select_path(&e.repo);
    e.write(".git/resume-hook", "");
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
    e.gated_pre_commit_hook();
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "In A".into(), description: "".into(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-started"));
    e.add_and_select(&other);
    e.ctrl.send(Action::SaveDraft { summary: "Draft in B".into(), description: "Keep this".into(), branch: "main".into() });
    e.write(".git/resume-hook", "");
    e.wait_for_commit("In A");
    std::thread::sleep(Duration::from_millis(100));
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

// A draft save queued for a branch that is no longer checked out is dropped,
// not written over the new branch's draft.
#[test]
fn draft_save_for_another_branch_is_dropped() {
    let e = setup(Settings::default());
    e.open();
    e.ctrl.send(Action::SaveDraft { summary: "For topic".into(), description: "".into(), branch: "topic".into() });
    e._rt.block_on(e.ctrl.flush());
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().draft, (String::new(), String::new()));
    e.ctrl.send(Action::SaveDraft { summary: "For main".into(), description: "".into(), branch: "main".into() });
    e._rt.block_on(e.ctrl.flush());
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().draft, ("For main".into(), String::new()));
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

#[cfg(unix)]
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
    e.gated_pre_commit_hook_seq();
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "c1".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.ctrl.send(Action::Commit { summary: "c2".into(), description: "".into(), amend: true, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-1-started"));
    e.write(".git/resume-1", "");
    e.wait_for_commit("c1");
    wait_for_path(&e.repo.join(".git/hook-2-started"));
    // c1's completion must not clear the indicator while c2 still runs.
    assert_eq!(e.busy_label().as_deref(), Some("Amending"), "busy cleared while the amend is still running");
    e.write(".git/resume-2", "");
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
    e.gated_pre_commit_hook();
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "slow".into(), description: "".into(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-started"));
    e.add_and_select(&other);
    assert_eq!(e.busy_label(), None, "A's op shows on B");
    e.select_path(&e.repo);
    assert_eq!(e.busy_label().as_deref(), Some("Committing"), "busy lost on reselect");
    e.write(".git/resume-hook", "");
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

    e.gated_pre_commit_hook();
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "in flight".into(), description: "".into(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-started"));
    e.ctrl.send(Action::RemoveRepo { id, move_to_trash: false });
    e._rt.block_on(e.ctrl.flush());
    assert!(e.ctrl.snapshot().repos.is_empty());
    assert!(discards.is_dir(), "removal ran before the commit finished");
    e.write(".git/resume-hook", "");
    e.wait_for_commit("in flight");
    let start = std::time::Instant::now();
    while discards.exists() && start.elapsed() < T {
        std::thread::sleep(Duration::from_millis(10));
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
    // The refresh only lists stashes when `refs/stash` exists, so make one
    // for the wrapper to pause on.
    e.write("stashed.txt", "stash me\n");
    e.git(&["stash", "push", "-u", "-m", "pause point"]);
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
        push_urls: Vec::new(),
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
    e.wait("force prompt", |s| matches!(&s.prompt, Some(Prompt::ForceDeleteBranch(t)) if t.name == "feature" && t.delete_remote));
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
        push_urls: Vec::new(),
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
        push_urls: Vec::new(),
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

// ------------------------------------------------------------------
// Phase 3.5: state and UI fixes from the fix review.

#[cfg(unix)]
fn errors_of(e: &Env) -> Vec<String> {
    e.ctrl.snapshot().errors.iter().map(|x| format!("{}: {}", x.title, x.message)).collect()
}

fn selected_id(e: &Env) -> i64 {
    e.ctrl.snapshot().selected.expect("a repo is selected")
}

// R-146: undoing an amend re-syncs the index only for paths still matching
// the amended commit; content staged independently since stays staged.
#[test]
fn restoring_amend_backup_keeps_independently_staged_content() {
    let e = setup(Settings::default());
    e.write("a.txt", "second\n");
    e.git(&["commit", "-q", "-am", "second"]);
    let second = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    e.write("b.txt", "b\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "second amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("amended", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    let Some(UndoBanner::Rewrite { backup_id, .. }) = undo_banner(&e) else { panic!("no amend banner") };
    // Staged content that's in neither the amended commit nor the worktree.
    e.write("a.txt", "staged only\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "worktree\n");
    e.write("b.txt", "b staged\n");
    e.git(&["add", "b.txt"]);
    e.write("b.txt", "b worktree\n");
    e.refresh();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.id == backup_id)));
    e.ctrl.send(Action::UndoRewrite(backup_id));
    e.wait("undone", |s| s.toasts.iter().any(|(_, t)| t == "Undid amend"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), second);
    assert_eq!(e.git(&["show", ":a.txt"]), "staged only\n", "staged content was erased");
    assert_eq!(e.git(&["show", ":b.txt"]), "b staged\n", "staged content was erased");
    assert_eq!(e.read("a.txt"), "worktree\n");
}

// R-146: restoring the "Undo commit" backup of a first commit keeps a path
// staged again since the undo.
#[test]
fn restoring_unborn_undo_backup_keeps_restaged_content() {
    let e = setup(Settings::default());
    e.open();
    let root = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::UndoLastCommit { expected: root.clone(), branch: Some("refs/heads/main".into()) });
    e.wait("message restored", |s| s.repo.as_ref().and_then(|r| r.message_restore.as_ref()).is_some_and(|m| m.0 == "first"));
    e.idle();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Undo commit")));
    e.write("a.txt", "staged since\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "worktree\n");
    e.refresh();
    let b = backups_with(&e, "Undo commit").remove(0);
    e.ctrl.send(Action::UndoRewrite(b.id));
    e.wait("restored", |s| s.toasts.iter().any(|(_, t)| t == "Undid undo commit"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), root);
    assert_eq!(e.git(&["show", ":a.txt"]), "staged since\n");
}

// R-146: an Amend restore refuses while a merge has conflicts, so their
// stages are never cleared.
#[test]
fn restoring_amend_backup_refuses_during_conflicts() {
    let e = setup(Settings::default());
    e.write("s.txt", "second\n");
    e.git(&["add", "s.txt"]);
    e.git(&["commit", "-q", "-m", "second"]);
    e.git(&["checkout", "-q", "-b", "other"]);
    e.write("a.txt", "other\n");
    e.git(&["commit", "-q", "-am", "other"]);
    e.git(&["checkout", "-q", "main"]);
    e.open();
    e.write("c.txt", "c\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("amended", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    let Some(UndoBanner::Rewrite { backup_id, .. }) = undo_banner(&e) else { panic!("no amend banner") };
    e.write("a.txt", "mine\n");
    e.git(&["commit", "-q", "-am", "mine"]);
    let out = std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).args(["merge", "other"]).output().unwrap();
    assert!(!out.status.success(), "the merge should conflict");
    e.refresh();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.id == backup_id)));
    e.ctrl.send(Action::RestoreBackup(backup_id));
    e.wait("refused", |s| s.errors.iter().any(|x| x.message.contains("Finish or abort the operation")));
    e.idle();
    assert!(!e.git(&["ls-files", "-u"]).trim().is_empty(), "conflict stages were cleared");
}

// R-148: the force-push confirmation pins the remote's push URL.
#[test]
fn force_push_refuses_when_push_url_changes() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["push", "-q", "-u", "origin", "main"]);
    let pushed = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("a.txt", "rewritten\n");
    e.git(&["commit", "-q", "-a", "--amend", "-m", "rewritten"]);
    e.open();
    e.wait("diverged", |s| s.repo.as_ref().and_then(|r| r.current_branch_info()).is_some_and(|b| b.ahead == 1 && b.behind == 1));
    e.ctrl.send(Action::Push);
    e.wait("force prompt", |s| matches!(s.prompt, Some(Prompt::ForcePush { .. })));
    let Some(Prompt::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls, .. }) = e.ctrl.snapshot().prompt.clone() else {
        unreachable!()
    };
    assert_eq!(push_urls, vec![bare.to_str().unwrap().to_string()]);
    let evil = e._home.path().join("evil.git");
    git(&e.env, e._home.path(), &["init", "-q", "--bare", evil.to_str().unwrap()]);
    e.git(&["remote", "set-url", "--push", "origin", evil.to_str().unwrap()]);
    e.ctrl.send(Action::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't force push" && x.message.contains("pushes to changed")));
    e.idle();
    assert_eq!(git(&e.env, &bare, &["rev-parse", "refs/heads/main"]).trim(), pushed);
    assert_eq!(git(&e.env, &evil, &["for-each-ref"]).trim(), "");
    assert!(backups_with(&e, "Force push").is_empty());
}

fn unmerged_feature_with_upstream(e: &Env) -> (PathBuf, String) {
    let bare = add_bare_remote(e);
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "pushed\n");
    e.git(&["add", "f.txt"]);
    e.git(&["commit", "-q", "-m", "pushed"]);
    e.git(&["push", "-q", "-u", "origin", "feature"]);
    e.write("f.txt", "local only\n");
    e.git(&["commit", "-q", "-am", "local only"]);
    let local = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    (bare, local)
}

// R-149: `-D` deletes only the branch tip and upstream `-d` saw.
#[test]
fn force_delete_refuses_when_branch_or_upstream_changes() {
    let e = setup(Settings::default());
    let (bare, local) = unmerged_feature_with_upstream(&e);
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature" && b.upstream_remote.is_some())));
    let ask = |e: &Env| {
        e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: true, force: false });
        e.wait("force prompt", |s| matches!(&s.prompt, Some(Prompt::ForceDeleteBranch(t)) if t.name == "feature"));
        let Some(Prompt::ForceDeleteBranch(t)) = e.ctrl.snapshot().prompt.clone() else { unreachable!() };
        t
    };
    let t = ask(&e);
    assert_eq!(t.expected_oid, local);
    assert_eq!(t.expected_upstream, Some(("origin".into(), "feature".into())));
    assert_eq!(t.push_urls, vec![bare.to_str().unwrap().to_string()]);

    // The branch is replaced (still unmerged) before confirming.
    e.git(&["checkout", "-q", "feature"]);
    e.write("f.txt", "replaced\n");
    e.git(&["commit", "-q", "-am", "replaced"]);
    let replaced = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    e.refresh();
    e.wait("back on main", |s| s.repo.as_ref().and_then(|r| r.current_branch()) == Some("main"));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("refused", |s| s.errors.iter().any(|x| x.message.contains("changed since you confirmed")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/feature"]).trim(), replaced);
    assert!(git(&e.env, &bare, &["for-each-ref", "refs/heads/"]).contains("feature"));
    assert!(backups_with(&e, "Delete branch").is_empty(), "the refused delete must not leave a backup");

    // The upstream is pointed elsewhere before confirming.
    let t = ask(&e);
    assert_eq!(t.expected_oid, replaced);
    e.git(&["push", "-q", "origin", "main:other"]);
    e.git(&["config", "branch.feature.merge", "refs/heads/other"]);
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("refused", |s| s.errors.iter().any(|x| x.message.contains("upstream of 'feature' changed")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/feature"]).trim(), replaced);
    let server = git(&e.env, &bare, &["for-each-ref", "--format=%(refname)", "refs/heads/"]);
    assert!(server.contains("refs/heads/feature") && server.contains("refs/heads/other"), "{server}");
    assert!(backups_with(&e, "Delete branch").is_empty());
}

// R-153: pause an app rebase, abort it outside, start another rebase: the
// first rebase's messages and backup are never used for the second.
#[test]
fn external_rebase_after_abort_never_reuses_pending_metadata() {
    let e = setup(Settings::default());
    e.write("a.txt", "2\n");
    e.git(&["commit", "-q", "-am", "two"]);
    let c2 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.write("a.txt", "3\n");
    e.git(&["commit", "-q", "-am", "three"]);
    let c3 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["branch", "base", &c2]);
    e.open();
    e.ctrl.send(Action::MoveCommit { oid: c3.clone(), to: c2.clone() });
    e.wait("conflict", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());
    e.idle();
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Reorder")));
    assert!(e.repo.join(".git/rebase-merge/gh-rustop-op-id").is_file(), "the paused rebase is marked");
    assert!(!prepared_rebase_dirs(&e.repo).is_empty());

    // Outside gh-rustop: abort, then start a different rebase that pauses.
    // Unfocus first so the file watcher doesn't observe the brief state
    // between aborting the first rebase and starting the second.
    e.ctrl.send(Action::WindowFocus(false));
    e._rt.block_on(e.ctrl.flush());
    e.git(&["rebase", "--abort"]);
    e.git(&["checkout", "-q", "base"]);
    e.write("a.txt", "X\n");
    e.git(&["commit", "-q", "-am", "x"]);
    e.git(&["checkout", "-q", "main"]);
    // Deterministic on headless CI whatever EDITOR is: the external rebase
    // and the app's Continue (which has no prepared messages for this
    // rebase) both take the message as is.
    e.git(&["config", "core.editor", "true"]);
    let out =
        std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).env("GIT_EDITOR", "true").args(["rebase", "base"]).output().unwrap();
    assert!(!out.status.success(), "the external rebase should stop on a conflict");
    e.refresh();
    // The stale records are cleared while the unrelated rebase is paused.
    let start = std::time::Instant::now();
    while !prepared_rebase_dirs(&e.repo).is_empty() && start.elapsed() < T {
        e.refresh();
    }
    assert!(prepared_rebase_dirs(&e.repo).is_empty(), "stale rebase messages kept");
    e.wait("conflict shown", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some());

    e.write("a.txt", "resolved\n");
    e.refresh();
    e.wait("resolved", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.unresolved().is_empty()));
    e.ctrl.send(Action::ContinueOperation);
    e.wait("finished", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert_eq!(e.git(&["log", "-1", "--format=%s"]).trim(), "three");
    assert!(!matches!(undo_banner(&e), Some(UndoBanner::Rewrite { .. })), "Undo offered for the unrelated rebase");
    e.wait("backups loaded", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Reorder")));
    let b = backups_with(&e, "Reorder").remove(0);
    assert_eq!(b.refs[0].old.as_deref(), Some(c3.as_str()));
    assert_eq!(b.refs[0].new, None, "the first rebase's backup recorded the second rebase's result");
}

// R-154: a squash merge started outside gh-rustop stays in progress after
// its last conflict is resolved.
#[test]
fn external_squash_merge_stays_active_after_resolving() {
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("a.txt", "feature\n");
    e.git(&["commit", "-q", "-am", "feature"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "main\n");
    e.git(&["commit", "-q", "-am", "main"]);
    let out = std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).args(["merge", "--squash", "feature"]).output().unwrap();
    assert!(!out.status.success(), "the squash merge should conflict");
    e.open();
    e.wait("squash conflict", |s| {
        s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.op == gh_rustop_state::git::conflict::OperationKind::SquashMerge)
    });
    e.write("a.txt", "resolved\n");
    e.git(&["add", "a.txt"]);
    e.refresh();
    e.idle();
    e.refresh();
    let s = e.ctrl.snapshot();
    let c = s.repo.as_ref().unwrap().conflicts.as_ref().expect("Continue banner gone while SQUASH_MSG remains");
    assert_eq!(c.op, gh_rustop_state::git::conflict::OperationKind::SquashMerge);
    assert!(e.repo.join(".git/SQUASH_MSG").is_file());
}

// R-155: re-adding a repo whose removal is still queued is refused until
// the removal has run; then it can be added again.
#[cfg(unix)]
#[test]
fn readding_repo_waits_for_queued_removal() {
    let e = setup(Settings::default());
    e.open();
    let id = selected_id(&e);
    e.gated_pre_commit_hook();
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "in flight".into(), description: "".into(), amend: false, co_authors: vec![] });
    wait_for_path(&e.repo.join(".git/hook-started"));
    e.ctrl.send(Action::RemoveRepo { id, move_to_trash: false });
    e.ctrl.send(Action::AddLocalRepo(e.repo.clone()));
    e.wait("re-add refused", |s| s.errors.iter().any(|x| x.message.contains("still being removed")));
    assert!(e.ctrl.snapshot().repos.is_empty(), "{:?}", errors_of(&e));
    e.write(".git/resume-hook", "");
    e.wait_for_commit("in flight");
    let repo = e.repo.clone();
    let start = std::time::Instant::now();
    loop {
        let errs_before = e.ctrl.snapshot().errors.len();
        e.ctrl.send(Action::AddLocalRepo(repo.clone()));
        let r = repo.clone();
        e.wait("re-add attempt settled", move |s| s.repos.iter().any(|x| x.record.path == r) || s.errors.len() > errs_before);
        if e.ctrl.snapshot().repos.iter().any(|x| x.record.path == repo) {
            break;
        }
        assert!(start.elapsed() < T, "repo never finished removing: {:?}", errors_of(&e));
        std::thread::sleep(Duration::from_millis(20));
    }
    let new_id = e.ctrl.snapshot().repos[0].record.id;
    assert_ne!(new_id, id, "R-158: a removed repo's ID is never reused");
}

// R-158: removing the newest repo and adding another gives a fresh ID, so
// in-flight work for the removed repo can't match the new one.
#[test]
fn removed_repo_id_is_never_reused() {
    let e = setup(Settings::default());
    e.open();
    let first = selected_id(&e);
    let other = e.other_repo(&[]);
    e.add_and_select(&other);
    let removed = selected_id(&e);
    assert_ne!(removed, first);
    e.ctrl.send(Action::RemoveRepo { id: removed, move_to_trash: false });
    e.wait("removed", move |s| !s.repos.iter().any(|r| r.record.id == removed));
    let third = e._home.path().join("third");
    std::fs::create_dir_all(&third).unwrap();
    git(&e.env, &third, &["init", "-q", "-b", "main"]);
    git(&e.env, &third, &["commit", "-q", "--allow-empty", "-m", "third"]);
    let third = git::repo::dunce_canonicalize(&third);
    e.add_and_select(&third);
    let id = selected_id(&e);
    assert!(id != removed && id != first, "ID {id} reused (removed {removed})");
}

// R-159: an action scoped to a repo is dropped once another is selected.
#[test]
fn for_repo_action_is_dropped_after_switching_repos() {
    let e = setup(Settings::default());
    e.open();
    let a = selected_id(&e);
    let other = e.other_repo(&[("a.txt", "other\n")]);
    e.add_and_select(&other);
    let b = selected_id(&e);
    std::fs::write(other.join("a.txt"), "dirty\n").unwrap();
    e.write("a.txt", "dirty in a\n");
    e.ctrl.send(Action::RefreshStatus);
    e.wait("dirty", |s| s.repo.as_ref().is_some_and(|r| r.status.is_dirty()));
    e.ctrl.send(Action::ForRepo { repo_id: a, action: Box::new(Action::DiscardFilesNoBackup(vec!["a.txt".into()])) });
    e._rt.block_on(e.ctrl.flush());
    std::thread::sleep(Duration::from_millis(300));
    e._rt.block_on(e.ctrl.flush());
    assert_eq!(std::fs::read_to_string(other.join("a.txt")).unwrap(), "dirty\n", "acted on the newly selected repo");
    assert_eq!(e.read("a.txt"), "dirty in a\n");
    e.ctrl.send(Action::ForRepo { repo_id: b, action: Box::new(Action::DiscardFilesNoBackup(vec!["a.txt".into()])) });
    let p = other.join("a.txt");
    e.wait("discarded in the selected repo", move |_| std::fs::read_to_string(&p).is_ok_and(|c| c == "other\n"));
}

// R-160: if HEAD switches branches before a queued amend runs, nothing is
// amended (so no branch is left without a backup).
#[cfg(unix)]
#[test]
fn amend_refuses_when_branch_switched_before_it_runs() {
    let e = with_git_wrapper(
        r#"#!/bin/sh
case " $* " in
  *" stash push "*)
    if [ -f .git/pause-stash ]; then
      touch .git/stash-started
      while [ ! -f .git/resume-stash ]; do sleep 0.01; done
    fi
    ;;
esac
exec git "$@"
"#,
    );
    let first = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["branch", "topic"]);
    e.write(".git/pause-stash", "");
    e.write("b.txt", "untracked\n");
    e.refresh();
    e.ctrl.send(Action::StashAll);
    wait_for_path(&e.repo.join(".git/stash-started"));
    e.ctrl.send(Action::Commit { summary: "amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    std::thread::sleep(Duration::from_millis(200));
    e.git(&["checkout", "-q", "topic"]);
    e.write(".git/resume-stash", "");
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't amend the commit" && x.message.contains("changed before the amend")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "refs/heads/topic"]).trim(), first);
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), first);
    assert!(backups_with(&e, "Amend").is_empty());
}

// R-161: a post-commit hook that commits again doesn't make Undo target the
// hook's commit.
#[cfg(unix)]
#[test]
fn post_commit_hook_commit_marks_undo_moved() {
    let e = setup(Settings::default());
    e.open();
    write_executable(
        &e.repo.join(".git/hooks/post-commit"),
        "#!/bin/sh\nif [ -z \"$IN_HOOK\" ]; then IN_HOOK=1 env -u GIT_INDEX_FILE git commit -q --allow-empty --no-verify -m hook; fi\n",
    );
    e.write("a.txt", "mine\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "mine".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))));
    e.idle();
    assert_eq!(e.git(&["log", "-1", "--format=%s"]).trim(), "hook");
    let mine = e.git(&["rev-parse", "HEAD~1"]).trim().to_string();
    let Some(UndoBanner::Commit { oid, moved, summary, .. }) = undo_banner(&e) else { panic!("no commit banner") };
    assert_eq!(summary, "mine");
    assert_eq!(oid, mine, "Undo must point at gh-rustop's commit, not the hook's");
    assert!(moved, "Undo must be unavailable while HEAD is past the commit");
}

// R-162: the comparison follows the compared branch: recomputed when it
// moves, closed when it's deleted.
#[test]
fn compare_follows_branch_moves_and_deletion() {
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "1\n");
    e.git(&["add", "f.txt"]);
    e.git(&["commit", "-q", "-m", "f1"]);
    let f1 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    let head = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.open();
    e.ctrl.send(Action::Compare(Some("feature".into())));
    e.wait("compared", |s| s.repo.as_ref().and_then(|r| r.compare.as_ref()).is_some_and(|c| c.ahead.len() == 1 && c.preview.is_some()));
    let c = e.ctrl.snapshot().repo.as_ref().unwrap().compare.clone().unwrap();
    assert_eq!((c.head_oid.as_str(), c.other_oid.as_str()), (head.as_str(), f1.as_str()));

    // Unfocus while moving `feature` externally so the file watcher doesn't
    // observe the temporary checkout to `feature` and close the comparison.
    e.ctrl.send(Action::WindowFocus(false));
    e._rt.block_on(e.ctrl.flush());
    e.git(&["checkout", "-q", "feature"]);
    e.write("f.txt", "2\n");
    e.git(&["commit", "-q", "-am", "f2"]);
    let f2 = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.git(&["checkout", "-q", "main"]);
    e.ctrl.send(Action::WindowFocus(true));
    let f2b = f2.clone();
    e.wait("recompared", move |s| {
        s.repo.as_ref().and_then(|r| r.compare.as_ref()).is_some_and(|c| c.other_oid == f2b && c.ahead.len() == 2 && c.preview.is_some())
    });

    e.git(&["branch", "-D", "feature"]);
    e.ctrl.send(Action::WindowFocus(true));
    e.wait("closed", |s| s.repo.as_ref().is_some_and(|r| r.compare.is_none() && !r.branches.iter().any(|b| b.name == "feature")));
}

// R-157: switching repos while "Stash and continue" runs still finishes the
// confirmed merge on the original repo, and never touches the new one.
#[cfg(unix)]
#[test]
fn stash_and_continue_finishes_on_original_repo_after_switch() {
    let e = with_git_wrapper(
        r#"#!/bin/sh
case " $* " in
  *" stash push "*)
    if [ -f .git/pause-stash ]; then
      touch .git/stash-started
      while [ ! -f .git/resume-stash ]; do sleep 0.01; done
    fi
    ;;
esac
exec git "$@"
"#,
    );
    let other = e.other_repo(&[]);
    git(&e.env, &other, &["switch", "-q", "-c", "feature"]);
    git(&e.env, &other, &["commit", "-q", "--allow-empty", "-m", "other feature"]);
    git(&e.env, &other, &["switch", "-q", "main"]);
    let other_head = git(&e.env, &other, &["rev-parse", "HEAD"]);
    e.add_and_select(&other);
    e.select_path(&e.repo);
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "feature\n");
    e.git(&["add", "f.txt"]);
    e.git(&["commit", "-q", "-m", "feature work"]);
    let feature = e.git(&["rev-parse", "HEAD"]);
    e.git(&["checkout", "-q", "main"]);
    e.write(".git/pause-stash", "");
    e.write("a.txt", "dirty\n");
    e.ctrl.send(Action::RefreshStatus);
    e.wait("dirty repo", |s| s.repo.as_ref().is_some_and(|r| r.status.is_dirty() && r.branches.iter().any(|b| b.name == "feature")));
    e.ctrl.send(Action::MergeBranch { branch: "feature".into(), squash: false });
    e.wait("stash offered", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    wait_for_path(&e.repo.join(".git/stash-started"));
    e.select_path(&other);
    e.write(".git/resume-stash", "");
    let start = std::time::Instant::now();
    while e.git(&["rev-parse", "HEAD"]) != feature && start.elapsed() < T {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(e.git(&["rev-parse", "HEAD"]), feature, "the confirmed merge never ran; errors: {:?}", errors_of(&e));
    assert!(e.git(&["stash", "list"]).contains("!!gh-rustop<main>"));
    e.idle();
    assert_eq!(git(&e.env, &other, &["rev-parse", "HEAD"]), other_head, "the newly selected repo was merged");
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().paths.workdir, other);
}

// R-148: a remote that pushes to several URLs is never force pushed to.
#[test]
fn force_push_refuses_several_push_urls() {
    let e = setup(Settings::default());
    let bare = add_bare_remote(&e);
    e.git(&["push", "-q", "-u", "origin", "main"]);
    let pushed = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    let second = e._home.path().join("second.git");
    git(&e.env, e._home.path(), &["init", "-q", "--bare", second.to_str().unwrap()]);
    e.git(&["config", "--add", "remote.origin.pushurl", bare.to_str().unwrap()]);
    e.git(&["config", "--add", "remote.origin.pushurl", second.to_str().unwrap()]);
    e.write("a.txt", "rewritten\n");
    e.git(&["commit", "-q", "-a", "--amend", "-m", "rewritten"]);
    e.open();
    e.wait("diverged", |s| s.repo.as_ref().and_then(|r| r.current_branch_info()).is_some_and(|b| b.ahead == 1 && b.behind == 1));
    e.ctrl.send(Action::Push);
    e.wait("force prompt", |s| matches!(s.prompt, Some(Prompt::ForcePush { .. })));
    let Some(Prompt::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls, .. }) = e.ctrl.snapshot().prompt.clone() else {
        unreachable!()
    };
    assert_eq!(push_urls.len(), 2);
    e.ctrl.send(Action::ForcePush { branch, local_oid, remote, remote_branch, upstream_oid, push_urls });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't force push" && x.message.contains("more than one URL")));
    e.idle();
    assert_eq!(git(&e.env, &bare, &["rev-parse", "refs/heads/main"]).trim(), pushed);
    assert_eq!(git(&e.env, &second, &["for-each-ref"]).trim(), "");
    assert!(backups_with(&e, "Force push").is_empty());
}

// R-148/R-31: with `pushurl` != `url`, deleting the remote branch leases
// and backs up the tip on the server the delete goes to.
#[test]
fn delete_remote_branch_reads_the_tip_from_the_push_url() {
    let e = setup(Settings::default());
    let (bare, _local) = unmerged_feature_with_upstream(&e);
    let server_tip = git(&e.env, &bare, &["rev-parse", "refs/heads/feature"]).trim().to_string();
    // Fetches come from a mirror that doesn't have the branch.
    let mirror = e._home.path().join("mirror.git");
    git(&e.env, e._home.path(), &["init", "-q", "--bare", mirror.to_str().unwrap()]);
    e.git(&["config", "remote.origin.pushurl", bare.to_str().unwrap()]);
    e.git(&["config", "remote.origin.url", mirror.to_str().unwrap()]);
    e.open();
    e.wait("upstream loaded", |s| s.repo.as_ref().is_some_and(|r| r.branches.iter().any(|b| b.name == "feature" && b.upstream_remote.is_some())));
    e.ctrl.send(Action::DeleteBranch { name: "feature".into(), delete_remote: true, force: false });
    e.wait("force prompt", |s| matches!(&s.prompt, Some(Prompt::ForceDeleteBranch(t)) if t.name == "feature"));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("deleted", |s| s.toasts.iter().any(|t| t.1.contains("Branch deleted")));
    e.idle();
    assert!(!git(&e.env, &bare, &["for-each-ref", "refs/heads/"]).contains("feature"), "the remote branch wasn't deleted");
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.action == "Delete branch")));
    let b = backups_with(&e, "Delete branch").remove(0);
    let remote_entry = b.refs.iter().find(|r| r.name == "refs/remotes/origin/feature").expect("remote tip backed up");
    assert_eq!(remote_entry.old.as_deref(), Some(server_tip.as_str()));
}

// R-152: Recover keeps what is in the way as a create-new copy that never
// overwrites an existing `.before-restore` and keeps its permission bits.
#[cfg(unix)]
#[test]
fn restore_discard_never_overwrites_before_restore_copies() {
    use std::os::unix::fs::PermissionsExt;
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "precious edit\n");
    e.refresh();
    e.ctrl.send(Action::DiscardFiles(vec!["a.txt".into()]));
    e.idle();
    e.ctrl.send(Action::LoadDiscards);
    e.wait("discard recorded", |s| s.recover.len() == 1);
    let id = e.ctrl.snapshot().recover[0].id.clone();
    e.write("a.txt", "in the way\n");
    std::fs::set_permissions(e.repo.join("a.txt"), std::fs::Permissions::from_mode(0o600)).unwrap();
    e.write("a.txt.before-restore", "someone else's\n");
    e.ctrl.send(Action::RestoreDiscard(id));
    e.wait("restored", |s| s.recover.is_empty());
    e.idle();
    assert_eq!(e.read("a.txt"), "precious edit\n");
    assert_eq!(e.read("a.txt.before-restore"), "someone else's\n");
    assert_eq!(e.read("a.txt.before-restore-2"), "in the way\n");
    assert_eq!(std::fs::metadata(e.repo.join("a.txt.before-restore-2")).unwrap().permissions().mode() & 0o7777, 0o600);
}

// R-160: a pre-commit hook that switches to another branch at the same
// commit makes the amend rewrite that branch; it is the one backed up.
#[cfg(unix)]
#[test]
fn amend_backs_up_the_branch_a_hook_switched_to() {
    use std::os::unix::fs::PermissionsExt;
    let e = setup(Settings::default());
    e.open();
    let first = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    let hook = e.repo.join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nenv -u GIT_INDEX_FILE git checkout -q -b other\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    e.write("b.txt", "b\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "first amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("amended", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    let amended = e.git(&["rev-parse", "refs/heads/other"]).trim().to_string();
    assert_ne!(amended, first);
    assert_eq!(e.git(&["rev-parse", "refs/heads/main"]).trim(), first, "main was not the branch amended");
    let Some(UndoBanner::Rewrite { backup_id, .. }) = undo_banner(&e) else { unreachable!() };
    e.wait("backup listed", |s| s.repo.as_ref().is_some_and(|r| r.backups.iter().any(|b| b.id == backup_id)));
    let b = backups_with(&e, "Amend").into_iter().find(|b| b.id == backup_id).unwrap();
    assert_eq!(b.refs.len(), 1);
    assert_eq!(b.refs[0].name, "refs/heads/other");
    assert_eq!(b.refs[0].old.as_deref(), Some(first.as_str()));
    assert_eq!(b.refs[0].new.as_deref(), Some(amended.as_str()));
}

// R-144: restoring an amend backup fails before moving the branch while
// another process holds the index lock.
#[test]
fn restore_amend_refuses_while_index_is_locked() {
    let e = setup(Settings::default());
    e.open();
    e.write("b.txt", "b\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "first amended".into(), description: "".into(), amend: true, co_authors: vec![] });
    e.wait("amended", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    let amended = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    let Some(UndoBanner::Rewrite { backup_id, .. }) = undo_banner(&e) else { unreachable!() };
    std::fs::write(e.repo.join(".git/index.lock"), b"").unwrap();
    e.ctrl.send(Action::UndoRewrite(backup_id));
    e.wait("refused", |s| !s.errors.is_empty());
    e.idle();
    std::fs::remove_file(e.repo.join(".git/index.lock")).unwrap();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), amended, "the branch moved although the index was locked");
}

// R-157: "Stash and continue" stashes nothing once HEAD has switched
// branches since the prompt.
#[test]
fn stash_before_operation_refuses_after_a_branch_switch() {
    let e = setup(Settings::default());
    e.git(&["branch", "feature"]);
    e.git(&["branch", "other"]);
    e.open();
    e.write("a.txt", "dirty\n");
    e.refresh();
    e.wait("dirty", |s| s.repo.as_ref().is_some_and(|r| !r.status.files.is_empty()));
    e.ctrl.send(Action::MergeBranch { branch: "feature".into(), squash: false });
    e.wait("stash prompt", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    e.git(&["checkout", "-q", "other"]);
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("refused", |s| s.errors.iter().any(|x| x.message.contains("nothing was stashed")));
    e.idle();
    assert_eq!(e.git(&["stash", "list"]).trim(), "", "something was stashed");
    assert_eq!(e.read("a.txt"), "dirty\n");
}

// ------------------------------------------------------------------
// Phase 4A: commit pipeline.

fn open_diff(e: &Env, path: &str) {
    e.ctrl.send(Action::SelectFile(Some(path.into())));
    e.wait("diff loaded", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).is_some_and(|d| d.path == path));
}

// R-12: lines picked on a file that's no longer open, then changed on disk,
// are not committed from the old diff.
#[test]
fn stale_line_selection_on_closed_file_is_not_committed() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ONE\n2_buggy\nthree\n");
    e.write("b.txt", "b\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let s = e.ctrl.snapshot();
    let text = s.repo.as_ref().unwrap().diff.as_ref().unwrap().diff.text().unwrap().clone();
    // Keep only the `two` → `2_buggy` change.
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i) && matches!(&*text.line_str(i), "one" | "ONE")).collect();
    assert_eq!(lines.len(), 2);
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines, on: false, fingerprint: diff_lines_fingerprint(&text) });
    e.wait("lines picked", |s| s.repo.as_ref().is_some_and(|r| matches!(r.selection.get("a.txt"), Some(FileSel::Lines { .. }))));
    open_diff(&e, "b.txt");
    // The file is fixed on disk while another file's diff is open.
    e.write("a.txt", "ONE\n2_fixed\nthree\n");
    e.refresh();
    e.wait("selection reset", |s| s.repo.as_ref().is_some_and(|r| matches!(r.selection.get("a.txt"), Some(FileSel::All))));
    e.ctrl.send(Action::Commit { summary: "fix".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))));
    e.idle();
    let committed = e.git(&["show", "HEAD:a.txt"]);
    assert!(!committed.contains("2_buggy"), "the stale line was committed: {committed}");
    assert_eq!(committed, "ONE\n2_fixed\nthree\n");
}

// R-21: files whose diff is empty (pure rename, deleted empty file,
// whitespace-only edit with hidden whitespace) stay checkable and commit.
#[test]
fn empty_diff_files_stay_committable() {
    let mut settings = Settings::default();
    settings.diffs.hide_whitespace = true;
    let e = setup(settings);
    e.write("old.txt", "same\n");
    e.write("empty.txt", "");
    e.write("ws.txt", "a b\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-q", "-m", "more"]);
    e.git(&["mv", "old.txt", "new.txt"]);
    std::fs::remove_file(e.repo.join("empty.txt")).unwrap();
    e.write("ws.txt", "a  b\n");
    e.open();
    e.refresh();
    for path in ["new.txt", "empty.txt", "ws.txt"] {
        open_diff(&e, path);
        let s = e.ctrl.snapshot();
        let r = s.repo.as_ref().unwrap();
        assert!(!r.diff.as_ref().unwrap().index_only, "{path} was treated as index-only");
        assert!(!matches!(r.selection.get(path), Some(FileSel::None)), "{path} was unchecked");
    }
    e.ctrl.send(Action::Commit { summary: "all".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("committed", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Commit { .. }))));
    e.idle();
    let tree = e.git(&["ls-tree", "--name-only", "HEAD"]);
    assert_eq!(tree.lines().collect::<Vec<_>>(), vec!["a.txt", "new.txt", "ws.txt"]);
    assert_eq!(e.git(&["show", "HEAD:ws.txt"]), "a  b\n");
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "");
}

// R-71: Discard Lines is refused while whitespace is hidden.
#[test]
fn discard_lines_refused_with_hidden_whitespace() {
    let mut settings = Settings::default();
    settings.diffs.hide_whitespace = true;
    let e = setup(settings);
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let s = e.ctrl.snapshot();
    let text = s.repo.as_ref().unwrap().diff.as_ref().unwrap().diff.text().unwrap().clone();
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines, fingerprint: diff_lines_fingerprint(&text) });
    e.wait("refused", |s| s.toasts.iter().any(|(_, t)| t.contains("Hide whitespace")));
    e.idle();
    assert_eq!(e.read("a.txt"), "one\nTWO\nthree\n");
}

// R-66: a pending index sync is retried on refresh, and dropping it is
// never silent.
#[cfg(unix)]
#[test]
fn pending_sync_is_retried_on_refresh_and_drop_is_announced() {
    let e = setup(Settings::default());
    e.open();
    // The sync after the commit fails: something holds index.lock.
    write_executable(&e.repo.join(".git/hooks/post-commit"), "#!/bin/sh\n: > \"$(git rev-parse --git-dir)/index.lock\"\n");
    e.write("a.txt", "changed\n");
    e.refresh();
    e.ctrl.send(Action::Commit { summary: "c".into(), description: "".into(), amend: false, co_authors: vec![] });
    e.wait("sync failed", |s| s.errors.iter().any(|x| x.fix == Some(ErrorFix::RetrySync)));
    e.idle();
    std::fs::remove_file(e.repo.join(".git/hooks/post-commit")).unwrap();
    // Staged elsewhere meanwhile: the retry must not wipe it. Staged into a
    // copy of the index swapped in before the lock goes, so an automatic
    // retry still in flight can't sync in between and skip the notice.
    e.write("a.txt", "staged elsewhere\n");
    let staged = e.repo.join(".git/index-staged-elsewhere");
    std::fs::copy(e.repo.join(".git/index"), &staged).unwrap();
    let mut env = e.env.clone();
    env.push(("GIT_INDEX_FILE".into(), staged.to_string_lossy().into_owned()));
    git(&env, &e.repo, &["add", "a.txt"]);
    std::fs::rename(&staged, e.repo.join(".git/index")).unwrap();
    std::fs::remove_file(e.repo.join(".git/index.lock")).unwrap();
    let start = std::time::Instant::now();
    while start.elapsed() < T && !e.ctrl.snapshot().notices.iter().any(|n| n.text.contains("staging area wasn't updated")) {
        e.refresh();
        std::thread::sleep(Duration::from_millis(300));
    }
    let s = e.ctrl.snapshot();
    assert!(s.notices.iter().any(|n| n.text.contains("staging area wasn't updated")), "the dropped sync wasn't announced");
    assert!(!s.errors.iter().any(|x| x.fix == Some(ErrorFix::RetrySync)));
    assert_eq!(e.git(&["show", ":a.txt"]), "staged elsewhere\n");
}

// R-21: a staged edit whose worktree went back to HEAD (`MM`, index-only)
// can't be checked, with or without hidden whitespace; a whitespace-only
// edit hidden by -w still can.
#[test]
fn staged_edit_reverted_in_worktree_is_index_only() {
    let mut settings = Settings::default();
    settings.diffs.hide_whitespace = true;
    let e = setup(settings);
    e.write("a.txt", "one\nSTAGED\nthree\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "one\ntwo\nthree\n");
    e.open();
    e.refresh();
    let row = |s: &AppState| s.repo.as_ref().unwrap().status.files.iter().find(|f| f.path == "a.txt").map(|f| (f.kind, f.staged));
    assert_eq!(row(&e.ctrl.snapshot()), Some((git::status::ChangeKind::Modified, true)));
    for hide in [true, false] {
        let mut s = (*e.ctrl.snapshot().settings).clone();
        s.diffs.hide_whitespace = hide;
        e.ctrl.send(Action::UpdateSettings(Box::new(s)));
        e.ctrl.send(Action::SelectFile(None));
        e._rt.block_on(e.ctrl.flush());
        open_diff(&e, "a.txt");
        let s = e.ctrl.snapshot();
        let r = s.repo.as_ref().unwrap();
        assert!(r.diff.as_ref().unwrap().index_only, "hide_whitespace={hide}: not index-only");
        assert!(matches!(r.selection.get("a.txt"), Some(FileSel::None)), "hide_whitespace={hide}: still checked");
        e.ctrl.send(Action::SetFileChecked { path: "a.txt".into(), checked: true });
        e.ctrl.send(Action::SetAllChecked(true));
        e.idle();
        assert!(matches!(e.ctrl.snapshot().repo.as_ref().unwrap().selection.get("a.txt"), Some(FileSel::None)), "hide_whitespace={hide}: re-checked");
    }
    // Whitespace-only in the worktree on top: hidden by -w but a real change.
    e.write("a.txt", "one \ntwo\nthree\n");
    let mut s = (*e.ctrl.snapshot().settings).clone();
    s.diffs.hide_whitespace = true;
    e.ctrl.send(Action::UpdateSettings(Box::new(s)));
    e.refresh();
    e.ctrl.send(Action::SelectFile(None));
    e._rt.block_on(e.ctrl.flush());
    open_diff(&e, "a.txt");
    let s = e.ctrl.snapshot();
    let r = s.repo.as_ref().unwrap();
    assert!(!r.diff.as_ref().unwrap().index_only, "whitespace-only edit treated as index-only");
}

// R-71: with Hide Whitespace just turned off but the -w diff still loaded
// (its reload in flight), lines can't be discarded or picked from it.
#[test]
fn stale_whitespace_hidden_diff_refuses_line_actions() {
    let mut settings = Settings::default();
    settings.diffs.hide_whitespace = true;
    let e = setup(settings);
    e.open();
    e.write("a.txt", "one  \nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let s = e.ctrl.snapshot();
    let ld = s.repo.as_ref().unwrap().diff.as_ref().unwrap().clone();
    assert!(ld.ignore_whitespace);
    let text = ld.diff.text().unwrap().clone();
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    // Turned off without a refresh: the loaded diff is still the -w one.
    let mut settings = (*s.settings).clone();
    settings.diffs.hide_whitespace = false;
    e.ctrl.send(Action::UpdateSettings(Box::new(settings)));
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines: lines.clone(), fingerprint: diff_lines_fingerprint(&text) });
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines: lines[..1].to_vec(), on: false, fingerprint: diff_lines_fingerprint(&text) });
    e.idle();
    assert_eq!(e.read("a.txt"), "one  \nTWO\nthree\n");
    assert!(!matches!(e.ctrl.snapshot().repo.as_ref().unwrap().selection.get("a.txt"), Some(FileSel::Lines { .. })));
}

// ------------------------------------------------------------------
// Phase 5 wave 5.1.

fn history_of(s: &AppState) -> Option<&HistoryState> {
    s.repo.as_ref()?.history.as_ref()
}

/// A repo whose `main` is pushed to a local bare remote with upstream set.
fn pushed_repo(e: &Env) {
    add_bare_remote(e);
    e.write("a.txt", "second\n");
    e.git(&["commit", "-q", "-am", "second"]);
    e.git(&["push", "-q", "-u", "origin", "main"]);
}

// R-82: "Stash and continue" no longer skips the pushed-commit warning:
// the warning comes first, and its answer is carried through the stash.
#[test]
fn stash_and_continue_keeps_the_pushed_warning() {
    let e = setup(Settings::default());
    pushed_repo(&e);
    e.open();
    e.write("a.txt", "dirty\n");
    e.refresh();
    let head = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.ctrl.send(Action::RewordCommit { oid: head, message: "reworded".into() });
    e.wait("pushed warning", |s| matches!(s.prompt, Some(Prompt::RewritePushed { .. })));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("stash offered after the warning", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { pushed_confirmed: true, .. })));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("reworded", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    assert!(e.ctrl.snapshot().prompt.is_none(), "no further question");
    assert_eq!(e.git(&["log", "-1", "--format=%s"]).trim(), "reworded");
    assert!(e.git(&["stash", "list", "--format=%gs"]).contains("!!gh-rustop<main>"));
}

// R-83: resetting past a pushed commit warns first; resetting only
// unpushed commits doesn't.
#[test]
fn reset_past_pushed_commits_warns() {
    let e = setup(Settings::default());
    pushed_repo(&e);
    e.write("a.txt", "local\n");
    e.git(&["commit", "-q", "-am", "local only"]);
    e.open();
    let pushed_tip = e.git(&["rev-parse", "HEAD~1"]).trim().to_string();
    let root = e.git(&["rev-parse", "HEAD~2"]).trim().to_string();
    e.ctrl.send(Action::ResetToCommit(root.clone()));
    e.wait("pushed warning", |s| matches!(s.prompt, Some(Prompt::RewritePushed { .. })));
    e.ctrl.send(Action::DismissPrompt);
    e.idle();
    assert_eq!(e.git(&["log", "-1", "--format=%s"]).trim(), "local only", "nothing was reset");
    // Dropping only the unpushed commit needs no warning.
    e.ctrl.send(Action::ResetToCommit(pushed_tip.clone()));
    e.wait("reset", |s| s.repo.as_ref().is_some_and(|r| matches!(r.undo, Some(UndoBanner::Rewrite { .. }))));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "HEAD"]).trim(), pushed_tip);
}

// R-29: changing the query back and forth never mixes in batches from an
// earlier search.
#[test]
fn repeated_searches_do_not_duplicate_results() {
    let e = setup(Settings::default());
    for i in 0..30 {
        e.write("a.txt", &format!("{i}\n"));
        e.git(&["commit", "-q", "-am", &format!("commit number {i}")]);
    }
    e.open();
    e.ctrl.send(Action::SelectTab(Tab::History));
    e.wait("page 0", |s| history_of(s).is_some_and(|h| h.pages.pages.contains_key(&0)));
    for q in ["number 1", "number", "number 1", "numb", "number 1"] {
        e.ctrl.send(Action::SearchHistory(q.into()));
    }
    e.wait("search done", |s| history_of(s).and_then(|h| h.search.as_ref()).is_some_and(|x| x.done && x.query == "number 1"));
    e.idle();
    let s = e.ctrl.snapshot();
    let results = history_of(&s).unwrap().search.as_ref().unwrap().results.to_vec();
    assert_eq!(results.len(), 11, "{results:?}");
    let unique: std::collections::HashSet<_> = results.iter().map(|r| r.1).collect();
    assert_eq!(unique.len(), 11);
}

#[test]
fn commits_on_no_remote_branch_are_unpublished_until_there_is_an_upstream() {
    let e = setup(Settings::default());
    e.git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
    e.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    e.git(&["switch", "-qc", "topic"]);
    e.git(&["commit", "-q", "--allow-empty", "-m", "local"]);
    let head = gh_rustop_git::ObjectId::from_hex(e.git(&["rev-parse", "HEAD"]).trim().as_bytes()).unwrap();
    e.open();
    e.ctrl.send(Action::SelectTab(Tab::History));
    e.wait("unpublished", |s| history_of(s).is_some_and(|h| h.unpublished.iter().eq([&head]) && h.unpushed.is_empty()));
    e.git(&["update-ref", "refs/remotes/origin/topic", "HEAD~1"]);
    e.git(&["branch", "-q", "--set-upstream-to=origin/topic"]);
    e.wait("unpushed", |s| history_of(s).is_some_and(|h| h.unpushed.iter().eq([&head]) && h.unpublished.is_empty()));
}

// R-118 / R-140: a full walk completes, and page loads still answer while
// it runs.
#[test]
fn walk_all_history_completes_and_pages_still_load() {
    let e = setup(Settings::default());
    for i in 0..40 {
        e.git(&["commit", "-q", "--allow-empty", "-m", &format!("c{i}")]);
    }
    e.open();
    e.ctrl.send(Action::SelectTab(Tab::History));
    e.wait("page 0", |s| history_of(s).is_some_and(|h| h.pages.pages.contains_key(&0)));
    e.ctrl.send(Action::WalkAllHistory);
    e.ctrl.send(Action::WalkAllHistory);
    e.ctrl.send(Action::LoadHistoryPage(0));
    e.wait("walked", |s| history_of(s).is_some_and(|h| h.done && !h.walking_all && h.known == 41));
}

/// A controller on an on-disk database in `home` (R-35 / R-93 tests).
fn disk_controller(home: &Path, env: &[(String, String)], rt: &tokio::runtime::Runtime) -> Controller {
    let dirs = AppDirs { config: home.join("cfg"), data: home.join("data"), cache: home.join("cache") };
    let mut settings = Settings::default();
    settings.behaviour.fetch_interval_minutes = 0;
    Controller::start_on(
        rt.handle().clone(),
        ControllerConfig {
            dirs,
            exe: PathBuf::from("gh-rustop"),
            settings,
            settings_error: None,
            in_memory_db: false,
            git_env: env.to_vec(),
            helpers: false,
            os_integration: false,
        },
        Arc::new(|| {}),
    )
}

// R-35: an unusable database is reported in a banner (with its path),
// not silently replaced by an empty one.
#[test]
fn unusable_database_is_reported() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("gh-rustop.db"), vec![b'x'; 8192]).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let ctrl = disk_controller(home.path(), &[], &rt);
    ctrl.send(Action::Startup);
    assert!(rt.block_on(ctrl.wait_for(T, |s| s.ready)));
    let s = ctrl.snapshot();
    let msg = s.db_error.as_deref().expect("the banner is shown");
    assert!(msg.contains("gh-rustop.db") && msg.contains("damaged"), "{msg}");
    // A healthy database shows no banner.
    let home2 = tempfile::tempdir().unwrap();
    let ctrl2 = disk_controller(home2.path(), &[], &rt);
    ctrl2.send(Action::Startup);
    assert!(rt.block_on(ctrl2.wait_for(T, |s| s.ready)));
    assert!(ctrl2.snapshot().db_error.is_none());
}

// R-93: a link passed at launch is handled after the repo list loads, so a
// known repo is selected instead of being offered for cloning.
#[test]
fn launch_link_waits_for_the_repo_list() {
    let e = setup(Settings::default());
    e.git(&["remote", "add", "origin", "https://github.com/owner/repo.git"]);
    let home = e._home.path().join("profile");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    {
        let first = disk_controller(&home, &e.env, &rt);
        first.send(Action::Startup);
        first.send(Action::AddLocalRepo(e.repo.clone()));
        assert!(rt.block_on(first.wait_for(T, |s| s.repo.as_ref().is_some_and(|r| r.status_loaded))));
    }
    let ctrl = disk_controller(&home, &e.env, &rt);
    ctrl.send(Action::Startup);
    ctrl.send(Action::HandleLaunchArgs { argv: vec!["x-github-client://openRepo/https://github.com/owner/repo".into()], cwd: "/".into() });
    assert!(rt.block_on(ctrl.wait_for(T, |s| s.repo.as_ref().is_some_and(|r| r.paths.workdir == e.repo))), "the known repo is selected");
    rt.block_on(ctrl.flush());
    assert!(ctrl.snapshot().clone.is_none(), "no clone dialog for a known repo");
}

// R-95: the background fetch on select runs once the remotes are known,
// and its result is kept per repo across switches.
#[test]
fn select_fetches_after_refs_and_keeps_schedule_per_repo() {
    let e = setup(Settings::default());
    pushed_repo(&e);
    e.open();
    e.wait("fetched on select", |s| s.repo.as_ref().is_some_and(|r| r.last_fetch.is_some()));
    let first_fetch = e.ctrl.snapshot().repo.as_ref().unwrap().last_fetch;
    e.idle();
    let other = e._home.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&e.env, &other, &["init", "-q"]);
    e.ctrl.send(Action::AddLocalRepo(other.clone()));
    e.wait("other selected", |s| s.repo.as_ref().is_some_and(|r| r.paths.workdir.ends_with("other")));
    let id = e.ctrl.snapshot().repos.iter().find(|r| r.record.path == e.repo).unwrap().record.id;
    e.ctrl.send(Action::SelectRepo(id));
    e.wait("back", |s| s.repo.as_ref().is_some_and(|r| r.paths.workdir == e.repo && !r.branches.is_empty()));
    e.idle();
    // Not fetched again straight away: the earlier fetch is remembered.
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().last_fetch, first_fetch);
}

// R-105: a link's file opens only after its branch checkout finished, and
// not at all when the checkout fails.
#[test]
fn link_file_opens_only_after_a_successful_checkout() {
    let mut s = Settings::default();
    s.behaviour.switch_changes = store::settings::SwitchChanges::Bring;
    let e = setup(s);
    e.git(&["remote", "add", "origin", "https://github.com/Owner/Repo.git"]);
    e.git(&["branch", "feature"]);
    // `blocked` changes a.txt, so carrying local edits of a.txt there fails.
    e.git(&["checkout", "-q", "-b", "blocked"]);
    e.write("a.txt", "one\ntwo\nthree\nblocked\n");
    e.git(&["commit", "-q", "-am", "blocked"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "local edit\n");
    e.write("z.txt", "new file\n");
    e.open();
    e.wait("changes loaded", |s| s.repo.as_ref().is_some_and(|r| r.status.files.len() == 2));
    let selected = |e: &Env| e.ctrl.snapshot().repo.as_ref().and_then(|r| r.selected_file.clone());
    let before = selected(&e);
    assert_ne!(before.as_deref(), Some("z.txt"));

    // Fails: the file isn't opened.
    e.ctrl.send(Action::OpenLink("https://github.com/owner/repo/blob/blocked/z.txt".into()));
    e.wait("switch refused", |s| s.errors.iter().any(|x| x.title == "Couldn't switch branches"));
    e.idle();
    let s = e.ctrl.snapshot();
    assert_eq!(s.repo.as_ref().unwrap().current_branch(), Some("main"));
    assert_eq!(selected(&e), before, "the link's file opened although the checkout failed");

    // Succeeds: opened once on the new branch.
    e.ctrl.send(Action::OpenLink("https://github.com/owner/repo/blob/feature/z.txt".into()));
    e.wait("on feature with the file open", |s| {
        s.repo.as_ref().is_some_and(|r| r.current_branch() == Some("feature") && r.selected_file.as_deref() == Some("z.txt"))
    });
    assert_eq!(e.git(&["symbolic-ref", "--short", "HEAD"]).trim(), "feature");
}

// ------------------------------------------------------------------
// Phase 5 cross-model review fixes.

// R-83: the rewrite-pushed warning is about the branch it was asked on;
// confirming it after another branch was checked out changes nothing.
#[test]
fn rewrite_warning_is_refused_after_a_branch_switch() {
    let e = setup(Settings::default());
    pushed_repo(&e);
    e.git(&["branch", "other"]);
    e.write("a.txt", "local\n");
    e.git(&["commit", "-q", "-am", "local only"]);
    e.open();
    let root = e.git(&["rev-parse", "HEAD~2"]).trim().to_string();
    let main_tip = e.git(&["rev-parse", "main"]).trim().to_string();
    let other_tip = e.git(&["rev-parse", "other"]).trim().to_string();
    e.ctrl.send(Action::ResetToCommit(root));
    e.wait("pushed warning", |s| matches!(s.prompt, Some(Prompt::RewritePushed { .. })));
    e.idle();
    e.git(&["checkout", "-q", "other"]);
    e.refresh();
    e.wait("other checked out", |s| s.repo.as_ref().is_some_and(|r| r.current_branch() == Some("other")));
    assert!(matches!(e.ctrl.snapshot().prompt, Some(Prompt::RewritePushed { branch: Some(ref b), .. }) if b == "main"));
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't rewrite the branch"));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "main"]).trim(), main_tip);
    assert_eq!(e.git(&["rev-parse", "other"]).trim(), other_tip);
}

// R-83: a reset queued behind a branch switch never resets the branch the
// switch checked out.
#[test]
fn reset_queued_behind_a_switch_refuses_the_new_branch() {
    let e = setup(Settings::default());
    e.write("a.txt", "second\n");
    e.git(&["commit", "-q", "-am", "second"]);
    e.git(&["branch", "other"]);
    e.open();
    let target = e.git(&["rev-parse", "HEAD~1"]).trim().to_string();
    let tip = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    // Both are handled before the switch runs, so the reset still sees main.
    e.ctrl.send(Action::SwitchBranch("other".into()));
    e.ctrl.send(Action::ResetToCommit(target));
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't reset" && x.message.contains("main is no longer checked out")));
    e.idle();
    assert_eq!(e.git(&["symbolic-ref", "--short", "HEAD"]).trim(), "other");
    assert_eq!(e.git(&["rev-parse", "other"]).trim(), tip, "the new branch was reset");
    assert_eq!(e.git(&["rev-parse", "main"]).trim(), tip);
}

// R-105: of two overlapping links, the first one's checkout never opens
// the second one's file (here the second's checkout fails, so no link
// file opens at all).
#[test]
fn overlapping_links_open_only_their_own_file() {
    let mut s = Settings::default();
    s.behaviour.switch_changes = store::settings::SwitchChanges::Bring;
    let e = setup(s);
    e.git(&["remote", "add", "origin", "https://github.com/Owner/Repo.git"]);
    e.git(&["branch", "feature"]);
    // `blocked` changes a.txt, so carrying local edits of a.txt there fails.
    e.git(&["checkout", "-q", "-b", "blocked"]);
    e.write("a.txt", "one\ntwo\nthree\nblocked\n");
    e.git(&["commit", "-q", "-am", "blocked"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "local edit\n");
    e.write("y.txt", "new file\n");
    e.write("z.txt", "new file\n");
    e.open();
    e.wait("changes loaded", |s| s.repo.as_ref().is_some_and(|r| r.status.files.len() == 3));
    let selected = |e: &Env| e.ctrl.snapshot().repo.as_ref().and_then(|r| r.selected_file.clone());
    assert_ne!(selected(&e).as_deref(), Some("y.txt"));
    e.ctrl.send(Action::OpenLink("https://github.com/owner/repo/blob/feature/z.txt".into()));
    e.ctrl.send(Action::OpenLink("https://github.com/owner/repo/blob/blocked/y.txt".into()));
    e.wait("second switch refused", |s| s.errors.iter().any(|x| x.title == "Couldn't switch branches"));
    e.idle();
    assert_eq!(e.git(&["symbolic-ref", "--short", "HEAD"]).trim(), "feature");
    assert_ne!(selected(&e).as_deref(), Some("y.txt"), "the second link's file opened on the first link's branch");
}

// R-105: after a switch that left the changes behind, the link's file is
// clean on the new branch, so it opens in the editor rather than in a
// stale Changes entry.
#[cfg(unix)]
#[test]
fn link_file_after_leaving_changes_opens_in_the_editor() {
    let mut s = Settings::default();
    s.behaviour.switch_changes = store::settings::SwitchChanges::Leave;
    let e = setup_with(s, false, |s, home| {
        let script = home.join("record-editor");
        write_executable(&script, "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$(dirname \"$0\")/opened\"\n");
        s.integrations.editor = Some("custom".into());
        s.integrations.editor_command = Some(script.to_string_lossy().into_owned());
    });
    e.git(&["remote", "add", "origin", "https://github.com/Owner/Repo.git"]);
    e.git(&["branch", "feature"]);
    e.write("a.txt", "local edit\n");
    e.open();
    e.wait("changes loaded", |s| s.repo.as_ref().is_some_and(|r| r.status.files.len() == 1));
    e.ctrl.send(Action::SelectFile(None));
    e.ctrl.send(Action::OpenLink("https://github.com/owner/repo/blob/feature/a.txt".into()));
    let opened = e._home.path().join("opened");
    wait_for_path(&opened);
    e.idle();
    assert_eq!(e.git(&["symbolic-ref", "--short", "HEAD"]).trim(), "feature");
    assert!(std::fs::read_to_string(&opened).unwrap().trim_end().ends_with("a.txt"));
    let s = e.ctrl.snapshot();
    assert_ne!(s.repo.as_ref().unwrap().selected_file.as_deref(), Some("a.txt"), "opened a stale Changes entry");
}

// ------------------------------------------------------------------
// Phase 6: UI correctness.

fn loaded_text(e: &Env) -> Arc<gh_rustop_state::git::diff::DiffText> {
    e.ctrl.snapshot().repo.as_ref().unwrap().diff.as_ref().unwrap().diff.text().unwrap().clone()
}

// R-44: discarding lines from the diff on screen undoes exactly them.
#[test]
fn discard_lines_with_current_fingerprint_discards() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let text = loaded_text(&e);
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines, fingerprint: diff_lines_fingerprint(&text) });
    e.idle();
    assert_eq!(e.read("a.txt"), "one\ntwo\nthree\n");
}

// R-44: the confirmation's indices were picked from an older diff; after an
// external edit and refresh they'd point at other lines, so nothing runs.
#[test]
fn discard_lines_refuses_indices_from_an_older_diff() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let old = loaded_text(&e);
    let old_fp = diff_lines_fingerprint(&old);
    // Only the added `TWO` line: discarding it alone would delete that line.
    let lines: Vec<usize> = (0..old.lines.len()).filter(|&i| old.is_change(i) && old.line_str(i) == "TWO").collect();
    assert_eq!(lines.len(), 1);
    // Edited outside the app; the refresh reloads the open diff.
    e.write("a.txt", "one\ntwo\nTHREE\nfour\n");
    e.refresh();
    e.wait("diff reloaded", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).and_then(|d| d.diff.text()).is_some_and(|t| diff_lines_fingerprint(t) != old_fp));
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines, fingerprint: old_fp });
    e.wait("refused", |s| s.toasts.iter().any(|(_, t)| t.contains("changed since those lines were picked")));
    e.idle();
    assert_eq!(e.read("a.txt"), "one\ntwo\nTHREE\nfour\n");
}

// R-44: the file changes after its diff was read but before the refresh
// notices; the queued discard re-checks the working tree and refuses.
#[test]
fn discard_lines_refuses_when_the_working_tree_changed_since_the_diff() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let text = loaded_text(&e);
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    e.write("a.txt", "one\nTWO\nthree\nextra\n");
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines, fingerprint: diff_lines_fingerprint(&text) });
    e.wait("refused", |s| {
        s.errors.iter().any(|b| b.message.contains("changed after its lines were picked"))
            || s.toasts.iter().any(|(_, t)| t.contains("changed since those lines were picked"))
    });
    e.idle();
    assert_eq!(e.read("a.txt"), "one\nTWO\nthree\nextra\n");
}

// R-47: "Start from the default branch" creates the branch at the default
// branch's tip, not the current branch's.
#[test]
fn create_branch_from_default_starts_at_the_default_branch() {
    let e = setup(Settings::default());
    e.open();
    let main_tip = e.git(&["rev-parse", "main"]).trim().to_string();
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.write("f.txt", "f\n");
    e.git(&["add", "-A"]);
    e.git(&["commit", "-q", "-m", "feature work"]);
    let feature_tip = e.git(&["rev-parse", "HEAD"]).trim().to_string();
    e.refresh();
    e.wait("on feature", |s| s.repo.as_ref().is_some_and(|r| r.current_branch() == Some("feature")));
    e.ctrl.send(Action::CreateBranch { name: "topic".into(), from_current: false });
    e.wait("on topic", |s| s.repo.as_ref().is_some_and(|r| r.current_branch() == Some("topic")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "topic"]).trim(), main_tip);
    e.ctrl.send(Action::CreateBranch { name: "topic2".into(), from_current: true });
    e.wait("on topic2", |s| s.repo.as_ref().is_some_and(|r| r.current_branch() == Some("topic2")));
    e.idle();
    assert_eq!(e.git(&["rev-parse", "topic2"]).trim(), main_tip);
    assert_ne!(main_tip, feature_tip);
}

// R-119: "Show in file manager" on a sidebar repo acts on that repo, not on
// whichever one is selected.
#[test]
fn show_repo_in_file_manager_targets_the_given_repo() {
    let e = setup(Settings::default());
    e.open();
    let first = e.ctrl.snapshot().selected.unwrap();
    let other = e.other_repo(&[("o.txt", "o\n")]);
    e.add_and_select(&other);
    assert_ne!(e.ctrl.snapshot().selected, Some(first));
    // Unknown ids do nothing.
    e.ctrl.send(Action::ShowRepoInFileManager(first + 1000));
    // Without its folder the first repo can't be shown, and the error names
    // it (never the selected repo, whose folder exists).
    std::fs::rename(&e.repo, e._home.path().join("moved")).unwrap();
    e.ctrl.send(Action::ShowRepoInFileManager(first));
    e.wait("error for the first repo", |s| s.errors.iter().any(|b| b.message.contains("\"repo\" is missing")));
    assert!(!e.ctrl.snapshot().errors.iter().any(|b| b.message.contains("\"other\"")));
}

// R-44: if HEAD advances (an external commit) while the working-tree bytes
// stay identical to the displayed diff, the queued discard must refuse
// instead of reverting committed lines.
#[test]
fn discard_lines_refuses_when_head_committed_the_change() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let text = loaded_text(&e);
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    // Commit externally without refreshing the controller: working-tree bytes
    // are unchanged, so diffing against the old HEAD would still match!
    e.git(&["add", "a.txt"]);
    e.git(&["commit", "-q", "-m", "external commit"]);
    e.ctrl.send(Action::DiscardSelectedLines { path: "a.txt".into(), lines, fingerprint: diff_lines_fingerprint(&text) });
    e.wait("refused", |s| {
        s.errors.iter().any(|b| b.message.contains("changed after its lines were picked"))
            || s.toasts.iter().any(|(_, t)| t.contains("changed since those lines were picked"))
    });
    e.idle();
    assert_eq!(e.read("a.txt"), "one\nTWO\nthree\n");
}

// R-47: repos with a custom default branch (e.g. `trunk`) expose it on
// RepoState.default_branch so the New Branch dialog offers the checkbox.
#[test]
fn custom_default_branch_is_resolved_on_repo_state() {
    let mut settings = Settings::default();
    settings.git.default_branch = "trunk".into();
    let e = setup(settings);
    e.git(&["branch", "-m", "main", "trunk"]);
    e.git(&["checkout", "-q", "-b", "feature"]);
    e.open();
    e.wait("default_branch populated", |s| s.repo.as_ref().and_then(|r| r.default_branch.as_deref()) == Some("trunk"));
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().default_branch.as_deref(), Some("trunk"));
}

// R-120: switching repos clears the cached GitIdentity so Settings never
// prefills the previous repo's local name/email into the new repo.
#[test]
fn switching_repo_clears_cached_identity() {
    let e = setup(Settings::default());
    e.open();
    e.git(&["config", "--local", "user.name", "Repo A User"]);
    e.git(&["config", "--local", "user.email", "a@example.invalid"]);
    e.ctrl.send(Action::LoadGitIdentity);
    e.wait("identity loaded", |s| s.identity.as_ref().and_then(|i| i.repo_name.as_deref()) == Some("Repo A User"));
    let other = e.other_repo(&[("o.txt", "o\n")]);
    e.add_and_select(&other);
    assert!(e.ctrl.snapshot().identity.is_none());
}

// R-123: SetLinesSelected with a stale diff fingerprint is ignored so a
// refresh race can't toggle the wrong lines.
#[test]
fn set_lines_selected_ignores_stale_fingerprint() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nTWO\nthree\n");
    e.refresh();
    open_diff(&e, "a.txt");
    let text = loaded_text(&e);
    let lines: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i)).collect();
    let stale_fp = diff_lines_fingerprint(&text).wrapping_add(1);
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines, on: false, fingerprint: stale_fp });
    e.idle();
    assert!(matches!(e.ctrl.snapshot().repo.as_ref().unwrap().file_sel("a.txt"), FileSel::All));
}

// ------------------------------------------------------------------
// v0.2.8 review Batch 1: data loss and conflicts.

// V2-2: discarding a rename backs up a recreated file at `old_path` before
// `git checkout HEAD -- old_path` overwrites it.
#[test]
fn discard_rename_backs_up_recreated_old_path() {
    let e = setup(Settings::default());
    e.git(&["mv", "a.txt", "b.txt"]);
    e.write("a.txt", "recreated contents\n");
    e.open();
    e.wait("rename visible", |s| s.repo.as_ref().is_some_and(|r| r.status.files.iter().any(|f| f.path == "b.txt" && f.old_path.as_deref() == Some("a.txt"))));
    e.ctrl.send(Action::DiscardFiles(vec!["b.txt".into()]));
    e.wait("discard finished", |s| s.repo.as_ref().is_some_and(|r| !r.status.files.iter().any(|f| f.path == "b.txt")));
    e.idle();
    assert_eq!(std::fs::read_to_string(e.repo.join("a.txt")).unwrap(), "one\ntwo\nthree\n");
    let discarded = e._home.path().join("data/discarded");
    let backed_up: Vec<_> = std::fs::read_dir(&discarded)
        .unwrap()
        .flat_map(|r| std::fs::read_dir(r.unwrap().path()).unwrap())
        .map(|d| d.unwrap().path().join("a.txt"))
        .filter(|p| p.is_file())
        .collect();
    assert!(!backed_up.is_empty(), "expected recreated old_path a.txt to be backed up");
    assert_eq!(std::fs::read_to_string(&backed_up[0]).unwrap(), "recreated contents\n");
}

// Discarding a worktree rename resets its old path in the index too, so a
// staged edit there must be in the backup.
#[test]
fn discard_worktree_rename_backs_up_staged_edit_at_old_path() {
    let e = setup(Settings::default());
    e.write("a.txt", "one\ntwo\nthree\nstaged edit\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "one\ntwo\nthree\nworktree edit\n");
    std::fs::rename(e.repo.join("a.txt"), e.repo.join("b.txt")).unwrap();
    e.git(&["add", "-N", "b.txt"]);
    e.open();
    e.wait("rename visible", |s| s.repo.as_ref().is_some_and(|r| r.status.files.iter().any(|f| f.path == "b.txt" && f.old_path.as_deref() == Some("a.txt"))));
    e.ctrl.send(Action::DiscardFiles(vec!["b.txt".into()]));
    e.wait("discard finished", |s| s.repo.as_ref().is_some_and(|r| !r.status.files.iter().any(|f| f.path == "b.txt")));
    e.idle();
    e.ctrl.send(Action::LoadDiscards);
    e.wait("discard recorded", |s| s.recover.len() == 1);
    let rec = &e.ctrl.snapshot().recover[0];
    assert_eq!(std::fs::read_to_string(rec.folder.join("b.txt")).unwrap(), "one\ntwo\nthree\nworktree edit\n");
    assert_eq!(std::fs::read_to_string(rec.folder.join("a.txt")).unwrap(), "one\ntwo\nthree\nstaged edit\n");
}

// V2-14: an Unknown conflict state (e.g. terminal `git stash pop`) ignores
// AbortOperation so staged work isn't dropped by `git reset --merge`.
#[test]
fn abort_is_ignored_for_unknown_conflict_operation() {
    use gh_rustop_state::git::conflict::OperationKind;
    let e = setup(Settings::default());
    e.write("a.txt", "stashed change\n");
    e.git(&["stash", "push", "-q"]);
    e.write("a.txt", "new base\n");
    e.git(&["commit", "-q", "-am", "diverge"]);
    e.write("staged.txt", "staged work\n");
    e.git(&["add", "staged.txt"]);
    // External `git stash pop` leaves unmerged `a.txt` with no MERGE_HEAD/REBASE dir.
    let _ = std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).args(["stash", "pop", "-q"]).output().unwrap();
    e.open();
    e.wait("unknown conflict detected", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.op == OperationKind::Unknown));
    e.ctrl.send(Action::AbortOperation);
    e.idle();
    // Staged file is still staged and untouched.
    assert_eq!(e.git(&["show", ":staged.txt"]), "staged work\n");
    assert!(e.ctrl.snapshot().repo.as_ref().unwrap().conflicts.as_ref().is_some_and(|c| c.op == OperationKind::Unknown));
    // Resolving the conflict by hand and clicking Continue stages the resolved
    // file and clears the conflict banner without touching unrelated staged work.
    e.write("a.txt", "resolved by hand\n");
    e.refresh();
    e.wait("unknown conflict markers gone", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.unresolved().is_empty()));
    e.ctrl.send(Action::ContinueOperation);
    e.wait("unknown conflict cleared", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert_eq!(e.git(&["show", ":staged.txt"]), "staged work\n");
    assert_eq!(e.git(&["show", ":a.txt"]), "resolved by hand\n");
    assert!(e.git(&["ls-files", "-u"]).trim().is_empty());
}

// M-14: creating a repo in an existing folder preserves existing `.gitignore`
// and `LICENSE` instead of overwriting them with templates.
#[test]
fn init_repo_keeps_existing_gitignore_and_license() {
    let e = setup(Settings::default());
    let path = e._home.path().join("existing-folder");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join(".gitignore"), "custom-ignore/\n").unwrap();
    std::fs::write(path.join("LICENSE"), "Custom License\n").unwrap();
    e.ctrl.send(Action::InitRepo { path: path.clone(), readme: true, gitignore: Some("Rust".into()), license: Some("MIT".into()), publish: None });
    e.wait("repo opened", |s| s.repo.as_ref().is_some_and(|r| r.paths.workdir.ends_with("existing-folder")));
    e.idle();
    assert_eq!(std::fs::read_to_string(path.join(".gitignore")).unwrap(), "custom-ignore/\n");
    assert_eq!(std::fs::read_to_string(path.join("LICENSE")).unwrap(), "Custom License\n");
    assert!(path.join("README.md").is_file());
}

// M-10: UD/DU delete/modify conflicts show as unresolved until the user
// explicitly chooses Keep or Delete.
#[test]
fn delete_modify_conflict_requires_explicit_resolution() {
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "del"]);
    e.git(&["rm", "-q", "a.txt"]);
    e.git(&["commit", "-q", "-m", "delete a"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "modified on main\n");
    e.git(&["commit", "-q", "-am", "modify a"]);
    let _ = std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).args(["merge", "del"]).output().unwrap();
    e.open();
    e.wait("delete/modify conflict loaded", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.files.iter().any(|f| f.path == "a.txt")));
    let s = e.ctrl.snapshot();
    let c = s.repo.as_ref().unwrap().conflicts.as_ref().unwrap();
    assert_eq!(c.unresolved(), vec!["a.txt"], "UD conflict must remain unresolved until resolved");
    // MarkResolved is rejected for NeedsSide.
    e.ctrl.send(Action::MarkResolved { path: "a.txt".into(), resolved: true });
    e.idle();
    assert_eq!(e.ctrl.snapshot().repo.as_ref().unwrap().conflicts.as_ref().unwrap().unresolved(), vec!["a.txt"]);
    // Choosing DeleteFile resolves the conflict and allows ContinueOperation.
    e.ctrl.send(Action::DeleteFile("a.txt".into()));
    e.wait("conflict cleared after delete", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.unresolved().is_empty()));
    e.ctrl.send(Action::ContinueOperation);
    e.wait("merge finished", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert!(!e.repo.join("a.txt").exists());
}

// M-11: resolving a conflict by deleting the file and marking it resolved
// passes that path to `stage_paths` so ContinueOperation succeeds.
#[test]
fn continue_stages_deleted_conflict_marked_resolved() {
    use gh_rustop_state::git::conflict::Resolution;
    let e = setup(Settings::default());
    e.git(&["checkout", "-q", "-b", "other"]);
    e.write("a.txt", "other side\n");
    e.git(&["commit", "-q", "-am", "other"]);
    e.git(&["checkout", "-q", "main"]);
    e.write("a.txt", "main side\n");
    e.git(&["commit", "-q", "-am", "main"]);
    let _ = std::process::Command::new("git").current_dir(&e.repo).envs(e.env.iter().cloned()).args(["merge", "other"]).output().unwrap();
    std::fs::remove_file(e.repo.join("a.txt")).unwrap();
    e.open();
    e.wait("deleted conflict loaded", |s| {
        s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.files.iter().any(|f| f.path == "a.txt" && f.resolution == Resolution::Deleted))
    });
    e.ctrl.send(Action::MarkResolved { path: "a.txt".into(), resolved: true });
    e.wait("marked resolved", |s| s.repo.as_ref().and_then(|r| r.conflicts.as_ref()).is_some_and(|c| c.unresolved().is_empty()));
    e.ctrl.send(Action::ContinueOperation);
    e.wait("merge completed", |s| s.repo.as_ref().is_some_and(|r| r.conflicts.is_none()));
    e.idle();
    assert!(!e.repo.join("a.txt").exists());
    assert!(e.git(&["ls-files", "-u"]).trim().is_empty());
}

// ------------------------------------------------------------------
// v0.2.8 review Batch 2: UI behavior and Graph.

// V2-7: global/link prompts (`prompt_repo == None`) remain answerable even
// while a missing repo is selected (`state.repo == None`).
#[test]
fn global_prompt_answer_works_while_missing_repo_is_selected() {
    let clone_dir = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    settings.git.clone_folder = Some(clone_dir.path().to_path_buf());
    let e = setup(settings);
    // Create an unadded local repo inside `default_clone_dir` so opening a
    // matching link raises `Prompt::AddFoundRepo` (`prompt_repo == None`).
    let found = clone_dir.path().join("found-repo");
    std::fs::create_dir_all(&found).unwrap();
    git(&e.env, &found, &["init", "-q", "-b", "main"]);
    git(&e.env, &found, &["remote", "add", "origin", "https://github.com/example/found-repo.git"]);

    e.open();
    let main_id = e.ctrl.snapshot().selected.unwrap();
    let missing = e.other_repo(&[("m.txt", "m\n")]);
    e.add_and_select(&missing);
    let missing_id = e.ctrl.snapshot().selected.unwrap();
    e.ctrl.send(Action::SelectRepo(main_id));
    e.wait("main repo reselected", |s| s.repo.as_ref().is_some_and(|r| r.id == main_id && r.status_loaded));
    e.idle();
    // Move the other repo out of the way and re-select it so `state.selected`
    // is `Some(missing_id)` while `state.repo` is `None`.
    let gone = missing.with_extension("gone");
    std::fs::rename(&missing, &gone).unwrap();
    e.ctrl.send(Action::SelectRepo(missing_id));
    e.wait("missing repo selected", |s| s.selected == Some(missing_id) && s.repo.is_none());

    e.ctrl.send(Action::OpenLink("x-github-client://openRepo/https://github.com/example/found-repo".into()));
    e.wait("add-found-repo prompt shown", |s| matches!(s.prompt, Some(Prompt::AddFoundRepo { .. })));
    let snap = e.ctrl.snapshot();
    assert_eq!(snap.prompt_repo, None);
    e.ctrl.send(Action::ForPrompt { prompt_id: snap.prompt_id, repo_id: snap.prompt_repo, action: Box::new(Action::ConfirmAddFoundRepo) });
    e.wait("found repo added and selected", |s| s.prompt.is_none() && s.repo.as_ref().is_some_and(|r| r.paths.workdir.ends_with("found-repo")));
}

// M-32: with Graph filters enabled (e.g. tags off), a refs refresh with
// unchanged wanted refs does not mark the graph stale and rebuild from chunk 0.
#[test]
fn filtered_graph_does_not_rebuild_on_unchanged_refs_refresh() {
    let e = setup(Settings::default());
    e.git(&["tag", "v1"]);
    e.open();
    e.ctrl.send(Action::SetGraphOptions(GraphOptions { remotes: true, tags: false, current_only: false }));
    e.ctrl.send(Action::LoadGraph(None));
    e.wait("filtered graph loaded", |s| s.repo.as_ref().and_then(|r| r.graph.as_ref()).is_some_and(|g| !g.options.tags && !g.stale && g.rows > 0));
    let gen_before = e.ctrl.snapshot().repo.as_ref().unwrap().graph.as_ref().unwrap().generation;
    // Force a full refresh without changing any wanted ref.
    e.refresh();
    e.ctrl.send(Action::LoadGraph(None));
    e.idle();
    let g = e.ctrl.snapshot().repo.as_ref().unwrap().graph.as_ref().unwrap().clone();
    assert!(!g.stale, "filtered graph must not be marked stale by filtered-out tags");
    assert_eq!(g.generation, gen_before, "filtered graph should not have rebuilt");
}

#[test]
fn stash_selected_lines_and_restore_beside_other_edits() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "ONE\nTWO\nthree\n");
    e.write("new.txt", "new\n");
    e.refresh();
    e.ctrl.send(Action::SelectFile(Some("a.txt".into())));
    e.wait("diff loaded", |s| s.repo.as_ref().and_then(|r| r.diff.as_ref()).is_some());
    let s = e.ctrl.snapshot();
    let text = s.repo.as_ref().unwrap().diff.as_ref().unwrap().diff.text().unwrap().clone();
    let keep: Vec<usize> = (0..text.lines.len()).filter(|&i| text.is_change(i) && text.line_str(i).eq_ignore_ascii_case("two")).collect();
    e.ctrl.send(Action::SetLinesSelected { path: "a.txt".into(), lines: keep, on: false, fingerprint: diff_lines_fingerprint(&text) });
    e.wait("lines picked", |s| matches!(s.repo.as_ref().unwrap().file_sel("a.txt"), FileSel::Lines { .. }));

    let picks = e.ctrl.snapshot().repo.as_ref().unwrap().stash_picks(Some("a.txt"));
    e.ctrl.send(Action::StashSelected { picks, name: String::new() });
    e.wait("stashed", |s| s.repo.as_ref().is_some_and(|r| r.stashes.len() == 1 && r.busy.is_none()));
    e.idle();
    assert_eq!((e.read("a.txt"), e.read("new.txt")), ("one\nTWO\nthree\n".into(), "new\n".into()));
    let s = e.ctrl.snapshot();
    let r = s.repo.as_ref().unwrap();
    assert_eq!(r.stashes[0].title(), "2 lines in a.txt");
    assert!(r.branch_stash().is_none(), "a picked stash never replaces the branch's own");
    assert_eq!(r.branch_stashes().count(), 1);

    e.ctrl.send(Action::StashApply { oid: r.stashes[0].oid.clone(), pop: true });
    e.wait("restored", |s| s.repo.as_ref().is_some_and(|r| r.stashes.is_empty() && r.busy.is_none()));
    e.idle();
    assert_eq!((e.read("a.txt"), e.read("new.txt")), ("ONE\nTWO\nthree\n".into(), "new\n".into()));
    assert!(e.ctrl.snapshot().prompt.is_none());
}

#[test]
fn stash_selected_backs_up_staged_content() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "staged\n");
    e.git(&["add", "a.txt"]);
    e.write("a.txt", "working\n");
    e.write("b.txt", "b\n");
    e.refresh();
    e.ctrl.send(Action::SetFileChecked { path: "b.txt".into(), checked: false });
    e.wait("unticked", |s| s.repo.as_ref().unwrap().stash_picks(None).len() == 1);
    let picks = e.ctrl.snapshot().repo.as_ref().unwrap().stash_picks(None);
    e.ctrl.send(Action::StashSelected { picks, name: " my name ".into() });
    e.wait("stashed", |s| s.repo.as_ref().is_some_and(|r| r.stashes.len() == 1 && r.busy.is_none()));
    e.idle();
    assert_eq!(e.git(&["stash", "list", "--format=%gs"]).trim(), "On main: my name");
    assert_eq!(e.git(&["status", "--porcelain"]).trim(), "?? b.txt");
    assert_eq!(e.git(&["show", "stash@{0}:a.txt"]), "working\n");
    // The stash holds the working copy; the staged one is in the backups.
    e.ctrl.send(Action::LoadDiscards);
    e.wait("staged content backed up", |s| s.recover.len() == 1);
    assert_eq!(std::fs::read_to_string(e.ctrl.snapshot().recover[0].folder.join("a.txt")).unwrap(), "staged\n");
}

#[test]
fn stashing_a_rename_keeps_a_new_file_at_the_old_path() {
    let e = setup(Settings::default());
    e.open();
    // On Linux a name that differs only in case is another file too.
    let renamed = if cfg!(windows) { "b.txt" } else { "A.txt" };
    e.git(&["mv", "a.txt", renamed]);
    e.write("a.txt", "brand new\n");
    e.refresh();
    let mut picks = e.ctrl.snapshot().repo.as_ref().unwrap().stash_picks(None);
    assert_eq!(picks.len(), 2);
    picks.retain(|(f, _)| f.path == renamed);
    e.ctrl.send(Action::StashSelected { picks, name: String::new() });
    e.wait("refused", |s| s.errors.iter().any(|x| x.message.contains("renamed from 'a.txt'")));
    assert_eq!(e.read("a.txt"), "brand new\n");
    assert_eq!(e.git(&["stash", "list"]), "");
}

#[test]
fn stash_selected_never_takes_a_file_that_was_not_picked() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "picked\n");
    e.write("b.txt", "not picked\n");
    e.refresh();
    let picks = e.ctrl.snapshot().repo.as_ref().unwrap().stash_picks(Some("a.txt"));
    // Only b.txt is left by the time the name dialog is confirmed.
    e.git(&["checkout", "--", "a.txt"]);
    e.refresh();
    e.ctrl.send(Action::StashSelected { picks, name: String::new() });
    e.wait("refused", |s| s.errors.iter().any(|x| x.title == "Couldn't stash the changes"));
    assert_eq!(e.read("b.txt"), "not picked\n");
    assert_eq!(e.git(&["stash", "list"]), "");
}

#[test]
fn clashing_restore_offers_to_stash_first() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "stashed\n");
    e.refresh();
    e.ctrl.send(Action::StashAll);
    e.wait("stashed", |s| s.repo.as_ref().is_some_and(|r| r.stashes.len() == 1 && r.busy.is_none()));
    e.write("a.txt", "edited since\n");
    e.refresh();
    e.ctrl.send(Action::RestoreBranchStash);
    e.wait("stash offered", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    assert_eq!(e.read("a.txt"), "edited since\n");
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("restored", |s| s.repo.as_ref().is_some_and(|r| r.busy.is_none()) && e.read("a.txt") == "stashed\n");
    e.idle();
    let list = e.git(&["stash", "list", "--format=%H"]);
    assert_eq!(list.lines().count(), 1);
    assert_eq!(e.git(&["show", "stash@{0}:a.txt"]), "edited since\n");
}

#[test]
fn open_stash_shows_its_files_and_diffs() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nstashed\nthree\n");
    e.write("u.txt", "untracked\n");
    e.refresh();
    e.ctrl.send(Action::StashAll);
    e.wait("stashed", |s| s.repo.as_ref().is_some_and(|r| r.stashes.len() == 1 && r.busy.is_none()));
    let oid = e.ctrl.snapshot().repo.as_ref().unwrap().stashes[0].oid.clone();
    let added = |s: &AppState, file: usize| {
        let v = s.repo.as_ref()?.stash_view.as_ref().filter(|v| v.selected_file == Some(file))?;
        let t = v.diff.as_ref()?.diff.text()?.clone();
        Some((0..t.lines.len()).filter(|&i| t.lines[i].kind == git::diff::LineKind::Add).map(|i| t.line_str(i).into_owned()).collect::<Vec<_>>())
    };
    e.ctrl.send(Action::OpenStash(Some(oid)));
    e.wait("first diff", |s| added(s, 0) == Some(vec!["stashed".into()]));
    e.ctrl.send(Action::SelectStashFile(1));
    e.wait("untracked diff", |s| added(s, 1) == Some(vec!["untracked".into()]));
    e.ctrl.send(Action::OpenStash(None));
    e.wait("freed", |s| s.repo.as_ref().unwrap().stash_view.is_none());
    e.ctrl.send(Action::OpenStash(Some("0".repeat(40))));
    e.wait("missing stash", |s| s.repo.as_ref().unwrap().stash_view.as_ref().is_some_and(|v| v.error.is_some()));
}

#[test]
fn one_file_of_a_stash_can_be_restored() {
    let e = setup(Settings::default());
    e.open();
    e.write("a.txt", "one\nstashed\nthree\n");
    e.write("u.txt", "untracked\n");
    e.refresh();
    e.ctrl.send(Action::StashAll);
    e.wait("stashed", |s| s.repo.as_ref().is_some_and(|r| r.stashes.len() == 1 && r.busy.is_none()));
    let oid = e.ctrl.snapshot().repo.as_ref().unwrap().stashes[0].oid.clone();
    e.ctrl.send(Action::OpenStash(Some(oid)));
    e.wait("contents", |s| s.repo.as_ref().unwrap().stash_view.as_ref().is_some_and(|v| v.contents.is_some()));
    let files = e.ctrl.snapshot().repo.as_ref().unwrap().stash_view.as_ref().unwrap().contents.as_ref().unwrap().files.clone();
    let restore = |path: &str| Action::RestoreStashFile(Box::new(files.iter().find(|f| f.new_path == path).unwrap().clone()));

    e.ctrl.send(restore("u.txt"));
    e.wait("untracked file back", |s| s.repo.as_ref().unwrap().busy.is_none() && e.repo.join("u.txt").exists());
    assert_eq!(e.read("u.txt"), "untracked\n");
    assert!(!e.read("a.txt").contains("stashed"));
    assert_eq!(e.git(&["stash", "list"]).lines().count(), 1);

    // A clash changes nothing until the edits are stashed.
    e.write("a.txt", "one\nedited since\nthree\n");
    e.refresh();
    e.ctrl.send(restore("a.txt"));
    e.wait("stash offered", |s| matches!(s.prompt, Some(Prompt::StashBeforeOperation { .. })));
    assert_eq!(e.read("a.txt"), "one\nedited since\nthree\n");
    e.ctrl.send(Action::ConfirmPrompt { dont_ask_again: false });
    e.wait("restored", |s| s.repo.as_ref().is_some_and(|r| r.busy.is_none()) && e.read("a.txt") == "one\nstashed\nthree\n");
    e.idle();
    assert_eq!(e.git(&["stash", "list"]).lines().count(), 2);

    // Edits that were committed can't be stashed away, so it only explains.
    e.write("a.txt", "one\ncommitted since\nthree\n");
    e.git(&["commit", "-qam", "clash"]);
    e.refresh();
    e.ctrl.send(restore("a.txt"));
    e.wait("explained", |s| s.repo.as_ref().unwrap().busy.is_none() && s.errors.iter().any(|x| x.title == "Couldn't restore the file"));
    assert_eq!(e.read("a.txt"), "one\ncommitted since\nthree\n");
}

#[test]
fn stashes_follow_a_renamed_branch() {
    let e = setup(Settings::default());
    e.open();
    let old = e.ctrl.snapshot().repo.as_ref().unwrap().current_branch().unwrap().to_string();
    e.write("a.txt", "automatic\n");
    e.refresh();
    e.git(&["stash", "push", "-m", &format!("!!gh-rustop<{old}>")]);
    e.write("a.txt", "named\n");
    e.git(&["stash", "push", "-m", "named"]);
    e.refresh();
    for (from, to) in [(old.as_str(), "second"), ("second", "third")] {
        e.ctrl.send(Action::RenameBranch { old: from.into(), new: to.into() });
        e.wait("stashes follow", |s| {
            let r = s.repo.as_ref().unwrap();
            r.busy.is_none() && r.current_branch() == Some(to) && r.branch_stashes().count() == 2 && r.branch_stash().is_some()
        });
    }
    // A new branch with the old name doesn't get them back.
    e.git(&["switch", "-qc", &old]);
    e.refresh();
    e.wait("none here", |s| s.repo.as_ref().is_some_and(|r| r.current_branch() == Some(old.as_str()) && r.branch_stashes().count() == 0));
}
