use std::sync::Arc;

use crate::common::Fixture;
use gh_rustop_git::commit::Selection;
use gh_rustop_git::diff::{DiffOptions, RawStatus, working_tree_diff};
use gh_rustop_git::stash::{self, BuiltStash, RestorePlan};
use gh_rustop_git::status::{ChangeKind, FileChange, status};
use gh_rustop_git::{GitErrorKind, ops};

async fn change(f: &Fixture, path: &str) -> FileChange {
    status(&f.runner, f.wd()).await.unwrap().files.into_iter().find(|c| c.path == path).unwrap()
}

/// Picks the changed lines of `path` whose text is in `lines`.
async fn pick(f: &Fixture, path: &str, lines: &[&str]) -> (FileChange, Selection) {
    let fc = change(f, path).await;
    let head = f.head().await;
    let untracked = fc.kind == ChangeKind::Untracked;
    let diff = working_tree_diff(&f.runner, f.wd(), Some(&head), path, fc.old_path.as_deref(), untracked, DiffOptions::default()).await.unwrap();
    let text = diff.text().unwrap().clone();
    let selected: Vec<bool> = (0..text.lines.len()).map(|i| text.is_change(i) && lines.contains(&&*text.line_str(i))).collect();
    assert_eq!(selected.iter().filter(|s| **s).count(), lines.len());
    (fc, Selection::Lines { diff, text, selected: Arc::new(selected) })
}

async fn whole(f: &Fixture, path: &str) -> (FileChange, Selection) {
    (change(f, path).await, Selection::All)
}

/// Builds the stash, stores it and takes its changes out of the working tree.
async fn stash_picks(f: &Fixture, picks: &[(FileChange, Selection)]) -> BuiltStash {
    let built = stash::build(&f.runner, &f.paths, picks, "picked").await.unwrap();
    ops::stash_store(&f.runner, f.wd(), &built.oid, &built.message).await.unwrap();
    if !built.reverse.is_empty() {
        ops::apply_reverse(&f.runner, f.wd(), built.reverse.clone()).await.unwrap();
    }
    let files: Vec<FileChange> = picks.iter().filter(|(_, s)| matches!(s, Selection::All)).map(|(f, _)| f.clone()).collect();
    ops::discard_files(&f.runner, f.wd(), &files, true).await.unwrap();
    built
}

async fn restore(f: &Fixture, oid: &str) -> Option<Vec<String>> {
    let c = stash::contents(&f.runner, f.wd(), oid).await.unwrap();
    match stash::plan_restore(&f.runner, &f.paths, &c.files).await.unwrap() {
        RestorePlan::Clash => None,
        RestorePlan::Merged { patch, paths } => {
            stash::apply(&f.runner, f.wd(), patch).await.unwrap();
            Some(paths)
        }
    }
}

#[tokio::test]
async fn neighbouring_lines_are_split_and_go_back_together() {
    let f = Fixture::new().await;
    f.write("a.txt", "one\ntwo\nthree\nfour\n");
    f.write("b.txt", "b\n");
    f.commit_all("init").await;
    let edited = "one\nTWO\nTHREE\nfour\n";
    f.write("a.txt", edited);
    f.write("b.txt", "whole\n");
    f.write("new.txt", "stays\ngoes\n");
    f.git(&["add", "a.txt"]).await;

    let picks = [pick(&f, "a.txt", &["two", "TWO"]).await, whole(&f, "b.txt").await, pick(&f, "new.txt", &["goes"]).await];
    let built = stash_picks(&f, &picks).await;
    assert_eq!(f.read("a.txt"), b"one\ntwo\nTHREE\nfour\n");
    assert_eq!(f.read("b.txt"), b"b\n");
    assert_eq!(f.read("new.txt"), b"stays\n");

    let list = ops::stash_list(&f.runner, f.wd()).await.unwrap();
    assert_eq!((list[0].title(), list[0].branch.as_deref(), list[0].branch_marker.as_deref()), ("picked", Some("main"), None));
    // It holds exactly the picked lines.
    let shown = f.git(&["diff", "--unified=0", &format!("{0}^1", built.oid), &built.oid]).await;
    let changed: Vec<&str> = shown.lines().filter(|l| (l.starts_with('+') || l.starts_with('-')) && !l.starts_with("+++") && !l.starts_with("---")).collect();
    assert_eq!(changed, ["-two", "+TWO", "-b", "+whole", "+goes"]);

    let index = f.git(&["ls-files", "-s"]).await;
    assert_eq!(restore(&f, &built.oid).await.unwrap(), ["a.txt", "b.txt", "new.txt"]);
    assert_eq!(f.read("a.txt"), edited.as_bytes());
    assert_eq!(f.read("b.txt"), b"whole\n");
    assert_eq!(f.read("new.txt"), b"stays\ngoes\n");
    assert_eq!(f.git(&["ls-files", "-s"]).await, index, "the real index is left alone");
}

#[tokio::test]
async fn plain_git_can_apply_a_line_stash() {
    let f = Fixture::new().await;
    f.write("a.txt", "one\ntwo\nthree\n");
    f.commit_all("init").await;
    f.write("a.txt", "ONE\ntwo\nTHREE\n");
    let picks = [pick(&f, "a.txt", &["one", "ONE"]).await];
    stash_picks(&f, &picks).await;
    f.commit_all("the rest").await;
    f.git(&["stash", "pop", "-q"]).await;
    assert_eq!(f.read("a.txt"), b"ONE\ntwo\nTHREE\n");
}

#[tokio::test]
async fn restore_merges_every_kind_of_change_over_local_edits() {
    let f = Fixture::new().await;
    f.git(&["config", "core.autocrlf", "true"]).await;
    let lines = |edit: &[(usize, &str)]| {
        let mut v: Vec<String> = (1..=20).map(|i| i.to_string()).collect();
        for (i, s) in edit {
            v[i - 1] = s.to_string();
        }
        v.join("\r\n") + "\r\n"
    };
    f.write("a é.txt", lines(&[]));
    f.write("gone.txt", "x\r\n");
    f.write("bin", [0u8, 1, 2]);
    f.write("old.txt", lines(&[(1, "rename me")]));
    f.commit_all("init").await;
    f.write("a é.txt", lines(&[(2, "stashed")]));
    f.write("bin", [0u8, 9, 9, 9]);
    f.write("dir/untracked.txt", "u\r\n");
    std::fs::remove_file(f.wd().join("gone.txt")).unwrap();
    f.git(&["mv", "old.txt", "moved.txt"]).await;
    let oid = ops::stash_push(&f.runner, f.wd(), "all kinds").await.unwrap().unwrap();

    let c = stash::contents(&f.runner, f.wd(), &oid).await.unwrap();
    let kinds: Vec<_> = c.files.iter().map(|e| (e.new_path.as_str(), e.status)).collect();
    use RawStatus::*;
    assert_eq!(kinds, [("a é.txt", Modified), ("bin", Modified), ("gone.txt", Deleted), ("moved.txt", Renamed), ("dir/untracked.txt", Added)]);
    assert_eq!(c.diff_source(0), (oid.as_str(), Some(c.base.as_str())));
    assert_eq!(c.diff_source(4), (c.untracked.as_deref().unwrap(), None));

    f.write("a é.txt", lines(&[(18, "local")]));
    f.write("other.txt", "local\r\n");
    f.git(&["add", "other.txt"]).await;
    restore(&f, &oid).await.unwrap();
    assert_eq!(String::from_utf8(f.read("a é.txt")).unwrap(), lines(&[(2, "stashed"), (18, "local")]));
    assert_eq!(f.read("bin"), [0u8, 9, 9, 9]);
    assert_eq!(f.read("dir/untracked.txt"), b"u\r\n");
    assert_eq!(f.read("moved.txt"), lines(&[(1, "rename me")]).as_bytes());
    assert!(!f.wd().join("old.txt").exists() && !f.wd().join("gone.txt").exists());
    assert_eq!(f.git(&["diff", "--cached", "--name-only"]).await.trim(), "other.txt");
    // Doing it again finds everything there already.
    assert_eq!(restore(&f, &oid).await.unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn restore_reports_a_clash_and_changes_nothing() {
    let f = Fixture::new().await;
    f.write("a.txt", "one\n");
    f.write("b.txt", "b\n");
    f.commit_all("init").await;
    f.write("a.txt", "stashed\n");
    f.write("b.txt", "stashed\n");
    f.write("u.txt", "stashed\n");
    let oid = ops::stash_push(&f.runner, f.wd(), "x").await.unwrap().unwrap();
    f.write("u.txt", "another file now\n");
    let before = f.git(&["status", "--porcelain"]).await;
    assert!(restore(&f, &oid).await.is_none());
    assert_eq!(f.git(&["status", "--porcelain"]).await, before);
    assert_eq!(f.read("u.txt"), b"another file now\n");
}

#[tokio::test]
async fn restore_never_skips_a_file_that_something_blocks() {
    let f = Fixture::new().await;
    f.write("name.txt", "x\n");
    f.commit_all("init").await;
    f.write("dir/new.txt", "stashed\n");
    let nested = ops::stash_push(&f.runner, f.wd(), "x").await.unwrap().unwrap();
    f.write("dir", "in the way\n");
    assert!(restore(&f, &nested).await.is_none());

    std::fs::remove_file(f.wd().join("dir")).unwrap();
    f.write("dir/new.txt/file", "in the way\n");
    assert!(restore(&f, &nested).await.is_none());

    f.git(&["mv", "name.txt", "Name.txt"]).await;
    let renamed = ops::stash_push(&f.runner, f.wd(), "x").await.unwrap().unwrap();
    // Where case is ignored `git apply` can't do this, so it must not try.
    let ignores_case = f.wd().join("NAME.txt").exists();
    assert_eq!(restore(&f, &renamed).await.is_none(), ignores_case);
}

#[tokio::test]
async fn stale_lines_and_submodules_are_refused() {
    let f = Fixture::new().await;
    f.write("a.txt", "one\ntwo\n");
    f.commit_all("init").await;
    f.write("a.txt", "ONE\ntwo\nthree\n");
    let picks = [pick(&f, "a.txt", &["three"]).await];
    f.write("a.txt", "ONE\ntwo\nthree\nfour\n");
    let err = stash::build(&f.runner, &f.paths, &picks, "x").await.unwrap_err();
    assert_eq!(err.kind, GitErrorKind::SelectionMismatch);

    let mut sub = whole(&f, "a.txt").await;
    sub.0.submodule = true;
    let err = stash::build(&f.runner, &f.paths, &[sub], "x").await.unwrap_err();
    assert!(err.message.contains("submodule"), "{}", err.message);
    assert_eq!(f.git(&["stash", "list"]).await, "");
}

#[tokio::test]
async fn part_of_a_deletion_or_rename_can_be_stashed() {
    let f = Fixture::new().await;
    f.write("gone.txt", "one\ntwo\nthree\n");
    f.write("old.txt", "1\n2\n3\n4\n5\n6\n7\n8\n");
    f.commit_all("init").await;
    std::fs::remove_file(f.wd().join("gone.txt")).unwrap();
    f.git(&["mv", "old.txt", "new.txt"]).await;
    f.write("new.txt", "1\n2\n3\n4\n5\n6\n7\n8\n9\nTEN\n");
    let picks = [pick(&f, "gone.txt", &["two"]).await, pick(&f, "new.txt", &["TEN"]).await];
    let built = stash_picks(&f, &picks).await;
    assert_eq!(f.read("gone.txt"), b"two\n");
    assert_eq!(f.read("new.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n");
    restore(&f, &built.oid).await.unwrap();
    assert!(!f.wd().join("gone.txt").exists());
    assert_eq!(f.read("new.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\nTEN\n");
}
