//! The Graph panel: every branch, remote branch and tag as one lane graph,
//! with ref and pull request labels on the rows, the refs on the side, and
//! the selected commit below the graph.

use std::collections::HashMap;

use gh_rustop_state::gh::{CheckState, PullRequest};
use gh_rustop_state::git::ObjectId;
use gh_rustop_state::git::graph::{GraphChunk, LOOKAHEAD, SegKind};
use gh_rustop_state::git::refs::{Branch, RefLabel, RefLabelKind, Tag};
use gh_rustop_state::{Action, AppState, GraphOptions, GraphState, RepoState};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::Input;
use gpui_component::menu::ContextMenuExt;
use gpui_component::resizable::{resizable_panel, v_resizable};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::AppView;
use crate::history::{commit_menu_actions, commit_menu_links};
use crate::keymap::CTX_LIST;
use crate::kit::{self, Ico, Metrics, Palette, icon};
use crate::shell::Panel;
use crate::util;

/// Width of one lane.
const LANE_W: f32 = 12.;
/// Lanes drawn at most; lanes further right are clipped.
const MAX_LANES: u16 = 24;
/// Labels shown on a row before "+N".
const MAX_CHIPS: usize = 3;
/// How far past the rows laid out when a jump started it lays out more
/// looking for the commit before giving up.
const JUMP_LIMIT: usize = 20_000;
/// Below this window width the author column is dropped.
const NARROW_W: f32 = 960.;

fn lane_x(left: Pixels, lane: u16) -> Pixels {
    left + px(LANE_W / 2. + LANE_W * f32::from(lane))
}

/// Paints one row's lane segments and its commit dot. `fill` is the row's
/// background, used inside hollow dots.
fn paint_row(bounds: Bounds<Pixels>, chunk: &GraphChunk, idx: usize, head: bool, fill: Hsla, p: Palette, window: &mut Window) {
    let Some(row) = chunk.rows.get(idx) else { return };
    let color = |c: u8| p.lanes[usize::from(c) % p.lanes.len()];
    let (top, bottom) = (bounds.top(), bounds.bottom());
    let mid = top + bounds.size.height / 2.;
    let left = bounds.left() + px(4.);
    let x_col = lane_x(left, row.col);
    for s in chunk.segs(row) {
        if s.lane >= MAX_LANES || (s.kind != SegKind::Through && row.col >= MAX_LANES) {
            continue;
        }
        let x = lane_x(left, s.lane);
        let (a, b) = match s.kind {
            SegKind::Through => (point(x, top), point(x, bottom)),
            SegKind::In => (point(x, top), point(x_col, mid)),
            SegKind::Out => (point(x_col, mid), point(x, bottom)),
        };
        let mut path = PathBuilder::stroke(px(1.5));
        path.move_to(a);
        if a.x == b.x {
            path.line_to(b);
        } else {
            let ym = (a.y + b.y) / 2.;
            path.cubic_bezier_to(b, point(a.x, ym), point(b.x, ym));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, color(s.color));
        }
    }
    if row.col >= MAX_LANES {
        return;
    }
    let c = color(row.color);
    let dot = |r: f32| Bounds::new(point(x_col - px(r), mid - px(r)), size(px(r * 2.), px(r * 2.)));
    if head {
        // HEAD: a ring with a dot inside.
        window.paint_quad(quad(dot(5.), px(5.), fill, px(2.), c, BorderStyle::Solid));
        window.paint_quad(quad(dot(2.), px(2.), c, px(0.), c, BorderStyle::Solid));
    } else if row.parent_count > 1 {
        window.paint_quad(quad(dot(4.), px(4.), fill, px(2.), c, BorderStyle::Solid));
    } else {
        window.paint_quad(quad(dot(4.), px(4.), c, px(0.), c, BorderStyle::Solid));
    }
}

/// The side list's sections.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sec {
    Local,
    Remote,
    Prs,
    Tags,
}

impl Sec {
    fn title(self) -> &'static str {
        match self {
            Sec::Local => "BRANCHES",
            Sec::Remote => "REMOTE BRANCHES",
            Sec::Prs => "PULL REQUESTS",
            Sec::Tags => "TAGS",
        }
    }
}

enum SideItem<'a> {
    Header(Sec, usize),
    Branch(&'a Branch),
    Pr(&'a PullRequest),
    Tag(&'a Tag),
}

fn show_pr(r: &RepoState, pr: &PullRequest) -> bool {
    let Some(head) = pr.head_oid.as_deref() else { return false };
    if !r.graph_options.current_only {
        return true;
    }
    r.current_branch_info().is_some_and(|b| b.oid == head)
}

/// The sections shown and how many items each has. All sections follow the
/// graph's options so the sidebar only offers refs that are in the graph.
fn sections(r: &RepoState) -> [(Sec, usize); 4] {
    let o = r.graph_options;
    let all = !o.current_only;
    [
        (Sec::Local, r.branches.iter().filter(|b| r.graph_includes_local(b)).count()),
        (Sec::Remote, if all && o.remotes { r.branches.iter().filter(|b| b.is_remote).count() } else { 0 }),
        (Sec::Prs, r.prs.list.iter().filter(|p| show_pr(r, p)).count()),
        (Sec::Tags, if all && o.tags { r.tags.len() } else { 0 }),
    ]
}

fn side_len(r: &RepoState) -> usize {
    sections(r).iter().filter(|(_, n)| *n > 0).map(|(_, n)| n + 1).sum()
}

/// Row `i` of the side list (a header, then its items, per section).
fn side_item(r: &RepoState, mut i: usize) -> Option<SideItem<'_>> {
    for (sec, n) in sections(r).into_iter().filter(|(_, n)| *n > 0) {
        if i == 0 {
            return Some(SideItem::Header(sec, n));
        }
        if i <= n {
            let k = i - 1;
            return match sec {
                Sec::Local => r.branches.iter().filter(|b| r.graph_includes_local(b)).nth(k).map(SideItem::Branch),
                Sec::Remote => r.branches.iter().filter(|b| b.is_remote).nth(k).map(SideItem::Branch),
                Sec::Prs => r.prs.list.iter().filter(|p| show_pr(r, p)).nth(k).map(SideItem::Pr),
                Sec::Tags => r.tags.get(k).map(SideItem::Tag),
            };
        }
        i -= n + 1;
    }
    None
}

/// The row at or after `top` whose commit is in both graphs, else the
/// nearest one before it: its place in `old` and in `new`.
fn same_commit(old: &GraphState, new: &GraphState, top: usize) -> Option<(usize, usize)> {
    let rows: HashMap<ObjectId, usize> = new.chunks.iter().flat_map(|c| c.rows.iter().enumerate().map(|(i, r)| (r.id, c.start + i))).collect();
    (top..old.rows).chain((0..top.min(old.rows)).rev()).find_map(|i| Some((i, *rows.get(&old.row(i)?.1.id)?)))
}

fn parse_oid(s: &str) -> Option<ObjectId> {
    ObjectId::from_hex(s.as_bytes()).ok()
}

/// Checks: colour and icon, when there's a result to show.
fn checks_icon(s: Option<&CheckState>, p: Palette) -> Option<(Ico, Hsla)> {
    match s? {
        CheckState::Success => Some((Ico::Check, p.ok)),
        CheckState::Failure | CheckState::Error => Some((Ico::CircleX, p.bad)),
        CheckState::Pending => Some((Ico::Dash, p.warn)),
        _ => None,
    }
}

fn label_rank(l: &RefLabel, current: Option<&str>) -> u8 {
    match l.kind {
        RefLabelKind::Local if Some(l.name.as_str()) == current => 0,
        RefLabelKind::Local => 1,
        RefLabelKind::Remote => 2,
        RefLabelKind::Tag => 3,
    }
}

fn current_chip(name: String, p: Palette, m: Metrics) -> Div {
    div()
        .flex_initial()
        .min_w_0()
        .max_w(px(160.))
        .h(px(16.))
        .px_1()
        .flex()
        .items_center()
        .rounded(px(3.))
        .bg(p.accent)
        .text_color(p.accent_fg)
        .text_size(m.caption)
        .font_weight(FontWeight::SEMIBOLD)
        .child(div().min_w_0().truncate().child(name))
}

impl AppView {
    // ------------------------------------------------------------ side

    pub fn render_graph_side(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let o = r.graph_options;
        let n = side_len(r);
        let view = cx.entity().downgrade();
        let toggle = |id: &'static str, label: &'static str, on: bool, enabled: bool, next: GraphOptions, cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .flex_none()
                .gap_1p5()
                .text_size(m.small)
                .text_color(if enabled { p.fg } else { p.faint })
                .when(enabled, |el| el.cursor_pointer().on_click(cx.listener(move |this, _, _, _| this.send(Action::SetGraphOptions(next)))))
                .child(kit::tri_check(Some(on && enabled), p))
                .child(label)
        };
        let options = h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1p5()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .child(kit::segmented("graph-scope", &["All", "Current"], usize::from(o.current_only), p, m, move |i, _, cx| {
                let _ = view.update(cx, |v, _| v.send(Action::SetGraphOptions(GraphOptions { current_only: i == 1, ..o })));
            }))
            .child(toggle("graph-remotes", "Remotes", o.remotes, !o.current_only, GraphOptions { remotes: !o.remotes, ..o }, cx))
            .child(toggle("graph-tags", "Tags", o.tags, !o.current_only, GraphOptions { tags: !o.tags, ..o }, cx));
        let list = uniform_list(
            "graph-refs",
            n,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| range.map(|i| this.render_graph_side_row(i, cx)).collect()),
        )
        .flex_1();
        v_flex()
            .size_full()
            .child(kit::panel_header("Graph", p, m))
            .child(options)
            .child(v_flex().flex_1().min_h_0().child(if n == 0 {
                kit::empty_state(Ico::GitBranch, "No branches yet", None, p, m).into_any_element()
            } else {
                list.into_any_element()
            }))
            .into_any_element()
    }

    fn render_graph_side_row(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let Some(item) = side_item(r, i) else { return div().id(("graph-ref", i)).h(m.row).into_any_element() };
        let row = |target: Option<ObjectId>| {
            kit::list_row(("graph-ref", i), false, p, m)
                .pl_4()
                .when_some(target, |el, t| el.on_click(cx.listener(move |this, _, _, cx| this.graph_jump_to(t, cx))))
        };
        match item {
            SideItem::Header(sec, n) => h_flex()
                .id(("graph-ref", i))
                .w_full()
                .h(m.row)
                .px_3()
                .gap_1()
                .text_size(m.caption)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.muted)
                .child(div().flex_1().child(sec.title()))
                .child(div().text_color(p.faint).font_weight(FontWeight::NORMAL).child(n.to_string()))
                .into_any_element(),
            SideItem::Branch(b) => {
                let current = !b.is_remote && r.current_branch() == Some(b.name.as_str());
                let sync = match (b.ahead, b.behind) {
                    (0, 0) => None,
                    (a, 0) => Some(format!("↑{a}")),
                    (0, d) => Some(format!("↓{d}")),
                    (a, d) => Some(format!("↑{a} ↓{d}")),
                };
                row(parse_oid(&b.oid))
                    .child(icon(Ico::GitBranch).size(px(13.)).text_color(if current { p.accent } else { p.faint }))
                    .child(div().flex_1().min_w_0().truncate().when(current, |el| el.font_weight(FontWeight::SEMIBOLD)).child(b.name.clone()))
                    .when_some(sync, |el, s| el.child(div().flex_none().text_size(m.caption).text_color(p.faint).child(s)))
                    .into_any_element()
            }
            SideItem::Pr(pr) => {
                let n = pr.number;
                row(pr.head_oid.as_deref().and_then(parse_oid))
                    .child(icon(Ico::GitPullRequest).size(px(13.)).text_color(if pr.is_draft { p.muted } else { p.ok }))
                    .child(div().flex_none().text_color(p.muted).child(format!("#{n}")))
                    .child(div().flex_1().min_w_0().truncate().child(pr.title.clone()))
                    .when_some(checks_icon(pr.checks_state.as_ref(), p), |el, (ico, c)| el.child(icon(ico).size(px(12.)).text_color(c)))
                    .into_any_element()
            }
            SideItem::Tag(t) => row(parse_oid(&t.target))
                .child(icon(Ico::Info).size(px(13.)).text_color(p.warn))
                .child(div().flex_1().min_w_0().truncate().child(t.name.clone()))
                .into_any_element(),
        }
    }

    // ----------------------------------------------------------- jumps

    /// Scrolls to and selects `oid`, laying out more rows first if needed.
    fn graph_jump_to(&mut self, oid: ObjectId, cx: &mut Context<Self>) {
        let start = self.repo().and_then(|r| r.graph.as_ref()).map(|g| g.rows).unwrap_or(0);
        self.graph_jump = Some(oid);
        self.graph_jump_start = start;
        self.continue_graph_jump();
        cx.notify();
    }

    /// Finishes a pending jump once its commit is laid out (called on every
    /// new state); gives up when the graph ends or after [`JUMP_LIMIT`] rows.
    pub(crate) fn continue_graph_jump(&mut self) {
        let Some(target) = self.graph_jump else { return };
        let Some(g) = self.repo().and_then(|r| r.graph.as_ref()) else { return };
        if let Some(i) = g.find(&target) {
            self.graph_jump = None;
            self.graph_scroll.scroll_to_item(i, ScrollStrategy::Center);
            self.send(Action::SelectCommit(Some(target)));
        } else if g.done || g.rows.saturating_sub(self.graph_jump_start) > JUMP_LIMIT {
            self.graph_jump = None;
        } else if !g.loading {
            self.send(Action::LoadGraphMore);
        }
    }

    /// Selects the next commit the search found, or the previous one. The
    /// next one may need more rows laid out; after the last comes the first,
    /// once the search is done.
    pub(crate) fn step_graph_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(r) = self.repo() else { return };
        let Some(g) = r.graph.as_ref() else { return };
        let Some(search) = g.search.as_ref() else { return };
        let found = &search.results;
        let is_match = |i: &usize| g.row(*i).is_some_and(|(_, row)| found.contains(row.walk_index as usize));
        let cur = r.history.as_ref().and_then(|h| h.selected).and_then(|s| g.find(&s));
        let id_at = |i: usize| g.row(i).map(|(_, row)| row.id);
        let target = if forward {
            (cur.map_or(0, |i| i + 1)..g.rows)
                .find(is_match)
                .and_then(id_at)
                .or_else(|| found.find_from(g.rows.saturating_sub(LOOKAHEAD), |id| g.find(id).is_none()))
                .or_else(|| (0..g.rows).find(|i| search.done && is_match(i)).and_then(id_at))
        } else {
            (0..cur.unwrap_or(0)).rev().find(is_match).and_then(id_at)
        };
        if let Some(id) = target {
            self.graph_jump_to(id, cx);
        }
    }

    /// The first row on screen; None at the very top.
    fn graph_top_row(&self) -> Option<usize> {
        let scrolled = -self.graph_scroll.0.borrow().base_handle.offset().y;
        let row = self.metrics().row;
        (scrolled >= row).then(|| (scrolled / row) as usize)
    }

    /// Keeps the commits on screen where they are when a rebuilt graph
    /// replaces `old`'s. At the very top it stays there, showing what's new.
    pub(crate) fn keep_graph_scroll(&self, old: &AppState) {
        fn graph(s: &AppState) -> Option<(i64, &GraphState)> {
            let r = s.repo.as_deref()?;
            Some((r.id, r.graph.as_ref()?))
        }
        let (Some((old_repo, old)), Some((repo, new))) = (graph(old), graph(&self.state)) else { return };
        if old_repo != repo || old.generation == new.generation {
            return;
        }
        let Some(top) = self.graph_top_row() else { return };
        let Some((was, now)) = same_commit(old, new, top) else { return };
        let handle = self.graph_scroll.0.borrow().base_handle.clone();
        let mut offset = handle.offset();
        offset.y -= self.metrics().row * (now as f32 - was as f32);
        handle.set_offset(offset);
    }

    /// Arrow keys, Home and End in the graph (End goes to the last row laid
    /// out so far).
    pub fn move_graph_selection(&mut self, delta: i64) {
        let Some(r) = self.repo() else { return };
        let Some(g) = r.graph.as_ref() else { return };
        if g.rows == 0 {
            return;
        }
        let cur = r.history.as_ref().and_then(|h| h.selected).and_then(|s| g.find(&s));
        let next = match (delta, cur) {
            (i64::MIN, _) | (_, None) => 0,
            (i64::MAX, _) => g.rows - 1,
            (d, Some(i)) => (i as i64).saturating_add(d).clamp(0, g.rows as i64 - 1) as usize,
        };
        let Some((_, row)) = g.row(next) else { return };
        let id = row.id;
        self.graph_scroll.scroll_to_item(next, ScrollStrategy::Top);
        self.send(Action::SelectCommit(Some(id)));
    }

    // ------------------------------------------------------------ main

    pub fn render_graph_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        // The graph and its commit detail stay visible when the sidebar is hidden.
        if r.graph_wanted() {
            let top = self.graph_top_row().and_then(|i| Some(r.graph.as_ref()?.row(i)?.1.id));
            self.send(Action::LoadGraph(top));
        }
        if r.history.is_none() && r.format_problem.is_none() && r.head.as_ref().and_then(|h| h.oid()).is_some() {
            self.send(Action::LoadHistoryPage(0));
        }
        let Some(g) = r.graph.as_ref() else {
            return match r.graph_error.clone() {
                Some(e) => kit::empty_state(Ico::TriangleAlert, "Couldn't draw the graph", Some(e.into()), p, m),
                None => kit::empty_state(Ico::GitFork, "Drawing the graph…", None, p, m),
            }
            .into_any_element();
        };
        let (rows, more) = (g.rows, !g.done);
        let updating = g.stale || r.graph_build.is_some();
        let lanes = g.lanes.clamp(1, MAX_LANES);
        let graph_w = px(8. + LANE_W * f32::from(lanes));
        let head = r.head.as_ref().and_then(|h| h.oid()).and_then(parse_oid);
        let narrow = window.viewport_size().width < px(NARROW_W);
        let count = if updating && rows == 0 { 0 } else { rows + usize::from(more) };
        let summary = format!("{rows}{} commit{}", if more { "+" } else { "" }, if rows == 1 && !more { "" } else { "s" });
        let found = g.search.as_ref().map(|s| match (s.results.len(), s.done) {
            (0, false) => "Searching…".to_string(),
            (0, true) => "No matches".to_string(),
            (1, true) => "1 match".to_string(),
            (n, true) => format!("{n} matches"),
            (n, false) => format!("{n}+ matches"),
        });
        let no_match = g.search.as_ref().is_some_and(|s| s.results.is_empty());
        let header = h_flex()
            .flex_none()
            .w_full()
            .h(m.diff_header)
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .text_size(m.small)
            .text_color(p.muted)
            .child(div().flex_none().child(summary))
            .when(updating, |el| el.child(div().flex_none().text_color(p.faint).child("Updating…")))
            .child(div().flex_1())
            .when_some(found, |el, found| {
                el.child(div().flex_none().child(found))
                    .child(
                        kit::icon_button("graph-prev-match", Ico::ArrowUp, self.tip("Previous match"))
                            .disabled(no_match)
                            .on_click(cx.listener(|this, _, _, cx| this.step_graph_match(false, cx))),
                    )
                    .child(
                        kit::icon_button("graph-next-match", Ico::ArrowDown, self.tip("Next match (Enter)"))
                            .disabled(no_match)
                            .on_click(cx.listener(|this, _, _, cx| this.step_graph_match(true, cx))),
                    )
            })
            .child(
                div()
                    .flex_initial()
                    .w(px(240.))
                    .min_w(px(100.))
                    .child(Input::new(&self.graph_search).small().cleanable(true).prefix(icon(Ico::Search).size(px(13.)).text_color(p.faint))),
            )
            .when_some(head, |el, h| {
                el.child(kit::icon_button("graph-head", Ico::GitCommit, self.tip("Go to HEAD")).on_click(cx.listener(move |this, _, window, cx| {
                    this.list_focus.focus(window);
                    this.graph_jump_to(h, cx);
                })))
            });
        let list = uniform_list(
            "graph-list",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| range.map(|i| this.render_graph_row(i, graph_w, narrow, cx)).collect()),
        )
        .track_scroll(self.graph_scroll.clone())
        .flex_1();
        let list_wrap = v_flex()
            .id("graph-list-wrap")
            .key_context(CTX_LIST)
            .track_focus(&self.list_focus)
            .flex_1()
            .min_h_0()
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, _| this.list_focus.focus(window)))
            .child(if count == 0 { kit::empty_state(Ico::GitFork, "No commits yet", None, p, m).into_any_element() } else { list.into_any_element() });
        let detail = self.render_commit_detail(false, window, cx);
        v_resizable("graph-split")
            // The header is outside the list's key context: Space, Home and
            // the arrows belong to its search field there.
            .child(resizable_panel().child(v_flex().size_full().child(header).child(list_wrap)))
            .child(
                resizable_panel().size(px(300.)).size_range(px(120.)..px(900.)).child(v_flex().size_full().border_t_1().border_color(p.border).child(detail)),
            )
            .into_any_element()
    }

    fn render_graph_row(&self, i: usize, graph_w: Pixels, narrow: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(r) = self.repo() else { return div().into_any_element() };
        let Some(g) = r.graph.as_ref() else { return div().into_any_element() };
        let Some((chunk, row)) = g.row(i) else {
            if !g.loading && !g.done {
                self.send(Action::LoadGraphMore);
            }
            return div()
                .id(("graph-loading", i))
                .h(m.row)
                .px_3()
                .flex()
                .items_center()
                .text_size(m.small)
                .text_color(p.muted)
                .child("Loading…")
                .into_any_element();
        };
        let (chunk, row) = (chunk.clone(), *row);
        let oid = row.id;
        let hex = oid.to_string();
        let selected = r.history.as_ref().and_then(|h| h.selected) == Some(oid);
        let head = r.head.as_ref().and_then(|h| h.oid()) == Some(hex.as_str());
        let current = r.current_branch();
        let o = r.graph_options;
        let mut labels: Vec<&RefLabel> = g
            .labels
            .by_commit
            .get(&oid)
            .map(|v| {
                v.iter()
                    .filter(|l| match l.kind {
                        RefLabelKind::Local => true,
                        RefLabelKind::Remote => o.current_only || o.remotes,
                        RefLabelKind::Tag => !o.current_only && o.tags,
                    })
                    .collect()
            })
            .unwrap_or_default();
        labels.sort_by_key(|l| label_rank(l, current));
        let prs: Vec<&PullRequest> = r.prs.list.iter().filter(|pr| show_pr(r, pr) && pr.head_oid.as_deref() == Some(hex.as_str())).collect();
        let max_chips = if narrow { 2 } else { MAX_CHIPS };
        let hidden = (labels.len() + prs.len()).saturating_sub(max_chips);
        let mut chips: Vec<AnyElement> = labels
            .iter()
            .take(max_chips)
            .map(|l| match l.kind {
                RefLabelKind::Local if Some(l.name.as_str()) == current => current_chip(l.name.clone(), p, m).into_any_element(),
                RefLabelKind::Local => kit::ref_tag(l.name.clone(), p.accent, m).flex_initial().min_w_0().into_any_element(),
                RefLabelKind::Remote => kit::ref_tag(l.name.clone(), p.muted, m).flex_initial().min_w_0().into_any_element(),
                RefLabelKind::Tag => kit::ref_tag(l.name.clone(), p.warn, m).flex_initial().min_w_0().into_any_element(),
            })
            .collect();
        for pr in prs.iter().take(max_chips.saturating_sub(chips.len())) {
            let n = pr.number;
            let c = if pr.is_draft { p.muted } else { p.ok };
            let tip = self.tip(format!("#{n} {}{}", pr.title, if pr.is_draft { " (draft)" } else { "" }));
            chips.push(
                h_flex()
                    .id(("graph-pr", n as usize))
                    .flex_none()
                    .h(px(16.))
                    .px_1()
                    .gap_1()
                    .rounded(px(3.))
                    .border_1()
                    .border_color(c.opacity(0.6))
                    .text_color(c)
                    .text_size(m.caption)
                    .cursor_pointer()
                    .when_some(tip, |el, t| el.tooltip(move |w, cx| gpui_component::tooltip::Tooltip::new(t.clone()).build(w, cx)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_pr = Some(n);
                        this.select_panel(Panel::PullRequests, cx);
                    }))
                    .child(icon(Ico::GitPullRequest).size(px(11.)))
                    .child(format!("#{n}"))
                    .when_some(checks_icon(pr.checks_state.as_ref(), p), |el, (ico, ck)| el.child(icon(ico).size(px(11.)).text_color(ck)))
                    .into_any_element(),
            );
        }
        let author = g.walk.author(row.author).map(|a| a.name.clone()).unwrap_or_default();
        let summary = chunk.summary(&row).to_string();
        let merge = row.parent_count > 1;
        let dim = g.search.as_ref().is_some_and(|s| !s.results.contains(row.walk_index as usize));
        let faded = |el: Div| el.when(dim, |el| el.opacity(0.35));
        let fill = if selected { p.sel } else { p.s0 };
        let idx = i - chunk.start;
        let graph = canvas(|_, _, _| {}, move |bounds, _, window, _| paint_row(bounds, &chunk, idx, head, fill, p, window)).flex_none().w(graph_w).h_full();
        let mono = cx.theme().mono_font_family.clone();
        let view = cx.entity().downgrade();
        let is_github = r.is_github;
        let has_chips = !chips.is_empty();
        // Reserve space for the summary, time and SHA before laying out ref labels
        // so long branch names truncate rather than crowding out commit metadata.
        let middle = h_flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap_2()
            .when(has_chips, |el| {
                el.child(
                    h_flex()
                        .flex_initial()
                        .min_w_0()
                        .max_w(relative(if narrow { 0.45 } else { 0.55 }))
                        .overflow_hidden()
                        .gap_1()
                        .children(chips)
                        .when(hidden > 0, |el| el.child(div().flex_none().text_size(m.caption).text_color(p.faint).child(format!("+{hidden}")))),
                )
            })
            .child(div().flex_1().min_w_0().truncate().when(merge, |el| el.text_color(p.muted)).child(summary));
        h_flex()
            .id(("graph-row", i))
            .w_full()
            .h(m.row)
            .pr_3()
            .gap_2()
            .overflow_hidden()
            .text_size(m.body)
            .cursor_pointer()
            .when(selected, |el| el.bg(p.sel))
            .when(!selected, |el| el.hover(|s| s.bg(p.s2)))
            .on_click(cx.listener(move |this, _, window, _| {
                this.list_focus.focus(window);
                this.send(Action::SelectCommit(Some(oid)));
            }))
            .child(graph)
            .child(faded(middle))
            .when(!narrow, |el| el.child(faded(div().flex_none().w(px(120.)).truncate().text_size(m.small).text_color(p.muted).child(author))))
            .child(faded(div().flex_none().w(px(76.)).truncate().text_size(m.caption).text_color(p.faint).child(util::relative_time(row.time))))
            .child(faded(div().flex_none().w(px(56.)).font_family(mono).text_size(m.caption).text_color(p.faint).child(util::short(&hex).to_string())))
            .context_menu(move |menu, _, _| commit_menu_links(commit_menu_actions(menu, &view, &hex), &view, &hex, is_github))
            .into_any_element()
    }
}
