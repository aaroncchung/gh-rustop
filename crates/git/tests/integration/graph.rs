use crate::common::Fixture;
use gh_rustop_git::ObjectId;
use gh_rustop_git::graph::{GraphWalk, SegKind};

fn id(s: &str) -> ObjectId {
    ObjectId::from_hex(s.trim().as_bytes()).unwrap()
}

#[tokio::test]
async fn graph_lays_out_every_branch() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    f.commit_all("base").await;
    f.git(&["checkout", "-q", "-b", "feature"]).await;
    f.write("b.txt", "b\n");
    let feature = f.commit_all("feature work").await;
    f.git(&["checkout", "-q", "main"]).await;
    f.write("c.txt", "c\n");
    f.commit_all("main work").await;
    f.git(&["merge", "-q", "--no-ff", "-m", "merge feature", "feature"]).await;
    let merge = f.head().await;
    f.git(&["checkout", "-q", "-b", "side", "HEAD~1"]).await;
    f.write("d.txt", "d\n");
    let side = f.commit_all("side work").await;

    let walk = GraphWalk::start(&f.paths, vec![id(&merge), id(&side), id(&feature)], Default::default()).unwrap();
    let (chunk, done) = walk.next_chunk(0).unwrap();
    let chunk = chunk.unwrap();
    assert!(done);
    // base, feature, main work, merge, side: every commit once.
    assert_eq!(chunk.rows.len(), 5);
    let ids: std::collections::HashSet<_> = chunk.rows.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 5);
    let m = chunk.rows.iter().find(|r| r.id == id(&merge)).unwrap();
    assert_eq!(m.parent_count, 2);
    assert_eq!(chunk.segs(m).iter().filter(|s| s.kind == SegKind::Out).count(), 2);
    assert_eq!(chunk.summary(m), "merge feature");
    assert!(chunk.lanes >= 2);
    // Every commit has the same timestamp here, so commit-date order alone
    // could put a parent before a child; no edge may be lost.
    let outs: usize = chunk.rows.iter().map(|r| chunk.segs(r).iter().filter(|s| s.kind == SegKind::Out).count()).sum();
    let parents: usize = chunk.rows.iter().map(|r| usize::from(r.parent_count)).sum();
    assert_eq!(outs, parents);
    let pos = |o: &str| chunk.rows.iter().position(|r| r.id == id(o)).unwrap();
    assert!(pos(&merge) < pos(&feature));
    // The root ends every lane: nothing passes below it.
    let root = chunk.rows.last().unwrap();
    assert_eq!(root.parent_count, 0);
    assert!(chunk.segs(root).iter().all(|s| s.kind == SegKind::In));
    // Laying out from a stale position does nothing.
    assert!(walk.next_chunk(0).unwrap().0.is_none());
}

#[tokio::test]
async fn graph_chunks_carry_lanes_across() {
    let f = Fixture::new().await;
    // 700 commits on main with a 3-commit branch off commit 300.
    let mut script = String::new();
    for i in 1..=700 {
        script.push_str(&format!("commit refs/heads/main\nmark :{i}\ncommitter T <t@e> {} +0000\ndata <<E\nc{i}\nE\n", 1_700_000_000 + i));
        if i > 1 {
            script.push_str(&format!("from :{}\n", i - 1));
        }
        script.push('\n');
    }
    for j in 1..=3 {
        let from = if j == 1 { 300 } else { 1000 + j - 1 };
        script.push_str(&format!(
            "commit refs/heads/side\nmark :{}\ncommitter T <t@e> {} +0000\ndata <<E\ns{j}\nE\nfrom :{from}\n\n",
            1000 + j,
            1_700_000_300 + j
        ));
    }
    f.git_stdin(&["fast-import", "--quiet"], script.as_bytes()).await;
    let main = f.git(&["rev-parse", "main"]).await;
    let side = f.git(&["rev-parse", "side"]).await;
    let walk = GraphWalk::start(&f.paths, vec![id(&main), id(&side)], Default::default()).unwrap();
    let (a, done) = walk.next_chunk(0).unwrap();
    let a = a.unwrap();
    assert_eq!(a.rows.len(), gh_rustop_git::graph::GRAPH_CHUNK);
    assert!(!done);
    let (b, done) = walk.next_chunk(a.rows.len()).unwrap();
    let b = b.unwrap();
    assert!(done);
    assert_eq!(a.rows.len() + b.rows.len(), 703);
    let outs: usize = [&a, &b].iter().flat_map(|c| c.rows.iter().map(|r| c.segs(r).iter().filter(|s| s.kind == SegKind::Out).count())).sum();
    let parents: usize = [&a, &b].iter().flat_map(|c| c.rows.iter().map(|r| usize::from(r.parent_count))).sum();
    assert_eq!(outs, parents);
    assert_eq!(b.rows.last().map(|r| r.parent_count), Some(0));
    assert!(walk.next_chunk(703).unwrap().0.is_none());
}

// M-30: tags pointing to blobs or trees (e.g. git/git, linux) are skipped
// rather than aborting the entire graph walk.
#[tokio::test]
async fn graph_skips_blob_and_tree_tags() {
    let f = Fixture::new().await;
    f.write("a.txt", "a\n");
    let commit = f.commit_all("initial").await;
    let blob = f.git(&["rev-parse", "HEAD:a.txt"]).await;
    let tree = f.git(&["rev-parse", "HEAD^{tree}"]).await;
    f.git(&["tag", "blob-tag", blob.trim()]).await;
    f.git(&["tag", "tree-tag", tree.trim()]).await;
    f.git(&["tag", "-a", "-m", "annotated blob", "ann-blob", blob.trim()]).await;

    let labels = gh_rustop_git::refs::ref_labels(&f.paths).unwrap();
    assert!(!labels.by_commit.contains_key(&id(&blob)), "blob tag should be skipped in ref_labels");
    assert!(!labels.by_commit.contains_key(&id(&tree)), "tree tag should be skipped in ref_labels");
    assert!(labels.by_commit.contains_key(&id(&commit)));

    let walk = GraphWalk::start(&f.paths, vec![id(&commit), id(&blob), id(&tree)], Default::default()).unwrap();
    let (chunk, done) = walk.next_chunk(0).unwrap();
    assert!(done);
    assert!(walk.error().is_none());
    assert_eq!(chunk.unwrap().rows.len(), 1);
}
