use std::sync::Arc;

#[cfg(unix)]
use crate::common;
use crate::common::Fixture;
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
    CommitRequest { files, message: msg.into(), amend: false, co_authors: vec![], expected_symref: None }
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
    assert_eq!(out.head_moved_after_commit, None);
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
    let out =
        commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "a.txt".into(), old_path: None, selection: s }], "first")).await.unwrap();
    assert_eq!(f.show("HEAD:a.txt").await, b"1\n");
    let undo = commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, Some("refs/heads/main")).await.unwrap();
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
    let undo = commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, Some("refs/heads/main")).await.unwrap();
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
    let entries = commit::pending_sync_entries(&f.runner, f.wd(), &["a.txt".to_string()]).await.unwrap();
    let pending = commit::PendingSync { paths: vec!["a.txt".into()], new_head: head.clone(), index_entries: Some(entries) };
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Synced);
    // Staging after the failure means the retry is dropped.
    f.git(&["add", "a.txt"]).await;
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Dropped);
}

// R-49: a held index.lock means another Git command is writing the index;
// the retry fails (and is kept for later) instead of racing it.
#[tokio::test]
async fn pending_sync_retry_waits_for_index_lock() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let head = f.head().await;
    let entries = commit::pending_sync_entries(&f.runner, f.wd(), &["a.txt".to_string()]).await.unwrap();
    let pending = commit::PendingSync { paths: vec!["a.txt".into()], new_head: head, index_entries: Some(entries) };
    let lock = f.paths.git_dir.join("index.lock");
    std::fs::write(&lock, b"").unwrap();
    let err = commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::IndexLocked);
    std::fs::remove_file(&lock).unwrap();
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Synced);
}

// R-67: unknown index entries can never prove the index is unchanged.
#[tokio::test]
async fn pending_sync_without_entries_is_dropped() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let pending = commit::PendingSync { paths: vec!["a.txt".into()], new_head: f.head().await, index_entries: None };
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Dropped);
}

// R-67: thousands of paths don't overflow the command line, and only the
// exact paths are listed (not entries below a folder of that name).
#[tokio::test]
async fn ls_files_stage_handles_many_paths() {
    let f = Fixture::new().await;
    let mut paths = Vec::new();
    for i in 0..3000 {
        let p = format!("dir/a-rather-long-file-name-to-fill-the-command-line-{i:05}.txt");
        f.write(&p, "x\n");
        paths.push(p);
    }
    f.write("only/below.txt", "x\n");
    f.commit_all("init").await;
    paths.sort();
    let mut asked = paths.clone();
    asked.push("only".into());
    let out = commit::ls_files_stage(&f.runner, f.wd(), &asked).await.unwrap();
    let listed: Vec<&str> = out.split('\0').filter(|r| !r.is_empty()).map(|r| r.split_once('\t').unwrap().1).collect();
    assert_eq!(listed, paths.iter().map(String::as_str).collect::<Vec<_>>());
}

// ------------------------------------------------------------------
// Phase 3 review: failing tests that prove confirmed defects. They are
// ignored so the normal suite stays green; run with `-- --ignored`.

#[tokio::test]
async fn undo_detached_root_commit_keeps_head() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let root = f.commit_all("root").await;
    f.git(&["checkout", "-q", "--detach", &root]).await;
    // Undo either refuses or leaves a usable repository; it must never
    // delete HEAD itself.
    let err = commit::undo_last_commit(&f.runner, &f.paths, &root, None).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::InvalidArgument);
    assert!(f.paths.git_dir.join("HEAD").exists(), ".git/HEAD was deleted");
    assert_eq!(f.head().await, root);
    let st = f.runner.cmd(f.wd()).args(["status", "--porcelain"]).run().await;
    assert!(st.is_ok(), "repository unusable after undo: {st:?}");
}

#[tokio::test]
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
    let err = commit::undo_last_commit(&f.runner, &paths, &tip, Some("refs/heads/main")).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::InvalidArgument);
    assert!(err.message.contains("shallow"), "{}", err.message);
    let main = commit::rev_parse_opt(&f.runner, &clone_dir, "refs/heads/main").await.unwrap();
    assert_eq!(main.as_deref(), Some(tip.as_str()), "branch main was deleted or moved");
    let staged = f.runner.cmd(&clone_dir).args(["ls-files"]).run().await.unwrap().stdout_str();
    assert!(staged.contains("a.txt"), "the tip's files were removed from the index");
}

#[tokio::test]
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
    let sel = FileSelection::for_change(ren, Selection::All);
    assert_eq!(sel.old_path.as_deref(), Some("old.txt"));
    let _ = commit::create_commit(&f.runner, &f.paths, &req(vec![sel], "rename")).await;
    let tree = f.git(&["ls-tree", "--name-only", "HEAD"]).await;
    assert!(!tree.lines().any(|l| l == "old.txt"), "unselected old.txt was committed: {tree}");
    assert!(tree.lines().any(|l| l == "new.txt"), "{tree}");
    // The recreated file is untouched and still shows as a change.
    assert_eq!(f.read("old.txt"), b"secret\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert_eq!(st.files.iter().map(|x| (x.path.as_str(), x.kind)).collect::<Vec<_>>(), vec![("old.txt", ChangeKind::Untracked)]);
}

// R-11: checking both the rename and the file recreated at its old path
// commits both.
#[tokio::test]
async fn rename_and_recreated_old_path_both_checked() {
    let f = Fixture::new().await;
    f.write("old.txt", "content\n");
    f.commit_all("init").await;
    f.git(&["mv", "old.txt", "new.txt"]).await;
    f.write("old.txt", "replacement\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let files: Vec<FileSelection> = st.files.iter().map(|x| FileSelection::for_change(x, Selection::All)).collect();
    assert_eq!(files.len(), 2, "{:?}", st.files);
    commit::create_commit(&f.runner, &f.paths, &req(files, "both")).await.unwrap();
    assert_eq!(f.show("HEAD:new.txt").await, b"content\n");
    assert_eq!(f.show("HEAD:old.txt").await, b"replacement\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert!(st.files.is_empty(), "{:?}", st.files);
}

// R-11: a partly selected rename also never adds the recreated old path.
#[tokio::test]
async fn partial_rename_does_not_commit_recreated_old_path() {
    let f = Fixture::new().await;
    f.write("old.txt", "1\n2\n3\n");
    f.commit_all("init").await;
    f.git(&["mv", "old.txt", "new.txt"]).await;
    f.write("new.txt", "1\n2\n3\n4\n5\n");
    f.write("old.txt", "secret\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let ren = st.files.iter().find(|x| x.path == "new.txt").unwrap();
    let head = f.head().await;
    let d = diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "new.txt", ren.old_path.as_deref(), false, DiffOptions::default()).await.unwrap();
    let sel = select(&d, |l, _| l != "5");
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection::for_change(ren, sel)], "partial rename")).await.unwrap();
    let tree = f.git(&["ls-tree", "--name-only", "HEAD"]).await;
    assert_eq!(tree.trim(), "new.txt");
    assert_eq!(f.show("HEAD:new.txt").await, b"1\n2\n3\n4\n");
}

// R-11: checking a copy commits only the copy, never unchecked edits to its
// source.
#[tokio::test]
async fn copy_selection_does_not_commit_source_edits() {
    let f = Fixture::new().await;
    let base: String = (1..=20).map(|i| format!("{i}\n")).collect();
    f.write("src.txt", &base);
    f.commit_all("init").await;
    f.git(&["config", "status.renames", "copies"]).await;
    f.write("copy.txt", &base);
    f.git(&["add", "copy.txt"]).await;
    f.write("src.txt", format!("{base}edit\n"));
    f.git(&["add", "src.txt"]).await;
    f.write("src.txt", format!("{base}edit\nmore\n"));
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let copy = st.files.iter().find(|x| x.path == "copy.txt").unwrap();
    assert_eq!((copy.kind, copy.old_path.as_deref()), (ChangeKind::Copied, Some("src.txt")));
    let sel = FileSelection::for_change(copy, Selection::All);
    assert_eq!(sel.old_path, None);
    commit::create_commit(&f.runner, &f.paths, &req(vec![sel], "copy")).await.unwrap();
    assert_eq!(f.show("HEAD:copy.txt").await, base.as_bytes());
    assert_eq!(f.show("HEAD:src.txt").await, base.as_bytes(), "unchecked source edits were committed");
}

// R-12: lines picked from an older version of the file are refused at
// commit time, even before a refresh noticed the change.
#[tokio::test]
async fn stale_line_selection_is_refused() {
    let f = Fixture::new().await;
    f.write("a.txt", "1\n2\n3\n");
    f.commit_all("init").await;
    f.write("a.txt", "1\n2_buggy\n3\n");
    let d = diff_of(&f, "a.txt", false).await;
    let sel = select(&d, |l, k| k == LineKind::Add && l == "2_buggy" || k == LineKind::Delete);
    // The file changes before Commit is clicked.
    f.write("a.txt", "1\n2_fixed\n3\n");
    let head = f.head().await;
    let err = commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "a.txt".into(), old_path: None, selection: sel }], "stale"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, GitErrorKind::SelectionMismatch, "{}", err.message);
    assert_eq!(f.head().await, head, "nothing may be committed");
    // An untracked file edited after picking lines is refused too.
    f.write("u.txt", "a\nb\n");
    let d = diff_of(&f, "u.txt", true).await;
    let sel = select(&d, |l, _| l == "a");
    f.write("u.txt", "a2\nb\n");
    let err = commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "u.txt".into(), old_path: None, selection: sel }], "stale"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, GitErrorKind::SelectionMismatch, "{}", err.message);
    // Unchanged since: the selection commits.
    f.write("u.txt", "a\nb\n");
    let d = diff_of(&f, "u.txt", true).await;
    let sel = select(&d, |l, _| l == "a");
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "u.txt".into(), old_path: None, selection: sel }], "ok")).await.unwrap();
    assert_eq!(f.show("HEAD:u.txt").await, b"a\n");
}

// R-24: with `diff.ignoreSubmodules=all`, a committed submodule bump is
// still synced into the real index.
#[tokio::test]
async fn submodule_bump_syncs_index_when_diff_ignores_submodules() {
    let f = Fixture::new().await;
    let sm = f.home.path().join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    f.runner.cmd(&sm).args(["init", "-q", "-b", "main"]).run().await.unwrap();
    std::fs::write(sm.join("x"), "1\n").unwrap();
    f.runner.cmd(&sm).args(["add", "x"]).run().await.unwrap();
    f.runner.cmd(&sm).args(["commit", "-q", "-m", "s1"]).run().await.unwrap();
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let url = sm.to_string_lossy().replace('\\', "/");
    f.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "sub"]).await;
    f.git(&["commit", "-q", "-m", "add sub"]).await;
    let sub = f.wd().join("sub");
    std::fs::write(sub.join("x"), "2\n").unwrap();
    f.runner.cmd(&sub).args(["commit", "-q", "-a", "-m", "s2"]).run().await.unwrap();
    let bumped = f.runner.cmd(&sub).args(["rev-parse", "HEAD"]).run().await.unwrap().stdout_trimmed();
    f.git(&["config", "diff.ignoreSubmodules", "all"]).await;
    // R-70: the worktree diff shows the checked-out commit.
    let head = f.head().await;
    let d = diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "sub", None, false, DiffOptions::default()).await.unwrap();
    assert!(matches!(&d.content, diff::DiffContent::Submodule { new: Some(n), .. } if *n == bumped), "{:?}", d.content);
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("sub")], "bump")).await.unwrap();
    assert!(out.pending_sync.is_none());
    assert_eq!(out.committed_paths, vec!["sub".to_string()]);
    let staged = f.git(&["ls-files", "-s", "sub"]).await;
    assert!(staged.contains(&bumped), "real index keeps the old gitlink: {staged}");
    let cached = f.git(&["-c", "diff.ignoreSubmodules=none", "diff", "--cached", "--name-only"]).await;
    assert_eq!(cached.trim(), "", "a staged revert of the submodule is left");
}

// R-22: a file → symlink type change doesn't shift the next file's patch.
#[cfg(unix)]
#[tokio::test]
async fn type_change_does_not_shift_later_diffs() {
    let f = Fixture::new().await;
    f.write("f", "x\ny\n");
    f.write("g", "g\n");
    f.commit_all("init").await;
    std::fs::remove_file(f.wd().join("f")).unwrap();
    std::os::unix::fs::symlink("g", f.wd().join("f")).unwrap();
    f.write("g", "g2\n");
    f.git(&["add", "-A"]).await;
    f.git(&["commit", "-q", "-m", "change"]).await;
    let files = diff::tree_diff(&f.runner, f.wd(), "HEAD~1", "HEAD", DiffOptions::default()).await.unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].status, diff::RawStatus::TypeChanged);
    let t = files[0].text().unwrap();
    assert_eq!(t.added(), 1);
    assert_eq!(t.deleted(), 2);
    let g = files[1].text().unwrap();
    let changed: Vec<String> = (0..g.lines.len()).filter(|i| g.is_change(*i)).map(|i| g.line_str(i).into_owned()).collect();
    assert_eq!(changed, vec!["g", "g2"]);
}

// R-71: discarding lines of a deleted file brings back just those lines.
#[tokio::test]
async fn discard_lines_of_deleted_file_recreates_it() {
    let f = Fixture::new().await;
    f.write("d.txt", "1\n2\n3\n");
    f.commit_all("init").await;
    std::fs::remove_file(f.wd().join("d.txt")).unwrap();
    let d = diff_of(&f, "d.txt", false).await;
    assert_eq!(d.status, diff::RawStatus::Deleted);
    let text = d.text().unwrap().clone();
    let p = patch::build_reverse_patch(&d, &text, &|i| text.is_change(i) && text.line_str(i) == "2").unwrap();
    gh_rustop_git::ops::apply_reverse(&f.runner, f.wd(), p).await.unwrap();
    assert_eq!(f.read("d.txt"), b"2\n");
    // All lines: the whole file comes back.
    std::fs::remove_file(f.wd().join("d.txt")).unwrap();
    let p = patch::build_reverse_patch(&d, &text, &|i| text.is_change(i)).unwrap();
    gh_rustop_git::ops::apply_reverse(&f.runner, f.wd(), p).await.unwrap();
    assert_eq!(f.read("d.txt"), b"1\n2\n3\n");
}

// R-68: a partial commit of a rename whose paths need quoting.
#[cfg(unix)]
#[tokio::test]
async fn partial_rename_with_special_characters() {
    let f = Fixture::new().await;
    f.write("old\t\"q\".txt", "1\n2\n3\n");
    f.commit_all("init").await;
    f.git(&["mv", "old\t\"q\".txt", "new\\x.txt"]).await;
    f.write("new\\x.txt", "1\n2\n3\n4\n5\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let ren = st.files.iter().find(|x| x.kind == ChangeKind::Renamed).unwrap();
    let head = f.head().await;
    let d = diff::working_tree_diff(&f.runner, f.wd(), Some(&head), &ren.path, ren.old_path.as_deref(), false, DiffOptions::default()).await.unwrap();
    assert_eq!(d.status, diff::RawStatus::Renamed);
    let sel = select(&d, |l, _| l == "4");
    commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection::for_change(ren, sel)], "quoted")).await.unwrap();
    assert_eq!(f.show("HEAD:new\\x.txt").await, b"1\n2\n3\n4\n");
    let tree = f.git(&["ls-tree", "--name-only", "-z", "HEAD"]).await;
    assert_eq!(tree, "new\\x.txt\0");
}

// R-69: porcelain v2 rows for `git rm --cached` and `git add -N`.
#[tokio::test]
async fn status_reconciles_rm_cached_and_intent_to_add() {
    let f = Fixture::new().await;
    f.write("kept.txt", "a\n");
    f.commit_all("init").await;
    f.git(&["rm", "-q", "--cached", "kept.txt"]).await;
    f.write("n.txt", "n\n");
    f.git(&["add", "-N", "n.txt"]).await;
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let rows: Vec<_> = st.files.iter().map(|x| (x.path.as_str(), x.kind, x.staged)).collect();
    assert_eq!(rows, vec![("kept.txt", ChangeKind::Modified, true), ("n.txt", ChangeKind::Added, false)]);
    // Discarding the kept file restores it from HEAD instead of deleting it.
    gh_rustop_git::ops::discard_files(&f.runner, f.wd(), &st.files[..1], true).await.unwrap();
    assert_eq!(f.read("kept.txt"), b"a\n");
    assert_eq!(f.git(&["ls-files", "kept.txt"]).await.trim(), "kept.txt");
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

// R-23: Undo targets the commit the banner was shown for; a commit made
// since (by another tool) must not be undone instead.
#[tokio::test]
async fn undo_refuses_when_head_moved_since_banner() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let ours = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    f.write("b.txt", "b\n");
    let theirs = f.commit_all("theirs").await;
    let err = commit::undo_last_commit(&f.runner, &f.paths, &ours.new_head, ours.head_ref.as_deref()).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.head().await, theirs);
    assert_eq!(f.git(&["status", "--porcelain"]).await.trim(), "");
}

// R-23: apply_undo is a compare-and-swap, so HEAD moving between plan and
// apply leaves the branch alone.
#[tokio::test]
async fn apply_undo_refuses_when_head_moved_after_plan() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let ours = f.commit_all("ours").await;
    let plan = commit::plan_undo(&f.runner, &f.paths, &ours, Some("refs/heads/main")).await.unwrap();
    assert_eq!(plan.head_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(plan.committed, vec!["a.txt".to_string()]);
    f.write("b.txt", "b\n");
    let theirs = f.commit_all("theirs").await;
    let err = commit::apply_undo(&f.runner, &f.paths, &plan).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.head().await, theirs);
}

// A root-commit plan whose branch was recreated elsewhere isn't applied.
#[tokio::test]
async fn apply_undo_root_commit_is_compare_and_swap() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let root = f.commit_all("root").await;
    let plan = commit::plan_undo(&f.runner, &f.paths, &root, Some("refs/heads/main")).await.unwrap();
    assert!(plan.parent.is_none());
    f.write("a.txt", "b\n");
    let next = f.commit_all("next").await;
    let err = commit::apply_undo(&f.runner, &f.paths, &plan).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.head().await, next);
}

/// A `git` wrapper that, once `marker` exists, makes an "external" commit on
/// top of HEAD right before running `git commit --amend`, then writes that
/// commit's OID to `marker.done`. Simulates another tool committing between
/// gh-rustop's HEAD check and the amend.
#[cfg(unix)]
fn racing_git(dir: &std::path::Path, marker: &std::path::Path) -> std::path::PathBuf {
    racing_git_with_parent(dir, marker, "HEAD")
}

/// Like [`racing_git`], with the external commit's parent given as a rev
/// (`HEAD^` makes it an external amend: same parent as HEAD).
#[cfg(unix)]
fn racing_git_with_parent(dir: &std::path::Path, marker: &std::path::Path, parent: &str) -> std::path::PathBuf {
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
      p=$(env -u GIT_INDEX_FILE "{real}" rev-parse "{parent}")
      c=$(env -u GIT_INDEX_FILE "{real}" commit-tree -p "$p" -m external "$t" </dev/null)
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
    // Another test thread may have forked while the script was open for
    // writing ("Text file busy"); wait until it can be run.
    for _ in 0..100 {
        match std::process::Command::new(&p).arg("--version").output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => break,
        }
    }
    p
}

// R-48: an amend that raced another tool's commit replaced that commit, not
// the one gh-rustop meant to amend. The warning says which commit it was.
#[cfg(unix)]
#[tokio::test]
async fn amend_parent_mismatch_records_replaced_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let second = f.commit_all("second").await;
    let marker = f.home.path().join("race");
    let git = racing_git(f.home.path(), &marker);
    let runner = common::isolated_runner_with(&git, f.home.path());
    std::fs::write(&marker, "").unwrap();
    f.write("b.txt", "b\n");
    let mut r = req(vec![all("b.txt")], "second amended");
    r.amend = true;
    let out = commit::create_commit(&runner, &f.paths, &r).await.unwrap();
    let external = std::fs::read_to_string(marker.with_extension("done")).unwrap().trim().to_string();
    assert_ne!(external, second);
    match out.warning {
        Some(commit::CommitWarning::ParentMismatch { replaced, actual, .. }) => {
            assert_eq!(replaced.as_deref(), Some(external.as_str()), "replaced should be the external commit");
            assert_eq!(actual, vec![second.clone()]);
        }
        w => panic!("expected ParentMismatch, got {w:?}"),
    }
}

// R-48: another tool amended HEAD (same parent) right before our amend, so
// the parents still match; the reflog shows the amend replaced its commit.
#[cfg(unix)]
#[tokio::test]
async fn amend_after_external_same_parent_amend_is_flagged() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let second = f.commit_all("second").await;
    let marker = f.home.path().join("race");
    let git = racing_git_with_parent(f.home.path(), &marker, "HEAD^");
    let runner = common::isolated_runner_with(&git, f.home.path());
    std::fs::write(&marker, "").unwrap();
    f.write("b.txt", "b\n");
    let mut r = req(vec![all("b.txt")], "second amended");
    r.amend = true;
    let out = commit::create_commit(&runner, &f.paths, &r).await.unwrap();
    let external = std::fs::read_to_string(marker.with_extension("done")).unwrap().trim().to_string();
    assert_ne!(external, second);
    match out.warning {
        Some(commit::CommitWarning::ParentMismatch { replaced, actual, expected }) => {
            assert_eq!(replaced.as_deref(), Some(external.as_str()));
            assert_eq!(actual, vec![first.clone()]);
            assert_eq!(expected.as_deref(), Some(first.as_str()));
        }
        w => panic!("expected ParentMismatch, got {w:?}"),
    }
}

// An ordinary amend reads the reflog too, and doesn't warn.
#[tokio::test]
async fn plain_amend_has_no_warning_and_records_head_ref() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("b.txt", "b\n");
    let mut r = req(vec![all("b.txt")], "first amended");
    r.amend = true;
    let out = commit::create_commit(&f.runner, &f.paths, &r).await.unwrap();
    assert!(out.warning.is_none(), "{:?}", out.warning);
    assert_eq!(out.head_ref.as_deref(), Some("refs/heads/main"));
}

// R-23/R-87: switching to another branch at the same commit counts as
// HEAD moving; the other branch is never moved.
#[tokio::test]
async fn undo_refuses_after_switching_branch_at_same_oid() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let ours = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    f.git(&["checkout", "-q", "-b", "other"]).await;
    let err = commit::undo_last_commit(&f.runner, &f.paths, &ours.new_head, ours.head_ref.as_deref()).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.git(&["rev-parse", "refs/heads/other"]).await.trim(), ours.new_head);
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), ours.new_head);
    // A plan made on main isn't applied once HEAD is on another branch.
    f.git(&["checkout", "-q", "main"]).await;
    let plan = commit::plan_undo(&f.runner, &f.paths, &ours.new_head, Some("refs/heads/main")).await.unwrap();
    f.git(&["checkout", "-q", "other"]).await;
    let err = commit::apply_undo(&f.runner, &f.paths, &plan).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.git(&["rev-parse", "refs/heads/other"]).await.trim(), ours.new_head);
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), ours.new_head);
}

// Undo on a detached HEAD moves HEAD only, never a branch at that commit.
#[tokio::test]
async fn undo_on_detached_head_moves_only_head() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let second = f.commit_all("second").await;
    f.git(&["checkout", "-q", "--detach", &second]).await;
    let undo = commit::undo_last_commit(&f.runner, &f.paths, &second, None).await.unwrap();
    assert_eq!(undo.new_head.as_deref(), Some(first.as_str()));
    assert_eq!(f.head().await, first);
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), second);
    // Detached when planned: refused once HEAD is on a branch at that commit.
    f.git(&["checkout", "-q", "-f", "main"]).await;
    let err = commit::undo_last_commit(&f.runner, &f.paths, &second, None).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), second);
}

// Track 2A: no Undo while a merge is in progress.
#[tokio::test]
async fn undo_refuses_during_merge() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.git(&["checkout", "-q", "-b", "side"]).await;
    f.write("a.txt", "side\n");
    f.commit_all("side").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    let ours = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    let r = f.runner.cmd(f.wd()).args(["merge", "side"]).ok_codes(&[0, 1]).run().await.unwrap();
    assert_eq!(r.exit_code, 1, "expected a conflict");
    let err = commit::undo_last_commit(&f.runner, &f.paths, &ours.new_head, Some("refs/heads/main")).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::InvalidArgument);
    assert!(err.message.contains("operation in progress"), "{}", err.message);
    assert_eq!(f.head().await, ours.new_head);
    assert!(f.paths.git_dir.join("MERGE_HEAD").exists());
}

// ------------------------------------------------------------------
// Phase 3.5 fixes.

#[cfg(unix)]
fn make_executable(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}
#[cfg(not(unix))]
fn make_executable(_: &std::path::Path) {}

fn write_hook(f: &Fixture, name: &str, body: &str) {
    let hook = f.paths.git_dir.join("hooks").join(name);
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, body).unwrap();
    make_executable(&hook);
}

/// A `git` wrapper that runs `before` (sh) right before any command whose
/// arguments contain `pattern`, once `marker` exists (then removes it), and
/// `after` right after it.
#[cfg(unix)]
fn wrapped_git(dir: &std::path::Path, marker: &std::path::Path, pattern: &str, before: &str, after: &str) -> std::path::PathBuf {
    let real = String::from_utf8(std::process::Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout).unwrap().trim().to_string();
    let p = dir.join(format!("wrapped-git-{}", std::process::id()));
    let m = marker.display();
    std::fs::write(
        &p,
        format!(
            r#"#!/bin/sh
case " $* " in
  *"{pattern}"*)
    if [ -f "{m}" ]; then
      rm -f "{m}"
      GIT="{real}"
      {before}
      "{real}" "$@"
      rc=$?
      {after}
      exit $rc
    fi
    ;;
esac
exec "{real}" "$@"
"#
        ),
    )
    .unwrap();
    make_executable(&p);
    for _ in 0..100 {
        match std::process::Command::new(&p).arg("--version").output() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => break,
        }
    }
    p
}

// R-142: content staged after the commit (different from both the commit
// and the working tree) survives Undo; unchanged paths are unstaged.
#[tokio::test]
async fn undo_keeps_content_staged_after_the_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a1\n");
    f.write("b.txt", "b1\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    f.write("b.txt", "b2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt"), all("b.txt")], "second")).await.unwrap();
    f.write("a.txt", "a3\n");
    f.git(&["add", "a.txt"]).await;
    f.write("a.txt", "a4\n");
    let staged_blob = f.git(&["rev-parse", ":a.txt"]).await.trim().to_string();
    commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, out.head_ref.as_deref()).await.unwrap();
    assert_eq!(f.head().await, first);
    assert_eq!(f.git(&["rev-parse", ":a.txt"]).await.trim(), staged_blob, "staged a3 was lost");
    assert_eq!(f.show(":b.txt").await, b"b1\n", "b.txt is unstaged back to the parent");
    assert_eq!(f.read("a.txt"), b"a4\n");
}

#[tokio::test]
async fn sync_index_matching_skips_changed_and_unmerged_paths() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.write("b.txt", "b\n");
    f.write("c.txt", "c\n");
    let base = f.commit_all("base").await;
    f.git(&["checkout", "-q", "-b", "side"]).await;
    f.write("c.txt", "side\n");
    f.commit_all("side").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "a2\n");
    f.write("b.txt", "b2\n");
    f.write("c.txt", "main\n");
    let tip = f.commit_all("tip").await;
    let r = f.runner.cmd(f.wd()).args(["merge", "side"]).ok_codes(&[0, 1]).run().await.unwrap();
    assert_eq!(r.exit_code, 1);
    f.write("b.txt", "b3\n");
    f.git(&["add", "b.txt"]).await;
    let paths: Vec<String> = ["a.txt", "b.txt", "c.txt"].map(String::from).to_vec();
    let kept = commit::sync_index_matching(&f.runner, f.wd(), Some(&tip), Some(&base), &paths).await.unwrap();
    assert_eq!(kept, vec!["b.txt".to_string(), "c.txt".to_string()]);
    assert_eq!(f.show(":a.txt").await, b"a\n");
    assert_eq!(f.show(":b.txt").await, b"b3\n");
    assert!(!f.git(&["ls-files", "-u", "--", "c.txt"]).await.trim().is_empty(), "conflict stages were touched");
}

// R-143: a merge started after the plan (HEAD unmoved) makes apply refuse
// without touching the ref or the conflict stages.
#[tokio::test]
async fn apply_undo_refuses_when_merge_started_after_plan() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.git(&["checkout", "-q", "-b", "side"]).await;
    f.write("a.txt", "side\n");
    f.commit_all("side").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    let ours = f.commit_all("ours").await;
    let plan = commit::plan_undo(&f.runner, &f.paths, &ours, Some("refs/heads/main")).await.unwrap();
    let r = f.runner.cmd(f.wd()).args(["merge", "side"]).ok_codes(&[0, 1]).run().await.unwrap();
    assert_eq!(r.exit_code, 1);
    let err = commit::apply_undo(&f.runner, &f.paths, &plan).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::InvalidArgument);
    assert_eq!(f.head().await, ours);
    assert!(f.paths.git_dir.join("MERGE_HEAD").exists());
    assert!(!f.git(&["ls-files", "-u"]).await.trim().is_empty());
}

// R-144: a held index.lock fails Undo before the branch moves.
#[tokio::test]
async fn undo_fails_fast_when_index_locked() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let ours = f.commit_all("ours").await;
    std::fs::write(f.paths.git_dir.join("index.lock"), b"").unwrap();
    let err = commit::undo_last_commit(&f.runner, &f.paths, &ours, Some("refs/heads/main")).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::IndexLocked);
    assert_eq!(f.head().await, ours);
}

// R-144: when the index sync fails after the ref moved (a lock taken in
// between), the branch is moved back before the error is returned.
#[cfg(unix)]
#[tokio::test]
async fn undo_rolls_back_the_branch_when_index_sync_fails() {
    for root in [false, true] {
        let f = Fixture::new().await;
        f.write("a.txt", "a\n");
        let mut ours = f.commit_all("first").await;
        if !root {
            f.write("a.txt", "a2\n");
            ours = f.commit_all("ours").await;
        }
        let marker = f.home.path().join("lock-after-update-ref");
        let lock = f.paths.git_dir.join("index.lock");
        let git = wrapped_git(f.home.path(), &marker, " update-ref ", "", &format!("touch '{}'", lock.display()));
        let runner = common::isolated_runner_with(&git, f.home.path());
        std::fs::write(&marker, "").unwrap();
        let err = commit::undo_last_commit(&runner, &f.paths, &ours, Some("refs/heads/main")).await.unwrap_err();
        assert!(lock.exists(), "the wrapper didn't run");
        assert_eq!(err.kind, GitErrorKind::IndexLocked, "{err:?}");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(f.head().await, ours, "root={root}: the branch was left rewound");
        assert_eq!(f.git(&["symbolic-ref", "HEAD"]).await.trim(), "refs/heads/main");
    }
}

// R-145: a detached-HEAD Undo never detaches a HEAD another tool attached
// to a branch at the same commit just before the ref update.
#[cfg(unix)]
#[tokio::test]
async fn detached_undo_does_not_detach_a_reattached_head() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let second = f.commit_all("second").await;
    f.git(&["checkout", "-q", "--detach", &second]).await;
    let marker = f.home.path().join("attach");
    let git = wrapped_git(f.home.path(), &marker, " update-ref --stdin ", r#""$GIT" symbolic-ref HEAD refs/heads/main"#, "");
    let runner = common::isolated_runner_with(&git, f.home.path());
    std::fs::write(&marker, "").unwrap();
    let err = commit::undo_last_commit(&runner, &f.paths, &second, None).await.unwrap_err();
    assert!(!marker.exists(), "the wrapper didn't run");
    assert_eq!(err.kind, GitErrorKind::HeadMoved, "{err:?}");
    assert_eq!(f.git(&["symbolic-ref", "HEAD"]).await.trim(), "refs/heads/main", "HEAD was detached");
    assert_eq!(f.head().await, second);
}

// R-161: a post-commit hook that commits again doesn't make the outcome
// (and so the Undo banner) point at its commit.
#[tokio::test]
async fn post_commit_hook_moving_head_is_reported() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    write_hook(
        &f,
        "post-commit",
        "#!/bin/sh\n[ -n \"$GH_RUSTOP_TEST_IN_HOOK\" ] && exit 0\necho noise\nGH_RUSTOP_TEST_IN_HOOK=1 env -u GIT_INDEX_FILE git commit -q --allow-empty -m hook\n",
    );
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    let head = f.head().await;
    assert_eq!(f.git(&["log", "-1", "--format=%s", &out.new_head]).await.trim(), "ours");
    assert_eq!(out.head_moved_after_commit.as_deref(), Some(head.as_str()));
    assert_eq!(f.git(&["rev-parse", "HEAD^"]).await.trim(), out.new_head);
    assert!(out.warning.is_none(), "{:?}", out.warning);
    assert_eq!(out.old_head.as_deref(), Some(first.as_str()));
    let err = commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, out.head_ref.as_deref()).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
}

// R-161: a pre-commit hook that changes what's committed isn't mistaken
// for HEAD moving afterwards.
#[tokio::test]
async fn pre_commit_hook_is_not_a_head_move() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    write_hook(&f, "pre-commit", "#!/bin/sh\necho generated > generated.txt\ngit add generated.txt\n");
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "hooked")).await.unwrap();
    assert_eq!(out.head_moved_after_commit, None);
    assert_eq!(out.new_head, f.head().await);
    // Root commit and amend too.
    let g = Fixture::new().await;
    g.write("a.txt", "a\n");
    let out = commit::create_commit(&g.runner, &g.paths, &req(vec![all("a.txt")], "root")).await.unwrap();
    assert_eq!((out.head_moved_after_commit, out.new_head.clone()), (None, g.head().await));
    let mut r = req(vec![], "root amended");
    r.amend = true;
    let out = commit::create_commit(&g.runner, &g.paths, &r).await.unwrap();
    assert_eq!((out.head_moved_after_commit, out.new_head.clone()), (None, g.head().await));
    assert!(out.warning.is_none(), "{:?}", out.warning);
}

// R-156: a temp index whose owner lock is held is never cleaned up,
// however old; an unlocked old owner file and its index are.
#[tokio::test]
async fn cleanup_skips_locked_temp_indexes_whatever_their_age() {
    let f = Fixture::new().await;
    let g = &f.paths.git_dir;
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    let age = |p: &std::path::Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
    let live = g.join(format!("{}live", commit::TEMP_INDEX_PREFIX));
    std::fs::write(&live, b"index").unwrap();
    let owner = std::fs::File::create(g.join(format!("{}live.owner", commit::TEMP_INDEX_PREFIX))).unwrap();
    owner.lock().unwrap();
    age(&live);
    age(&g.join(format!("{}live.owner", commit::TEMP_INDEX_PREFIX)));
    let dead = g.join(format!("{}dead", commit::TEMP_INDEX_PREFIX));
    std::fs::write(&dead, b"index").unwrap();
    std::fs::write(g.join(format!("{}dead.owner", commit::TEMP_INDEX_PREFIX)), b"").unwrap();
    age(&dead);
    age(&g.join(format!("{}dead.owner", commit::TEMP_INDEX_PREFIX)));
    commit::cleanup_temp_indexes(g);
    assert!(live.exists(), "a locked temp index was deleted");
    assert!(!dead.exists() && !g.join(format!("{}dead.owner", commit::TEMP_INDEX_PREFIX)).exists(), "an orphaned temp index was kept");
    drop(owner);
    // A child process forked by a parallel test can hold a copy of the
    // locked descriptor until it execs, so allow a few tries.
    for _ in 0..50 {
        commit::cleanup_temp_indexes(g);
        if !live.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!live.exists(), "an unlocked stale temp index was kept");
}

// R-142/R-146: undoing a commit that deleted `a` keeps a separately staged
// `a/x` (resetting `a` back to a file would have dropped it).
#[tokio::test]
async fn undo_keeps_staged_path_below_a_deleted_file() {
    let f = Fixture::new().await;
    f.write("a", "file\n");
    f.write("b.txt", "b\n");
    let first = f.commit_all("first").await;
    std::fs::remove_file(f.wd().join("a")).unwrap();
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a")], "delete a")).await.unwrap();
    f.write("a/x", "staged\n");
    f.git(&["add", "a/x"]).await;
    f.write("a/x", "working\n");
    let staged_blob = f.git(&["rev-parse", ":a/x"]).await.trim().to_string();
    commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, out.head_ref.as_deref()).await.unwrap();
    assert_eq!(f.head().await, first);
    assert_eq!(f.git(&["rev-parse", ":a/x"]).await.trim(), staged_blob, "staged a/x was lost");
    assert_eq!(f.read("a/x"), b"working\n");
    // The other direction: `a/x` committed, `a` staged in its place.
    let paths = vec!["a/x".to_string(), "b.txt".to_string()];
    let kept = commit::sync_index_matching(&f.runner, f.wd(), Some(&first), Some(&first), &paths).await.unwrap();
    assert_eq!(kept, vec!["a/x".to_string()]);
}

// R-161: the summary's abbreviated hash is never resolved as a name, so a
// branch named like it can't stand in for the commit.
#[tokio::test]
async fn ref_named_like_the_abbreviated_hash_is_ignored() {
    let f = Fixture::new().await;
    f.git(&["config", "core.abbrev", "7"]).await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let ours = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap().new_head;
    // Same tree, parent, message and dates: the commit is made again.
    f.git(&["reset", "-q", "--soft", &first]).await;
    f.git(&["branch", &ours[..7], &first]).await;
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    assert_eq!(out.new_head, ours);
    assert_eq!(out.head_moved_after_commit, None);
    assert!(out.pending_sync.is_none());
}

// R-161: a post-commit hook that switches to another branch at the same
// commit leaves `head_ref` on the branch committed to, marks HEAD as moved
// and leaves the index unsynced.
#[tokio::test]
async fn post_commit_hook_switching_branch_at_same_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    write_hook(&f, "post-commit", "#!/bin/sh\nenv -u GIT_INDEX_FILE git checkout -q -b other\n");
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    assert_eq!(f.git(&["symbolic-ref", "HEAD"]).await.trim(), "refs/heads/other");
    assert_eq!(out.head_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), out.new_head);
    assert_eq!(out.head_moved_after_commit.as_deref(), Some(out.new_head.as_str()));
    let (pending, _) = out.pending_sync.clone().expect("the index sync is left for a retry");
    assert_eq!(pending.new_head, out.new_head);
    let err = commit::undo_last_commit(&f.runner, &f.paths, &out.new_head, out.head_ref.as_deref()).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
}

// R-160: a pre-commit hook's switch to a branch at the same commit makes the
// commit land there, and `head_ref` says so.
#[tokio::test]
async fn pre_commit_hook_switching_branch_reports_the_branch_committed_to() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    write_hook(&f, "pre-commit", "#!/bin/sh\nenv -u GIT_INDEX_FILE git checkout -q -b other\n");
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    assert_eq!(f.git(&["rev-parse", "refs/heads/main"]).await.trim(), first);
    assert_eq!(f.git(&["rev-parse", "refs/heads/other"]).await.trim(), out.new_head);
    assert_eq!(out.head_ref.as_deref(), Some("refs/heads/other"));
    assert_eq!(out.head_moved_after_commit, None);
}

// R-160: `expected_symref` is checked right before `git commit`.
#[tokio::test]
async fn commit_refuses_when_branch_differs_from_expected() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let first = f.commit_all("first").await;
    f.write("a.txt", "a2\n");
    let mut r = req(vec![all("a.txt")], "ours");
    r.expected_symref = Some(Some("refs/heads/other".into()));
    let err = commit::create_commit(&f.runner, &f.paths, &r).await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::HeadMoved);
    assert_eq!(f.head().await, first);
    r.expected_symref = Some(Some("refs/heads/main".into()));
    let out = commit::create_commit(&f.runner, &f.paths, &r).await.unwrap();
    assert_eq!(out.new_head, f.head().await);
}

// R-161: a hook that deletes the branch doesn't turn a made commit into an
// error.
#[tokio::test]
async fn post_commit_hook_deleting_the_branch_still_reports_the_commit() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("first").await;
    write_hook(&f, "post-commit", "#!/bin/sh\ngit update-ref -d refs/heads/main\n");
    f.write("a.txt", "a2\n");
    let out = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "ours")).await.unwrap();
    assert_eq!(f.git(&["log", "-1", "--format=%s", &out.new_head]).await.trim(), "ours");
    assert_eq!(out.head_moved_after_commit.as_deref(), Some(""));
    assert_eq!(out.head_ref.as_deref(), Some("refs/heads/main"));
    assert!(out.pending_sync.is_some());
}

// ------------------------------------------------------------------
// Phase 4 review fixes.

// R-49/R-67: a pending sync of `a` (absent when the sync failed) is dropped
// once `a/child` is staged, instead of `git reset -- a` wiping it.
#[tokio::test]
async fn pending_sync_retry_keeps_entry_staged_below_the_path() {
    let f = Fixture::new().await;
    f.write("a", "file\n");
    f.write("b.txt", "b\n");
    f.commit_all("init").await;
    f.git(&["rm", "-q", "a"]).await;
    f.git(&["commit", "-q", "-m", "delete a"]).await;
    let head = f.head().await;
    let paths = vec!["a".to_string()];
    let entries = commit::pending_sync_entries(&f.runner, f.wd(), &paths).await.unwrap();
    assert_eq!(entries, "");
    let pending = commit::PendingSync { paths, new_head: head, index_entries: Some(entries) };
    f.write("a/child", "staged\n");
    f.git(&["add", "a/child"]).await;
    let blob = f.git(&["rev-parse", ":a/child"]).await;
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Dropped);
    assert_eq!(f.git(&["rev-parse", ":a/child"]).await, blob, "staged a/child was wiped");
    // The other direction: a pending `a/child`, with `a` staged since.
    f.git(&["rm", "-q", "--cached", "a/child"]).await;
    let paths = vec!["a/child".to_string()];
    let entries = commit::pending_sync_entries(&f.runner, f.wd(), &paths).await.unwrap();
    let pending = commit::PendingSync { paths, new_head: f.head().await, index_entries: Some(entries) };
    std::fs::remove_dir_all(f.wd().join("a")).unwrap();
    f.write("a", "file again\n");
    f.git(&["add", "a"]).await;
    assert_eq!(commit::retry_pending_sync(&f.runner, &f.paths, &pending).await.unwrap(), commit::RetryOutcome::Dropped);
    assert!(f.git(&["ls-files", "-s", "--", "a"]).await.contains("\ta\n"));
}

// R-11: with `core.ignoreCase`, a case-only rename commits the new name
// instead of deleting the file.
#[tokio::test]
async fn case_only_rename_with_ignore_case() {
    let f = Fixture::new().await;
    f.write("f", "content\n");
    f.commit_all("init").await;
    f.git(&["config", "core.ignoreCase", "true"]).await;
    f.git(&["mv", "f", "F"]).await;
    let sel = FileSelection { path: "F".into(), old_path: Some("f".into()), selection: Selection::All };
    commit::create_commit(&f.runner, &f.paths, &req(vec![sel], "rename")).await.unwrap();
    assert_eq!(f.git(&["ls-tree", "--name-only", "HEAD"]).await.trim(), "F");
    assert_eq!(f.show("HEAD:F").await, b"content\n");
}

// R-11: a partly selected rename and the old path recreated with HEAD's
// bytes, both checked, commit both.
#[tokio::test]
async fn partial_rename_and_recreated_old_path_both_checked() {
    let f = Fixture::new().await;
    f.write("old.txt", "1\n2\n3\n");
    f.commit_all("init").await;
    f.git(&["mv", "old.txt", "new.txt"]).await;
    f.write("new.txt", "1\n2\n3\n4\n5\n");
    f.write("old.txt", "1\n2\n3\n");
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let ren = st.files.iter().find(|x| x.path == "new.txt").unwrap();
    let head = f.head().await;
    let d = diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "new.txt", ren.old_path.as_deref(), false, DiffOptions::default()).await.unwrap();
    let sel = select(&d, |l, _| l != "5");
    let old = st.files.iter().find(|x| x.path == "old.txt").expect("old.txt row");
    let files = vec![FileSelection::for_change(ren, sel), FileSelection::for_change(old, Selection::All)];
    commit::create_commit(&f.runner, &f.paths, &req(files, "both")).await.unwrap();
    let tree = f.git(&["ls-tree", "--name-only", "HEAD"]).await;
    assert_eq!(tree.lines().collect::<Vec<_>>(), vec!["new.txt", "old.txt"]);
    assert_eq!(f.show("HEAD:new.txt").await, b"1\n2\n3\n4\n");
    assert_eq!(f.show("HEAD:old.txt").await, b"1\n2\n3\n");
}

// R-12: an execute bit flipped after lines were picked refuses the commit.
#[cfg(unix)]
#[tokio::test]
async fn mode_change_after_picking_lines_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new().await;
    f.write("a.sh", "1\n2\n3\n");
    f.commit_all("init").await;
    f.write("a.sh", "1\n2 changed\n3\n");
    let d = diff_of(&f, "a.sh", false).await;
    let sel = select(&d, |_, _| true);
    std::fs::set_permissions(f.wd().join("a.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let head = f.head().await;
    let err = commit::create_commit(&f.runner, &f.paths, &req(vec![FileSelection { path: "a.sh".into(), old_path: None, selection: sel }], "stale"))
        .await
        .unwrap_err();
    assert_eq!(err.kind, GitErrorKind::SelectionMismatch, "{}", err.message);
    assert_eq!(f.head().await, head);
}

fn change_lines(d: &diff::FileDiff) -> Vec<(LineKind, String)> {
    let t = d.text().expect("text diff");
    (0..t.lines.len()).filter(|i| t.is_change(*i)).map(|i| (t.lines[i].kind, t.line_str(i).into_owned())).collect()
}

// R-69: after `git rm --cached f` with `f` kept (and edited), the row's diff
// is HEAD against the worktree file, not a full deletion.
#[tokio::test]
async fn rm_cached_row_diffs_head_against_the_kept_file() {
    let f = Fixture::new().await;
    f.write("f.txt", "a\nb\nc\n");
    f.commit_all("init").await;
    f.write("f.txt", "a\nB\nc\n");
    f.git(&["rm", "-q", "--cached", "f.txt"]).await;
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    assert_eq!(st.files.iter().map(|x| (x.path.as_str(), x.kind)).collect::<Vec<_>>(), vec![("f.txt", ChangeKind::Modified)]);
    let d = diff_of(&f, "f.txt", false).await;
    assert_eq!(d.status, diff::RawStatus::Modified);
    assert_eq!(change_lines(&d), vec![(LineKind::Delete, "b".into()), (LineKind::Add, "B".into())]);
    // The real index is untouched by the diff.
    assert_eq!(f.git(&["ls-files", "f.txt"]).await.trim(), "");
    // Unchanged content: an empty diff rather than a deletion.
    f.write("f.txt", "a\nb\nc\n");
    let d = diff_of(&f, "f.txt", false).await;
    assert!(matches!(d.content, diff::DiffContent::Empty), "{:?}", d.content);
    // A real deletion is still one.
    std::fs::remove_file(f.wd().join("f.txt")).unwrap();
    let d = diff_of(&f, "f.txt", false).await;
    assert_eq!(d.status, diff::RawStatus::Deleted);
}

// R-21: a staged edit whose worktree went back to HEAD has no worktree diff
// at all; a whitespace-only edit hidden by -w or a mode change does.
#[tokio::test]
async fn worktree_matching_head_is_told_apart_from_hidden_changes() {
    let f = Fixture::new().await;
    f.write("g.txt", "a\nb\n");
    f.commit_all("init").await;
    let head = f.head().await;
    f.write("g.txt", "a\nX\n");
    f.git(&["add", "g.txt"]).await;
    f.write("g.txt", "a\nb\n");
    let d = diff_of(&f, "g.txt", false).await;
    assert!(matches!(d.content, diff::DiffContent::Empty) && d.old_mode == 0 && d.new_mode == 0, "{d:?}");
    assert!(diff::worktree_matches_head(&f.runner, f.wd(), &head, "g.txt").await.unwrap());
    // Whitespace-only, hidden by -w: no raw entry either, but not index-only.
    f.write("g.txt", "a \nb\n");
    let opts = DiffOptions { ignore_whitespace: true, ..DiffOptions::default() };
    let d = diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "g.txt", None, false, opts).await.unwrap();
    assert!(matches!(d.content, diff::DiffContent::Empty), "{d:?}");
    assert!(!diff::worktree_matches_head(&f.runner, f.wd(), &head, "g.txt").await.unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.write("g.txt", "a\nb\n");
        std::fs::set_permissions(f.wd().join("g.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!diff::worktree_matches_head(&f.runner, f.wd(), &head, "g.txt").await.unwrap());
    }
}

// R-70: a user's `diff.submodule=log` doesn't replace the submodule's
// `Subproject commit` section or shift later files.
#[tokio::test]
async fn submodule_diff_ignores_diff_submodule_log() {
    let f = Fixture::new().await;
    let sm = f.home.path().join("sm");
    std::fs::create_dir_all(&sm).unwrap();
    f.runner.cmd(&sm).args(["init", "-q", "-b", "main"]).run().await.unwrap();
    std::fs::write(sm.join("x"), "1\n").unwrap();
    f.runner.cmd(&sm).args(["add", "x"]).run().await.unwrap();
    f.runner.cmd(&sm).args(["commit", "-q", "-m", "s1"]).run().await.unwrap();
    f.write("a.txt", "a\n");
    f.write("z.txt", "z\n");
    f.commit_all("init").await;
    let url = sm.to_string_lossy().replace('\\', "/");
    f.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "sub"]).await;
    f.git(&["commit", "-q", "-m", "add sub"]).await;
    let before = f.head().await;
    let sub = f.wd().join("sub");
    std::fs::write(sub.join("x"), "2\n").unwrap();
    f.runner.cmd(&sub).args(["commit", "-q", "-a", "-m", "s2"]).run().await.unwrap();
    let bumped = f.runner.cmd(&sub).args(["rev-parse", "HEAD"]).run().await.unwrap().stdout_trimmed();
    f.git(&["config", "diff.submodule", "log"]).await;
    let d = diff_of(&f, "sub", false).await;
    assert!(matches!(&d.content, diff::DiffContent::Submodule { new: Some(n), .. } if *n == bumped), "{:?}", d.content);
    f.write("a.txt", "A\n");
    f.write("z.txt", "Z\n");
    let after = f.commit_all("bump").await;
    let files = diff::tree_diff(&f.runner, f.wd(), &before, &after, DiffOptions::default()).await.unwrap();
    let paths: Vec<_> = files.iter().map(|x| x.new_path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "sub", "z.txt"]);
    assert_eq!(change_lines(&files[0]), vec![(LineKind::Delete, "a".into()), (LineKind::Add, "A".into())]);
    assert!(matches!(&files[1].content, diff::DiffContent::Submodule { new: Some(n), .. } if *n == bumped));
    assert_eq!(change_lines(&files[2]), vec![(LineKind::Delete, "z".into()), (LineKind::Add, "Z".into())]);
}

// M-3: `log.showSignature=true` does not break parsed `git log` output for
// amend backup tracking, Undo, or stash listing.
#[tokio::test]
async fn log_show_signature_does_not_break_amend_undo_or_stash_list() {
    let f = Fixture::new().await;
    f.write("a.txt", "first\n");
    f.commit_all("first").await;
    f.git(&["config", "log.showSignature", "true"]).await;
    // Also test a signed commit if GPG isn't configured by testing with
    // `log.showSignature=true` directly on commit, amend, undo, and stash_list.
    f.write("a.txt", "second\n");
    let created = commit::create_commit(&f.runner, &f.paths, &req(vec![all("a.txt")], "second")).await.unwrap();
    assert_eq!(created.new_head, f.head().await);
    f.write("a.txt", "amended\n");
    let mut amend_req = req(vec![all("a.txt")], "second amended");
    amend_req.amend = true;
    let amended = commit::create_commit(&f.runner, &f.paths, &amend_req).await.unwrap();
    assert_eq!(amended.old_head.as_deref(), Some(created.new_head.as_str()));
    let undone = commit::undo_last_commit(&f.runner, &f.paths, &amended.new_head, Some("refs/heads/main")).await.unwrap();
    assert_eq!(undone.message, "second amended");
    f.write("a.txt", "stashed\n");
    f.git(&["stash", "push", "-q", "-m", "my stash"]).await;
    let stashes = gh_rustop_git::ops::stash_list(&f.runner, f.wd()).await.unwrap();
    assert_eq!(stashes.len(), 1);
    assert!(stashes[0].message.contains("my stash"));
}
