//! The Files tab of a pull request (F7): its files, and the picked one's diff
//! with the review threads, drafts and text box under their lines.

use std::collections::HashMap;
use std::sync::Arc;

use gh_rustop_state::gh::{DraftComment, PrDetail, Side as PrSide};
use gh_rustop_state::git::diff::{DiffText, FileDiff, LineKind, RawEntry};
use gh_rustop_state::{Action, LoadedDiff, PrFiles};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::resizable::{resizable_panel, v_resizable};
use gpui_component::{ActiveTheme, h_flex, v_flex};

use crate::app_view::AppView;
use crate::diff::{DiffDrag, DiffSource, DragPoint, Side, SplitRow};
use crate::diff_row::Gutter;
use crate::history::raw_file_row;
use crate::kit::{self, Ico, icon};
use crate::pr_review::{Target, thread_line};
use crate::shell::Panel;

/// How wide threads and text boxes in the diff get.
const CARD_W: Pixels = px(760.);

/// One row of the diff list.
#[derive(Debug, Clone, PartialEq)]
pub enum DiffItem {
    /// A row of the diff: a line, or a split row.
    Row(usize),
    Thread {
        id: String,
        writing: bool,
    },
    Draft {
        draft: DraftComment,
        writing: bool,
    },
    /// The box for a new comment.
    Write,
}

/// What the rows were built from.
pub struct ItemsKey {
    diff: Arc<FileDiff>,
    split: bool,
    detail: Arc<PrDetail>,
    drafts: Arc<Vec<DraftComment>>,
    writing: Option<Target>,
}

impl ItemsKey {
    fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.diff, &other.diff)
            && self.split == other.split
            && Arc::ptr_eq(&self.detail, &other.detail)
            && Arc::ptr_eq(&self.drafts, &other.drafts)
            && self.writing == other.writing
    }
}

fn entry_path(e: &RawEntry) -> &str {
    if e.new_path.is_empty() { &e.old_path } else { &e.new_path }
}

fn is_listed(files: &PrFiles, path: &str) -> bool {
    files.entries.iter().any(|e| entry_path(e) == path)
}

/// The diff's `rows`, with each of `extra` under the line it's about. What
/// has no line in the diff goes on top.
fn diff_items(text: &DiffText, rows: usize, row_of: impl Fn(usize) -> usize, extra: Vec<(Option<(PrSide, u32)>, DiffItem)>) -> Vec<DiffItem> {
    let mut lines: HashMap<(PrSide, u32), usize> = HashMap::new();
    if !extra.is_empty() {
        for (i, l) in text.lines.iter().enumerate() {
            let old = l.old_no.filter(|_| l.kind != LineKind::Add).map(|n| (PrSide::Old, n));
            let new = l.new_no.filter(|_| l.kind != LineKind::Delete).map(|n| (PrSide::New, n));
            lines.extend(old.into_iter().chain(new).map(|at| (at, i)));
        }
    }
    let mut under: HashMap<usize, Vec<DiffItem>> = HashMap::new();
    let mut out = Vec::with_capacity(rows + extra.len());
    for (at, item) in extra {
        match at.and_then(|at| lines.get(&at)) {
            Some(i) => under.entry(row_of(*i)).or_default().push(item),
            None => out.push(item),
        }
    }
    for row in 0..rows {
        out.push(DiffItem::Row(row));
        out.extend(under.remove(&row).into_iter().flatten());
    }
    out
}

/// Where the box for `c` goes in the diff of `path` at `head`: under its line,
/// or on top (`Some(None)`) when new commits replaced the version it's about,
/// so what's typed doesn't disappear. `listed`: the PR still changes its file.
fn box_place(c: &DraftComment, path: &str, head: &str, listed: bool) -> Option<Option<(PrSide, u32)>> {
    let here = c.path == path;
    (here || !listed).then(|| (here && c.head_oid == head).then_some((c.side, c.line)))
}

/// The side and lines a drag in the gutter covers. A comment is about one
/// side of one hunk.
fn comment_range(text: &DiffText, split: Option<&[SplitRow]>, anchor: DragPoint, last: DragPoint) -> Option<(PrSide, u32, u32)> {
    let rows = anchor.pos.min(last.pos)..=anchor.pos.max(last.pos);
    let line = |row: usize| match split {
        None => Some(row),
        Some(split) => split.get(row).and_then(|(a, b)| if anchor.side == Side::Old { *a } else { *b }),
    };
    let hunk = text.hunks.get(text.hunk_of_line(line(anchor.pos)?)?)?;
    let lines: Vec<_> = rows.filter_map(line).filter(|i| hunk.body.contains(i)).filter_map(|i| text.lines.get(i)).collect();
    let old = match anchor.side {
        Side::Old => true,
        Side::New => false,
        Side::Unified => lines.iter().all(|l| l.kind == LineKind::Delete),
    };
    let numbers = lines.iter().filter_map(|l| match l.kind {
        LineKind::Delete if !old => None,
        LineKind::Add if old => None,
        _ if old => l.old_no,
        _ => l.new_no,
    });
    let (first, end) = (numbers.clone().min()?, numbers.max()?);
    Some((if old { PrSide::Old } else { PrSide::New }, first, end))
}

impl AppView {
    /// Shows the diff of `path` in the PR on screen.
    pub(crate) fn select_pr_path(&self, path: &str) {
        let Some(v) = self.pr_view() else { return };
        if let Some(i) = v.files.as_ref().and_then(|f| f.entries.iter().position(|e| entry_path(e) == path))
            && v.selected_file != Some(i)
        {
            self.send(Action::SelectPrFile(i));
        }
    }

    pub(crate) fn render_pr_files(&mut self, d: &Arc<PrDetail>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let state = |title: &'static str, detail: Option<SharedString>| kit::empty_state(Ico::FileDiff, title, detail, p, m).into_any_element();
        let Some(v) = self.pr_view() else { return state("Loading…", None) };
        let Some(files) = v.files.clone() else {
            return match &v.files_error {
                Some(e) => state("Couldn't read the changes", Some(e.clone().into())),
                None => state("Loading…", None),
            };
        };
        if files.entries.is_empty() {
            let empty = state("This pull request has no changes", None);
            return self.under_open_box(&files, None, empty, window, cx);
        }
        // The files may have loaded after the thread was picked.
        if let Some(path) = self.pr.jump.as_ref().and_then(|id| d.threads.iter().find(|t| t.id == *id)).map(|t| t.path.clone()) {
            if is_listed(&files, &path) {
                self.select_pr_path(&path);
            } else {
                self.pr.jump = None;
            }
        }
        let v = self.pr_view();
        let selected = v.and_then(|v| v.selected_file);
        let mut comments: HashMap<String, usize> = HashMap::new();
        for path in d.threads.iter().filter(|t| !t.outdated).map(|t| &t.path).chain(v.iter().flat_map(|v| v.drafts.iter()).map(|c| &c.path)) {
            *comments.entry(path.clone()).or_default() += 1;
        }
        let n = files.entries.len();
        let all = files.clone();
        let list = uniform_list(
            "pr-files",
            n,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let p = this.palette(cx);
                let m = this.metrics();
                range
                    .filter_map(|i| {
                        let f = files.entries.get(i)?;
                        let comments = comments.get(entry_path(f)).copied();
                        let count = |n: u32, sign: &str, color: Hsla| div().flex_none().text_color(color).child(format!("{sign}{n}"));
                        let row = raw_file_row(("pr-file", i), f, selected == Some(i), p, m)
                            .when_some(comments, |el, n| {
                                el.child(
                                    h_flex()
                                        .flex_none()
                                        .gap_1()
                                        .text_size(m.small)
                                        .text_color(p.accent)
                                        .child(icon(Ico::Message).size(px(12.)))
                                        .child(n.to_string()),
                                )
                            })
                            .when_some(files.counts.get(i).copied().flatten(), |el, (added, deleted)| {
                                el.child(h_flex().flex_none().gap_1().text_size(m.small).child(count(added, "+", p.ok)).child(count(deleted, "−", p.bad)))
                            })
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.pr.jump = None;
                                this.send(Action::SelectPrFile(i));
                            }));
                        Some(row.into_any_element())
                    })
                    .collect()
            }),
        )
        .size_full();
        let list_h = px((n as f32 * f32::from(m.row) + 8.).min(180.));
        let diff = match v.and_then(|v| v.diff.clone()) {
            Some(ld) => {
                let diff = self.render_diff(DiffSource::PullRequest, window, cx);
                let has_rows = !ld.index_only && ld.images.is_none() && ld.diff.text().is_some();
                if has_rows { diff } else { self.under_open_box(&all, Some(&ld.path), diff, window, cx) }
            }
            None => state("Loading…", None),
        };
        v_resizable("pr-split")
            .child(resizable_panel().size(list_h).size_range(px(40.)..px(480.)).child(div().size_full().py_1().child(list)))
            .child(resizable_panel().child(div().size_full().border_t_1().border_color(p.border).child(diff)))
            .into_any_element()
    }

    /// `body`, which has no lines, with the text box that would be under one
    /// above it: new commits can leave a file without a text diff.
    fn under_open_box(&mut self, files: &PrFiles, path: Option<&str>, body: AnyElement, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let item = self.pr_view().zip(self.pr.writing.clone()).and_then(|(v, target)| {
            let (about, item) = match target {
                Target::Lines(c) => (c.path, DiffItem::Write),
                Target::Draft(draft) => (v.drafts.contains(&draft).then(|| draft.path.clone())?, DiffItem::Draft { draft, writing: true }),
                Target::Reply(id) => (v.detail.as_ref()?.threads.iter().find(|t| t.id == id)?.path.clone(), DiffItem::Thread { id, writing: true }),
                Target::Comment | Target::Review => return None,
            };
            (path == Some(&*about) || !is_listed(files, &about)).then_some(item)
        });
        let Some(item) = item else { return body };
        let card = self.render_diff_card(&item, window, cx);
        v_flex()
            .size_full()
            .child(div().flex_none().w_full().px_3().py_2().child(div().w_full().max_w(CARD_W).child(card)))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// The commit the diff on screen ends at: what new comments are written on.
    fn pr_diff_head(&self) -> Option<&str> {
        self.pr_view()?.files.as_ref().map(|f| f.head_oid.as_str())
    }

    /// Builds the rows again when something they show changed.
    fn sync_diff_items(&mut self, ld: &LoadedDiff, text: &DiffText, cx: &App) {
        let Some((detail, drafts, files)) = self.pr_view().and_then(|v| Some((v.detail.clone()?, v.drafts.clone(), v.files.clone()?))) else { return };
        let key = ItemsKey { diff: ld.diff.clone(), split: self.diff_split, detail, drafts, writing: self.pr.writing.clone() };
        if self.pr.diff_key.as_ref().is_some_and(|k| k.is(&key)) {
            return;
        }
        let here = |c: &DraftComment| c.path == ld.path && c.head_oid == files.head_oid;
        let box_at = |c: &DraftComment| box_place(c, &ld.path, &files.head_oid, is_listed(&files, &c.path));
        let mut extra: Vec<(Option<(PrSide, u32)>, DiffItem)> = Vec::new();
        for t in key.detail.threads.iter() {
            let writing = key.writing.as_ref() == Some(&Target::Reply(t.id.clone()));
            let here = t.path == ld.path;
            // Their lines are those of the newest commit, which may still be loading.
            let current = here && key.detail.head_oid == files.head_oid;
            // One being replied to stays, on top, like the boxes below.
            if current && !t.outdated || writing && (here || !is_listed(&files, &t.path)) {
                extra.push((thread_line(t).filter(|_| current), DiffItem::Thread { id: t.id.clone(), writing }));
            }
        }
        for c in key.drafts.iter() {
            let writing = key.writing.as_ref() == Some(&Target::Draft(c.clone()));
            let at = if writing { box_at(c) } else { here(c).then_some(Some((c.side, c.line))) };
            extra.extend(at.map(|at| (at, DiffItem::Draft { draft: c.clone(), writing })));
        }
        if let Some(Target::Lines(c)) = &key.writing {
            extra.extend(box_at(c).map(|at| (at, DiffItem::Write)));
        }
        let items = if key.split {
            diff_items(text, self.diff_cache.split.len(), |i| self.diff_cache.row_of(i), extra)
        } else {
            diff_items(text, text.lines.len(), |i| i, extra)
        };
        let same = self.pr.diff_key.as_ref().is_some_and(|k| Arc::ptr_eq(&k.diff, &key.diff) && k.split == key.split);
        if same {
            let focus = self.pr.editor.read(cx).focus_handle(cx);
            self.pr.diff.set(items, |i| {
                matches!(i, DiffItem::Write | DiffItem::Thread { writing: true, .. } | DiffItem::Draft { writing: true, .. }).then(|| focus.clone())
            });
        } else {
            self.pr.diff.reset(items);
            self.pr.diff_x = px(0.);
        }
        self.pr.diff_key = Some(key);
    }

    /// The diff's rows. Unlike the other diffs' they aren't all as high, and
    /// only the lines scroll sideways, not what's written about them.
    pub(crate) fn render_pr_diff(&mut self, ld: &LoadedDiff, text: &Arc<DiffText>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.diff_cache.ensure(&ld.diff, text);
        self.sync_diff_items(ld, text, cx);
        if let Some(id) = self.pr.jump.take() {
            let at = self.pr.diff.keys.iter().position(|k| matches!(k, DiffItem::Thread { id: i, .. } if *i == id));
            match at {
                // With the lines it's about.
                Some(ix) => self.pr.diff.state.scroll_to(ListOffset { item_ix: ix.saturating_sub(4), offset_in_item: px(0.) }),
                // Another file's diff is still on screen.
                None if self.pr_view().and_then(|v| v.detail.as_ref()).is_some_and(|d| d.threads.iter().any(|t| t.id == id && t.path != ld.path)) => {
                    self.pr.jump = Some(id);
                }
                None => {}
            }
        }
        let mono = cx.theme().mono_font_family.clone();
        let style = TextStyle { font_family: mono.clone(), font_size: self.metrics().diff_text.into(), ..window.text_style() };
        let widest = if self.diff_split { self.diff_cache.widest_row } else { self.diff_cache.widest };
        let content_w = self.pr_diff_row(ld, text, widest, cx).map(|r| r.content_width(&style, window)).unwrap_or_default();
        let max_x = move |list: &ListState| (content_w - list.viewport_bounds().size.width).max(px(0.));
        let scroll_x = self.pr.diff_x.min(max_x(&self.pr.diff.state));
        let (ld, text) = (ld.clone(), text.clone());
        let render = cx.processor(move |this: &mut Self, ix: usize, window, cx| {
            let Some(item) = this.pr.diff.keys.get(ix).cloned() else { return div().into_any_element() };
            match item {
                DiffItem::Row(row) => {
                    this.ensure_row_words(&text, row);
                    match this.pr_diff_row(&ld, &text, row, cx) {
                        Some(mut r) => {
                            (r.scroll_x, r.min_width) = (scroll_x, content_w);
                            r.into_any_element()
                        }
                        None => div().into_any_element(),
                    }
                }
                item => {
                    let card = this.render_diff_card(&item, window, cx);
                    div().w_full().px_3().py_2().font_family(cx.theme().font_family.clone()).child(div().w_full().max_w(CARD_W).child(card)).into_any_element()
                }
            }
        });
        div()
            .id("pr-diff")
            .size_full()
            .font_family(mono)
            .text_size(self.metrics().diff_text)
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, w, cx| this.finish_line_drag(w, cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _, w, cx| this.finish_line_drag(w, cx)))
            .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, _, cx| {
                let x = (scroll_x - ev.delta.pixel_delta(px(20.)).x).clamp(px(0.), max_x(&this.pr.diff.state));
                if x != this.pr.diff_x {
                    this.pr.diff_x = x;
                    cx.notify();
                }
            }))
            .child(list(self.pr.diff.state.clone(), render).size_full())
            .into_any_element()
    }

    fn pr_diff_row(&self, ld: &LoadedDiff, text: &DiffText, row: usize, cx: &mut Context<Self>) -> Option<crate::diff_row::DiffRow> {
        if self.diff_split {
            let (a, b) = *self.diff_cache.split.get(row)?;
            Some(self.render_split_row(ld, text, row, a, b, None, cx))
        } else {
            (row < text.lines.len()).then(|| self.render_unified_row(ld, text, row, None, cx))
        }
    }

    fn render_diff_card(&mut self, item: &DiffItem, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let Some(detail) = self.pr_view().and_then(|v| v.detail.clone()) else { return div().into_any_element() };
        let card = || v_flex().w_full().p_2().gap_2().rounded(p.radius).border_1().border_color(p.accent.opacity(0.6)).bg(p.s1).text_size(m.body);
        let head = self.pr_diff_head().unwrap_or_default().to_string();
        let about = |c: &DraftComment, what: &'static str| {
            let lines = match c.start_line {
                Some(a) => format!("lines {a} to {}", c.line),
                None => format!("line {}", c.line),
            };
            let old = if c.side == PrSide::Old { " before the change" } else { "" };
            let version = if c.head_oid == head { String::new() } else { format!(" of {}, as it was before the latest commits", c.path) };
            div().flex_1().text_size(m.small).text_color(p.muted).child(format!("{what} {lines}{old}{version}"))
        };
        match item {
            DiffItem::Row(_) => div().into_any_element(),
            DiffItem::Thread { id, .. } => match detail.threads.iter().find(|t| t.id == *id) {
                Some(t) => self.render_thread(t, true, window, cx),
                None => div().into_any_element(),
            },
            DiffItem::Write => match self.pr.writing.clone() {
                Some(t @ Target::Lines(_)) => {
                    let Target::Lines(c) = &t else { return div().into_any_element() };
                    let title = about(c, "Comment on");
                    card().child(title).child(self.render_text_box(&t, cx)).into_any_element()
                }
                _ => div().into_any_element(),
            },
            DiffItem::Draft { draft, writing: true } => {
                let title = about(draft, "Comment on");
                card().child(title).child(self.render_text_box(&Target::Draft(draft.clone()), cx)).into_any_element()
            }
            DiffItem::Draft { draft, writing: false } => {
                let (number, d1, d2) = (detail.number, draft.clone(), draft.clone());
                // Not the line: there can be more than one on it.
                let ix = self.pr_view().and_then(|v| v.drafts.iter().position(|d| d == draft)).unwrap_or_default();
                let id = |what: &str| SharedString::from(format!("{what} {ix}"));
                let body = self.render_markdown(&id("draft"), &draft.body, window, cx);
                card()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(about(draft, "In your review, on"))
                            .child(
                                kit::text_button(id("edit"), "Edit")
                                    .on_click(cx.listener(move |this, _, w, cx| this.open_editor(Target::Draft(d1.clone()), w, cx))),
                            )
                            .child(
                                kit::text_button(id("remove"), "Remove")
                                    .on_click(cx.listener(move |this, _, _, _| this.change_draft(number, Some(d2.clone()), None))),
                            ),
                    )
                    .child(body)
                    .into_any_element()
            }
        }
    }

    // --------------------------------------------- picking lines to write on

    /// The gutter of a PR's diff: clicking or dragging over it picks what a
    /// new comment is about.
    pub(crate) fn comment_gutter(&self, text: &DiffText, i: usize, at: DragPoint, numbers: Vec<Option<u32>>, cx: &App) -> Gutter {
        let plain = |numbers| Gutter { numbers, ..Default::default() };
        if self.panel() != Panel::PullRequests || text.lines[i].kind == LineKind::HunkHeader {
            return plain(numbers);
        }
        let p = self.palette(cx);
        let dragged = self.pr.drag.as_ref().is_some_and(|d| d.covers(at));
        Gutter {
            bg: (dragged || self.is_written_on(text, i, at.side)).then(|| p.accent.opacity(0.22)),
            hover_bg: Some(p.s3.opacity(0.6)),
            plus: Some((p.accent, p.accent_fg)),
            pick: Some((i, at)),
            ..plain(numbers)
        }
    }

    /// Whether the open text box is about line `i`.
    fn is_written_on(&self, text: &DiffText, i: usize, side: Side) -> bool {
        let Some(Target::Lines(c) | Target::Draft(c)) = &self.pr.writing else { return false };
        let shown = self.pr_view().and_then(|v| v.diff.as_ref()).is_some_and(|d| d.path == c.path);
        if !shown || self.pr_diff_head() != Some(&c.head_oid) {
            return false;
        }
        let l = text.lines[i];
        let number = match c.side {
            PrSide::Old if side == Side::New || l.kind == LineKind::Add => None,
            PrSide::New if side == Side::Old || l.kind == LineKind::Delete => None,
            PrSide::Old => l.old_no,
            PrSide::New => l.new_no,
        };
        number.is_some_and(|n| (c.start_line.unwrap_or(c.line)..=c.line).contains(&n))
    }

    pub(crate) fn start_line_drag(&mut self, at: DragPoint, cx: &mut Context<Self>) {
        let Some(ld) = self.diff_for(DiffSource::PullRequest) else { return };
        self.pr.drag = Some(DiffDrag { path: ld.path, diff: ld.diff, split: self.diff_split, anchor: at, last: at, on: true });
        cx.notify();
    }

    /// Opens the text box for the lines that were picked.
    fn finish_line_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.pr.drag.take() else { return };
        cx.notify();
        // Only for the diff and layout it started on.
        let Some(ld) = self.diff_for(DiffSource::PullRequest).filter(|ld| Arc::ptr_eq(&ld.diff, &d.diff) && d.split == self.diff_split) else { return };
        let (Some(text), Some(head_oid)) = (ld.diff.text().cloned(), self.pr_diff_head().map(String::from)) else { return };
        self.diff_cache.ensure(&ld.diff, &text);
        let split = d.split.then(|| self.diff_cache.split.clone());
        let Some((side, first, line)) = comment_range(&text, split.as_deref().map(|v| &v[..]), d.anchor, d.last) else { return };
        let start_line = (first < line).then_some(first);
        self.open_editor(Target::Lines(DraftComment { path: ld.path, side, start_line, line, body: String::new(), head_oid }), window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{DiffItem, DraftComment, PrSide, box_place, comment_range, diff_items};
    use crate::diff::{DragPoint, Side};
    use gh_rustop_state::git::diff::parse_hunks;

    // 0 @@, 1 ctx (1,1), 2 -a (2), 3 -b (3), 4 +A (2), 5 ctx (4,3), 6 @@, 7 +Z (11)
    const PATCH: &[u8] = b"@@ -1,4 +1,3 @@\n x\n-a\n-b\n+A\n y\n@@ -11,0 +11,1 @@\n+Z\n";

    #[::core::prelude::v1::test]
    fn comments_go_under_their_line() {
        let text = parse_hunks(PATCH);
        let item = |id: &str| DiffItem::Thread { id: id.into(), writing: false };
        let extra = vec![
            (Some((PrSide::Old, 3)), item("old")),
            (None, item("file")),
            (Some((PrSide::New, 11)), item("z")),
            (Some((PrSide::Old, 3)), item("old2")),
            (Some((PrSide::New, 99)), item("elsewhere")),
        ];
        let items = diff_items(&text, text.lines.len(), |i| i, extra.clone());
        assert_eq!(items[..3], [item("file"), item("elsewhere"), DiffItem::Row(0)]);
        assert_eq!(items[5..8], [DiffItem::Row(3), item("old"), item("old2")]);
        assert_eq!(items.last(), Some(&item("z")));
        assert_eq!(items.len(), text.lines.len() + 5);
        // Split rows pair -a with +A, so there's one less.
        let split = diff_items(&text, 7, |i| if i < 4 { i } else { [2, 4, 5, 6][i - 4] }, extra);
        assert_eq!(split[5..8], [DiffItem::Row(3), item("old"), item("old2")]);
    }

    #[::core::prelude::v1::test]
    fn a_box_stays_when_new_commits_arrive() {
        let c = DraftComment { path: "a".into(), side: PrSide::New, start_line: None, line: 4, body: String::new(), head_oid: "old".into() };
        assert_eq!(box_place(&c, "a", "old", true), Some(Some((PrSide::New, 4))));
        assert_eq!(box_place(&c, "b", "old", true), None);
        assert_eq!(box_place(&c, "a", "new", true), Some(None));
        // Still in the PR: it's in that file's diff.
        assert_eq!(box_place(&c, "b", "new", true), None);
        assert_eq!(box_place(&c, "b", "new", false), Some(None));
        // Another base can take the file out without new commits.
        assert_eq!(box_place(&c, "b", "old", false), Some(None));
    }

    #[::core::prelude::v1::test]
    fn a_drag_picks_one_side_of_one_hunk() {
        let text = parse_hunks(PATCH);
        let at = |pos, side| DragPoint { pos, side };
        let unified = |a, b| comment_range(&text, None, at(a, Side::Unified), at(b, Side::Unified));
        assert_eq!(unified(2, 2), Some((PrSide::Old, 2, 2)));
        assert_eq!(unified(3, 2), Some((PrSide::Old, 2, 3)));
        assert_eq!(unified(4, 4), Some((PrSide::New, 2, 2)));
        // Deleted and added lines: the ones that are there now.
        assert_eq!(unified(2, 5), Some((PrSide::New, 2, 3)));
        assert_eq!(unified(1, 1), Some((PrSide::New, 1, 1)));
        // Not into the next hunk.
        assert_eq!(unified(5, 7), Some((PrSide::New, 3, 3)));
        assert_eq!(unified(7, 1), Some((PrSide::New, 11, 11)));
        let rows = [(Some(0), None), (Some(1), Some(1)), (Some(2), Some(4)), (Some(3), None), (Some(5), Some(5)), (Some(6), None), (None, Some(7))];
        let split = |a, b, side| comment_range(&text, Some(&rows), at(a, side), at(b, side));
        assert_eq!(split(1, 4, Side::Old), Some((PrSide::Old, 1, 4)));
        assert_eq!(split(2, 3, Side::New), Some((PrSide::New, 2, 2)));
        assert_eq!(split(3, 3, Side::New), None);
    }
}
