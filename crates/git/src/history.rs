//! History pages with gix (§5.7).
//!
//! A walker thread owns the gix revision walk and appends commit ids to a
//! shared list on demand. Pages of 500 compact rows are built from those ids
//! and can be dropped and rebuilt at any time without walking again.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::errors::GitError;
use crate::repo::RepoPaths;

pub const PAGE_SIZE: usize = 500;

#[derive(Debug, Clone, Copy)]
pub struct CommitRow {
    pub id: ObjectId,
    pub author: u32,
    pub time: i64,
    pub summary_start: u32,
    pub summary_end: u32,
    pub parent_count: u8,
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
        Ok(Arc::new(Self {
            paths: paths.clone(),
            ids,
            done,
            tx: Mutex::new(Some(tx)),
            order,
            authors: Mutex::new(AuthorTable::default()),
            error,
        }))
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
        let mut authors = self.authors.lock();
        for id in ids {
            let Ok(c) = repo.find_commit(id) else { continue };
            let (name, email, time) = match c.author() {
                Ok(a) => (
                    a.name.to_str_lossy().trim().to_string(),
                    a.email.to_str_lossy().trim().to_string(),
                    a.time().map(|t| t.seconds).unwrap_or(0),
                ),
                Err(_) => (String::new(), String::new(), 0),
            };
            let summary = c.message().map(|m| m.summary().to_str_lossy().into_owned()).unwrap_or_default();
            let s = arena.len() as u32;
            arena.push_str(&summary);
            rows.push(CommitRow {
                id,
                author: authors.intern(&name, &email),
                time,
                summary_start: s,
                summary_end: arena.len() as u32,
                parent_count: c.parent_ids().count().min(255) as u8,
            });
        }
        arena.shrink_to_fit();
        Ok(HistoryPage { index: k, rows, arena })
    }

    /// Walks the whole history (the `End` key, §5.7).
    pub fn walk_all(&self) {
        self.ensure(usize::MAX);
    }

    /// Searches by message, author or SHA prefix page by page, calling
    /// `on_match` with each batch of matches. Stops when `cancel` is set.
    pub fn search(
        &self,
        query: &str,
        cancel: &AtomicBool,
        mut on_match: impl FnMut(Vec<(usize, ObjectId)>),
    ) -> Result<(), GitError> {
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
                        .map(|a| {
                            a.name.to_str_lossy().to_lowercase().contains(&q)
                                || a.email.to_str_lossy().to_lowercase().contains(&q)
                        })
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
        HistoryOrder::CommitDate => {
            gix::revision::walk::Sorting::ByCommitTime(gix::traverse::commit::simple::CommitTimeOrder::NewestFirst)
        }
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
                    // Keep answering requests until the walk is dropped.
                    while let Ok(WalkRequest::Ensure(_, r)) = rx.recv() {
                        let _ = r.send(());
                    }
                    return;
                }
            }
        }
        ids.write().append(&mut batch);
        let _ = reply.send(());
    }
}

/// Commits on `head` not on `upstream` (the ↑ marker, F3).
pub fn unpushed(paths: &RepoPaths, head: ObjectId, upstream: Option<ObjectId>) -> Result<HashSet<ObjectId>, GitError> {
    let repo = paths.open_gix()?;
    let mut set = HashSet::new();
    let Some(up) = upstream else { return Ok(set) };
    let walk = repo.rev_walk([head]).with_hidden([up]).all().map_err(|e| GitError::other(e.to_string()))?;
    for info in walk.take(10_000) {
        if let Ok(i) = info {
            set.insert(i.id);
        }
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
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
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

    #[test]
    fn splits_messages() {
        assert_eq!(split_message("fix\n\nbody\nmore\n"), ("fix".into(), "body\nmore".into()));
        assert_eq!(split_message("\n\nsummary"), ("summary".into(), String::new()));
        assert_eq!(split_message("#123 fix"), ("#123 fix".into(), String::new()));
    }
}
