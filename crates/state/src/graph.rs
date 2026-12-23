//! The Graph panel: every branch, remote branch and tag in one lane graph,
//! laid out in chunks as the user scrolls.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gh_rustop_git::ObjectId;
use gh_rustop_git::errors::GitError;
use gh_rustop_git::graph::{GRAPH_CHUNK, GraphWalk, branch_colors};
use gh_rustop_git::refs::{self, Branch, RefLabel, RefLabelKind};

use crate::controller::{Engine, Msg};
use crate::model::*;

/// Rows laid out past the anchor of a rebuild: more than fit on a screen.
const PAST_ANCHOR: usize = 200;
/// How many rows more than before a rebuild lays out looking for its anchor,
/// which moves down as commits arrive and may be gone.
const ANCHOR_LIMIT: usize = 10 * GRAPH_CHUNK;

/// Whether the graph walks from (and shows badges for) this ref. `keep`
/// (Current only) lists the branch names to include instead of the options.
fn wanted(l: &RefLabel, o: GraphOptions, keep: Option<&[String]>) -> bool {
    match keep {
        Some(k) => l.kind != RefLabelKind::Tag && k.contains(&l.name),
        None => match l.kind {
            RefLabelKind::Local => true,
            RefLabelKind::Remote => o.remotes,
            RefLabelKind::Tag => o.tags,
        },
    }
}

/// Keeps only the labels included by `options` and `keep` (used both when
/// building a graph and when checking whether a refs refresh made it stale).
pub(crate) fn filter_labels(labels: &refs::RefLabels, options: GraphOptions, keep: Option<&[String]>) -> refs::RefLabels {
    let mut out = labels.clone();
    out.by_commit.retain(|_, ls| {
        ls.retain(|l| wanted(l, options, keep));
        !ls.is_empty()
    });
    out
}

impl RepoState {
    /// Branch names (local and remote) walked in Graph's Current-only mode:
    /// HEAD's branch and its upstream, plus the default branch locally and
    /// on the remote.
    pub fn graph_current_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(b) = self.current_branch_info() {
            names.push(b.name.clone());
            names.extend(b.upstream_short());
        }
        if let Some(d) = self.default_branch.clone() {
            for b in self.branches.iter().filter(|b| b.name == d || b.upstream_short().as_deref() == Some(d.as_str())) {
                names.push(b.name.clone());
                names.extend(b.upstream_short());
            }
            names.push(d);
        }
        names
    }

    /// Marks the graph stale when `labels` or the default branch differ from
    /// what it was built from. Labels are compared as the graph's own options
    /// filter them (M-32), so an active filter (e.g. tags/remotes off or
    /// Current only) doesn't trigger a rebuild on every refresh.
    pub(crate) fn check_graph_refs(&mut self, labels: &refs::RefLabels, head_changed: bool) {
        let Some(options) = self.graph.as_ref().map(|g| g.options) else { return };
        let keep = options.current_only.then(|| self.graph_current_names());
        let filtered = filter_labels(labels, options, keep.as_deref());
        if let Some(g) = self.graph.as_mut() {
            g.stale |= head_changed || *g.labels != filtered || g.default_branch != self.default_branch;
        }
    }

    fn head_id(&self) -> Option<ObjectId> {
        self.head.as_ref().and_then(|h| h.oid()).and_then(|o| ObjectId::from_hex(o.as_bytes()).ok())
    }

    /// Whether a local branch is included in the current Graph scope.
    pub fn graph_includes_local(&self, b: &Branch) -> bool {
        if b.is_remote {
            return false;
        }
        if !self.graph_options.current_only {
            return true;
        }
        self.current_branch() == Some(b.name.as_str())
            || self.default_branch.as_deref() == Some(b.name.as_str())
            || (self.default_branch.is_some() && b.upstream_short().as_deref() == self.default_branch.as_deref())
    }
}

impl Engine {
    /// Builds the graph when there is none, or rebuilds one whose refs or
    /// options changed. A stale graph stays on screen until the new one's
    /// rows are ready, down to `anchor` if given.
    pub fn load_graph(&mut self, anchor: Option<ObjectId>) {
        let Some(r) = self.repo() else { return };
        if r.format_problem.is_some() || r.graph.as_ref().is_some_and(|g| !g.stale && g.options == r.graph_options) {
            return;
        }
        if r.graph.is_none() && r.graph_error.is_some() {
            return;
        }
        if r.graph_build.is_some() {
            return;
        }
        let id = r.id;
        let paths = r.paths.clone();
        let options = r.graph_options;
        let head = r.head_id();
        let keep = options.current_only.then(|| r.graph_current_names());
        let default_branch = r.default_branch.clone();
        let limit = r.graph.as_ref().map_or(0, |g| g.rows) + ANCHOR_LIMIT;
        let fetch_prs = r.is_github && r.prs.fetched_at.is_none() && !r.prs.loading;
        let generation = self.id();
        if let Some(r) = self.repo_mut() {
            r.graph_build = Some(GraphBuild { generation, refs: None });
        }
        self.spawn_blocking(
            move || -> Result<_, GitError> {
                let raw = refs::ref_labels(&paths)?;
                let labels = filter_labels(&raw, options, keep.as_deref());
                let mut tips: Vec<ObjectId> = head.into_iter().collect();
                tips.extend(labels.by_commit.keys().copied());
                let walk = GraphWalk::start(&paths, tips, branch_colors(&labels, default_branch.as_deref()))?;
                let mut g = GraphState {
                    walk,
                    generation,
                    options,
                    chunks: Arc::default(),
                    rows: 0,
                    lanes: 0,
                    loading: false,
                    done: false,
                    stale: false,
                    labels: Arc::new(labels),
                    default_branch,
                    search: None,
                };
                let mut wanted = if anchor.is_some() { limit } else { 1 };
                while !g.done && g.rows < wanted {
                    let (chunk, done) = g.walk.next_chunk(g.rows)?;
                    g.add_chunk(chunk, done);
                    if let Some(at) = anchor.and_then(|a| g.chunks.last()?.rows.iter().position(|r| r.id == a)) {
                        wanted = wanted.min(g.chunks.last().map_or(0, |c| c.start) + at + PAST_ANCHOR);
                    }
                }
                Ok(g)
            },
            move |e, res| {
                let Some(r) = e.repo_mut_if(id) else { return };
                let Some(build) = r.graph_build.take_if(|b| b.generation == generation) else { return };
                match res {
                    Ok(g) => {
                        r.graph_error = None;
                        let query = r.graph.replace(g).and_then(|old| old.search).map(|s| s.query);
                        if let Some(labels) = build.refs {
                            r.check_graph_refs(&labels, r.head_id() != head);
                        }
                        e.search_graph(query.unwrap_or_default());
                    }
                    Err(err) => {
                        // Keep a stale graph rather than retrying on every frame.
                        if let Some(g) = r.graph.as_mut() {
                            g.stale = false;
                            g.options = options;
                        } else {
                            r.graph_error = Some(err.message.clone());
                        }
                        tracing::warn!(error = %err.message, "graph failed");
                    }
                }
            },
        );
        if fetch_prs {
            self.refresh_pull_requests(false);
        }
    }

    /// Lays out the next chunk of rows (scrolling near the end, or jumping
    /// to a ref further down).
    pub fn load_graph_more(&mut self) {
        let Some(r) = self.repo_mut() else { return };
        let id = r.id;
        let Some(g) = r.graph.as_mut() else { return };
        if g.loading || g.done {
            return;
        }
        g.loading = true;
        let (walk, start, generation) = (g.walk.clone(), g.rows, g.generation);
        self.spawn_blocking(
            move || walk.next_chunk(start),
            move |e, res| {
                let Some(g) = e.repo_mut_if(id).and_then(|r| r.graph.as_mut()).filter(|g| g.generation == generation) else { return };
                g.loading = false;
                match res {
                    Ok((chunk, done)) => g.add_chunk(chunk, done),
                    Err(err) => {
                        g.done = true;
                        tracing::warn!(error = %err.message, "graph chunk failed");
                    }
                }
            },
        );
    }

    pub fn set_graph_options(&mut self, o: GraphOptions) {
        if let Some(r) = self.repo_mut() {
            r.graph_options = o;
            r.graph_error = None;
        }
        self.load_graph(None);
    }

    /// Finds the commits matching `query` in the whole graph, laid out or
    /// not. An empty query ends the search.
    pub fn search_graph(&mut self, query: String) {
        self.cancel_graph_search();
        let Some(r) = self.repo_mut() else { return };
        let id = r.id;
        let Some(g) = r.graph.as_mut() else { return };
        let query = query.trim().to_string();
        if query.is_empty() {
            g.search = None;
            return;
        }
        g.search = Some(SearchState { query: query.clone(), results: SearchResults::default(), done: false });
        let walk = g.walk.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.graph_search_cancel = Some(cancel.clone());
        let (tx, this) = (self.tx.clone(), cancel.clone());
        self.spawn_blocking(
            move || {
                walk.search(&query, &cancel, |batch| {
                    let cancel = cancel.clone();
                    let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                        if let Some(s) = e.graph_search(id, &cancel) {
                            s.results.extend(batch);
                        }
                    })));
                })
            },
            move |e, res| {
                if let Some(s) = e.graph_search(id, &this) {
                    s.done = true;
                }
                if let Err(err) = res {
                    tracing::warn!(error = %err.message, "graph search failed");
                }
            },
        );
    }

    pub fn cancel_graph_search(&mut self) {
        if let Some(c) = self.graph_search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }

    /// The graph search `cancel` belongs to, unless another replaced it.
    fn graph_search(&mut self, repo_id: i64, cancel: &Arc<AtomicBool>) -> Option<&mut SearchState> {
        self.graph_search_cancel.as_ref().filter(|c| Arc::ptr_eq(c, cancel))?;
        self.repo_mut_if(repo_id)?.graph.as_mut()?.search.as_mut()
    }
}
