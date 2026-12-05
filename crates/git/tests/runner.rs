//! `GitRunner` process lifecycle: grandchildren holding pipes (R-20),
//! cancellation (R-55), spawn errors and signals (R-80), and the editor
//! environment without a helper (R-132).

mod common;

#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

use common::isolated_runner;
use gh_rustop_git::GitErrorKind;
use gh_rustop_git::runner::HelperConfig;
#[cfg(unix)]
use gh_rustop_git::runner::ProgressFn;

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // A zombie still answers signal 0; it is gone once its new parent reaps it.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
async fn wait_gone(pid: i32) -> bool {
    let start = Instant::now();
    while alive(pid) && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !alive(pid)
}

#[cfg(unix)]
fn read_pid(path: &Path) -> i32 {
    std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

// R-20: a background job that inherits Git's stdout and stderr doesn't make
// the call wait for it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_grandchild_does_not_hold_the_call() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("bg.pid");
    let alias = format!("!sleep 30 & echo $! > '{}'; echo done", pid_file.display());
    let runner = isolated_runner(home.path());
    let started = Instant::now();
    let out = runner.cmd(dir.path()).config("alias.bg", &alias).arg("bg").run().await.unwrap();
    let took = started.elapsed();
    let pid = read_pid(&pid_file);
    // A normal exit leaves what Git started alone (an SSH ControlPersist
    // master must survive); clean up the test's own sleeper.
    let still_running = alive(pid);
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(took < Duration::from_millis(1500), "waited for the grandchild: {took:?}");
    assert_eq!(out.stdout_trimmed(), "done");
    assert!(still_running, "a normal exit killed a process Git started");
}

// R-55: cancelling a call kills Git's whole process tree and its progress
// callback stops.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_kills_the_tree_and_stops_progress() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("loop.pid");
    let alias = format!("!(while :; do printf 'Rebasing (1/2)\\r' >&2; sleep 0.02; done) & echo $! > '{}'; wait", pid_file.display());
    let runner = isolated_runner(home.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let progress: ProgressFn = Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let cmd = runner.cmd(dir.path()).config("alias.spin", &alias).arg("spin").progress(progress);
    let task = tokio::spawn(cmd.run());
    let start = Instant::now();
    while calls.load(Ordering::SeqCst) == 0 && start.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(calls.load(Ordering::SeqCst) > 0, "no progress before cancelling");
    let pid = read_pid(&pid_file);
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let gone = wait_gone(pid).await;
    if !gone {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    assert!(gone, "the grandchild outlived the cancelled call");
    let after = calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(calls.load(Ordering::SeqCst), after, "progress reported after cancelling");
}

// R-80: a missing working folder isn't reported as "Git not found".
#[tokio::test]
async fn missing_workdir_is_not_git_not_found() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("deleted-repo");
    let err = isolated_runner(home.path()).cmd(&gone).arg("status").run().await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::NotARepository, "{}", err.message);
    assert!(err.message.contains("deleted-repo"), "{}", err.message);

    let missing_git = dir.path().join("no-such-git");
    let err = gh_rustop_git::GitRunner::new(&missing_git).cmd(dir.path()).arg("status").run().await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::GitNotFound, "{}", err.message);
}

// R-80: Git killed by a signal reports the signal, not exit code -1.
#[cfg(unix)]
#[tokio::test]
async fn signal_termination_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("killed-git");
    std::fs::write(&fake, "#!/bin/sh\nkill -KILL $$\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runner = gh_rustop_git::GitRunner::new(&fake);
    let mut r = runner.cmd(dir.path()).arg("status").run().await;
    // A parallel test's fork can briefly hold the script open (ETXTBSY).
    for _ in 0..100 {
        match &r {
            Err(e) if e.message.contains("busy") => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                r = runner.cmd(dir.path()).arg("status").run().await;
            }
            _ => break,
        }
    }
    let err = r.unwrap_err();
    let out = err.output.as_ref().expect("git output");
    assert_eq!(out.exit_code, 128 + libc::SIGKILL);
    assert!(out.stderr.contains("signal 9"), "{}", out.stderr);
}

// R-132: without a helper, an editor inherited from the environment never
// runs, while an explicit `core.editor` still does.
#[tokio::test]
async fn no_helper_never_falls_back_to_an_inherited_editor() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let runner = isolated_runner(home.path());
    let editor = runner.cmd(dir.path()).args(["var", "GIT_EDITOR"]).run().await.unwrap();
    assert_eq!(editor.stdout_trimmed(), "false");
    let editor = runner.cmd(dir.path()).config("core.editor", "true").args(["var", "GIT_EDITOR"]).run().await.unwrap();
    assert_eq!(editor.stdout_trimmed(), "true");

    let with_helper = runner.clone().with_helper(HelperConfig { exe: dir.path().join("gh-rustop") });
    let editor = with_helper.cmd(dir.path()).config("core.editor", "true").args(["var", "GIT_EDITOR"]).run().await.unwrap();
    assert!(editor.stdout_trimmed().ends_with("gh-rustop' editor"), "{}", editor.stdout_trimmed());
}
