//! The Graph panel: every branch, remote branch and tag in one lane graph,
//! laid out in chunks as the user scrolls.

use std::sync::Arc;

use gh_rustop_git::ObjectId;
use gh_rustop_git::errors::GitError;
use gh_rustop_git::graph::GraphWalk;
use gh_rustop_git::refs::{self, Branch, RefLabel, RefLabelKind};

use crate::controller::Engine;
use crate::model::*;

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
    /// first rows are ready.
    pub fn load_graph(&mut self) {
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
        let head = r.head.as_ref().and_then(|h| h.oid()).and_then(|o| ObjectId::from_hex(o.as_bytes()).ok());
        let keep = options.current_only.then(|| r.graph_current_names());
        let fetch_prs = r.is_github && r.prs.fetched_at.is_none() && !r.prs.loading;
        let generation = self.id();
        if let Some(r) = self.repo_mut() {
            r.graph_build = Some(generation);
        }
        self.spawn_blocking(
            move || -> Result<_, GitError> {
                let raw = refs::ref_labels(&paths)?;
                let labels = filter_labels(&raw, options, keep.as_deref());
                let mut tips: Vec<ObjectId> = head.into_iter().collect();
                tips.extend(labels.by_commit.keys().copied());
                let walk = GraphWalk::start(&paths, tips)?;
                let (first, done) = walk.next_chunk(0)?;
                Ok((walk, labels, first, done))
            },
            move |e, res| {
                let Some(r) = e.repo_mut_if(id).filter(|r| r.graph_build == Some(generation)) else { return };
                r.graph_build = None;
                match res {
                    Ok((walk, labels, first, done)) => {
                        let (rows, lanes) = first.as_ref().map(|c| (c.rows.len(), c.lanes)).unwrap_or((0, 0));
                        r.graph_error = None;
                        r.graph = Some(GraphState {
                            walk,
                            generation,
                            options,
                            chunks: Arc::new(first.into_iter().map(Arc::new).collect()),
                            rows,
                            lanes,
                            loading: false,
                            done,
                            stale: false,
                            labels: Arc::new(labels),
                        });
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
                    Ok((chunk, done)) => {
                        g.done |= done;
                        if let Some(c) = chunk.filter(|c| c.start == g.rows) {
                            g.rows += c.rows.len();
                            g.lanes = g.lanes.max(c.lanes);
                            Arc::make_mut(&mut g.chunks).push(Arc::new(c));
                        }
                    }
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
        self.load_graph();
    }
}
