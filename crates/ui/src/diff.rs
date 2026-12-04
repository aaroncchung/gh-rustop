//! The diff view (F2): unified and split layouts, word highlights, syntax
//! colours, line/hunk selection in the gutter, expand context, large diffs,
//! images.

use std::collections::HashMap;
use std::sync::Arc;

use gh_rustop_state::git::diff::{DiffContent, DiffText, FileDiff, LineKind, word_diff};
use gh_rustop_state::{FileSel, LoadedDiff};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::util;

pub const ROW_HEIGHT: f32 = 20.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSource {
    /// Working tree diff in the Changes tab: lines can be picked.
    Changes,
    /// A commit's file in History.
    History,
}

/// Per-diff layout data, rebuilt when the diff changes.
#[derive(Default)]
pub struct DiffCache {
    ptr: usize,
    /// Split rows: (old side line, new side line).
    pub split: Arc<Vec<(Option<usize>, Option<usize>)>>,
    /// Paired changed lines (delete ↔ add) for word highlights.
    pub partner: Arc<HashMap<usize, usize>>,
    pub widest: usize,
}

impl DiffCache {
    pub fn ensure(&mut self, diff: &Arc<FileDiff>, text: &DiffText) {
        let ptr = Arc::as_ptr(diff) as usize;
        if ptr == self.ptr {
            return;
        }
        self.ptr = ptr;
        let mut split = Vec::with_capacity(text.lines.len());
        let mut partner = HashMap::new();
        let mut widest = 0;
        let mut widest_len = 0;
        let n = text.lines.len();
        let mut i = 0;
        while i < n {
            let l = &text.lines[i];
            if l.len as usize > widest_len {
                widest_len = l.len as usize;
                widest = i;
            }
            match l.kind {
                LineKind::Delete | LineKind::Add => {
                    // A block of deletes followed by adds is paired row by row.
                    let del_start = i;
                    while i < n && text.lines[i].kind == LineKind::Delete {
                        i += 1;
                    }
                    let dels: Vec<usize> = (del_start..i).collect();
                    let add_start = i;
                    while i < n && text.lines[i].kind == LineKind::Add {
                        i += 1;
                    }
                    let adds: Vec<usize> = (add_start..i).collect();
                    for k in dels.iter().chain(adds.iter()) {
                        let len = text.lines[*k].len as usize;
                        if len > widest_len {
                            widest_len = len;
                            widest = *k;
                        }
                    }
                    let rows = dels.len().max(adds.len());
                    for r in 0..rows {
                        let d = dels.get(r).copied();
                        let a = adds.get(r).copied();
                        if let (Some(d), Some(a)) = (d, a) {
                            partner.insert(d, a);
                            partner.insert(a, d);
                        }
                        split.push((d, a));
                    }
                    continue;
                }
                LineKind::Context => split.push((Some(i), Some(i))),
                LineKind::HunkHeader => split.push((Some(i), None)),
            }
            i += 1;
        }
        self.split = Arc::new(split);
        self.partner = Arc::new(partner);
        self.widest = widest;
    }
}

/// Expands tabs and returns the new text plus a byte-offset map.
fn expand_tabs(s: &str, width: usize) -> (String, Option<Vec<usize>>) {
    if !s.contains('\t') {
        return (s.to_string(), None);
    }
    let mut out = String::with_capacity(s.len() + 16);
    let mut map = Vec::with_capacity(s.len() + 1);
    let mut col = 0;
    for (bi, ch) in s.char_indices() {
        for _ in 0..ch.len_utf8() {
            map.push(out.len());
        }
        let _ = bi;
        if ch == '\t' {
            let n = width - (col % width.max(1));
            for _ in 0..n {
                out.push(' ');
            }
            col += n;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    map.push(out.len());
    (out, Some(map))
}

fn remap(r: &std::ops::Range<usize>, map: &Option<Vec<usize>>) -> std::ops::Range<usize> {
    match map {
        None => r.clone(),
        Some(m) => {
            let a = m.get(r.start).copied().unwrap_or(*m.last().unwrap_or(&0));
            let b = m.get(r.end).copied().unwrap_or(*m.last().unwrap_or(&0));
            a..b
        }
    }
}

impl AppView {
    pub fn diff_for(&self, src: DiffSource) -> Option<LoadedDiff> {
        let r = self.repo()?;
        match src {
            DiffSource::Changes => r.diff.clone(),
            DiffSource::History => r.history.as_ref()?.detail.as_ref()?.diff.clone(),
        }
    }

    /// Lines picked for the commit, as a per-line flag (None = not selectable).
    fn line_selection(&self, ld: &LoadedDiff, text: &DiffText) -> Option<Arc<Vec<bool>>> {
        let r = self.repo()?;
        match r.file_sel(&ld.path) {
            FileSel::All => Some(Arc::new((0..text.lines.len()).map(|i| text.is_change(i)).collect())),
            FileSel::None => Some(Arc::new(vec![false; text.lines.len()])),
            FileSel::Lines { selected, .. } if selected.len() == text.lines.len() => Some(selected),
            FileSel::Lines { .. } => Some(Arc::new((0..text.lines.len()).map(|i| text.is_change(i)).collect())),
        }
    }

    pub fn render_diff(&mut self, src: DiffSource, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(ld) = self.diff_for(src) else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("Select a file to see its changes")
                .into_any_element();
        };
        let header = self.render_diff_header(&ld, src, cx);
        let body: AnyElement = if ld.index_only {
            self.diff_message(
                "This file differs only in the index (staged by another tool). Its working copy matches the last commit, so there's nothing to commit here.",
                cx,
            )
        } else if let Some(images) = ld.images.clone() {
            self.render_images(&images, cx)
        } else {
            match &ld.diff.content {
                DiffContent::Text(text) => {
                    let text = text.clone();
                    self.render_text_diff(src, &ld, &text, window, cx)
                }
                DiffContent::Binary => self.diff_message("Binary file not shown.", cx),
                DiffContent::Empty => {
                    if ld.diff.mode_changed() {
                        self.diff_message(&format!("File mode changed from {:o} to {:o}.", ld.diff.old_mode, ld.diff.new_mode), cx)
                    } else {
                        self.diff_message("No changes to show.", cx)
                    }
                }
                DiffContent::Submodule { old, new } => {
                    let o = old.as_deref().map(util::short).unwrap_or("(none)");
                    let n = new.as_deref().map(util::short).unwrap_or("(none)");
                    self.diff_message(&format!("Submodule commit changed: {o} → {n}"), cx)
                }
                DiffContent::TooLarge { bytes, lines } => v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(format!("This diff is large ({} lines, {:.1} MB).", lines, *bytes as f64 / 1_048_576.0))
                    .child(
                        Button::new("load-large")
                            .label("Load diff")
                            .when(src == DiffSource::History, |b| b.disabled(true).tooltip("Large commit diffs aren't loaded in History"))
                            .on_click(cx.listener(|this, _, _, _| this.send(gh_rustop_state::Action::LoadLargeDiff))),
                    )
                    .into_any_element(),
            }
        };
        v_flex().size_full().min_w_0().child(header).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn diff_message(&self, msg: &str, cx: &mut Context<Self>) -> AnyElement {
        v_flex().size_full().items_center().justify_center().px_6().text_sm().text_color(cx.theme().muted_foreground).child(msg.to_string()).into_any_element()
    }

    fn render_diff_header(&self, ld: &LoadedDiff, src: DiffSource, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let stats = ld.diff.text().map(|t| format!("+{} −{}", t.added(), t.deleted()));
        let name = match &ld.old_path {
            Some(o) if o != &ld.path => format!("{o} → {}", ld.path),
            _ => ld.path.clone(),
        };
        let path = ld.path.clone();
        let hide_ws = self.state.settings.diffs.hide_whitespace;
        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(t.border)
            .text_sm()
            .child(div().flex_1().min_w_0().truncate().font_family(t.mono_font_family.clone()).child(name))
            .when(ld.diff.mode_changed(), |el| {
                el.child(div().text_xs().text_color(t.warning).child(format!("mode {:o} → {:o}", ld.diff.old_mode, ld.diff.new_mode)))
            })
            .when_some(stats, |el, s| el.child(div().text_xs().text_color(t.muted_foreground).child(s)))
            .when(src == DiffSource::Changes && ld.diff.text().is_some(), |el| {
                el.child(
                    Button::new("more-context")
                        .ghost()
                        .xsmall()
                        .label("More context")
                        .tooltip("Show 10 more lines around each change")
                        .on_click(cx.listener(|this, _, _, _| this.send(gh_rustop_state::Action::ContextExpand { lines: 10 }))),
                )
            })
            .child(
                Button::new("ws-toggle")
                    .ghost()
                    .xsmall()
                    .label(if hide_ws { "Showing: no whitespace" } else { "Hide whitespace" })
                    .tooltip("Hide whitespace changes (line picking is off while hidden)")
                    .on_click(cx.listener(move |this, _, _, _| {
                        let mut s = (*this.state.settings).clone();
                        s.diffs.hide_whitespace = !s.diffs.hide_whitespace;
                        this.send(gh_rustop_state::Action::UpdateSettings(Box::new(s)));
                        this.send(gh_rustop_state::Action::RefreshStatus);
                    })),
            )
            .child(
                Button::new("layout-toggle")
                    .ghost()
                    .xsmall()
                    .label(if self.diff_split { "Unified" } else { "Split" })
                    .tooltip("Toggle diff layout (Ctrl+Shift+D)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.diff_split = !this.diff_split;
                        cx.notify();
                    })),
            )
            .when(src == DiffSource::Changes, |el| {
                el.child(
                    Button::new("open-file")
                        .ghost()
                        .xsmall()
                        .label("Open")
                        .tooltip("Open in editor")
                        .on_click(cx.listener(move |this, _, _, _| this.send(gh_rustop_state::Action::OpenInEditor(Some(path.clone()))))),
                )
            })
            .into_any_element()
    }

    fn render_images(&self, images: &gh_rustop_state::ImagePair, cx: &mut Context<Self>) -> AnyElement {
        let fmt = match images.ext.as_str() {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
            "gif" => Some(ImageFormat::Gif),
            "webp" => Some(ImageFormat::Webp),
            "bmp" => Some(ImageFormat::Bmp),
            "svg" => Some(ImageFormat::Svg),
            "tif" | "tiff" => Some(ImageFormat::Tiff),
            _ => None,
        };
        let Some(fmt) = fmt else { return self.diff_message("Image preview isn't available for this format.", cx) };
        let side = |label: &'static str, bytes: Option<&Vec<u8>>, cx: &mut Context<Self>| {
            let t = cx.theme().clone();
            let dims = bytes.and_then(|b| imagesize::blob_size(b).ok()).map(|s| format!(" · {}×{}", s.width, s.height)).unwrap_or_default();
            let size = bytes.map(|b| format!(" · {:.1} KB", b.len() as f64 / 1024.0)).unwrap_or_default();
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .items_center()
                .child(div().text_xs().text_color(t.muted_foreground).child(format!("{label}{dims}{size}")))
                .child(match bytes {
                    Some(b) => {
                        let image = Arc::new(Image::from_bytes(fmt, b.clone()));
                        div()
                            .p_2()
                            .border_1()
                            .border_color(t.border)
                            .child(img(image).max_w(px(480.)).max_h(px(480.)).object_fit(ObjectFit::Contain))
                            .into_any_element()
                    }
                    None => div().text_sm().text_color(t.muted_foreground).child("(none)").into_any_element(),
                })
        };
        h_flex()
            .id("image-diff")
            .size_full()
            .p_4()
            .gap_4()
            .items_start()
            .overflow_y_scroll()
            .child(side("Before", images.before.as_ref(), cx))
            .child(side("After", images.after.as_ref(), cx))
            .into_any_element()
    }

    fn render_text_diff(&mut self, src: DiffSource, ld: &LoadedDiff, text: &Arc<DiffText>, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.diff_cache.ensure(&ld.diff, text);
        let split = self.diff_split;
        let count = if split { self.diff_cache.split.len() } else { text.lines.len() };
        let widest = if split {
            self.diff_cache.split.iter().position(|(a, b)| *a == Some(self.diff_cache.widest) || *b == Some(self.diff_cache.widest)).unwrap_or(0)
        } else {
            self.diff_cache.widest
        };
        let path = ld.path.clone();
        let selectable = src == DiffSource::Changes;
        let list = uniform_list(
            "diff-lines",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                let Some(ld) = this.diff_for(src) else { return Vec::new() };
                let Some(text) = ld.diff.text().cloned() else { return Vec::new() };
                if ld.path != path {
                    return Vec::new();
                }
                this.diff_cache.ensure(&ld.diff, &text);
                let sel = if selectable { this.line_selection(&ld, &text) } else { None };
                range
                    .map(|ix| {
                        if this.diff_split {
                            let (a, b) = this.diff_cache.split.get(ix).copied().unwrap_or((None, None));
                            this.render_split_row(&ld, &text, ix, a, b, sel.as_deref().map(|v| &v[..]), cx)
                        } else {
                            this.render_unified_row(&ld, &text, ix, sel.as_deref().map(|v| &v[..]), cx)
                        }
                    })
                    .collect()
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(Some(widest))
        .track_scroll(self.diff_scroll.clone())
        .size_full()
        .font_family(cx.theme().mono_font_family.clone())
        .text_size(px(12.5));
        let el = div()
            .size_full()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_drag(cx);
                }),
            )
            .child(list);
        if !selectable {
            return el.into_any_element();
        }
        let view = cx.entity().downgrade();
        let path = ld.path.clone();
        el.context_menu(move |menu, _window, _cx| {
            let p1 = path.clone();
            let p2 = path.clone();
            menu.item(PopupMenuItem::new("Discard selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_discard_lines(p1.clone(), w, cx)))).item(
                PopupMenuItem::new("Open in editor").on_click(on_menu(&view, move |v, _, _| v.send(gh_rustop_state::Action::OpenInEditor(Some(p2.clone()))))),
            )
        })
        .into_any_element()
    }

    /// Text of one diff line with syntax + word highlights.
    fn line_text(&self, ld: &LoadedDiff, text: &DiffText, i: usize, cx: &App) -> StyledText {
        let raw = text.line_str(i);
        let tab = self.state.settings.diffs.tab_width.max(1) as usize;
        let (s, map) = expand_tabs(&raw, tab);
        let kind = text.lines[i].kind;
        let colors = util::diff_colors(cx);
        let mut syn: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
        if let Some(lines) = self.syntax.get(&ld.path, &ld.diff) {
            if let Some(runs) = lines.get(&i) {
                syn = runs
                    .iter()
                    .map(|(r, st)| (remap(r, &map), *st))
                    .filter(|(r, _)| r.end <= s.len() && s.is_char_boundary(r.start) && s.is_char_boundary(r.end))
                    .collect();
            }
        }
        let mut words: Vec<(std::ops::Range<usize>, HighlightStyle)> = Vec::new();
        if matches!(kind, LineKind::Add | LineKind::Delete) {
            if let Some(&p) = self.diff_cache.partner.get(&i) {
                let (old_i, new_i) = if kind == LineKind::Delete { (i, p) } else { (p, i) };
                let old = text.line_str(old_i);
                let new = text.line_str(new_i);
                if old.len() + new.len() < 4000 {
                    let (od, nd) = word_diff(&old, &new);
                    let (ranges, bg) = if kind == LineKind::Delete { (od, colors.del_word) } else { (nd, colors.add_word) };
                    // Whole-line changes aren't worth highlighting word by word.
                    let total: usize = ranges.iter().map(|r| r.len()).sum();
                    if total < raw.len() {
                        words = ranges
                            .into_iter()
                            .map(|r| (remap(&r, &map), HighlightStyle { background_color: Some(bg), ..Default::default() }))
                            .filter(|(r, _)| r.end <= s.len() && s.is_char_boundary(r.start) && s.is_char_boundary(r.end))
                            .collect();
                    }
                }
            }
        }
        let highlights: Vec<_> = if words.is_empty() { syn } else { combine_highlights(syn, words).collect() };
        StyledText::new(SharedString::from(s)).with_highlights(highlights)
    }

    fn line_bg(&self, kind: LineKind, cx: &App) -> Option<Hsla> {
        let c = util::diff_colors(cx);
        match kind {
            LineKind::Add => Some(c.add_bg),
            LineKind::Delete => Some(c.del_bg),
            LineKind::HunkHeader => Some(c.hunk_bg),
            LineKind::Context => None,
        }
    }

    fn render_gutter(&self, text: &DiffText, i: usize, sel: Option<&[bool]>, cx: &mut Context<Self>) -> AnyElement {
        let Some(sel) = sel else { return div().w(px(6.)).h_full().into_any_element() };
        let colors = util::diff_colors(cx);
        let l = &text.lines[i];
        let in_drag = match (self.drag_anchor, self.drag_last) {
            (Some((a, _)), Some(b)) => (a.min(b)..=a.max(b)).contains(&i),
            _ => false,
        };
        let selected = match l.kind {
            LineKind::Add | LineKind::Delete => {
                let s = sel.get(i).copied().unwrap_or(false);
                if in_drag { self.drag_anchor.map(|(_, on)| on).unwrap_or(s) } else { s }
            }
            LineKind::HunkHeader => {
                let h = text.hunk_of_line(i).and_then(|h| text.hunks.get(h));
                h.map(|h| h.body.clone().filter(|j| text.is_change(*j)).all(|j| sel.get(j).copied().unwrap_or(false))).unwrap_or(false)
            }
            LineKind::Context => false,
        };
        let clickable = l.kind != LineKind::Context;
        div()
            .id(("gutter", i))
            .w(px(14.))
            .h_full()
            .flex_none()
            .when(clickable, |el| {
                el.cursor_pointer()
                    .bg(if selected { colors.selected_gutter } else { colors.gutter })
                    .hover(|s| s.opacity(0.8))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.start_drag(i, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                        if ev.pressed_button == Some(MouseButton::Left) && this.drag_anchor.is_some() && this.drag_last != Some(i) {
                            this.drag_last = Some(i);
                            cx.notify();
                        }
                    }))
            })
            .into_any_element()
    }

    fn start_drag(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(ld) = self.diff_for(DiffSource::Changes) else { return };
        let Some(text) = ld.diff.text().cloned() else { return };
        let Some(sel) = self.line_selection(&ld, &text) else { return };
        let l = &text.lines[i];
        if l.kind == LineKind::HunkHeader {
            // Toggle the whole hunk.
            if let Some(h) = text.hunk_of_line(i).and_then(|h| text.hunks.get(h)) {
                let lines: Vec<usize> = h.body.clone().filter(|j| text.is_change(*j)).collect();
                let all = lines.iter().all(|j| sel[*j]);
                self.send(gh_rustop_state::Action::SetLinesSelected { path: ld.path.clone(), lines, on: !all });
            }
            return;
        }
        let on = !sel.get(i).copied().unwrap_or(false);
        self.drag_anchor = Some((i, on));
        self.drag_last = Some(i);
        cx.notify();
    }

    pub fn finish_drag(&mut self, cx: &mut Context<Self>) {
        let (Some((a, on)), Some(b)) = (self.drag_anchor.take(), self.drag_last.take()) else { return };
        let Some(ld) = self.diff_for(DiffSource::Changes) else { return };
        let lines: Vec<usize> = (a.min(b)..=a.max(b)).collect();
        self.send(gh_rustop_state::Action::SetLinesSelected { path: ld.path.clone(), lines, on });
        cx.notify();
    }

    fn line_no(n: Option<u32>, cx: &App) -> Div {
        div().w(px(44.)).flex_none().pr_1().text_right().text_color(cx.theme().muted_foreground).child(n.map(|n| n.to_string()).unwrap_or_default())
    }

    fn render_unified_row(&self, ld: &LoadedDiff, text: &DiffText, i: usize, sel: Option<&[bool]>, cx: &mut Context<Self>) -> AnyElement {
        let l = text.lines[i];
        let bg = self.line_bg(l.kind, cx);
        let marker = match l.kind {
            LineKind::Add => "+",
            LineKind::Delete => "-",
            _ => " ",
        };
        let content: AnyElement = if l.kind == LineKind::HunkHeader {
            div().text_color(cx.theme().muted_foreground).child(text.line_str(i).to_string()).into_any_element()
        } else {
            self.line_text(ld, text, i, cx).into_any_element()
        };
        h_flex()
            .id(("diff-row", i))
            .h(px(ROW_HEIGHT))
            .w_full()
            .whitespace_nowrap()
            .when_some(bg, |el, bg| el.bg(bg))
            .child(self.render_gutter(text, i, sel, cx))
            .child(Self::line_no(l.old_no, cx))
            .child(Self::line_no(l.new_no, cx))
            .child(div().w(px(14.)).flex_none().text_color(cx.theme().muted_foreground).child(marker))
            .child(content)
            .when(l.no_newline, |el| el.child(div().pl_2().text_color(cx.theme().muted_foreground).child("⏎̸ no newline at end")))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_split_row(
        &self,
        ld: &LoadedDiff,
        text: &DiffText,
        ix: usize,
        a: Option<usize>,
        b: Option<usize>,
        sel: Option<&[bool]>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Hunk header spans both columns.
        if let (Some(h), None) = (a, b) {
            if text.lines[h].kind == LineKind::HunkHeader {
                return h_flex()
                    .id(("split-row", ix))
                    .h(px(ROW_HEIGHT))
                    .w_full()
                    .bg(util::diff_colors(cx).hunk_bg)
                    .child(self.render_gutter(text, h, sel, cx))
                    .child(div().pl_2().text_color(cx.theme().muted_foreground).child(text.line_str(h).to_string()))
                    .into_any_element();
            }
        }
        let side = |this: &Self, i: Option<usize>, new_side: bool, cx: &mut Context<Self>| -> AnyElement {
            match i {
                None => div().flex_1().h_full().bg(cx.theme().muted.opacity(0.4)).into_any_element(),
                Some(i) => {
                    let l = text.lines[i];
                    let bg = if l.kind == LineKind::Context { None } else { this.line_bg(l.kind, cx) };
                    let no = if new_side { l.new_no } else { l.old_no };
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .when_some(bg, |el, bg| el.bg(bg))
                        .when(l.kind != LineKind::Context || new_side, |el| {
                            el.child(this.render_gutter(text, i, if l.kind == LineKind::Context { None } else { sel }, cx))
                        })
                        .when(l.kind == LineKind::Context && !new_side, |el| el.child(div().w(px(14.)).flex_none()))
                        .child(Self::line_no(no, cx))
                        .child(this.line_text(ld, text, i, cx))
                        .into_any_element()
                }
            }
        };
        let left = side(self, a.filter(|i| text.lines[*i].kind != LineKind::Add), false, cx);
        let right = side(self, b.filter(|i| text.lines[*i].kind != LineKind::Delete), true, cx);
        h_flex()
            .id(("split-row", ix))
            .h(px(ROW_HEIGHT))
            .w_full()
            .whitespace_nowrap()
            .child(left)
            .child(div().w(px(1.)).h_full().bg(cx.theme().border))
            .child(right)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{expand_tabs, remap};

    #[test]
    fn tabs_expand_and_map() {
        let (s, m) = expand_tabs("a\tb", 4);
        assert_eq!(s, "a   b");
        let m = m.unwrap();
        assert_eq!(m[2], 4);
        assert_eq!(remap(&(2..3), &Some(m)), 4..5);
        assert_eq!(expand_tabs("abc", 4).1, None);
    }
}
