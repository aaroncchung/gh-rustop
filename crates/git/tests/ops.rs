mod common;

use common::Fixture;
use gh_rustop_git::conflict::{self, OperationKind, Resolution};
use gh_rustop_git::history::{HistoryOrder, HistoryWalk, PAGE_SIZE};
use gh_rustop_git::rebase::{self, plans};
use gh_rustop_git::{backup, ops, refs, status};

#[tokio::test]
async fn merge_preview_and_abort() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("init").await;
    f.git(&["checkout", "-q", "-b", "feature"]).await;
    f.write("a.txt", "feature\n");
    f.commit_all("feature").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    let before = f.commit_all("main").await;

    let preview = ops::merge_preview(&f.runner, f.wd(), "feature").await.unwrap();
    assert_eq!(preview.conflicted_files, vec!["a.txt".to_string()]);

    let err = ops::merge(&f.runner, f.wd(), "feature", false).await.unwrap_err();
    assert_eq!(err.kind, gh_rustop_git::GitErrorKind::MergeConflict);
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let op = conflict::detect_operation(&f.paths, st.has_conflicts(), None).unwrap();
    assert!(matches!(op, OperationKind::Merge { .. }));
    assert_eq!(conflict::scan_conflicted_file(&f.runner, f.wd(), "a.txt").await.unwrap(), Resolution::Unresolved);
    conflict::abort_operation(&f.runner, f.wd(), &op).await.unwrap();
    assert_eq!(f.head().await, before);
    assert!(status::status(&f.runner, f.wd()).await.unwrap().files.is_empty());
}

#[tokio::test]
async fn merge_conflict_resolve_and_continue() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("init").await;
    f.git(&["checkout", "-q", "-b", "feature"]).await;
    f.write("a.txt", "feature\n");
    f.commit_all("feature").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    f.commit_all("main").await;
    let _ = ops::merge(&f.runner, f.wd(), "feature", false).await;
    let op = conflict::detect_operation(&f.paths, true, None).unwrap();
    // "Use the version from feature"
    ops::checkout_side(&f.runner, f.wd(), "a.txt", false).await.unwrap();
    assert_eq!(conflict::scan_conflicted_file(&f.runner, f.wd(), "a.txt").await.unwrap(), Resolution::MarkersGone);
    conflict::continue_operation(&f.runner, f.wd(), &op, &["a.txt".into()]).await.unwrap();
    assert_eq!(f.read("a.txt"), b"feature\n");
    assert_eq!(f.git(&["rev-list", "--parents", "-n1", "HEAD"]).await.split_whitespace().count(), 3);
}

#[tokio::test]
async fn squash_merge_conflict_detected() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("init").await;
    f.git(&["checkout", "-q", "-b", "feature"]).await;
    f.write("a.txt", "feature\n");
    f.commit_all("feature").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    let before = f.commit_all("main").await;
    let _ = ops::merge(&f.runner, f.wd(), "feature", true).await;
    let op = conflict::detect_operation(&f.paths, true, None).unwrap();
    assert_eq!(op, OperationKind::SquashMerge);
    conflict::abort_operation(&f.runner, f.wd(), &op).await.unwrap();
    assert_eq!(f.head().await, before);
}

#[tokio::test]
async fn stash_u_conflict_abort_restores_exactly() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("init").await;
    // Stash a change to a.txt plus an untracked file.
    f.write("a.txt", "stashed\n");
    f.write("untracked.txt", "u\n");
    let oid = ops::stash_push(&f.runner, f.wd(), &ops::stash_marker("main")).await.unwrap().unwrap();
    assert_eq!(ops::stash_untracked_files(&f.runner, f.wd(), &oid).await.unwrap(), vec!["untracked.txt".to_string()]);
    let list = ops::stash_list(&f.runner, f.wd()).await.unwrap();
    assert_eq!(list[0].branch_marker.as_deref(), Some("main"));
    // A conflicting commit.
    f.write("a.txt", "committed\n");
    let head = f.commit_all("conflicting").await;
    let err = ops::stash_apply(&f.runner, f.wd(), &oid).await.unwrap_err();
    assert_eq!(err.kind, gh_rustop_git::GitErrorKind::MergeConflict, "{err:?}");
    assert!(f.wd().join("untracked.txt").exists());
    let op = OperationKind::StashApply { stash_oid: oid.clone(), pop: true };
    // Abort: reset --merge, then delete the untracked files the stash restored.
    conflict::abort_operation(&f.runner, f.wd(), &op).await.unwrap();
    for p in ops::stash_untracked_files(&f.runner, f.wd(), &oid).await.unwrap() {
        std::fs::remove_file(f.wd().join(p)).unwrap();
    }
    assert_eq!(f.head().await, head);
    assert!(status::status(&f.runner, f.wd()).await.unwrap().files.is_empty());
    assert_eq!(ops::stash_list(&f.runner, f.wd()).await.unwrap().len(), 1, "stash stays in the list");
}

#[tokio::test]
async fn branch_lifecycle_and_refs() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    ops::create_branch(&f.runner, f.wd(), "feature/x", None, true).await.unwrap();
    assert_eq!(refs::head(&f.paths).unwrap().branch(), Some("feature/x"));
    f.write("a.txt", "b\n");
    f.commit_all("on feature").await;
    ops::checkout_branch(&f.runner, f.wd(), "main").await.unwrap();
    ops::rename_branch(&f.runner, f.wd(), "feature/x", "feature/y").await.unwrap();
    let branches = refs::branches(&f.paths).unwrap();
    assert!(branches.iter().any(|b| b.name == "feature/y" && !b.is_remote));
    // Not merged: -d fails, -D works; back up the tip first.
    assert!(ops::delete_branch(&f.runner, f.wd(), "feature/y", false).await.is_err());
    let b = backup::create(&f.runner, f.wd(), "Delete branch", &["refs/heads/feature/y".into()]).await.unwrap();
    ops::delete_branch(&f.runner, f.wd(), "feature/y", true).await.unwrap();
    let r = f.git(&["for-each-ref", "--format=%(refname)", "refs/gh-rustop/"]).await;
    assert!(r.contains(&format!("refs/gh-rustop/backup/{}/refs/heads/feature/y", b.id)));
    assert!(!ops::branch_name_ok("bad name"));
    assert!(ops::is_valid_branch_name(&f.runner, "pr/12").await);
    assert!(!ops::is_valid_branch_name(&f.runner, "-x").await);
}

#[tokio::test]
async fn history_pages_and_search() {
    let f = Fixture::new().await;
    // 1,200 commits via fast-import.
    let mut script = String::new();
    for i in 1..=1200 {
        script.push_str(&format!(
            "commit refs/heads/main\ncommitter T <t@x> {} +0000\ndata <<EOM\ncommit {i}{}\nEOM\nM 644 inline f.txt\ndata <<EOD\n{i}\nEOD\n\n",
            1_700_000_000 + i,
            if i == 777 { " needle" } else { "" },
        ));
    }
    f.git_stdin(&["fast-import", "--quiet"], script.as_bytes()).await;
    f.git(&["reset", "-q", "--hard", "main"]).await;
    let head = refs::head(&f.paths).unwrap();
    let tip = gh_rustop_git::ObjectId::from_hex(head.oid().unwrap().as_bytes()).unwrap();
    let walk = HistoryWalk::start_with_order(&f.paths, vec![tip], HistoryOrder::CommitDate).unwrap();
    let p0 = walk.page(0).unwrap();
    assert_eq!(p0.rows.len(), PAGE_SIZE);
    assert_eq!(p0.summary(&p0.rows[0]), "commit 1200");
    let p2 = walk.page(2).unwrap();
    assert_eq!(p2.rows.len(), 200);
    assert!(walk.is_done());
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut hits = Vec::new();
    walk.search("needle", &cancel, |b| hits.extend(b)).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, 1200 - 777);
    // Commit-graph order.
    f.git(&["commit-graph", "write", "--reachable"]).await;
    assert!(f.paths.has_commit_graph());
    let walk = HistoryWalk::start(&f.paths, vec![tip]).unwrap();
    assert_eq!(walk.order, HistoryOrder::Topological);
    assert_eq!(walk.page(0).unwrap().rows.len(), PAGE_SIZE);
}

async fn linear(f: &Fixture, n: usize) -> Vec<String> {
    f.write("base.txt", "base\n");
    f.commit_all("base").await;
    let mut v = Vec::new();
    for i in 1..=n {
        f.write(&format!("f{i}.txt"), format!("{i}\n"));
        v.push(f.commit_all(&format!("c{i}")).await);
    }
    v.reverse(); // newest first
    v
}

#[tokio::test]
async fn reword_keeps_hash_lines_and_other_branches_stay() {
    let f = Fixture::new().await;
    let commits = linear(&f, 3).await;
    // A branch pointing into the rewritten range must not move even with
    // rebase.updateRefs=true.
    f.git(&["branch", "other", &commits[1]]).await;
    f.git(&["config", "rebase.updateRefs", "true"]).await;
    let base = f.git(&["rev-parse", &format!("{}^", commits[2])]).await.trim().to_string();
    let exe = f.helper_script();
    let plan = plans::reword(Some(base), &commits, &commits[1], "#123 fix\n\nbody");
    rebase::run_plan(&f.runner, &f.paths, &exe, &plan).await.unwrap();
    assert_eq!(f.git(&["log", "-1", "--format=%B", "HEAD~1"]).await.trim(), "#123 fix\n\nbody");
    assert_eq!(f.git(&["rev-parse", "other"]).await.trim(), commits[1]);
    assert_eq!(f.git(&["log", "--format=%s", "-3"]).await.trim(), "c3\n#123 fix\nc1");
}

#[tokio::test]
async fn squash_and_reorder() {
    let f = Fixture::new().await;
    let commits = linear(&f, 3).await;
    let base = f.git(&["rev-parse", &format!("{}^", commits[2])]).await.trim().to_string();
    let exe = f.helper_script();
    // Squash c3 into c1.
    let plan = plans::squash(Some(base.clone()), &commits, &commits[2], &[commits[0].clone()], "c1+c3");
    rebase::run_plan(&f.runner, &f.paths, &exe, &plan).await.unwrap();
    assert_eq!(f.git(&["log", "--format=%s", "-2"]).await.trim(), "c2\nc1+c3");
    // Reorder: move c2 to the bottom.
    let now: Vec<String> = f.git(&["rev-list", "-2", "HEAD"]).await.lines().map(str::to_string).collect();
    let plan = plans::reorder(Some(base), &now, &now[0], 0);
    rebase::run_plan(&f.runner, &f.paths, &exe, &plan).await.unwrap();
    assert_eq!(f.git(&["log", "--format=%s", "-2"]).await.trim(), "c1+c3\nc2");
}

#[tokio::test]
async fn root_reword_and_backup_undo() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let c1 = f.commit_all("first").await;
    f.write("a.txt", "b\n");
    let c2 = f.commit_all("second").await;
    let mut b = backup::create(&f.runner, f.wd(), "Reword", &["refs/heads/main".into()]).await.unwrap();
    let plan = plans::reword(None, &[c2.clone(), c1.clone()], &c1, "root reworded");
    rebase::run_plan(&f.runner, &f.paths, &f.helper_script(), &plan).await.unwrap();
    backup::record_new(&f.runner, f.wd(), &mut b).await.unwrap();
    assert_eq!(f.git(&["log", "--format=%s", "-2"]).await.trim(), "second\nroot reworded");
    assert_eq!(backup::moved_ref(&f.runner, f.wd(), &b).await.unwrap(), None);
    // Undo: reset --keep to the old OID.
    ops::reset(&f.runner, f.wd(), ops::ResetMode::Keep, b.refs[0].old.as_ref().unwrap()).await.unwrap();
    assert_eq!(f.head().await, c2);
    assert!(backup::moved_ref(&f.runner, f.wd(), &b).await.unwrap().is_some());
}

#[tokio::test]
async fn rebase_conflict_detected_and_aborted() {
    let f = Fixture::new().await;
    f.write("a.txt", "1\n");
    f.commit_all("base").await;
    f.write("a.txt", "2\n");
    let c2 = f.commit_all("two").await;
    f.write("a.txt", "3\n");
    let c3 = f.commit_all("three").await;
    let base = f.git(&["rev-parse", &format!("{c2}^")]).await.trim().to_string();
    // Swapping two commits that touch the same line conflicts.
    let plan = plans::reorder(Some(base), &[c3.clone(), c2.clone()], &c3, 0);
    let err = rebase::run_plan(&f.runner, &f.paths, &f.helper_script(), &plan).await.unwrap_err();
    assert_eq!(err.kind, gh_rustop_git::GitErrorKind::MergeConflict, "{err:?}");
    let op = conflict::detect_operation(&f.paths, true, None).unwrap();
    assert!(matches!(op, OperationKind::Rebase { .. }));
    conflict::abort_operation(&f.runner, f.wd(), &op).await.unwrap();
    assert_eq!(f.head().await, c3);
}

#[tokio::test]
async fn diff_kinds() {
    let f = Fixture::new().await;
    f.write("bin.dat", [0u8, 1, 2, 3]);
    f.write("script.sh", "echo\n");
    f.commit_all("init").await;
    f.write("bin.dat", [0u8, 9, 9]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(f.wd().join("script.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let head = f.head().await;
    let opts = gh_rustop_git::diff::DiffOptions::default();
    let d = gh_rustop_git::diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "bin.dat", None, false, opts).await.unwrap();
    assert_eq!(d.content, gh_rustop_git::diff::DiffContent::Binary);
    #[cfg(unix)]
    {
        let d = gh_rustop_git::diff::working_tree_diff(&f.runner, f.wd(), Some(&head), "script.sh", None, false, opts).await.unwrap();
        assert!(d.mode_changed());
        assert_eq!(d.new_mode, 0o100755);
        assert_eq!(d.content, gh_rustop_git::diff::DiffContent::Empty);
    }
}
