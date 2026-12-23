//! History pages with gix (§5.7).
//!
//! A walker thread owns the gix revision walk and appends commit ids to a
//! shared list on demand. Pages of 500 compact rows are built from those ids
//! and can be dropped and rebuilt at any time without walking again.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::errors::GitError;
use crate::repo::RepoPaths;
use crate::runner::GitRunner;

pub const PAGE_SIZE: usize = 500;

/// How many commits [`HistoryWalk::walk_all`] asks the walker for at a time,
/// so page and search requests queued behind it wait for one chunk at most
/// (R-140).
pub const WALK_CHUNK: usize = 2_000;

#[derive(Debug, Clone, Copy)]
pub struct CommitRow {
    pub id: ObjectId,
    pub author: u32,
    pub time: i64,
    pub summary_start: u32,
    pub summary_end: u32,
    pub parent_count: u8,
    /// See [`is_signed`].
    pub signed: bool,
}

#[derive(Debug)]
pub struct HistoryPage {
    pub index: usize,
    pub rows: Vec<CommitRow>,
    arena: String,
}

impl HistoryPage {
    pub fn summary(&self, row: &CommitRow) -> &str {
        &self.arena[row.summary_start as usize..row.summary_end as usize]
    }
    pub fn approx_bytes(&self) -> usize {
        self.rows.len() * std::mem::size_of::<CommitRow>() + self.arena.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Author {
    pub name: String,
    pub email: String,
}

/// Interned authors, shared by every page of one repo.
#[derive(Debug, Default)]
pub struct AuthorTable {
    list: Vec<Arc<Author>>,
    map: HashMap<(String, String), u32>,
}

impl AuthorTable {
    pub fn intern(&mut self, name: &str, email: &str) -> u32 {
        if let Some(i) = self.map.get(&(name.to_string(), email.to_string())) {
            return *i;
        }
        let i = self.list.len() as u32;
        self.list.push(Arc::new(Author { name: name.into(), email: email.into() }));
        self.map.insert((name.into(), email.into()), i);
        i
    }
    pub fn get(&self, i: u32) -> Option<Arc<Author>> {
        self.list.get(i as usize).cloned()
    }
    pub fn len(&self) -> usize {
        self.list.len()
    }
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryOrder {
    Topological,
    CommitDate,
}

enum WalkRequest {
    /// Walk until at least this many ids are known (or the walk ends).
    Ensure(usize, mpsc::Sender<()>),
}

/// The walk of one branch's history. Cheap to share between threads.
pub struct HistoryWalk {
    paths: RepoPaths,
    ids: Arc<RwLock<Vec<ObjectId>>>,
    done: Arc<AtomicBool>,
    tx: Mutex<Option<mpsc::Sender<WalkRequest>>>,
    pub order: HistoryOrder,
    pub authors: Mutex<AuthorTable>,
    error: Arc<Mutex<Option<String>>>,
}

impl HistoryWalk {
    /// Starts a walk from `tips` (usually HEAD). With a commit-graph the
    /// order is topological, otherwise commit-date order, which streams.
    pub fn start(paths: &RepoPaths, tips: Vec<ObjectId>) -> Result<Arc<Self>, GitError> {
        let order = if paths.has_commit_graph() { HistoryOrder::Topological } else { HistoryOrder::CommitDate };
        Self::start_with_order(paths, tips, order)
    }

    pub fn start_with_order(paths: &RepoPaths, tips: Vec<ObjectId>, order: HistoryOrder) -> Result<Arc<Self>, GitError> {
        let ids = Arc::new(RwLock::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(tips.is_empty()));
        let error = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<WalkRequest>();
        if !tips.is_empty() {
            let paths2 = paths.clone();
            let ids2 = ids.clone();
            let done2 = done.clone();
            let err2 = error.clone();
            std::thread::Builder::new()
                .name("history-walk".into())
                .spawn(move || walker_thread(paths2, tips, order, ids2, done2, err2, rx))
                .map_err(|e| GitError::other(e.to_string()))?;
        }
        Ok(Arc::new(Self { paths: paths.clone(), ids, done, tx: Mutex::new(Some(tx)), order, authors: Mutex::new(AuthorTable::default()), error }))
    }

    /// Number of commits walked so far.
    pub fn known(&self) -> usize {
        self.ids.read().len()
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().clone()
    }

    /// Blocks until at least `n` ids are known or the walk has ended.
    /// Call it from a background thread, never the UI thread.
    pub fn ensure(&self, n: usize) {
        if self.known() >= n || self.is_done() {
            return;
        }
        let (rtx, rrx) = mpsc::channel();
        let sent = self.tx.lock().as_ref().map(|tx| tx.send(WalkRequest::Ensure(n, rtx)).is_ok()).unwrap_or(false);
        if sent {
            let _ = rrx.recv();
        }
    }

    pub fn id_at(&self, i: usize) -> Option<ObjectId> {
        self.ids.read().get(i).copied()
    }

    pub fn ids_range(&self, r: Range<usize>) -> Vec<ObjectId> {
        let ids = self.ids.read();
        let e = r.end.min(ids.len());
        let s = r.start.min(e);
        ids[s..e].to_vec()
    }

    /// Builds page `k` (walking further if needed).
    pub fn page(&self, k: usize) -> Result<HistoryPage, GitError> {
        self.ensure((k + 1) * PAGE_SIZE);
        let ids = self.ids_range(k * PAGE_SIZE..(k + 1) * PAGE_SIZE);
        let repo = self.paths.open_gix()?;
        let mut rows = Vec::with_capacity(ids.len());
        let mut arena = String::with_capacity(ids.len() * 48);
        // R-116: authors are collected locally and interned under one brief
        // lock at the end, so rendering rows (which reads the table) never
        // waits for a whole page of object reads.
        let mut local: Vec<(String, String)> = Vec::new();
        let mut local_idx: HashMap<(String, String), u32> = HashMap::new();
        for id in ids {
            let Ok(c) = repo.find_commit(id) else { continue };
            let (author, time) = match c.author() {
                Ok(a) => {
                    let name_cow = a.name.to_str_lossy();
                    let name = name_cow.trim();
                    let email_cow = a.email.to_str_lossy();
                    let email = email_cow.trim();
                    let time = a.time().map(|t| t.seconds).unwrap_or(0);
                    let idx = if local.len() <= 16 {
                        if let Some(pos) = local.iter().position(|(n, e)| n == name && e == email) {
                            pos as u32
                        } else {
                            let idx = local.len() as u32;
                            local.push((name.to_string(), email.to_string()));
                            if local.len() > 16 {
                                for (i, k) in local.iter().enumerate() {
                                    local_idx.insert(k.clone(), i as u32);
                                }
                            }
                            idx
                        }
                    } else {
                        *local_idx.entry((name.to_string(), email.to_string())).or_insert_with_key(|k| {
                            local.push(k.clone());
                            local.len() as u32 - 1
                        })
                    };
                    (idx, time)
                }
                Err(_) => {
                    let idx = if let Some(pos) = local.iter().position(|(n, e)| n.is_empty() && e.is_empty()) {
                        pos as u32
                    } else {
                        let idx = local.len() as u32;
                        local.push((String::new(), String::new()));
                        if local.len() > 16 {
                            local_idx.insert((String::new(), String::new()), idx);
                        }
                        idx
                    };
                    (idx, 0)
                }
            };
            let s = arena.len() as u32;
            if let Ok(m) = c.message() {
                arena.push_str(&m.summary().to_str_lossy());
            }
            rows.push(CommitRow {
                id,
                author,
                time,
                summary_start: s,
                summary_end: arena.len() as u32,
                parent_count: c.parent_ids().count().min(255) as u8,
                signed: is_signed(&c.data),
            });
        }
        let interned: Vec<u32> = {
            let mut authors = self.authors.lock();
            local.iter().map(|(name, email)| authors.intern(name, email)).collect()
        };
        for row in &mut rows {
            row.author = interned[row.author as usize];
        }
        arena.shrink_to_fit();
        Ok(HistoryPage { index: k, rows, arena })
    }

    /// Walks the whole history (the `End` key, §5.7), [`WALK_CHUNK`] commits
    /// per request so page and search requests interleave with it instead of
    /// waiting for the whole walk (R-140). Stops early once `cancel` is set
    /// (HEAD or the repo changed). Returns whether the walk is complete.
    pub fn walk_all(&self, cancel: &AtomicBool) -> bool {
        while !self.is_done() {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let before = self.known();
            self.ensure(before.saturating_add(WALK_CHUNK));
            if self.known() == before && !self.is_done() {
                // The walker is gone (dropped): nothing more will come.
                return false;
            }
        }
        true
    }

    /// Searches by message, author or SHA prefix page by page, calling
    /// `on_match` with each batch of matches. Stops when `cancel` is set.
    pub fn search(&self, query: &str, cancel: &AtomicBool, mut on_match: impl FnMut(Vec<(usize, ObjectId)>)) -> Result<(), GitError> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Ok(());
        }
        let is_hex = q.len() >= 4 && q.chars().all(|c| c.is_ascii_hexdigit());
        let repo = self.paths.open_gix()?;
        let mut k = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            self.ensure((k + 1) * PAGE_SIZE);
            let ids = self.ids_range(k * PAGE_SIZE..(k + 1) * PAGE_SIZE);
            if ids.is_empty() {
                return Ok(());
            }
            let mut batch = Vec::new();
            for (j, id) in ids.iter().enumerate() {
                if is_hex && id.to_string().starts_with(&q) {
                    batch.push((k * PAGE_SIZE + j, *id));
                    continue;
                }
                let Ok(c) = repo.find_commit(*id) else { continue };
                let msg = c.message_raw_sloppy().to_str_lossy().to_lowercase();
                let hit = msg.contains(&q)
                    || c.author()
                        .map(|a| a.name.to_str_lossy().to_lowercase().contains(&q) || a.email.to_str_lossy().to_lowercase().contains(&q))
                        .unwrap_or(false);
                if hit {
                    batch.push((k * PAGE_SIZE + j, *id));
                }
            }
            if !batch.is_empty() {
                on_match(batch);
            }
            k += 1;
        }
    }
}

impl Drop for HistoryWalk {
    fn drop(&mut self) {
        // Closing the channel ends the walker thread.
        self.tx.lock().take();
    }
}

fn walker_thread(
    paths: RepoPaths,
    tips: Vec<ObjectId>,
    order: HistoryOrder,
    ids: Arc<RwLock<Vec<ObjectId>>>,
    done: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    rx: mpsc::Receiver<WalkRequest>,
) {
    let finish = |msg: Option<String>| {
        if let Some(m) = msg {
            *error.lock() = Some(m);
        }
        done.store(true, Ordering::Release);
    };
    let repo = match paths.open_gix() {
        Ok(r) => r,
        Err(e) => return finish(Some(e.to_string())),
    };
    let sorting = match order {
        HistoryOrder::Topological => gix::revision::walk::Sorting::TopoOrder,
        HistoryOrder::CommitDate => gix::revision::walk::Sorting::ByCommitTime(gix::traverse::commit::simple::CommitTimeOrder::NewestFirst),
    };
    let walk = match repo.rev_walk(tips).sorting(sorting).use_commit_graph(true).all() {
        Ok(w) => w,
        Err(e) => return finish(Some(e.to_string())),
    };
    let mut walk = walk.peekable();
    let mut batch = Vec::with_capacity(PAGE_SIZE);
    while let Ok(WalkRequest::Ensure(n, reply)) = rx.recv() {
        let mut have = ids.read().len();
        while have < n {
            match walk.next() {
                Some(Ok(info)) => {
                    batch.push(info.id);
                    have += 1;
                    if batch.len() >= PAGE_SIZE {
                        ids.write().append(&mut batch);
                    }
                }
                Some(Err(e)) => {
                    ids.write().append(&mut batch);
                    finish(Some(e.to_string()));
                    let _ = reply.send(());
                    return;
                }
                None => {
                    ids.write().append(&mut batch);
                    finish(None);
                    let _ = reply.send(());
                    // Walk is complete (`done == true`), so exit immediately to
                    // free the walker thread and its gix::Repository / pack cache.
                    return;
                }
            }
        }
        ids.write().append(&mut batch);
        let _ = reply.send(());
    }
}

/// Of `targets`, the one furthest from `head` along its first-parent chain.
/// Walks that chain one commit at a time and stops as soon as every target
/// has been seen, so only the needed part of the history is read (R-84).
/// `None` if any target isn't on the chain (within `limit` commits).
pub fn oldest_on_first_parent(paths: &RepoPaths, head: ObjectId, targets: &[ObjectId], limit: usize) -> Result<Option<ObjectId>, GitError> {
    let repo = paths.open_gix()?;
    let mut want: HashSet<ObjectId> = targets.iter().copied().collect();
    if want.is_empty() {
        return Ok(None);
    }
    let mut cur = Some(head);
    let mut steps = 0usize;
    while let Some(id) = cur {
        if want.remove(&id) && want.is_empty() {
            return Ok(Some(id));
        }
        steps += 1;
        if steps >= limit {
            break;
        }
        let c = repo.find_commit(id).map_err(|e| GitError::other(e.to_string()))?;
        cur = c.parent_ids().next().map(|p| p.detach());
    }
    Ok(None)
}

fn resolve_ref(repo: &gix::Repository, name: &str) -> Result<ObjectId, GitError> {
    Ok(repo.find_reference(name).map_err(|e| GitError::other(e.to_string()))?.peel_to_id().map_err(|e| GitError::other(e.to_string()))?.detach())
}

fn merge_base(repo: &gix::Repository, a: ObjectId, b: ObjectId) -> Result<Option<ObjectId>, GitError> {
    Ok(repo.merge_base(a, b).map_err(|e| GitError::other(e.to_string()))?.map(|i| i.detach()))
}

/// Whether `commit` is already on `upstream_ref` (F6: rewriting it needs a
/// force push).
pub fn on_upstream(paths: &RepoPaths, commit: ObjectId, upstream_ref: &str) -> Result<bool, GitError> {
    let repo = paths.open_gix()?;
    let up = resolve_ref(&repo, upstream_ref)?;
    Ok(merge_base(&repo, commit, up)? == Some(commit))
}

/// Whether resetting HEAD to `target` drops a commit that's already on
/// `upstream_ref` (R-83): the merge base of HEAD and the upstream isn't
/// contained in `target`.
pub fn reset_drops_upstream_commits(paths: &RepoPaths, target: ObjectId, upstream_ref: &str) -> Result<bool, GitError> {
    let repo = paths.open_gix()?;
    let up = resolve_ref(&repo, upstream_ref)?;
    let head = repo.head_id().map_err(|e| GitError::other(e.to_string()))?.detach();
    let Some(base) = merge_base(&repo, head, up)? else { return Ok(false) };
    if base == target {
        return Ok(false);
    }
    Ok(merge_base(&repo, base, target)? != Some(base))
}

/// Commits on `head` not on `upstream` (the ↑ marker, F3).
pub fn unpushed(paths: &RepoPaths, head: ObjectId, upstream: Option<ObjectId>) -> Result<HashSet<ObjectId>, GitError> {
    let repo = paths.open_gix()?;
    let mut set = HashSet::new();
    let Some(up) = upstream else { return Ok(set) };
    let walk = repo.rev_walk([head]).with_hidden([up]).all().map_err(|e| GitError::other(e.to_string()))?;
    for i in walk.take(10_000).flatten() {
        set.insert(i.id);
    }
    Ok(set)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    pub name: String,
    pub email: String,
    pub time: i64,
    pub offset: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub id: String,
    pub parents: Vec<String>,
    pub author: Signature,
    pub committer: Signature,
    pub summary: String,
    pub body: String,
    pub message: String,
    /// See [`is_signed`].
    pub signed: bool,
}

/// Whether a raw commit object carries a signature (GPG, SSH or X.509).
/// Says nothing about whether it's valid: see [`check_signature`].
fn is_signed(commit: &[u8]) -> bool {
    let headers = commit.find(b"\n\n").map_or(commit, |end| &commit[..end]);
    // Also `gpgsig-sha256`. A signed tag merged by the commit is in its
    // `mergetag` header, whose further lines all start with a space.
    headers.find(b"\ngpgsig").is_some()
}

/// What Git makes of a commit's signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureStatus {
    Good,
    /// Valid, but the key isn't trusted (GPG) or listed in the allowed
    /// signers file (SSH).
    Untrusted,
    /// Valid, but the signature or its key has expired.
    Expired,
    Revoked,
    Bad,
    /// The key, the allowed signers file or the program to check it with is
    /// missing.
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureCheck {
    pub status: SignatureStatus,
    /// Empty when unknown.
    pub signer: String,
    pub key: String,
}

/// Has Git verify a signed commit, with the user's own GPG or SSH setup.
pub async fn check_signature(runner: &GitRunner, wd: &Path, commit: &str) -> Result<SignatureCheck, GitError> {
    let out = runner.cmd(wd).args(["log", "-1", "--no-show-signature", "--format=%G?%x00%GS%x00%GK", commit, "--"]).run().await?;
    let text = out.stdout_str();
    let mut fields = text.trim_end_matches(['\r', '\n']).split('\0');
    let status = match fields.next().unwrap_or_default() {
        "G" => SignatureStatus::Good,
        "U" => SignatureStatus::Untrusted,
        "X" | "Y" => SignatureStatus::Expired,
        "R" => SignatureStatus::Revoked,
        "B" => SignatureStatus::Bad,
        // E, or N for an SSH signature without an allowed signers file.
        _ => SignatureStatus::Unchecked,
    };
    let mut field = || fields.next().unwrap_or_default().trim().to_string();
    Ok(SignatureCheck { status, signer: field(), key: field() })
}

pub fn commit_info(paths: &RepoPaths, id: &str) -> Result<CommitInfo, GitError> {
    let repo = paths.open_gix()?;
    let oid = repo.rev_parse_single(id).map_err(|e| GitError::other(e.to_string()))?.detach();
    commit_info_of(&repo, oid)
}

pub fn commit_info_of(repo: &gix::Repository, oid: ObjectId) -> Result<CommitInfo, GitError> {
    let c = repo.find_commit(oid).map_err(|e| GitError::other(e.to_string()))?;
    let sig = |s: Option<gix::actor::SignatureRef<'_>>| match s {
        Some(s) => {
            let t = s.time().ok();
            Signature {
                name: s.name.to_str_lossy().trim().to_string(),
                email: s.email.to_str_lossy().trim().to_string(),
                time: t.map(|t| t.seconds).unwrap_or(0),
                offset: t.map(|t| t.offset).unwrap_or(0),
            }
        }
        None => Signature { name: String::new(), email: String::new(), time: 0, offset: 0 },
    };
    let message = c.message_raw_sloppy().to_str_lossy().into_owned();
    let (summary, body) = split_message(&message);
    Ok(CommitInfo {
        id: oid.to_string(),
        parents: c.parent_ids().map(|p| p.detach().to_string()).collect(),
        author: sig(c.author().ok()),
        committer: sig(c.committer().ok()),
        summary,
        body,
        message,
        signed: is_signed(&c.data),
    })
}

/// Splits a commit message into summary and body.
pub fn split_message(message: &str) -> (String, String) {
    let mut lines = message.lines();
    let mut summary = String::new();
    for l in lines.by_ref() {
        if l.trim().is_empty() {
            if summary.is_empty() {
                continue;
            }
            break;
        }
        if !summary.is_empty() {
            summary.push(' ');
        }
        summary.push_str(l.trim());
    }
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
    (summary, body)
}

/// Every commit on `branch` that isn't on `base`, newest first (compare view).
pub fn commits_between(paths: &RepoPaths, tip: ObjectId, hidden: ObjectId, limit: usize) -> Result<Vec<ObjectId>, GitError> {
    let repo = paths.open_gix()?;
    let walk = repo
        .rev_walk([tip])
        .with_hidden([hidden])
        .sorting(gix::revision::walk::Sorting::ByCommitTime(gix::traverse::commit::simple::CommitTimeOrder::NewestFirst))
        .all()
        .map_err(|e| GitError::other(e.to_string()))?;
    Ok(walk.take(limit).filter_map(|i| i.ok().map(|i| i.id)).collect())
}

/// Contributors seen in the most recent commits (co-author picker, F2).
pub fn recent_authors(paths: &RepoPaths, tip: ObjectId, scan: usize) -> Result<Vec<Author>, GitError> {
    let repo = paths.open_gix()?;
    let walk = repo.rev_walk([tip]).all().map_err(|e| GitError::other(e.to_string()))?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for info in walk.take(scan) {
        let Ok(info) = info else { continue };
        let Ok(c) = repo.find_commit(info.id) else { continue };
        if let Ok(a) = c.author() {
            let email = a.email.to_str_lossy().trim().to_lowercase();
            if seen.insert(email.clone()) {
                out.push(Author { name: a.name.to_str_lossy().trim().to_string(), email });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join(".no-global"))
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A repo with `n` linear commits; returns its paths and the commit ids,
    /// oldest first.
    fn linear_repo(dir: &std::path::Path, n: usize) -> (RepoPaths, Vec<ObjectId>) {
        git(dir, &["init", "-q", "-b", "main"]);
        let mut ids = Vec::new();
        for i in 0..n {
            git(dir, &["commit", "-q", "--allow-empty", "-m", &format!("c{i}")]);
            ids.push(ObjectId::from_hex(git(dir, &["rev-parse", "HEAD"]).as_bytes()).unwrap());
        }
        (crate::repo::open(dir).unwrap(), ids)
    }

    // R-84: the oldest target is found without walking past it, and a
    // target that isn't on the chain gives None.
    #[test]
    fn oldest_on_first_parent_stops_early() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, ids) = linear_repo(dir.path(), 6);
        let head = *ids.last().unwrap();
        assert_eq!(oldest_on_first_parent(&paths, head, &[ids[4], ids[2]], usize::MAX).unwrap(), Some(ids[2]));
        assert_eq!(oldest_on_first_parent(&paths, head, &[head], usize::MAX).unwrap(), Some(head));
        // The limit bounds the walk: ids[0] is 6 steps away.
        assert_eq!(oldest_on_first_parent(&paths, head, &[ids[0]], 3).unwrap(), None);
        let missing = ObjectId::from_hex(b"0123456789012345678901234567890123456789").unwrap();
        assert_eq!(oldest_on_first_parent(&paths, head, &[ids[3], missing], usize::MAX).unwrap(), None);
    }

    // R-83 / F6: which commits count as pushed.
    #[test]
    fn pushed_checks() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, ids) = linear_repo(dir.path(), 5);
        // The upstream has the first three commits.
        git(dir.path(), &["update-ref", "refs/remotes/origin/main", &ids[2].to_string()]);
        let up = "refs/remotes/origin/main";
        assert!(on_upstream(&paths, ids[1], up).unwrap());
        assert!(on_upstream(&paths, ids[2], up).unwrap());
        assert!(!on_upstream(&paths, ids[3], up).unwrap());
        // Resetting to ids[2] or later drops only unpushed commits.
        assert!(!reset_drops_upstream_commits(&paths, ids[2], up).unwrap());
        assert!(!reset_drops_upstream_commits(&paths, ids[3], up).unwrap());
        // Resetting to ids[1] drops ids[2], which is pushed.
        assert!(reset_drops_upstream_commits(&paths, ids[1], up).unwrap());
    }

    // R-140 / R-116: walk_all runs in chunks (so other requests interleave),
    // honours cancel, and pages intern authors correctly.
    #[test]
    fn walk_all_is_chunked_and_cancellable() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, ids) = linear_repo(dir.path(), 5);
        let head = *ids.last().unwrap();
        let walk = HistoryWalk::start_with_order(&paths, vec![head], HistoryOrder::CommitDate).unwrap();
        let cancel = AtomicBool::new(true);
        assert!(!walk.walk_all(&cancel), "a cancelled walk stops before walking");
        cancel.store(false, Ordering::Relaxed);
        assert!(walk.walk_all(&cancel));
        assert!(walk.is_done());
        assert_eq!(walk.known(), 5);
        let page = walk.page(0).unwrap();
        assert_eq!(page.rows.len(), 5);
        let authors = walk.authors.lock();
        assert_eq!(authors.len(), 1);
        assert!(page.rows.iter().all(|r| authors.get(r.author).is_some_and(|a| a.name == "T")));
    }

    #[test]
    fn splits_messages() {
        assert_eq!(split_message("fix\n\nbody\nmore\n"), ("fix".into(), "body\nmore".into()));
        assert_eq!(split_message("\n\nsummary"), ("summary".into(), String::new()));
        assert_eq!(split_message("#123 fix"), ("#123 fix".into(), String::new()));
    }
}
