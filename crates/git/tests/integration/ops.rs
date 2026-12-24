use crate::common::Fixture;
use gh_rustop_git::conflict::{self, OperationKind, Resolution};
use gh_rustop_git::history::{HistoryOrder, HistoryWalk, PAGE_SIZE};
use gh_rustop_git::rebase::{self, plans};
use gh_rustop_git::{backup, ops, refs, status};

#[tokio::test]
async fn merge_preview_and_abort() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.write(".gitattributes", "a.txt conflict-marker-size=10\n");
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
    let contents = String::from_utf8(f.read("a.txt")).unwrap();
    let (opening, rest) = contents.split_once('\n').unwrap();
    assert!(opening.starts_with("<<<<<<<<<< "));
    f.write("a.txt", rest);
    assert_eq!(conflict::scan_conflicted_file(&f.runner, f.wd(), "a.txt").await.unwrap(), Resolution::Unresolved);
    conflict::abort_operation(&f.runner, f.wd(), &op).await.unwrap();
    assert_eq!(f.head().await, before);
    assert!(status::status(&f.runner, f.wd()).await.unwrap().files.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn conflicted_symlink_needs_a_side_without_reading_its_target() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new().await;
    f.git(&["config", "core.symlinks", "true"]).await;
    for name in ["base.txt", "ours.txt", "theirs.txt"] {
        f.write(name, "plain text\n");
    }
    let link = f.wd().join("link");
    symlink("base.txt", &link).unwrap();
    f.commit_all("base").await;
    f.git(&["switch", "-q", "-c", "feature"]).await;
    std::fs::remove_file(&link).unwrap();
    symlink("theirs.txt", &link).unwrap();
    f.commit_all("retarget theirs").await;
    f.git(&["switch", "-q", "main"]).await;
    std::fs::remove_file(&link).unwrap();
    symlink("ours.txt", &link).unwrap();
    f.commit_all("retarget ours").await;

    ops::merge(&f.runner, f.wd(), "feature", false).await.unwrap_err();
    assert!(status::status(&f.runner, f.wd()).await.unwrap().has_conflicts());
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert_eq!(f.read("link"), b"plain text\n");
    assert_eq!(conflict::scan_conflicted_file(&f.runner, f.wd(), "link").await.unwrap(), Resolution::NeedsSide);
}

// R-33: with `core.symlinks=false` a conflicted symlink is a regular file
// holding its target; the index stage modes still say it's a link.
#[tokio::test]
async fn conflicted_symlink_without_symlink_support_needs_a_side() {
    let f = Fixture::new().await;
    f.git(&["config", "core.symlinks", "false"]).await;
    let f = &f;
    let link_blob = |target: &'static str| async move { f.git_stdin(&["hash-object", "-w", "--stdin"], target.as_bytes()).await.trim().to_string() };
    let base = link_blob("base.txt").await;
    f.git(&["update-index", "--add", "--cacheinfo", &format!("120000,{base},link")]).await;
    f.git(&["checkout", "--", "link"]).await;
    f.git(&["commit", "-q", "-m", "base"]).await;
    f.git(&["switch", "-q", "-c", "feature"]).await;
    let theirs = link_blob("theirs.txt").await;
    f.git(&["update-index", "--cacheinfo", &format!("120000,{theirs},link")]).await;
    f.git(&["checkout", "--", "link"]).await;
    f.git(&["commit", "-q", "-m", "retarget theirs"]).await;
    f.git(&["switch", "-q", "main"]).await;
    let ours = link_blob("ours.txt").await;
    f.git(&["update-index", "--cacheinfo", &format!("120000,{ours},link")]).await;
    f.git(&["checkout", "--", "link"]).await;
    f.git(&["commit", "-q", "-m", "retarget ours"]).await;

    ops::merge(&f.runner, f.wd(), "feature", false).await.unwrap_err();
    assert!(status::status(&f.runner, f.wd()).await.unwrap().has_conflicts());
    assert!(std::fs::symlink_metadata(f.wd().join("link")).unwrap().file_type().is_file());
    assert_eq!(conflict::scan_conflicted_file(&f.runner, f.wd(), "link").await.unwrap(), Resolution::NeedsSide);
}

#[cfg(unix)]
#[tokio::test]
async fn conflict_scan_rejects_linked_parent_and_parent_traversal() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new().await;
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("file"), b"plain text\n").unwrap();
    symlink(other.path(), f.wd().join("linked")).unwrap();
    for path in ["linked/file", "../file"] {
        let err = conflict::scan_conflicted_file(&f.runner, f.wd(), path).await.unwrap_err();
        assert_eq!(err.kind, gh_rustop_git::GitErrorKind::InvalidArgument);
    }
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
    conflict::continue_operation(&f.runner, f.wd(), &op, &["a.txt".into()], None).await.unwrap();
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
    let branches = refs::read_all(&f.paths).unwrap().branches;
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

fn prepared_dirs(f: &Fixture) -> Vec<String> {
    std::fs::read_dir(&f.paths.git_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("gh-rustop-rebase-"))
        .collect()
}

// R-28: an annotated tag is backed up as its tag object, so restoring it
// brings back the message (not a lightweight tag at the commit).
#[tokio::test]
async fn annotated_tag_backup_restores_the_tag_object() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let c = f.commit_all("init").await;
    f.git(&["tag", "-a", "v1", "-m", "Release notes for v1"]).await;
    let tag_obj = f.git(&["rev-parse", "refs/tags/v1"]).await.trim().to_string();
    assert_ne!(tag_obj, c);
    let mut b = backup::create(&f.runner, f.wd(), "Delete tag", &["refs/tags/v1".into()]).await.unwrap();
    assert_eq!(b.refs[0].old.as_deref(), Some(tag_obj.as_str()));
    ops::delete_tag(&f.runner, f.wd(), "v1").await.unwrap();
    backup::record_new(&f.runner, f.wd(), &mut b).await.unwrap();
    assert_eq!(b.refs[0].new, None);
    let saved = f.git(&["rev-parse", &backup::backup_ref_name(&b.id, "refs/tags/v1")]).await.trim().to_string();
    assert_eq!(saved, tag_obj);
    // Restore the ref from the backup.
    ops::update_refs(&f.runner, f.wd(), &[ops::RefUpdate { name: "refs/tags/v1".into(), new: b.refs[0].old.clone(), old: None }]).await.unwrap();
    assert_eq!(f.git(&["cat-file", "-t", "refs/tags/v1"]).await.trim(), "tag");
    assert!(f.git(&["cat-file", "-p", "refs/tags/v1"]).await.contains("Release notes for v1"));
    // Unchanged tag: no move is reported.
    let mut b2 = backup::create(&f.runner, f.wd(), "x", &["refs/tags/v1".into()]).await.unwrap();
    backup::record_new(&f.runner, f.wd(), &mut b2).await.unwrap();
    assert!(backup::is_noop(&b2));
    assert_eq!(backup::moved_ref(&f.runner, f.wd(), &b2).await.unwrap(), None);
}

// R-91: a stale SquashMerge record without SQUASH_MSG is not an operation.
#[tokio::test]
async fn stale_squash_record_is_not_an_operation() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    assert_eq!(conflict::detect_operation(&f.paths, false, Some(&OperationKind::SquashMerge)), None);
    f.write(".git/SQUASH_MSG", "Squashed commit\n");
    assert_eq!(conflict::detect_operation(&f.paths, false, Some(&OperationKind::SquashMerge)), Some(OperationKind::SquashMerge));
}

// R-25: a plan that finishes leaves no prepared folder behind.
#[tokio::test]
async fn finished_plan_removes_its_prepared_folder() {
    let f = Fixture::new().await;
    let commits = linear(&f, 2).await;
    let base = f.git(&["rev-parse", &format!("{}^", commits[1])]).await.trim().to_string();
    let plan = plans::reword(Some(base), &commits, &commits[1], "reworded");
    rebase::run_plan(&f.runner, &f.paths, &f.helper_script(), &plan).await.unwrap();
    assert!(prepared_dirs(&f).is_empty(), "{:?}", prepared_dirs(&f));
}

// R-25: a squash that stops on a conflict keeps its messages, and
// `--continue` with them uses the user's message for the squashed commit.
#[tokio::test]
async fn squash_message_survives_conflict_continue() {
    let f = Fixture::new().await;
    let lines = |l2: &str, l8: &str| format!("1\n{l2}\n3\n4\n5\n6\n7\n{l8}\n9\n10\n");
    f.write("a.txt", lines("a", "p"));
    let c1 = f.commit_all("c1").await;
    f.write("a.txt", lines("b", "p"));
    let c2 = f.commit_all("c2").await;
    f.write("a.txt", lines("c", "q"));
    let c3 = f.commit_all("c3").await;
    // c1 is the root: squash c3 into it.
    let plan = plans::squash(None, &[c3.clone(), c2.clone(), c1.clone()], &c1, std::slice::from_ref(&c3), "#1 combined\n\nbody");
    let prepared = rebase::prepare_plan(&f.paths, &plan).unwrap();
    let err = rebase::run_prepared(&f.runner, &f.paths, &f.helper_script(), &prepared).await.unwrap_err();
    assert_eq!(err.kind, gh_rustop_git::GitErrorKind::MergeConflict, "{err:?}");
    assert!(prepared.messages_dir.is_dir(), "messages must outlive the paused rebase");
    // Resolve: keep line 2 from the base, take c3's line 8.
    f.write("a.txt", lines("a", "q"));
    let op = conflict::detect_operation(&f.paths, true, None).unwrap();
    let runner = f.runner.clone().with_helper(gh_rustop_git::runner::HelperConfig { exe: f.helper_script() });
    conflict::continue_operation(&runner, f.wd(), &op, &["a.txt".into()], Some(&prepared.messages_dir)).await.unwrap();
    assert_eq!(conflict::detect_operation(&f.paths, false, None), None);
    assert_eq!(f.git(&["log", "--format=%B", "-1", "HEAD~1"]).await.trim(), "#1 combined\n\nbody");
    assert_eq!(f.git(&["log", "--format=%s", "-1"]).await.trim(), "c2");
    rebase::cleanup_prepared(&f.paths.git_dir);
    assert!(prepared_dirs(&f).is_empty());
}

#[tokio::test]
async fn lists_worktree_branches() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let wt = f.home.path().join("linked wt");
    f.git(&["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]).await;
    let v = ops::worktree_branches(&f.runner, f.wd()).await.unwrap();
    assert!(v.iter().any(|(_, b)| b == "refs/heads/main"));
    assert!(v.iter().any(|(p, b)| b == "refs/heads/side" && std::fs::canonicalize(p).unwrap() == std::fs::canonicalize(&wt).unwrap()));
    assert!(ops::checked_out_elsewhere(&f.runner, f.wd(), "refs/heads/main").await.unwrap().is_none());
    assert!(ops::checked_out_elsewhere(&f.runner, f.wd(), "refs/heads/side").await.unwrap().is_some());
}

// R-15: a linked worktree in the middle of a rebase is detached, but the
// branch being rebased is still its own; the guard must see it.
#[tokio::test]
async fn worktree_mid_rebase_still_holds_its_branch() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("init").await;
    let wt = f.home.path().join("rebasing wt");
    f.git(&["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()]).await;
    std::fs::write(wt.join("a.txt"), "side\n").unwrap();
    f.runner.cmd(&wt).args(["commit", "-q", "-am", "side"]).run().await.unwrap();
    f.write("a.txt", "main\n");
    f.commit_all("main").await;
    let r = f.runner.cmd(&wt).args(["rebase", "main"]).ok_codes(&[0, 1]).run().await.unwrap();
    assert_eq!(r.exit_code, 1, "expected a rebase conflict");
    let v = ops::worktree_branches(&f.runner, f.wd()).await.unwrap();
    assert!(
        v.iter().any(|(p, b)| b == "refs/heads/side" && std::fs::canonicalize(p).unwrap() == std::fs::canonicalize(&wt).unwrap()),
        "mid-rebase worktree missing: {v:?}"
    );
    assert!(ops::checked_out_elsewhere(&f.runner, f.wd(), "refs/heads/side").await.unwrap().is_some());
}

// R-13: an isolated fetch ignores `remote.<name>.fetch` mappings, so a
// `+refs/pull/*/head:refs/heads/pr/*` mapping can't overwrite a diverged
// local `pr/1`, and it doesn't touch FETCH_HEAD.
#[tokio::test]
async fn isolated_fetch_ignores_configured_refmap() {
    let remote = Fixture::new().await;
    remote.write("a.txt", "base\n");
    remote.commit_all("base").await;
    remote.write("b.txt", "pr\n");
    let pr = remote.commit_all("pr").await;
    remote.git(&["update-ref", "refs/pull/1/head", &pr]).await;
    remote.git(&["tag", "v1"]).await;

    let f = Fixture::new().await;
    f.write("c.txt", "local\n");
    let local = f.commit_all("local").await;
    f.git(&["branch", "pr/1"]).await;
    f.git(&["remote", "add", "origin", remote.wd().to_str().unwrap()]).await;
    f.git(&["config", "--add", "remote.origin.fetch", "+refs/pull/*/head:refs/heads/pr/*"]).await;

    let got = ops::fetch_ref_isolated(&f.runner, f.wd(), "origin", "refs/pull/1/head", "test", &[]).await.unwrap().expect("fetched");
    assert_eq!(got.oid, pr);
    assert!(got.refname.starts_with(ops::TEMP_FETCH_PREFIX));
    assert_eq!(f.git(&["rev-parse", "refs/heads/pr/1"]).await.trim(), local, "pr/1 was overwritten by the refmap");
    assert!(!f.paths.git_dir.join("FETCH_HEAD").exists(), "FETCH_HEAD was written");
    assert_eq!(f.git(&["tag", "-l"]).await.trim(), "", "tags were fetched");
    assert_eq!(f.git(&["for-each-ref", "refs/remotes/"]).await.trim(), "", "tracking refs were updated");
    ops::delete_temp_ref(&f.runner, f.wd(), &got.refname).await.unwrap();
    assert_eq!(f.git(&["for-each-ref", ops::TEMP_FETCH_PREFIX]).await.trim(), "");

    // A ref the remote doesn't have: None, nothing left behind.
    assert!(ops::fetch_ref_isolated(&f.runner, f.wd(), "origin", "refs/pull/2/head", "test", &[]).await.unwrap().is_none());
    assert_eq!(f.git(&["for-each-ref", ops::TEMP_FETCH_PREFIX]).await.trim(), "");
}

// A PR's diff is read without checking it out: its commits are fetched by
// ID, and nothing in the repository changes.
#[tokio::test]
async fn merge_base_of_commits_that_are_only_on_the_remote() {
    let remote = Fixture::new().await;
    remote.write("a.txt", "base\n");
    let split = remote.commit_all("base").await;
    remote.write("b.txt", "pr\n");
    let pr = remote.commit_all("pr").await;
    remote.git(&["update-ref", "refs/pull/1/head", &pr]).await;
    remote.git(&["reset", "-q", "--hard", &split]).await;
    remote.write("a.txt", "newer\n");
    let main = remote.commit_all("newer").await;

    let f = Fixture::new().await;
    f.write("c.txt", "local\n");
    f.commit_all("local").await;
    f.git(&["remote", "add", "origin", remote.wd().to_str().unwrap()]).await;
    let refs = f.git(&["for-each-ref"]).await;

    assert_eq!(ops::merge_base_fetching(&f.runner, f.wd(), "origin", &main, &pr, &[]).await.unwrap(), split);
    assert_eq!(f.git(&["for-each-ref"]).await, refs);
    assert!(!f.paths.git_dir.join("FETCH_HEAD").exists(), "FETCH_HEAD was written");
    // Once here, the remote isn't asked again.
    f.git(&["remote", "remove", "origin"]).await;
    assert_eq!(ops::merge_base_fetching(&f.runner, f.wd(), "origin", &main, &pr, &[]).await.unwrap(), split);
}

// R-34: `pull.rebase=merges` keeps local merge commits.
#[tokio::test]
async fn pull_rebase_merges_keeps_local_merge_commits() {
    let remote = Fixture::new().await;
    remote.write("a.txt", "base\n");
    remote.commit_all("base").await;
    let f = Fixture::new().await;
    f.git(&["remote", "add", "origin", remote.wd().to_str().unwrap()]).await;
    f.git(&["fetch", "-q", "origin"]).await;
    f.git(&["reset", "-q", "--hard", "origin/main"]).await;
    f.git(&["branch", "-q", "--set-upstream-to=origin/main"]).await;
    f.git(&["switch", "-q", "-c", "side"]).await;
    f.write("side.txt", "side\n");
    f.commit_all("side").await;
    f.git(&["switch", "-q", "main"]).await;
    f.write("main.txt", "main\n");
    f.commit_all("main").await;
    f.git(&["merge", "-q", "--no-ff", "--no-edit", "side"]).await;
    remote.write("r.txt", "remote\n");
    let upstream = remote.commit_all("remote").await;

    ops::pull(&f.runner, f.wd(), "origin", "main", ops::PullMode::RebaseMerges, None, &[]).await.unwrap();
    assert_eq!(f.git(&["rev-list", "--merges", "--count", "HEAD"]).await.trim(), "1", "the local merge was flattened");
    assert_eq!(f.git(&["merge-base", "--is-ancestor", &upstream, "HEAD"]).await, "");
    for p in ["a.txt", "side.txt", "main.txt", "r.txt"] {
        assert!(f.wd().join(p).exists(), "{p}");
    }
}

// R-31: the remote delete is leased on the tip that was backed up.
#[tokio::test]
async fn remote_branch_delete_is_leased() {
    let remote = Fixture::new().await;
    remote.write("a.txt", "base\n");
    let base = remote.commit_all("base").await;
    remote.git(&["branch", "feature"]).await;
    let f = Fixture::new().await;
    f.git(&["remote", "add", "origin", remote.wd().to_str().unwrap()]).await;
    f.git(&["fetch", "-q", "origin"]).await;
    // Someone pushes to feature after our fetch.
    remote.git(&["checkout", "-q", "feature"]).await;
    remote.write("a.txt", "new\n");
    let newer = remote.commit_all("newer").await;
    remote.git(&["checkout", "-q", "main"]).await;
    let err = ops::delete_remote_branch(&f.runner, f.wd(), "origin", "feature", &base, &[]).await.unwrap_err();
    assert!(err.git_output().unwrap_or_default().contains("stale info"), "{err:?}");
    assert_eq!(remote.git(&["rev-parse", "refs/heads/feature"]).await.trim(), newer);
    ops::delete_remote_branch(&f.runner, f.wd(), "origin", "feature", &newer, &[]).await.unwrap();
    assert!(remote.runner.cmd(remote.wd()).args(["rev-parse", "--verify", "-q", "refs/heads/feature"]).ok_codes(&[0, 1]).run().await.unwrap().exit_code == 1);
}

// ------------------------------------------------------------------
// Phase 3.5 fixes.

// R-147: a local branch named exactly like the pinned commit's hash can't
// take its place in a push.
#[tokio::test]
async fn push_of_pinned_oid_ignores_branch_named_like_it() {
    let remote = Fixture::new().await;
    remote.write("r.txt", "r\n");
    remote.commit_all("remote").await;
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let a = f.commit_all("a").await;
    f.write("a.txt", "b\n");
    let b = f.commit_all("b").await;
    f.git(&["branch", &a, &b]).await;
    f.git(&["remote", "add", "origin", remote.wd().to_str().unwrap()]).await;
    let opts = ops::PushOptions { source_oid: Some(a.clone()), ..Default::default() };
    ops::push(&f.runner, f.wd(), "origin", "main", "feature", &opts, None, &[]).await.unwrap();
    assert_eq!(remote.git(&["rev-parse", "refs/heads/feature"]).await.trim(), a);
    let bad = ops::PushOptions { source_oid: Some("main".into()), ..Default::default() };
    assert!(ops::push(&f.runner, f.wd(), "origin", "main", "feature", &bad, None, &[]).await.is_err());
}

// R-148: every push URL (pushurls win over url) can be pinned.
#[tokio::test]
async fn remote_push_urls_reads_every_pushurl() {
    let f = Fixture::new().await;
    f.git(&["remote", "add", "origin", "https://example.com/a.git"]).await;
    assert_eq!(ops::remote_push_urls(&f.runner, f.wd(), "origin").await.unwrap(), vec!["https://example.com/a.git".to_string()]);
    f.git(&["config", "remote.origin.pushurl", "https://example.com/b.git"]).await;
    assert_eq!(ops::remote_push_urls(&f.runner, f.wd(), "origin").await.unwrap(), vec!["https://example.com/b.git".to_string()]);
    f.git(&["config", "--add", "remote.origin.pushurl", "https://example.com/c.git"]).await;
    f.git(&["config", "--add", "remote.origin.pushurl", "https://example.com/b.git"]).await;
    assert_eq!(
        ops::remote_push_urls(&f.runner, f.wd(), "origin").await.unwrap(),
        vec!["https://example.com/b.git".to_string(), "https://example.com/c.git".to_string()]
    );
    assert!(ops::remote_push_urls(&f.runner, f.wd(), "nope").await.unwrap().is_empty());
}

// R-149: with several `branch.<b>.merge` values, the pinned upstream is the
// one Git uses (`%(upstream)`), the first.
#[tokio::test]
async fn branch_upstream_matches_git_with_several_merge_values() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("a").await;
    f.git(&["branch", "topic"]).await;
    f.git(&["update-ref", "refs/remotes/origin/first", "HEAD"]).await;
    f.git(&["update-ref", "refs/remotes/origin/second", "HEAD"]).await;
    f.git(&["config", "remote.origin.url", "https://example.com/a.git"]).await;
    f.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]).await;
    f.git(&["config", "branch.topic.remote", "origin"]).await;
    f.git(&["config", "--add", "branch.topic.merge", "refs/heads/first"]).await;
    f.git(&["config", "--add", "branch.topic.merge", "refs/heads/second"]).await;
    let git_says = f.git(&["for-each-ref", "--format=%(upstream)", "refs/heads/topic"]).await;
    assert_eq!(git_says.trim(), "refs/remotes/origin/first");
    assert_eq!(ops::branch_upstream(&f.runner, f.wd(), "topic").await.unwrap(), Some(("origin".into(), "first".into())));
}

// R-149: a branch a bisect will return to can't be deleted, as with
// `git branch -D`.
#[tokio::test]
async fn delete_branch_cas_refuses_a_branch_being_bisected() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let a = f.commit_all("a").await;
    f.write("a.txt", "b\n");
    f.commit_all("b").await;
    f.git(&["checkout", "-q", "-b", "topic"]).await;
    f.write("a.txt", "c\n");
    let c = f.commit_all("c").await;
    f.git(&["bisect", "start", &c, &a]).await;
    assert_eq!(std::fs::read_to_string(f.paths.git_dir.join("BISECT_START")).unwrap().trim(), "topic");
    let err = ops::delete_branch_cas(&f.runner, f.wd(), "topic", &c).await.unwrap_err();
    assert!(err.message.contains("checked out"), "{err:?}");
    assert_eq!(f.git(&["rev-parse", "refs/heads/topic"]).await.trim(), c);
    f.git(&["bisect", "reset"]).await;
}

// R-149: upstream is read for pinning, and a forced delete only removes the
// branch while it's still at the confirmed commit.
#[tokio::test]
async fn delete_branch_cas_checks_the_tip() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let a = f.commit_all("a").await;
    f.git(&["checkout", "-q", "-b", "topic"]).await;
    f.write("a.txt", "b\n");
    let b = f.commit_all("b").await;
    f.git(&["checkout", "-q", "main"]).await;
    assert_eq!(ops::branch_upstream(&f.runner, f.wd(), "topic").await.unwrap(), None);
    ops::set_upstream(&f.runner, f.wd(), "topic", "origin", "feat/x").await.unwrap();
    assert_eq!(ops::branch_upstream(&f.runner, f.wd(), "topic").await.unwrap(), Some(("origin".into(), "feat/x".into())));
    let err = ops::delete_branch_cas(&f.runner, f.wd(), "topic", &a).await.unwrap_err();
    assert_eq!(err.kind, gh_rustop_git::GitErrorKind::HeadMoved, "{err:?}");
    assert_eq!(f.git(&["rev-parse", "refs/heads/topic"]).await.trim(), b);
    let err = ops::delete_branch_cas(&f.runner, f.wd(), "main", &a).await.unwrap_err();
    assert!(err.message.contains("checked out"), "{err:?}");
    ops::delete_branch_cas(&f.runner, f.wd(), "topic", &b).await.unwrap();
    assert!(f.runner.cmd(f.wd()).args(["rev-parse", "--verify", "-q", "refs/heads/topic"]).ok_codes(&[1]).run().await.is_ok());
    assert_eq!(ops::branch_upstream(&f.runner, f.wd(), "topic").await.unwrap(), None);
    assert!(f.git(&["config", "--list"]).await.lines().all(|l| !l.starts_with("branch.topic.")));
}

// R-150: a linked worktree on an unborn branch holds that branch.
#[tokio::test]
async fn unborn_branch_in_linked_worktree_is_checked_out_elsewhere() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("init").await;
    let wt = f.home.path().join("orphan wt");
    f.git(&["worktree", "add", "-q", "--orphan", "-b", "pr/1", wt.to_str().unwrap()]).await;
    let got = ops::checked_out_elsewhere(&f.runner, f.wd(), "refs/heads/pr/1").await.unwrap().expect("unborn pr/1 not found");
    assert_eq!(std::fs::canonicalize(got).unwrap(), std::fs::canonicalize(&wt).unwrap());
    assert!(ops::delete_branch_cas(&f.runner, f.wd(), "pr/1", &"0".repeat(40)).await.is_err());
}

async fn rename_into_own_folder(f: &Fixture) -> Vec<status::FileChange> {
    f.write("old", "content\n");
    f.commit_all("init").await;
    f.git(&["mv", "old", "tmp"]).await;
    f.git(&["mv", "tmp", "old-new-tmp"]).await;
    std::fs::create_dir(f.wd().join("old")).unwrap();
    f.git(&["mv", "old-new-tmp", "old/new"]).await;
    let st = status::status(&f.runner, f.wd()).await.unwrap();
    let files: Vec<_> = st.files.into_iter().filter(|c| c.path == "old/new").collect();
    assert_eq!(files.len(), 1, "expected a single rename row");
    assert_eq!(files[0].kind, status::ChangeKind::Renamed);
    assert_eq!(files[0].old_path.as_deref(), Some("old"));
    files
}

// R-151: a staged rename `old` -> `old/new` can be discarded.
#[tokio::test]
async fn discard_rename_into_its_own_folder() {
    let f = Fixture::new().await;
    let files = rename_into_own_folder(&f).await;
    ops::check_discard_files(f.wd(), &files, true).unwrap();
    ops::discard_files(&f.runner, f.wd(), &files, true).await.unwrap();
    assert_eq!(f.read("old"), b"content\n");
    assert_eq!(f.git(&["status", "--porcelain"]).await.trim(), "");
}

// R-151: an unselected file in the folder still blocks the restore.
#[tokio::test]
async fn discard_rename_into_folder_with_other_files_is_refused() {
    let f = Fixture::new().await;
    let files = rename_into_own_folder(&f).await;
    f.write("old/keep", "mine\n");
    assert!(ops::check_discard_files(f.wd(), &files, true).is_err());
    assert!(ops::discard_files(&f.runner, f.wd(), &files, true).await.is_err());
    assert_eq!(f.read("old/keep"), b"mine\n");
    assert_eq!(f.read("old/new"), b"content\n");
}

// R-162: the preview for exact commits matches the branch-name preview.
#[tokio::test]
async fn merge_preview_for_exact_commits() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("base").await;
    f.git(&["checkout", "-q", "-b", "feature"]).await;
    f.write("a.txt", "feature\n");
    let feature = f.commit_all("feature").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    let main = f.commit_all("main").await;
    let by_name = ops::merge_preview(&f.runner, f.wd(), "feature").await.unwrap();
    let by_oid = ops::merge_preview_commits(&f.runner, f.wd(), &main, &feature).await.unwrap();
    // Trees differ only in the conflict markers' labels.
    assert_eq!(by_oid.conflicted_files, by_name.conflicted_files);
    assert_eq!(by_oid.conflicted_files, vec!["a.txt".to_string()]);
    assert!(ops::merge_preview_commits(&f.runner, f.wd(), "HEAD", &feature).await.is_err());
}

#[tokio::test]
async fn merge_preview_reports_directory_split_without_conflicted_files() {
    let f = Fixture::new().await;
    f.git(&["config", "merge.directoryRenames", "true"]).await;
    f.write("old/a", "a\n");
    f.write("old/b", "b\n");
    let base = f.commit_all("base").await;
    f.git(&["switch", "-q", "-c", "feature"]).await;
    f.write("old/new", "new\n");
    let feature = f.commit_all("add a file in old").await;
    f.git(&["switch", "-q", "main"]).await;
    f.write("first/a", "a\n");
    f.write("second/b", "b\n");
    f.git(&["rm", "-r", "--", "old"]).await;
    let main = f.commit_all("split old into two directories").await;

    let clean = ops::merge_preview_commits(&f.runner, f.wd(), &base, &feature).await.unwrap();
    assert!(clean.is_clean());
    let preview = ops::merge_preview(&f.runner, f.wd(), "feature").await.unwrap();
    assert_eq!(preview, ops::merge_preview_commits(&f.runner, f.wd(), &main, &feature).await.unwrap());
    assert!(preview.conflicted_files.is_empty());
    assert!(!preview.is_clean());
}

// R-153: fingerprints tell paused operations of the same kind apart.
#[tokio::test]
async fn operation_fingerprints() {
    let f = Fixture::new().await;
    f.write("a.txt", "base\n");
    f.commit_all("base").await;
    f.git(&["checkout", "-q", "-b", "side"]).await;
    f.write("a.txt", "side\n");
    f.commit_all("side").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("a.txt", "main\n");
    f.commit_all("main").await;
    // Merge.
    f.runner.cmd(f.wd()).args(["merge", "side"]).ok_codes(&[1]).run().await.unwrap();
    let op = conflict::detect_operation(&f.paths, true, None).unwrap();
    let merge_fp = conflict::operation_fingerprint(&f.paths, &op).unwrap();
    assert!(merge_fp.starts_with("merge:"));
    f.git(&["merge", "--abort"]).await;
    assert_eq!(conflict::operation_fingerprint(&f.paths, &op), None);
    // Rebase: the same rebase started twice differs once tokens are written.
    let mut fps = Vec::new();
    for _ in 0..2 {
        f.git(&["checkout", "-q", "side"]).await;
        f.runner.cmd(f.wd()).args(["rebase", "main"]).ok_codes(&[1]).run().await.unwrap();
        let op = conflict::detect_operation(&f.paths, true, None).unwrap();
        let before = conflict::operation_fingerprint(&f.paths, &op).unwrap();
        assert!(before.starts_with("rebase:rebase-merge:"), "{before}");
        assert_eq!(conflict::read_rebase_token(&f.paths), None);
        let token = conflict::new_operation_token();
        conflict::write_rebase_token(&f.paths, &token).unwrap();
        assert_eq!(conflict::read_rebase_token(&f.paths).as_deref(), Some(token.as_str()));
        let after = conflict::operation_fingerprint(&f.paths, &op).unwrap();
        assert!(after.ends_with(&token) && after != before);
        fps.push((before, after));
        f.git(&["rebase", "--abort"]).await;
    }
    assert_eq!(fps[0].0, fps[1].0, "without a token the same rebase looks the same");
    assert_ne!(fps[0].1, fps[1].1);
    assert!(conflict::write_rebase_token(&f.paths, "x").is_err());
    let stash = OperationKind::StashApply { stash_oid: "abc".into(), pop: true };
    assert_eq!(conflict::operation_fingerprint(&f.paths, &stash).as_deref(), Some("stash:abc:pop"));
    assert_eq!(conflict::operation_fingerprint(&f.paths, &OperationKind::SquashMerge), None);
}

// The git crate stays independent of the platform crate (Track 2B).
#[test]
fn git_crate_does_not_depend_on_platform() {
    let manifest = include_str!("../../Cargo.toml");
    assert!(!manifest.contains("gh-rustop-platform"), "crates/git must not depend on gh-rustop-platform");
}
