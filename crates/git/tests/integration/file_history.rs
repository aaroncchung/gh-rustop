use super::common::Fixture;
use gh_rustop_git::{
    ObjectId,
    file_history::{FileQuery, FileResult},
};

#[tokio::test]
async fn file_history_follows_renames_and_blames_only_the_requested_snapshot() {
    let f = Fixture::new().await;
    let name = "dir/-sensor [1].txt";
    f.write("old.txt", "one\n\ttwo\nthree");
    let first = f.commit_all("initial").await;
    std::fs::create_dir(f.wd().join("dir")).unwrap();
    std::fs::rename(f.wd().join("old.txt"), f.wd().join(name)).unwrap();
    f.commit_all("rename").await;
    f.write(name, "one\n\tchanged\nthree");
    let last = f.commit_all("edit").await;
    f.write("dir/-sensor 1.txt", "unrelated");
    f.commit_all("unrelated").await;
    f.write(name, "local edit");
    let revision = ObjectId::from_hex(f.head().await.as_bytes()).unwrap();
    for limit in [2, 3] {
        let q = FileQuery::History { revision, path: name.into(), limit };
        let FileResult::History { commits, more } = q.read(&f.runner, f.wd()).await.unwrap() else { panic!() };
        assert_eq!(more, limit == 2);
        assert_eq!(commits.len(), limit);
        assert_eq!(commits[0].summary, "edit");
        assert_eq!(commits[1].path, name);
        if !more {
            assert_eq!(commits[2].path, "old.txt");
        }
    }
    let q = FileQuery::Blame { revision, path: name.into() };
    let FileResult::Blame { lines, .. } = q.read(&f.runner, f.wd()).await.unwrap() else { panic!() };
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0].commit.id.to_string(), first);
    assert_eq!(lines[0].commit.path, "old.txt");
    assert_eq!(lines[1].commit.id.to_string(), last);
    assert_eq!(lines[1].text, "\tchanged");
    assert_eq!(lines[2].commit.id.to_string(), first);
    assert_eq!(lines[2].text, "three");

    // Blame before a line's commit: the file as it was, under its name then.
    assert!(lines[0].commit.previous.is_none(), "the first commit added the file");
    assert_eq!(lines[1].line, 2);
    let (revision, path) = lines[1].commit.previous.clone().unwrap();
    assert_eq!((revision.to_string(), path.as_str()), (f.git(&["rev-parse", &format!("{last}~1")]).await.trim().to_string(), name));
    let FileResult::Blame { lines, .. } = FileQuery::Blame { revision, path }.read(&f.runner, f.wd()).await.unwrap() else { panic!() };
    assert_eq!((lines[1].text.as_str(), lines[1].commit.id.to_string()), ("\ttwo", first));
}

#[tokio::test]
async fn file_history_points_a_deletion_at_the_commit_before() {
    let f = Fixture::new().await;
    f.write("keep", "x");
    f.write("a b.txt", "one");
    let added = f.commit_all("add").await;
    f.git(&["rm", "-q", "a b.txt"]).await;
    let revision = ObjectId::from_hex(f.commit_all("delete").await.as_bytes()).unwrap();
    let q = FileQuery::History { revision, path: "a b.txt".into(), limit: 10 };
    let FileResult::History { commits, .. } = q.read(&f.runner, f.wd()).await.unwrap() else { panic!() };
    let previous = |i: usize| commits[i].previous.as_ref().map(|(id, path)| (id.to_string(), path.clone()));
    assert_eq!(commits.iter().map(|c| c.summary.as_str()).collect::<Vec<_>>(), ["delete", "add"]);
    assert_eq!((previous(0), previous(1)), (Some((added, "a b.txt".to_string())), None));
}

#[tokio::test]
async fn blame_keeps_both_source_paths_when_a_merge_combines_two_renames() {
    let f = Fixture::new().await;
    f.write("a.txt", "first\nsecond\n");
    f.write("b.txt", "third\nfourth\n");
    let original = ObjectId::from_hex(f.commit_all("both files").await.as_bytes()).unwrap();
    f.git(&["checkout", "-qb", "side"]).await;
    f.git(&["mv", "b.txt", "combined.txt"]).await;
    f.commit_all("rename b").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.git(&["mv", "a.txt", "combined.txt"]).await;
    f.commit_all("rename a").await;
    f.runner.cmd(f.wd()).args(["merge", "side"]).ok_codes(&[1]).run().await.unwrap();
    f.write("combined.txt", "first\nsecond\nthird\nfourth\n");
    let revision = ObjectId::from_hex(f.commit_all("combine").await.as_bytes()).unwrap();

    let q = FileQuery::Blame { revision, path: "combined.txt".into() };
    let FileResult::Blame { lines, .. } = q.read(&f.runner, f.wd()).await.unwrap() else { panic!() };
    assert_eq!(lines.iter().map(|l| l.commit.path.as_str()).collect::<Vec<_>>(), ["a.txt", "a.txt", "b.txt", "b.txt"]);
    assert!(lines.iter().all(|l| l.commit.id == original && l.commit.summary == "both files"));
}

#[tokio::test]
async fn file_history_handles_empty_binary_and_missing_files() {
    let f = Fixture::new().await;
    f.write("binary", b"a\0b");
    f.write("empty", "");
    f.write("many", "\n".repeat(20_001));
    let revision = ObjectId::from_hex(f.commit_all("add").await.as_bytes()).unwrap();
    let FileResult::Files(paths) = FileQuery::Files(revision).read(&f.runner, f.wd()).await.unwrap() else { panic!() };
    assert_eq!(paths, ["binary", "empty", "many"]);
    for path in ["binary", "missing", "many"] {
        assert!(FileQuery::Blame { revision, path: path.into() }.read(&f.runner, f.wd()).await.is_err());
    }
    let q = FileQuery::Blame { revision, path: "empty".into() };
    assert!(matches!(q.read(&f.runner, f.wd()).await, Ok(FileResult::Blame { lines, .. }) if lines.is_empty()));
}
