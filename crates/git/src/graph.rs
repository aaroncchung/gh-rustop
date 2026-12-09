//! The commit graph behind the Graph panel: every ref's history in one
//! walk, laid out in lanes row by row as the walk streams (§5.7), so only
//! the commits scrolled to so far cost memory.
//!
//! Each row stores the commit's lane and the lane segments crossing it,
//! which is all the UI needs to paint that row on its own.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use gix::ObjectId;
use gix::bstr::ByteSlice;
use parking_lot::Mutex;

use crate::errors::GitError;
use crate::history::{Author, HistoryOrder, HistoryWalk};
use crate::repo::RepoPaths;

/// Rows laid out per [`GraphWalk::next_chunk`] call.
pub const GRAPH_CHUNK: usize = 500;
/// Lane colours cycle through this many palette entries.
pub const LANE_COLORS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegKind {
    /// A lane passing the row from top to bottom.
    Through,
    /// A lane from the top that ends at this row's commit.
    In,
    /// From this row's commit down to a lane (the edge to a parent).
    Out,
}

/// One lane segment within a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seg {
    pub lane: u16,
    pub kind: SegKind,
    pub color: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct GraphRow {
    pub id: ObjectId,
    /// The commit's lane.
    pub col: u16,
    pub color: u8,
    pub parent_count: u8,
    pub author: u32,
    pub time: i64,
    summary: (u32, u32),
    segs: (u32, u32),
}

/// A run of consecutive rows. Never changes once built, so snapshots share it.
#[derive(Debug)]
pub struct GraphChunk {
    /// Index of the first row in the whole graph.
    pub start: usize,
    pub rows: Vec<GraphRow>,
    segs: Vec<Seg>,
    arena: String,
    /// The most lanes any row of this chunk uses.
    pub lanes: u16,
}

impl GraphChunk {
    pub fn summary(&self, row: &GraphRow) -> &str {
        &self.arena[row.summary.0 as usize..row.summary.1 as usize]
    }
    pub fn segs(&self, row: &GraphRow) -> &[Seg] {
        &self.segs[row.segs.0 as usize..row.segs.1 as usize]
    }
}

/// The lane assignment carried from one row to the next.
#[derive(Debug, Default)]
pub struct Lanes {
    /// The commit each lane is heading for, and its colour.
    slots: Vec<Option<(ObjectId, u8)>>,
    next_color: u8,
    placed: HashSet<ObjectId>,
}

impl Lanes {
    fn new_color(&mut self) -> u8 {
        let c = self.next_color;
        self.next_color = (c + 1) % LANE_COLORS;
        c
    }

    fn free_slot(&mut self) -> usize {
        match self.slots.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        }
    }

    fn slot_of(&self, id: &ObjectId) -> Option<usize> {
        self.slots.iter().position(|s| s.is_some_and(|(o, _)| o == *id))
    }

    /// Places the next commit (children always come first), appending the
    /// row's segments to `segs`. Returns the commit's lane and colour.
    pub fn place(&mut self, id: ObjectId, parents: &[ObjectId], segs: &mut Vec<Seg>) -> (u16, u8) {
        let mine = self.slot_of(&id);
        for (i, s) in self.slots.iter().enumerate() {
            if let Some((o, c)) = s {
                segs.push(Seg { lane: i as u16, kind: if *o == id { SegKind::In } else { SegKind::Through }, color: *c });
            }
        }
        let (col, color) = match mine {
            Some(i) => (i, self.slots[i].map(|s| s.1).unwrap_or(0)),
            None => (self.free_slot(), self.new_color()),
        };
        // Every lane heading here ends here.
        for s in &mut self.slots {
            if s.is_some_and(|(o, _)| o == id) {
                *s = None;
            }
        }
        self.placed.insert(id);
        for (n, p) in parents.iter().enumerate() {
            // A parent placed before one of its children (clock skew
            // beyond the lookahead): the edge is left out rather than
            // opening a lane that would never end.
            if self.placed.contains(p) {
                continue;
            }
            let (lane, c) = match self.slot_of(p) {
                Some(j) => (j, self.slots[j].map(|s| s.1).unwrap_or(0)),
                None => {
                    let lane = if n == 0 && self.slots[col].is_none() { col } else { self.free_slot() };
                    let c = if n == 0 { color } else { self.new_color() };
                    self.slots[lane] = Some((*p, c));
                    (lane, c)
                }
            };
            segs.push(Seg { lane: lane as u16, kind: SegKind::Out, color: c });
        }
        while matches!(self.slots.last(), Some(None)) {
            self.slots.pop();
        }
        (col as u16, color)
    }
}

/// Commits read ahead of the layout. In commit-date order (no
/// commit-graph) commits with equal timestamps can come parent first; a
/// commit is only placed once none of the commits read ahead is its child.
const LOOKAHEAD: usize = 256;

/// A commit read from the walk but not placed yet.
struct Pending {
    id: ObjectId,
    parents: Vec<ObjectId>,
    author: (String, String),
    time: i64,
    summary: String,
}

#[derive(Default)]
struct Layout {
    lanes: Lanes,
    /// Rows laid out so far.
    rows: usize,
    /// Walk entries read so far (placed or pending).
    read: usize,
    pending: VecDeque<Pending>,
    /// For each commit, how many pending commits have it as a parent.
    waiting_children: HashMap<ObjectId, u32>,
}

impl Layout {
    fn push(&mut self, p: Pending) {
        for parent in &p.parents {
            *self.waiting_children.entry(*parent).or_default() += 1;
        }
        self.pending.push_back(p);
    }

    /// The first pending commit none of whose children are still pending.
    fn pop_ready(&mut self) -> Option<Pending> {
        let k = self.pending.iter().position(|p| !self.waiting_children.contains_key(&p.id))?;
        let p = self.pending.remove(k)?;
        for parent in &p.parents {
            if let Some(n) = self.waiting_children.get_mut(parent) {
                *n -= 1;
                if *n == 0 {
                    self.waiting_children.remove(parent);
                }
            }
        }
        Some(p)
    }
}

fn read_commit(repo: &gix::Repository, id: ObjectId) -> Pending {
    let mut p = Pending { id, parents: Vec::new(), author: (String::new(), String::new()), time: 0, summary: String::new() };
    if let Ok(c) = repo.find_commit(id) {
        p.parents.extend(c.parent_ids().map(|x| x.detach()));
        if let Ok(a) = c.author() {
            p.author = (a.name.to_str_lossy().trim().to_string(), a.email.to_str_lossy().trim().to_string());
            p.time = a.time().map(|t| t.seconds).unwrap_or(0);
        }
        p.summary = c.message().map(|m| m.summary().to_str_lossy().into_owned()).unwrap_or_default();
    }
    p
}

/// The walk and layout for one graph. Cheap to share between threads; one
/// caller lays out a chunk at a time.
pub struct GraphWalk {
    paths: RepoPaths,
    walk: Arc<HistoryWalk>,
    layout: Mutex<Layout>,
}

impl GraphWalk {
    /// Starts a walk from `tips` (duplicates and non-commit objects are
    /// ignored). With a commit-graph the order is topological, otherwise
    /// commit-date order.
    pub fn start(paths: &RepoPaths, mut tips: Vec<ObjectId>) -> Result<Arc<Self>, GitError> {
        let repo = paths.open_gix()?;
        let mut seen = HashSet::new();
        tips.retain(|t| seen.insert(*t) && repo.find_commit(*t).is_ok());
        let walk = HistoryWalk::start(paths, tips)?;
        Ok(Arc::new(Self { paths: paths.clone(), walk, layout: Mutex::new(Layout::default()) }))
    }

    pub fn order(&self) -> HistoryOrder {
        self.walk.order
    }

    pub fn error(&self) -> Option<String> {
        self.walk.error()
    }

    pub fn author(&self, i: u32) -> Option<Arc<Author>> {
        self.walk.authors.lock().get(i)
    }

    /// Lays out the rows from `start`, up to [`GRAPH_CHUNK`] of them. Returns
    /// the chunk and whether the graph is complete. The chunk is None when
    /// nothing is left, or when `start` isn't where the layout stands
    /// (another call got there first).
    pub fn next_chunk(&self, start: usize) -> Result<(Option<GraphChunk>, bool), GitError> {
        let mut layout = self.layout.lock();
        let l = &mut *layout;
        if l.rows != start {
            return Ok((None, false));
        }
        self.walk.ensure(l.read + GRAPH_CHUNK + LOOKAHEAD);
        let ids = self.walk.ids_range(l.read..l.read + GRAPH_CHUNK + LOOKAHEAD);
        let mut ids = ids.into_iter();
        let repo = self.paths.open_gix()?;
        let mut rows = Vec::with_capacity(GRAPH_CHUNK);
        let mut segs = Vec::new();
        let mut arena = String::with_capacity(GRAPH_CHUNK * 48);
        let mut local: Vec<(String, String)> = Vec::new();
        let mut local_idx: HashMap<(String, String), u32> = HashMap::new();
        let mut lanes = 0u16;
        while rows.len() < GRAPH_CHUNK {
            while l.pending.len() <= LOOKAHEAD {
                let Some(id) = ids.next() else { break };
                l.read += 1;
                l.push(read_commit(&repo, id));
            }
            let Some(c) = l.pop_ready() else { break };
            let author = *local_idx.entry(c.author).or_insert_with_key(|k| {
                local.push(k.clone());
                local.len() as u32 - 1
            });
            let s0 = segs.len() as u32;
            let (col, color) = l.lanes.place(c.id, &c.parents, &mut segs);
            let width = segs[s0 as usize..].iter().map(|s| s.lane).chain([col]).max().unwrap_or(0) + 1;
            lanes = lanes.max(width);
            let a0 = arena.len() as u32;
            arena.push_str(&c.summary);
            rows.push(GraphRow {
                id: c.id,
                col,
                color,
                parent_count: c.parents.len().min(255) as u8,
                author,
                time: c.time,
                summary: (a0, arena.len() as u32),
                segs: (s0, segs.len() as u32),
            });
        }
        let done = self.walk.is_done() && l.read >= self.walk.known() && l.pending.is_empty();
        if rows.is_empty() {
            return Ok((None, done));
        }
        let interned: Vec<u32> = {
            let mut authors = self.walk.authors.lock();
            local.iter().map(|(n, e)| authors.intern(n, e)).collect()
        };
        for row in &mut rows {
            row.author = interned[row.author as usize];
        }
        l.rows += rows.len();
        arena.shrink_to_fit();
        segs.shrink_to_fit();
        Ok((Some(GraphChunk { start, rows, segs, arena, lanes }), done))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> ObjectId {
        ObjectId::from_bytes_or_panic(&[n; 20])
    }

    /// Places `(id, parents)` in order; returns each row's (col, segs).
    fn run(commits: &[(u8, &[u8])]) -> Vec<(u16, Vec<Seg>)> {
        let mut l = Lanes::default();
        commits
            .iter()
            .map(|(id, ps)| {
                let parents: Vec<ObjectId> = ps.iter().map(|p| oid(*p)).collect();
                let mut segs = Vec::new();
                let (col, _) = l.place(oid(*id), &parents, &mut segs);
                (col, segs)
            })
            .collect()
    }

    fn kinds(segs: &[Seg]) -> Vec<(u16, SegKind)> {
        segs.iter().map(|s| (s.lane, s.kind)).collect()
    }

    #[test]
    fn linear_history_stays_in_one_lane() {
        let rows = run(&[(3, &[2]), (2, &[1]), (1, &[])]);
        assert_eq!(rows[0], (0, vec![Seg { lane: 0, kind: SegKind::Out, color: 0 }]));
        assert_eq!(kinds(&rows[1].1), vec![(0, SegKind::In), (0, SegKind::Out)]);
        assert_eq!(kinds(&rows[2].1), vec![(0, SegKind::In)]);
        assert!(rows.iter().all(|r| r.0 == 0));
    }

    #[test]
    fn branch_and_merge() {
        // 5 = merge(4, 3); 4 and 3 both come from 2; 2 from 1.
        let rows = run(&[(5, &[4, 3]), (4, &[2]), (3, &[2]), (2, &[1]), (1, &[])]);
        assert_eq!(kinds(&rows[0].1), vec![(0, SegKind::Out), (1, SegKind::Out)]);
        // 4 continues lane 0; lane 1 passes by.
        assert_eq!(rows[1].0, 0);
        assert_eq!(kinds(&rows[1].1), vec![(0, SegKind::In), (1, SegKind::Through), (0, SegKind::Out)]);
        // 3 sits in lane 1 and joins lane 0, which already heads for 2.
        assert_eq!(rows[2].0, 1);
        assert_eq!(kinds(&rows[2].1), vec![(0, SegKind::Through), (1, SegKind::In), (0, SegKind::Out)]);
        assert_eq!(rows[3].0, 0);
        assert_eq!(kinds(&rows[3].1), vec![(0, SegKind::In), (0, SegKind::Out)]);
    }

    #[test]
    fn two_tips_get_two_lanes_and_lanes_are_reused() {
        // Two branch tips 4 and 3 off 2; later an unrelated tip 9 reuses lane 1.
        let rows = run(&[(4, &[2]), (3, &[2]), (2, &[1]), (9, &[1]), (1, &[])]);
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[1].0, 1);
        assert_eq!(kinds(&rows[1].1), vec![(0, SegKind::Through), (0, SegKind::Out)]);
        assert_eq!(rows[3].0, 1);
        assert_eq!(kinds(&rows[3].1), vec![(0, SegKind::Through), (0, SegKind::Out)]);
        assert_eq!(rows[4], (0, vec![Seg { lane: 0, kind: SegKind::In, color: 0 }]));
    }

    #[test]
    fn a_parent_seen_before_its_child_opens_no_lane() {
        // Clock skew in date order: 1 comes before its child 2.
        let rows = run(&[(3, &[1]), (1, &[]), (2, &[1])]);
        assert!(rows[2].1.is_empty());
    }

    #[test]
    fn colours_follow_the_first_parent() {
        let mut l = Lanes::default();
        let mut s = Vec::new();
        let (_, c5) = l.place(oid(5), &[oid(4), oid(3)], &mut s);
        let (_, c4) = l.place(oid(4), &[oid(2)], &mut s);
        let (_, c3) = l.place(oid(3), &[oid(2)], &mut s);
        assert_eq!(c5, c4);
        assert_ne!(c5, c3);
    }
}
