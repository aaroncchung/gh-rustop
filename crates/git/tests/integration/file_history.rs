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
