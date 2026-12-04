mod common;

use std::sync::Arc;

use common::Fixture;
use gh_rustop_git::commit::{self, CommitRequest, FileSelection, Selection};
use gh_rustop_git::diff::{self, DiffOptions, LineKind};
use gh_rustop_git::status::{self, ChangeKind};
use gh_rustop_git::{GitErrorKind, patch};

async fn diff_of(f: &Fixture, path: &str, untracked: bool) -> diff::FileDiff {
    let head = commit::rev_parse_opt(&f.runner, f.wd(), "HEAD").await.unwrap();
    diff::working_tree_diff(&f.runner, f.wd(), head.as_deref(), path, None, untracked, DiffOptions::default()).await.unwrap()
}

/// Selects changed lines whose text satisfies `pred`.
fn select(d: &diff::FileDiff, pred: impl Fn(&str, LineKind) -> bool) -> Selection {
    let text = d.text().expect("text diff").clone();
    let selected: Vec<bool> = (0..text.lines.len()).map(|i| text.is_change(i) && pred(&text.line_str(i), text.lines[i].kind)).collect();
    Selection::Lines { diff: d.clone(), text, selected: Arc::new(selected) }
}

fn req(files: Vec<FileSelection>, msg: &str) -> CommitRequest {
    CommitRequest { files, message: msg.into(), amend: false, co_authors: vec![] }
}

fn all(path: &str) -> FileSelection {
    FileSelection { path: path.into(), old_path: None, selection: Selection::All }
}

#[tokio::test]
async fn partial_commit_multiple_hunks() {
    let f = Fixture::new().await;
    let base: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    f.write("a.txt", &base);
    f.commit_all("init").await;
    let mut changed = base.replace("line 3\n", "line 3 changed\n").replace("line 25\n", "line 25 changed\n");
    changed.push_str("line 31\n");
    f.write("a.txt", &changed);

    let d = diff_of(&f, "a.txt", false).await;
    assert_eq!(d.text().unwrap().hunks.len(), 2);
    // Only the first hunk's change.
    let sel = select(&d, |l, _| l == "line 3" || l == "line 3 changed");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "a.txt".into(), old_path: None, selection: sel }], "partial"))
        .await
        .unwrap();
    assert!(out.warning.is_none());
    assert!(out.pending_sync.is_none());
    let committed = String::from_utf8(f.show("HEAD:a.txt").await).unwrap();
    assert_eq!(committed, base.replace("line 3\n", "line 3 changed\n"));
    // Working tree untouched; the rest is still a change; nothing staged.
    assert_eq!(String::from_utf8(f.read("a.txt")).unwrap(), changed);
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert_eq!(st.files.len(), 1);
    assert!(!st.files[0].staged, "real index must be synced");
    // No temporary index left behind.
    assert!(std::fs::read_dir(&f.paths.git_dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("gh-rustop-index-")));
}

#[tokio::test]
async fn partial_commit_crlf_and_no_final_newline() {
    let f = Fixture::new().await;
    f.write("crlf.txt", "a\r\nb\r\nc\r\n");
    f.write("nonl.txt", "x\ny");
    f.commit_all("init").await;
    f.write("crlf.txt", "a\r\nB\r\nc\r\nd\r\n");
    f.write("nonl.txt", "x\ny\nz");

    let d1 = diff_of(&f, "crlf.txt", false).await;
    let s1 = select(&d1, |l, _| l.starts_with('d'));
    let d2 = diff_of(&f, "nonl.txt", false).await;
    let s2 = select(&d2, |l, k| l == "z" || (l == "y" && k == LineKind::Add) || (l == "y" && k == LineKind::Delete));
    commit::create_commit(
        &f.runner,
        &f.paths,
        &req(
            vec![
                FileSelection { path: "crlf.txt".into(), old_path: None, selection: s1 },
                FileSelection { path: "nonl.txt".into(), old_path: None, selection: s2 },
            ],
            "partial",
        ),
    )
    .await
    .unwrap();
    assert_eq!(f.show("HEAD:crlf.txt").await, b"a\r\nb\r\nc\r\nd\r\n");
    assert_eq!(f.show("HEAD:nonl.txt").await, b"x\ny\nz");
}

#[tokio::test]
async fn partial_commit_only_added_line_after_missing_newline() {
    let f = Fixture::new().await;
    f.write("n.txt", "a\nb");
    f.commit_all("init").await;
    f.write("n.txt", "a\nb\nc");
    let d = diff_of(&f, "n.txt", false).await;
    let s = select(&d, |l, k| l == "c" && k == LineKind::Add);
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "n.txt".into(), old_path: None, selection: s }], "c")).await.unwrap();
    assert_eq!(f.show("HEAD:n.txt").await, b"a\nb\nc");
}

#[tokio::test]
async fn mixed_line_endings_partial() {
    let f = Fixture::new().await;
    f.write("m.txt", "one\r\ntwo\nthree\r\n");
    f.commit_all("init").await;
    f.write("m.txt", "one\r\nTWO\nthree\r\nfour\n");
    let d = diff_of(&f, "m.txt", false).await;
    let s = select(&d, |l, _| l.starts_with("four"));
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "m.txt".into(), old_path: None, selection: s }], "m")).await.unwrap();
    assert_eq!(f.show("HEAD:m.txt").await, b"one\r\ntwo\nthree\r\nfour\n");
}

#[tokio::test]
async fn untracked_file_partial_and_full() {
    let f = Fixture::new().await;
    f.write("keep.txt", "k\n");
    f.commit_all("init").await;
    f.write("new.txt", "1\n2\n3\n");
    f.write("whole.txt", "w\n");
    let d = diff_of(&f, "new.txt", true).await;
    assert_eq!(d.text().unwrap().added(), 3);
    let s = select(&d, |l, _| l != "2");
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "new.txt".into(), old_path: None, selection: s }, all("whole.txt")], "new"))
        .await
        .unwrap();
    assert_eq!(f.show("HEAD:new.txt").await, b"1\n3\n");
    assert_eq!(f.show("HEAD:whole.txt").await, b"w\n");
}

#[tokio::test]
async fn rename_full_and_deleted_file() {
    let f = Fixture::new().await;
    f.write("old.txt", "same content\nmore\n");
    f.write("gone.txt", "bye\n");
    f.commit_all("init").await;
    f.git(&["mv", "old.txt", "new.txt"]).await;
    std::fs::remove_file(f.wd().join("gone.txt")).unwrap();
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let r = st.files.iter().find(|x| x.kind == ChangeKind::Renamed).unwrap();
    assert_eq!(r.old_path.as_deref(), Some("old.txt"));
    commit::create_commit(
        &f.runner,
        &f.paths,
        &req(vec![FileSelection { path: "new.txt".into(), old_path: Some("old.txt".into()), selection: Selection::All }, all("gone.txt")], "mv"),
    )
    .await
    .unwrap();
    let tree = f.git(&["ls-tree", "--name-only", "HEAD"]).await;
    assert_eq!(tree.trim(), "new.txt");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert!(st.files.is_empty(), "{:?}", st.files);
}

#[tokio::test]
async fn pathspec_characters_are_literal() {
    let f = Fixture::new().await;
    f.write("notes[1].txt", "a\n");
    f.write("notes1.txt", "a\n");
    #[cfg(unix)]
    f.write("star*.txt", "a\n");
    f.commit_all("init").await;
    f.write("notes[1].txt", "b\n");
    f.write("notes1.txt", "b\n");
    #[cfg(unix)]
    f.write("star*.txt", "b\n");
    commit::create_commit(&f.runner, &f.paths, &req(vec![all("notes[1].txt")], "literal")).await.unwrap();
    assert_eq!(f.show("HEAD:notes1.txt").await, b"a\n");
    assert_eq!(f.show("HEAD:notes[1].txt").await, b"b\n");
}

#[tokio::test]
async fn staged_elsewhere_stays_staged() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.write("b.txt", "b\n");
    f.commit_all("init").await;
    f.write("a.txt", "a2\n");
    f.write("b.txt", "b2\n");
    f.git(&["add", "b.txt"]).await;
    commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "only a")).await.unwrap();
    assert_eq!(f.show("HEAD:b.txt").await, b"b\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let b = st.files.iter().find(|x| x.path == "b.txt").unwrap();
    assert!(b.staged, "b.txt stays staged");
    assert!(st.files.iter().all(|x| x.path != "a.txt"));
}

#[tokio::test]
async fn hook_that_stages_extra_files_is_synced() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let hook = f.paths.git_dir.join("hooks").join("pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho generated > generated.txt\ngit add generated.txt\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "hooked")).await.unwrap();
    assert!(out.committed_paths.contains(&"generated.txt".to_string()));
    assert_eq!(f.show("HEAD:generated.txt").await, b"generated\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert!(st.files.is_empty(), "everything committed and synced: {:?}", st.files);
}

#[tokio::test]
async fn failing_hook_leaves_index_unchanged() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.write("b.txt", "b\n");
    f.commit_all("init").await;
    let hook = f.paths.git_dir.join("hooks").join("pre-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    f.write("a.txt", "a2\n");
    f.write("b.txt", "b2\n");
    f.git(&["add", "b.txt"]).await;
    let index_before = std::fs::read(f.paths.git_dir.join("index")).unwrap();
    let head_before = f.head().await;
    let err = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "x")).await.unwrap_err();
    assert!(err.git_output().unwrap().contains("lint failed"));
    assert_eq!(std::fs::read(f.paths.git_dir.join("index")).unwrap(), index_before);
    assert_eq!(f.head().await, head_before);
}

#[tokio::test]
async fn unborn_branch_first_commit_and_undo() {
    let f = Fixture::new().await;
    f.write("a.txt", "1\n2\n");
    let d = diff_of(&f, "a.txt", true).await;
    let s = select(&d, |l, _| l == "1");
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "a.txt".into(), old_path: None, selection: s }], "first")).await.unwrap();
    assert_eq!(f.show("HEAD:a.txt").await, b"1\n");
    let undo = commit::undo_last_commit(&f.runner, &f.paths).await.unwrap();
    assert_eq!(undo.message, "first");
    assert!(undo.new_head.is_none());
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert_eq!(st.branch.oid, None);
    assert_eq!(st.files.len(), 1);
    assert_eq!(st.files[0].kind, ChangeKind::Untracked, "changes come back unstaged");
}

#[tokio::test]
async fn amend_and_undo_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "second")).await.unwrap();
    f.write("b.txt", "b\n");
    let mut r = req(vec![all("b.txt")], "second amended");
    r.amend = true;
    let out = commit::create_commit(&f.runner, &f.paths, &r).await.unwrap();
    assert!(out.warning.is_none());
    assert_eq!(f.git(&["rev-parse", "HEAD^"]).await.trim(), first);
    assert_eq!(f.git(&["log", "-1", "--format=%s"]).await.trim(), "second amended");
    let undo = commit::undo_last_commit(&f.runner, &f.paths).await.unwrap();
    assert_eq!(undo.new_head.as_deref(), Some(first.as_str()));
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert_eq!(st.files.len(), 2);
    assert!(st.files.iter().all(|x| !x.staged));
}

#[tokio::test]
async fn reword_message_with_hash_kept_on_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    f.write("a.txt", "b\n");
    commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "#123 fix\n\n# not a comment")).await.unwrap();
    assert_eq!(f.git(&["log", "-1", "--format=%B"]).await.trim(), "#123 fix\n\n# not a comment");
}

#[tokio::test]
async fn discard_selected_lines() {
    let f = Fixture::new().await;
    f.write("a.txt", "1\n2\n3\n");
    f.commit_all("init").await;
    f.write("a.txt", "1\nTWO\n3\n4\n");
    let d = diff_of(&f, "a.txt", false).await;
    let text = d.text().unwrap().clone();
    let sel = |i: usize| text.is_change(i) && text.line_str(i) == "4";
    let p = patch::build_reverse_patch(&d, &text, &sel).unwrap();
    gh_rustop_git::ops::apply_reverse(&f.runner, f.wd(), p).await.unwrap();
    assert_eq!(f.read("a.txt"), b"1\nTWO\n3\n");
}

#[tokio::test]
async fn nothing_selected_is_an_error() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let err = commit::create_commit(&f.runner, &f.paths, &req(vec![], "x")).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::InvalidArgument);
}

#[tokio::test]
async fn pending_sync_retry_rules() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    f.write("a.txt", "a2\n");
    let head = f.head().await;
    let entries = commit::ls_files_stage(&f.runner, f.wd(), &["a.txt".to_string()]).await.unwrap();
    let pending = commit::PendingSync { paths: vec!["a.txt".into()], new_head: head.clone(), index_entries: entries };
    assert_eq!(commit::retry_pending_sync(&f.runner, f.wd(), &pending).await.unwrap(), commit::RetryOutcome::Synced);
    // Staging after the failure means the retry is dropped.
    f.git(&["add", "a.txt"]).await;
    assert_eq!(commit::retry_pending_sync(&f.runner, f.wd(), &pending).await.unwrap(), commit::RetryOutcome::Dropped);
}

// ------------------------------------------------------------------
// Phase 3 review: failing tests that prove confirmed defects. They are
// ignored so the normal suite stays green; run with `-- --ignored`.

#[tokio::test]
#[ignore = "review R-1: undo on a detached root commit deletes .git/HEAD"]
async fn undo_detached_root_commit_keeps_head() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let root = f.commit_all("root").await;
    f.git(&["checkout", "-q", "--detach", &root]).await;
    // Undo either refuses or leaves a usable repository; it must never
    // delete HEAD itself.
    let _ = commit::undo_last_commit(&f.runner, &f.paths).await;
    assert!(f.paths.git_dir.join("HEAD").exists(), ".git/HEAD was deleted");
    let st = f.runner.cmd(f.wd()).args(["status", "--porcelain"]).run().await;
    assert!(st.is_ok(), "repository unusable after undo: {st:?}");
}

#[tokio::test]
#[ignore = "review R-10: undo in a shallow clone deletes the checked-out branch"]
async fn undo_in_shallow_clone_keeps_branch() {
    let f = Fixture::new().await;
    for i in 1..=3 {
        f.write("a.txt", format!("{i}\n"));
        f.commit_all(&format!("c{i}")).await;
    }
    let clone_dir = f.home.path().join("shallow");
    let url = format!("file://{}", f.wd().display());
    f.runner.cmd(f.home.path()).args(["clone", "-q", "--depth=1", &url]).arg(&clone_dir).run().await.unwrap();
    let paths = gh_rustop_git::repo::open(&clone_dir).unwrap();
    let tip = f.runner.cmd(&clone_dir).args(["rev-parse", "HEAD"]).run().await.unwrap().stdout_trimmed();
    // The tip's parent is just not fetched; Undo must not treat it as a
    // root commit.
    let _ = commit::undo_last_commit(&f.runner, &paths).await;
    let main = commit::rev_parse_opt(&f.runner, &clone_dir, "refs/heads/main").await.unwrap();
    assert_eq!(main.as_deref(), Some(tip.as_str()), "branch main was deleted or moved");
    let staged = f.runner.cmd(&clone_dir).args(["ls-files"]).run().await.unwrap().stdout_str();
    assert!(staged.contains("a.txt"), "the tip's files were removed from the index");
}

#[tokio::test]
#[ignore = "review R-11: checking a rename also commits an unselected file recreated at the old path"]
async fn rename_selection_does_not_commit_recreated_old_path() {
    let f = Fixture::new().await;
    f.write("old.txt", "content\n");
    f.commit_all("init").await;
    f.git(&["mv", "old.txt", "new.txt"]).await;
    // A new, unrelated file at the old path; the user doesn't check it.
    f.write("old.txt", "secret\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let ren = st.files.iter().find(|x| x.path == "new.txt").expect("rename row");
    assert_eq!(ren.old_path.as_deref(), Some("old.txt"));
    // What `Engine::commit` builds for a fully checked rename row.
    let sel = FileSelection { path: "new.txt".into(), old_path: ren.old_path.clone(), selection: Selection::All };
    let _ = commit::create_commit(&f.runner, &f.paths, &req(vec![sel], "rename")).await;
    let tree = f.git(&["ls-tree", "--name-only", "HEAD"]).await;
    assert!(!tree.lines().any(|l| l == "old.txt"), "unselected old.txt was committed: {tree}");
}

// R-8: a fresh temp index may belong to a running commit (possibly in another
// instance), so cleanup only removes stale ones.
#[tokio::test]
async fn cleanup_temp_indexes_skips_fresh_files() {
    let f = Fixture::new().await;
    let tmp = f.paths.git_dir.join(format!("{}test", commit::TEMP_INDEX_PREFIX));
    std::fs::write(&tmp, b"index").unwrap();
    commit::cleanup_temp_indexes(&f.paths.git_dir);
    assert!(tmp.exists(), "a fresh temp index was deleted");
    commit::cleanup_temp_indexes_older_than(&f.paths.git_dir, std::time::Duration::ZERO);
    assert!(!tmp.exists(), "a stale temp index was kept");
}

// Pruning a backup whose refs are already gone must succeed, so its row is
// deleted rather than retried forever.
#[tokio::test]
async fn delete_backup_refs_that_are_already_gone() {
    use gh_rustop_git::backup;
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    let b = backup::create(&f.runner, f.wd(), "Test", &["refs/heads/main".to_string()]).await.unwrap();
    backup::delete_refs(&f.runner, f.wd(), &b).await.unwrap();
    assert_eq!(f.git(&["for-each-ref", backup::BACKUP_PREFIX]).await.trim(), "");
    backup::delete_refs(&f.runner, f.wd(), &b).await.expect("deleting missing refs succeeds");
}
