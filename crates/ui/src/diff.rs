//! The diff view (F2): unified and split layouts, word highlights, syntax
//! colours, line/hunk selection in the gutter, expand context, large diffs,
//! images.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use gh_rustop_state::git::ObjectId;
use gh_rustop_state::git::diff::{DiffContent, DiffText, FileDiff, LineKind, word_diff};
use gh_rustop_state::{FileSel, ImagePair, LoadedDiff, Tab, diff_lines_fingerprint};
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::Button;
use gpui_component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme, Disableable, Selectable, Sizable, h_flex, v_flex};

use crate::app_view::{AppView, on_menu};
use crate::diff_row::{DiffCell, DiffRow, Gutter, Highlights};
use crate::history::file_menu_links;
use crate::keymap::{CTX_DIFF, DiffNextLine, DiffPrevLine, DiffToggleHunk, DiffToggleLine, FocusFileList};
use crate::kit::{self, Ico};
use crate::shell::Panel;
use crate::util;

/// Word highlights aren't computed for line pairs longer than this.
const MAX_WORD_DIFF_BYTES: usize = 4000;

/// Images with more pixels than this aren't decoded for the preview: a
/// decoded image takes 4 bytes per pixel, so this caps one side at 64 MB
/// (R-115).
pub const MAX_PREVIEW_PIXELS: u64 = 4096 * 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffSource {
    /// Working tree diff in the Changes tab: lines can be picked.
    Changes,
    /// A commit's file in History.
    History,
    /// A stash's file in the Stashes panel.
    Stash,
    /// A pull request's file: lines can be commented on.
    PullRequest,
}

/// One split-view row: (old side line, new side line), as unified indices.
pub type SplitRow = (Option<usize>, Option<usize>);

/// Per-diff layout data, built once per diff and kept while that diff is
/// shown, so rendering and scrolling never redo it (R-117).
#[derive(Default)]
pub struct DiffCache {
    /// The diff this was built for. Held, so its address can't be reused by
    /// a later diff while the cache still claims it.
    diff: Option<Arc<FileDiff>>,
    pub split: Arc<Vec<SplitRow>>,
    /// Unified line → the split row showing it.
    row_of_line: Vec<usize>,
    /// Paired changed lines (delete ↔ add) for word highlights.
    pub partner: Arc<HashMap<usize, usize>>,
    pub widest: usize,
    /// The split row holding `widest`.
    pub widest_row: usize,
    /// Per-line selection flags for "all changed lines" and "none".
    all_changes: Arc<Vec<bool>>,
    no_changes: Arc<Vec<bool>>,
    /// Changed lines in the order the keyboard cursor visits them.
    unified_order: Arc<Vec<usize>>,
    split_order: Arc<Vec<usize>>,
    /// Word-highlight ranges per changed line, computed the first time the
    /// line is shown; empty when the whole line changed.
    words: HashMap<usize, Arc<[Range<usize>]>>,
}

impl DiffCache {
    pub fn is_for(&self, diff: &Arc<FileDiff>) -> bool {
        self.diff.as_ref().is_some_and(|d| Arc::ptr_eq(d, diff))
    }

    pub fn clear(&mut self) {
        if self.diff.is_some() {
            *self = Self::default();
        }
    }

    pub fn ensure(&mut self, diff: &Arc<FileDiff>, text: &DiffText) {
        if self.is_for(diff) {
            return;
        }
        let n = text.lines.len();
        let mut split = Vec::with_capacity(n);
        let mut row_of_line = vec![0; n];
        let mut partner = HashMap::new();
        let mut widest = 0;
        let mut widest_len = 0;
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
                        for x in [d, a].into_iter().flatten() {
                            row_of_line[x] = split.len();
                        }
                        split.push((d, a));
                    }
                    continue;
                }
                LineKind::Context => {
                    row_of_line[i] = split.len();
                    split.push((Some(i), Some(i)));
                }
                LineKind::HunkHeader => {
                    row_of_line[i] = split.len();
                    split.push((Some(i), None));
                }
            }
            i += 1;
        }
        let kind = |i: usize| text.lines[i].kind;
        self.widest_row = row_of_line.get(widest).copied().unwrap_or(0);
        self.split_order = Arc::new(split_change_order(&split, kind));
        self.unified_order = Arc::new((0..n).filter(|&i| text.is_change(i)).collect());
        self.all_changes = Arc::new((0..n).map(|i| text.is_change(i)).collect());
        self.no_changes = Arc::new(vec![false; n]);
        self.split = Arc::new(split);
        self.row_of_line = row_of_line;
        self.partner = Arc::new(partner);
        self.widest = widest;
        self.words.clear();
        self.diff = Some(diff.clone());
    }

    /// Word highlights for `lines` (and their partners), computed once.
    fn ensure_words(&mut self, text: &DiffText, lines: impl IntoIterator<Item = usize>) {
        for i in lines {
            if self.words.contains_key(&i) {
                continue;
            }
            let Some(&p) = self.partner.get(&i) else { continue };
            let (old_i, new_i) = if text.lines[i].kind == LineKind::Delete { (i, p) } else { (p, i) };
            let old = text.line_str(old_i);
            let new = text.line_str(new_i);
            let (od, nd) = if old.len() + new.len() < MAX_WORD_DIFF_BYTES { word_diff(&old, &new) } else { (Vec::new(), Vec::new()) };
            self.words.insert(old_i, partial_change(od, old.len()));
            self.words.insert(new_i, partial_change(nd, new.len()));
        }
    }

    /// The split row showing unified line `i`.
    pub fn row_of(&self, i: usize) -> usize {
        self.row_of_line.get(i).copied().unwrap_or(0)
    }
}

/// Whole-line changes aren't worth highlighting word by word.
fn partial_change(ranges: Vec<Range<usize>>, line_len: usize) -> Arc<[Range<usize>]> {
    let total: usize = ranges.iter().map(|r| r.len()).sum();
    if total < line_len { ranges.into() } else { Arc::from(Vec::new()) }
}

/// Changed lines in split-view reading order: row by row, old side first.
pub fn split_change_order(split: &[SplitRow], kind: impl Fn(usize) -> LineKind) -> Vec<usize> {
    let mut v = Vec::new();
    for &(a, b) in split {
        v.extend(a.filter(|&a| kind(a) == LineKind::Delete));
        v.extend(b.filter(|&b| kind(b) == LineKind::Add));
    }
    v
}

/// Which gutter a drag point is in: the unified view's, or one side of the
/// split view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Unified,
    Old,
    New,
}

/// A gutter position: a unified line index, or a split row and side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragPoint {
    pub pos: usize,
    pub side: Side,
}

/// A gutter drag in progress, tied to the file and diff it started on so it
/// can never be applied to another one (R-46).
pub struct DiffDrag {
    pub path: String,
    pub diff: Arc<FileDiff>,
    pub split: bool,
    pub anchor: DragPoint,
    pub last: DragPoint,
    pub on: bool,
}

impl DiffDrag {
    pub fn covers(&self, at: DragPoint) -> bool {
        let (lo, hi) = (self.anchor.pos.min(self.last.pos), self.anchor.pos.max(self.last.pos));
        (lo..=hi).contains(&at.pos) && (at.side == Side::Unified || self.anchor.side == at.side || self.last.side == at.side)
    }
}

/// The changed lines a drag from `anchor` to `last` covers. In the split
/// view that's the lines shown in the dragged rows, on the side(s) the drag
/// touched; never the unified-index range between its ends (R-45).
pub fn drag_lines(split: Option<&[SplitRow]>, anchor: DragPoint, last: DragPoint, kind: impl Fn(usize) -> LineKind) -> Vec<usize> {
    let rows = anchor.pos.min(last.pos)..=anchor.pos.max(last.pos);
    let is_change = |i: usize| matches!(kind(i), LineKind::Add | LineKind::Delete);
    let Some(split) = split else { return rows.filter(|&i| is_change(i)).collect() };
    let old = anchor.side == Side::Old || last.side == Side::Old;
    let new = anchor.side == Side::New || last.side == Side::New;
    let mut v = Vec::new();
    for &(a, b) in split.get(*rows.start()..split.len().min(rows.end() + 1)).unwrap_or(&[]) {
        if old {
            v.extend(a.filter(|&a| kind(a) == LineKind::Delete));
        }
        if new {
            v.extend(b.filter(|&b| kind(b) == LineKind::Add));
        }
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// The keyboard cursor in the Changes diff (R-123), tied to its diff.
pub struct DiffCursor {
    path: String,
    diff: Arc<FileDiff>,
    line: usize,
}

/// Moves a cursor through `order` (changed lines in visual order); from no
/// cursor, or one not on a changed line, it starts at the first one.
pub fn step_cursor(order: &[usize], cur: Option<usize>, forward: bool) -> Option<usize> {
    let first = *order.first()?;
    let Some(k) = cur.and_then(|c| order.iter().position(|&x| x == c)) else { return Some(first) };
    Some(if forward { order[(k + 1).min(order.len() - 1)] } else { order[k.saturating_sub(1)] })
}

/// Which side of a diff a line can be linked to on GitHub, and its number
/// there: `true` for the old side. The new side of an uncommitted diff isn't
/// on GitHub, so only its old lines count.
fn linkable_line(kind: LineKind, old_no: Option<u32>, new_no: Option<u32>, uncommitted: bool) -> Option<(bool, u32)> {
    match kind {
        LineKind::HunkHeader => None,
        LineKind::Delete => old_no.map(|n| (true, n)),
        LineKind::Context if uncommitted => old_no.map(|n| (true, n)),
        LineKind::Add if uncommitted => None,
        LineKind::Context | LineKind::Add => new_no.map(|n| (false, n)),
    }
}

/// Whether an image of this size (and frame count, for animated GIFs) is
/// decoded for the preview (R-115). Unknown sizes are left to the decoder.
pub fn preview_fits(dims: Option<(u64, u64)>, frames: u64) -> bool {
    dims.is_none_or(|(w, h)| w.saturating_mul(h).saturating_mul(frames.max(1)) <= MAX_PREVIEW_PIXELS)
}

/// Counts image frames in a GIF stream so animated GIFs can't bypass the
/// pixel budget when GPUI decodes and retains every frame (R-115).
pub fn gif_frame_count(bytes: &[u8]) -> u64 {
    if bytes.len() < 13 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return 1;
    }
    let mut i = 13usize;
    let packed = bytes[10];
    if packed & 0x80 != 0 {
        let gct = 3usize << ((packed & 0x07) + 1);
        i = i.saturating_add(gct);
    }
    let skip_sub_blocks = |buf: &[u8], mut pos: usize| -> Option<usize> {
        loop {
            let len = *buf.get(pos)? as usize;
            pos += 1;
            if len == 0 {
                return Some(pos);
            }
            pos = pos.checked_add(len)?;
            if pos > buf.len() {
                return None;
            }
        }
    };
    let mut frames = 0u64;
    while let Some(&tag) = bytes.get(i) {
        match tag {
            0x3B => break, // trailer
            0x21 => {
                // Extension block: introducer + label + data sub-blocks.
                let Some(next) = i.checked_add(2).and_then(|p| skip_sub_blocks(bytes, p)) else { break };
                i = next;
            }
            0x2C => {
                // Image descriptor (1 + 9 bytes) + optional LCT + LZW min code size + sub-blocks.
                frames = frames.saturating_add(1);
                let Some(&img_packed) = bytes.get(i + 9) else { break };
                let mut pos = i + 10;
                if img_packed & 0x80 != 0 {
                    let lct = 3usize << ((img_packed & 0x07) + 1);
                    pos = pos.saturating_add(lct);
                }
                let Some(next) = pos.checked_add(1).and_then(|p| skip_sub_blocks(bytes, p)) else { break };
                i = next;
            }
            _ => break,
        }
    }
    frames.max(1)
}

/// One side of an image preview.
#[derive(Clone, Default)]
pub enum PreviewSide {
    /// The file doesn't exist on this side (or couldn't be read).
    #[default]
    Missing,
    TooLarge {
        width: u64,
        height: u64,
    },
    Image {
        image: Arc<Image>,
        dims: Option<(u64, u64)>,
        bytes: usize,
    },
}

/// The images shown for the Changes diff. Built once per image pair rather
/// than on every frame, and released from gpui's image cache when another
/// pair replaces them, so viewed images don't pile up decoded (R-115).
#[derive(Default)]
pub struct ImagePreviews {
    pair: Option<Arc<ImagePair>>,
    sides: Option<[PreviewSide; 2]>,
}

fn image_format(ext: &str) -> Option<ImageFormat> {
    Some(match ext {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        "svg" => ImageFormat::Svg,
        "tif" | "tiff" => ImageFormat::Tiff,
        _ => return None,
    })
}

fn preview_side(fmt: ImageFormat, bytes: Option<&Vec<u8>>) -> PreviewSide {
    let Some(b) = bytes else { return PreviewSide::Missing };
    let dims = imagesize::blob_size(b).ok().map(|s| (s.width as u64, s.height as u64));
    let frames = if fmt == ImageFormat::Gif { gif_frame_count(b) } else { 1 };
    if !preview_fits(dims, frames) {
        let (width, height) = dims.unwrap_or_default();
        return PreviewSide::TooLarge { width, height };
    }
    PreviewSide::Image { image: Arc::new(Image::from_bytes(fmt, b.clone())), dims, bytes: b.len() }
}

impl ImagePreviews {
    /// Shows `pair` (None: no images), releasing the previous pair's images.
    pub fn sync(&mut self, pair: Option<&Arc<ImagePair>>, window: &mut Window, cx: &mut App) {
        let same = match (&self.pair, pair) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        for side in self.sides.take().into_iter().flatten() {
            if let PreviewSide::Image { image, .. } = side {
                // Only images already decoded are in the atlas; asking for
                // one still loading doesn't block.
                if let Some(ri) = image.clone().get_render_image(window, cx) {
                    let _ = window.drop_image(ri);
                }
                image.remove_asset(cx);
            }
        }
        self.pair = pair.cloned();
        self.sides = pair.and_then(|p| image_format(&p.ext).map(|fmt| [preview_side(fmt, p.before.as_ref()), preview_side(fmt, p.after.as_ref())]));
    }

    fn sides_for(&self, pair: &Arc<ImagePair>) -> Option<&[PreviewSide; 2]> {
        self.pair.as_ref().filter(|p| Arc::ptr_eq(p, pair))?;
        self.sides.as_ref()
    }
}

/// Expands tabs and returns the new text plus a byte-offset map.
fn expand_tabs(s: &str, width: usize) -> (std::borrow::Cow<'_, str>, Option<Vec<usize>>) {
    if !s.contains('\t') {
        return (std::borrow::Cow::Borrowed(s), None);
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
    (std::borrow::Cow::Owned(out), Some(map))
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
            DiffSource::Stash => r.stash_view.as_ref()?.diff.clone(),
            DiffSource::PullRequest => r.prs.view.as_ref()?.diff.clone(),
        }
    }

    /// Lines picked for the commit, as a per-line flag (None = not selectable).
    fn line_selection(&self, ld: &LoadedDiff, text: &DiffText) -> Option<Arc<Vec<bool>>> {
        let r = self.repo()?;
        let cached = self.diff_cache.is_for(&ld.diff);
        let all = || if cached { self.diff_cache.all_changes.clone() } else { Arc::new((0..text.lines.len()).map(|i| text.is_change(i)).collect()) };
        match r.file_sel(&ld.path) {
            FileSel::All => Some(all()),
            FileSel::None if cached => Some(self.diff_cache.no_changes.clone()),
            FileSel::None => Some(Arc::new(vec![false; text.lines.len()])),
            FileSel::Lines { selected, .. } if selected.len() == text.lines.len() => Some(selected),
            FileSel::Lines { .. } => Some(all()),
        }
    }

    /// The Changes diff's loaded text, when the text diff view is actually
    /// rendered and lines can be picked from it (not `index_only` or image
    /// previews such as SVG, R-123).
    fn changes_text(&self) -> Option<(LoadedDiff, Arc<DiffText>)> {
        let ld = self.diff_for(DiffSource::Changes)?;
        if ld.index_only || ld.images.is_some() {
            return None;
        }
        let text = ld.diff.text()?.clone();
        Some((ld, text))
    }

    /// The commit, path and line number to link to for the diff line at `pos`.
    fn link_at(&self, src: DiffSource, pos: Point<Pixels>) -> Option<(ObjectId, String, u32)> {
        let ld = self.diff_for(src)?;
        let text = ld.diff.text()?;
        let (bounds, offset, width) = {
            let s = self.diff_scroll.0.borrow();
            let size = s.last_item_size?;
            (s.base_handle.bounds(), s.base_handle.offset(), size.item.width.max(size.contents.width))
        };
        if !bounds.contains(&pos) || !self.diff_cache.is_for(&ld.diff) {
            return None;
        }
        let at = pos - bounds.origin - offset;
        let row = (at.y / self.metrics().diff_row) as usize;
        let i = if self.diff_split {
            let (old, new) = *self.diff_cache.split.get(row)?;
            if at.x < width / 2. { old? } else { new? }
        } else {
            row
        };
        let l = text.lines.get(i)?;
        let (old_side, line) = linkable_line(l.kind, l.old_no, l.new_no, src == DiffSource::Changes)?;
        let old_path = || ld.old_path.clone().unwrap_or_else(|| ld.path.clone());
        match src {
            DiffSource::Changes => Some((self.head_revision()?, old_path(), line)),
            DiffSource::History => {
                let info = &self.repo()?.history.as_ref()?.detail.as_ref()?.info;
                let commit = if old_side { info.parents.first()? } else { &info.id };
                Some((ObjectId::from_hex(commit.as_bytes()).ok()?, if old_side { old_path() } else { ld.path.clone() }, line))
            }
            DiffSource::Stash | DiffSource::PullRequest => None,
        }
    }

    /// The keyboard cursor's line, while it belongs to the diff on screen.
    fn diff_cursor_line(&self) -> Option<usize> {
        let c = self.diff_cursor.as_ref()?;
        let ld = self.diff_for(DiffSource::Changes)?;
        (ld.path == c.path && Arc::ptr_eq(&ld.diff, &c.diff)).then_some(c.line)
    }

    /// Forgets a drag or cursor whose diff isn't the one on screen any more
    /// (another file, or the file reloaded), and keeps image previews in
    /// step with the Changes diff (R-46, R-115).
    pub fn sync_diff_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ld = self.diff_for(DiffSource::Changes);
        let current = |path: &str, diff: &Arc<FileDiff>| ld.as_ref().is_some_and(|ld| ld.path == path && Arc::ptr_eq(&ld.diff, diff));
        // R-46: leaving the Changes tab unmounts the diff's mouse-up handlers,
        // so drop any in-progress drag instead of letting it survive the switch.
        if self.state.tab != Tab::Changes || self.diff_drag.as_ref().is_some_and(|d| !current(&d.path, &d.diff)) {
            self.diff_drag = None;
        }
        if self.diff_cursor.as_ref().is_some_and(|c| !current(&c.path, &c.diff)) {
            self.diff_cursor = None;
        }
        let images = ld.as_ref().and_then(|ld| ld.images.as_ref());
        self.image_previews.sync(images, window, cx);
    }

    /// `Right` from the file list: keyboard focus to the Changes diff (R-123).
    pub fn focus_diff(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.tab != Tab::Changes || self.changes_text().is_none() {
            return;
        }
        self.diff_focus.focus(window);
        if self.diff_cursor_line().is_none() {
            self.move_diff_cursor(true, cx);
        }
        cx.notify();
    }

    fn move_diff_cursor(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some((ld, text)) = self.changes_text() else { return };
        self.diff_cache.ensure(&ld.diff, &text);
        let order = if self.diff_split { self.diff_cache.split_order.clone() } else { self.diff_cache.unified_order.clone() };
        let Some(line) = step_cursor(&order, self.diff_cursor_line(), forward) else { return };
        let row = if self.diff_split { self.diff_cache.row_of(line) } else { line };
        self.diff_cursor = Some(DiffCursor { path: ld.path.clone(), diff: ld.diff.clone(), line });
        self.diff_scroll.scroll_to_item(row, ScrollStrategy::Center);
        cx.notify();
    }

    fn toggle_cursor_line(&mut self, cx: &mut Context<Self>) {
        let Some(line) = self.diff_cursor_line() else { return self.move_diff_cursor(true, cx) };
        let Some((ld, text)) = self.changes_text() else { return };
        let Some(sel) = self.line_selection(&ld, &text) else { return };
        if text.is_change(line) {
            let on = !sel.get(line).copied().unwrap_or(false);
            let fingerprint = diff_lines_fingerprint(&text);
            self.send(gh_rustop_state::Action::SetLinesSelected { path: ld.path.clone(), lines: vec![line], on, fingerprint });
        }
    }

    fn toggle_cursor_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(line) = self.diff_cursor_line() else { return self.move_diff_cursor(true, cx) };
        let Some((ld, text)) = self.changes_text() else { return };
        self.toggle_hunk(&ld, &text, line);
    }

    /// Picks or unpicks every changed line of the hunk holding `line`.
    fn toggle_hunk(&self, ld: &LoadedDiff, text: &DiffText, line: usize) {
        let Some(sel) = self.line_selection(ld, text) else { return };
        if let Some(h) = text.hunk_of_line(line).and_then(|h| text.hunks.get(h)) {
            let lines: Vec<usize> = h.body.clone().filter(|j| text.is_change(*j)).collect();
            let all = lines.iter().all(|j| sel.get(*j).copied().unwrap_or(false));
            let fingerprint = diff_lines_fingerprint(text);
            self.send(gh_rustop_state::Action::SetLinesSelected { path: ld.path.clone(), lines, on: !all, fingerprint });
        }
    }

    pub fn render_diff(&mut self, src: DiffSource, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(ld) = self.diff_for(src) else {
            return crate::kit::empty_state(crate::kit::Ico::FileDiff, "Select a file to see its changes", None, self.palette(cx), self.metrics())
                .into_any_element();
        };
        let header = self.render_diff_header(&ld, src, cx);
        let body: AnyElement = if ld.index_only {
            self.diff_state(
                Ico::Info,
                "Only the index differs",
                "This file was staged by another tool. Its working copy matches the last commit, so there's nothing to commit here.",
                cx,
            )
        } else if let Some(images) = ld.images.clone() {
            self.render_images(&images, cx)
        } else {
            match &ld.diff.content {
                DiffContent::Text(text) => {
                    let text = text.clone();
                    if src == DiffSource::PullRequest {
                        self.render_pr_diff(&ld, &text, window, cx)
                    } else {
                        self.render_text_diff(src, &ld, &text, window, cx)
                    }
                }
                DiffContent::Binary => self.diff_state(Ico::File, "Binary file", "Binary files aren't shown.", cx),
                DiffContent::Empty => {
                    if ld.diff.mode_changed() {
                        self.diff_state(Ico::Info, "Mode changed", &format!("File mode changed from {:o} to {:o}.", ld.diff.old_mode, ld.diff.new_mode), cx)
                    } else {
                        self.diff_state(Ico::Info, "No changes to show", "", cx)
                    }
                }
                DiffContent::Submodule { old, new } => {
                    let o = old.as_deref().map(util::short).unwrap_or("(none)");
                    let n = new.as_deref().map(util::short).unwrap_or("(none)");
                    self.diff_state(Ico::GitCommit, "Submodule changed", &format!("Its commit changed: {o} → {n}"), cx)
                }
                DiffContent::TooLarge { bytes, lines } => crate::kit::empty_state(
                    Ico::FileDiff,
                    "This diff is large",
                    Some(format!("{} lines, {:.1} MB.", lines, *bytes as f64 / 1_048_576.0).into()),
                    self.palette(cx),
                    self.metrics(),
                )
                .child(
                    Button::new("load-large")
                        .small()
                        .label("Load diff")
                        .when(src == DiffSource::History, |b| b.disabled(true).tooltip("Large commit diffs aren't loaded in History"))
                        .when(src == DiffSource::Stash, |b| b.disabled(true).tooltip("Large diffs aren't loaded in Stashes"))
                        .when(src == DiffSource::PullRequest, |b| b.disabled(true).tooltip("Large diffs aren't loaded in Pull requests"))
                        .on_click(cx.listener(|this, _, _, _| this.send(gh_rustop_state::Action::LoadLargeDiff))),
                )
                .into_any_element(),
            }
        };
        v_flex().size_full().min_w_0().child(header).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn diff_state(&self, i: Ico, title: &'static str, detail: &str, cx: &mut Context<Self>) -> AnyElement {
        let detail = (!detail.is_empty()).then(|| SharedString::from(detail.to_string()));
        crate::kit::empty_state(i, title, detail, self.palette(cx), self.metrics()).into_any_element()
    }

    fn render_diff_header(&self, ld: &LoadedDiff, src: DiffSource, cx: &mut Context<Self>) -> AnyElement {
        let p = self.palette(cx);
        let m = self.metrics();
        let text = ld.diff.text();
        let path = ld.path.clone();
        let hide_ws = self.state.settings.diffs.hide_whitespace;
        let changes = src == DiffSource::Changes;
        // The file tab names a Changes file, so the header only names the
        // path in History, or while another tab's diff is still loading.
        let show_name = !changes || self.repo().and_then(|r| r.selected_file.as_deref()) != Some(ld.path.as_str());
        let revision = match src {
            DiffSource::Changes => self.head_revision(),
            DiffSource::History => self.repo().and_then(|r| r.history.as_ref()?.selected),
            DiffSource::Stash | DiffSource::PullRequest => None,
        };
        let selected_pr_file = self.pr_view().and_then(|v| v.selected_file).filter(|_| src == DiffSource::PullRequest);
        let history_path = if changes { ld.old_path.clone().unwrap_or_else(|| path.clone()) } else { path.clone() };
        let hunks = text.map(|t| t.hunks.len()).unwrap_or(0);
        let name = match &ld.old_path {
            Some(o) if o != &ld.path => format!("{o} → {}", ld.path),
            _ => ld.path.clone(),
        };
        h_flex()
            .flex_none()
            .w_full()
            .h(m.diff_header)
            .pl_3()
            .pr_1()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .text_size(m.small)
            .when_some(text, |el, t| {
                el.child(div().flex_none().text_color(p.ok).child(format!("+{}", t.added())))
                    .child(div().flex_none().text_color(p.bad).child(format!("−{}", t.deleted())))
                    .child(div().flex_none().text_color(p.faint).child(if hunks == 1 { "· 1 hunk".to_string() } else { format!("· {hunks} hunks") }))
            })
            .when(ld.diff.mode_changed(), |el| {
                el.child(div().flex_none().text_color(p.warn).child(format!("mode {:o} → {:o}", ld.diff.old_mode, ld.diff.new_mode)))
            })
            .child(div().flex_1().min_w_0().truncate().text_color(p.faint).when(show_name, |el| el.child(name)))
            .when_some(revision, |el, rev| {
                el.child(
                    kit::icon_button("diff-history", Ico::History, self.tip("File history and blame"))
                        .on_click(cx.listener(move |this, _, w, cx| this.open_file_history(rev, history_path.clone(), false, w, cx))),
                )
            })
            .child(kit::segmented("diff-layout", &["Unified", "Split"], usize::from(self.diff_split), p, m, {
                let view = cx.entity().downgrade();
                move |i, _, cx| {
                    let _ = view.update(cx, |v, cx| {
                        v.diff_split = i == 1;
                        cx.notify();
                    });
                }
            }))
            .child(
                kit::icon_button(
                    "ws-toggle",
                    Ico::Pilcrow,
                    self.tip(if hide_ws { "Show whitespace changes" } else { "Hide whitespace changes (line picking is off while hidden)" }),
                )
                .selected(hide_ws)
                .on_click(cx.listener(move |this, _, _, _| {
                    let mut s = (*this.state.settings).clone();
                    s.diffs.hide_whitespace = !s.diffs.hide_whitespace;
                    this.send(gh_rustop_state::Action::UpdateSettings(Box::new(s)));
                    this.send(gh_rustop_state::Action::RefreshStatus);
                    if let Some(i) = selected_pr_file {
                        this.send(gh_rustop_state::Action::SelectPrFile(i));
                    }
                })),
            )
            .when(changes && text.is_some(), |el| {
                el.child(
                    kit::icon_button("more-context", Ico::UnfoldVertical, self.tip("Show 10 more lines around each change"))
                        .on_click(cx.listener(|this, _, _, _| this.send(gh_rustop_state::Action::ContextExpand { lines: 10 }))),
                )
            })
            .when(changes, |el| {
                el.child(
                    kit::icon_button("open-file", Ico::Code, self.tip("Open in editor"))
                        .on_click(cx.listener(move |this, _, _, _| this.send(gh_rustop_state::Action::OpenInEditor(Some(path.clone()))))),
                )
            })
            .into_any_element()
    }

    fn render_images(&self, images: &Arc<ImagePair>, cx: &mut Context<Self>) -> AnyElement {
        if image_format(&images.ext).is_none() {
            return self.diff_state(Ico::File, "No preview", "Image preview isn't available for this format.", cx);
        }
        // Built in `on_state`, off the render path (R-115).
        let Some(sides) = self.image_previews.sides_for(images) else { return self.diff_state(Ico::File, "Loading preview…", "", cx) };
        let side = |label: &'static str, side: &PreviewSide, cx: &mut Context<Self>| {
            let t = crate::kit::palette(cx);
            let (info, body): (String, AnyElement) = match side {
                PreviewSide::Missing => (String::new(), div().text_sm().text_color(t.muted).child("(none)").into_any_element()),
                PreviewSide::TooLarge { width, height } => {
                    (format!(" · {width}×{height}"), div().text_sm().text_color(t.muted).child("Too large to preview").into_any_element())
                }
                PreviewSide::Image { image, dims, bytes } => (
                    format!("{} · {:.1} KB", dims.map(|(w, h)| format!(" · {w}×{h}")).unwrap_or_default(), *bytes as f64 / 1024.0),
                    div()
                        .p_2()
                        .border_1()
                        .border_color(t.border)
                        .child(img(image.clone()).max_w(px(480.)).max_h(px(480.)).object_fit(ObjectFit::Contain))
                        .into_any_element(),
                ),
            };
            v_flex().flex_1().min_w_0().gap_1().items_center().child(div().text_xs().text_color(t.muted).child(format!("{label}{info}"))).child(body)
        };
        h_flex()
            .id("image-diff")
            .size_full()
            .p_4()
            .gap_4()
            .items_start()
            .overflow_y_scroll()
            .child(side("Before", &sides[0], cx))
            .child(side("After", &sides[1], cx))
            .into_any_element()
    }

    fn render_text_diff(&mut self, src: DiffSource, ld: &LoadedDiff, text: &Arc<DiffText>, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.diff_cache.ensure(&ld.diff, text);
        let split = self.diff_split;
        let count = if split { self.diff_cache.split.len() } else { text.lines.len() };
        let widest = if split { self.diff_cache.widest_row } else { self.diff_cache.widest };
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
                // R-117: word highlights for the rows in view, once per line.
                if this.diff_split {
                    let rows = this.diff_cache.split.clone();
                    let lines = rows.get(range.start..range.end.min(rows.len())).unwrap_or(&[]).iter().flat_map(|(a, b)| [*a, *b]).flatten();
                    this.diff_cache.ensure_words(&text, lines);
                } else {
                    this.diff_cache.ensure_words(&text, range.start..range.end.min(text.lines.len()));
                }
                let sel = if selectable { this.line_selection(&ld, &text) } else { None };
                range
                    .map(|ix| {
                        if this.diff_split {
                            let (a, b) = this.diff_cache.split.get(ix).copied().unwrap_or((None, None));
                            this.render_split_row(&ld, &text, ix, a, b, sel.as_deref().map(|v| &v[..]), cx).into_any_element()
                        } else {
                            this.render_unified_row(&ld, &text, ix, sel.as_deref().map(|v| &v[..]), cx).into_any_element()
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
        .text_size(self.metrics().diff_text);
        let el = div()
            .id("diff-body")
            .size_full()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_drag(cx);
                }),
            )
            // R-46: a drag released outside the diff ends here too, not on
            // the next mouse-up over some other diff.
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_drag(cx);
                }),
            )
            .child(list);
        let view = cx.entity().downgrade();
        if src == DiffSource::History {
            return el.context_menu(move |menu, window, cx| line_menu_links(menu, &view, src, window, cx)).into_any_element();
        }
        if !selectable {
            return el.into_any_element();
        }
        // R-123: keyboard line picking while the diff has focus.
        let el = el
            .key_context(CTX_DIFF)
            .track_focus(&self.diff_focus)
            .on_action(cx.listener(|this, _: &DiffNextLine, _, cx| this.move_diff_cursor(true, cx)))
            .on_action(cx.listener(|this, _: &DiffPrevLine, _, cx| this.move_diff_cursor(false, cx)))
            .on_action(cx.listener(|this, _: &DiffToggleLine, _, cx| this.toggle_cursor_line(cx)))
            .on_action(cx.listener(|this, _: &DiffToggleHunk, _, cx| this.toggle_cursor_hunk(cx)))
            .on_action(cx.listener(|this, _: &FocusFileList, window, cx| {
                this.list_focus.focus(window);
                cx.notify();
            }));
        let path = ld.path.clone();
        el.context_menu(move |menu, window, cx| {
            let (p0, p1, p2) = (path.clone(), path.clone(), path.clone());
            let menu = menu
                .item(PopupMenuItem::new("Stash selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_stash_selected(Some(p0.clone()), w, cx))))
                .item(PopupMenuItem::new("Discard selected lines…").on_click(on_menu(&view, move |v, w, cx| v.request_discard_lines(p1.clone(), w, cx))))
                .item(
                    PopupMenuItem::new("Open in editor")
                        .on_click(on_menu(&view, move |v, _, _| v.send(gh_rustop_state::Action::OpenInEditor(Some(p2.clone()))))),
                );
            line_menu_links(menu, &view, src, window, cx)
        })
        .into_any_element()
    }

    /// Text of one diff line with syntax + word highlights.
    fn line_text(&self, ld: &LoadedDiff, text: &DiffText, i: usize, cx: &App) -> (SharedString, Highlights) {
        let raw = text.line_str(i);
        let tab = self.state.settings.diffs.tab_width.max(1) as usize;
        let (s, map) = expand_tabs(&raw, tab);
        let kind = text.lines[i].kind;
        let s_len = s.len();
        let mut syn = Highlights::new();
        if let Some(lines) = self.syntax.get(&ld.path, &ld.diff) {
            for (r, st) in lines.line(i) {
                let mr = remap(&r, &map);
                if mr.end <= s_len && s.is_char_boundary(mr.start) && s.is_char_boundary(mr.end) {
                    syn.push((mr, st));
                }
            }
        }
        let mut words = Highlights::new();
        if matches!(kind, LineKind::Add | LineKind::Delete) && self.diff_cache.is_for(&ld.diff) {
            // Computed once per line by `ensure_words` (R-117).
            if let Some(ranges) = self.diff_cache.words.get(&i) {
                if !ranges.is_empty() {
                    let colors = util::diff_colors(cx);
                    let bg = if kind == LineKind::Delete { colors.del_word } else { colors.add_word };
                    words.reserve(ranges.len());
                    for r in ranges.iter() {
                        let mr = remap(r, &map);
                        if mr.end <= s_len && s.is_char_boundary(mr.start) && s.is_char_boundary(mr.end) {
                            words.push((mr, HighlightStyle { background_color: Some(bg), ..Default::default() }));
                        }
                    }
                }
            }
        }
        let highlights = match (syn.is_empty(), words.is_empty()) {
            (_, true) => syn,
            (true, false) => words,
            (false, false) => combine_highlights(syn, words).collect(),
        };
        (SharedString::from(s.into_owned()), highlights)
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

    /// The line-number gutter. In the Changes diff a picked line gets a
    /// 3 px accent bar at its left edge; clicking or dragging over changed
    /// lines picks them.
    fn gutter(&self, text: &DiffText, i: usize, at: DragPoint, sel: Option<&[bool]>, numbers: Vec<Option<u32>>, cx: &App) -> Gutter {
        let p = self.palette(cx);
        let Some(sel) = sel else { return self.comment_gutter(text, i, at, numbers, cx) };
        let l = &text.lines[i];
        // A drag only shows on the diff and layout it started on (R-46).
        let drag = self.diff_drag.as_ref().filter(|d| d.split == self.diff_split && self.is_changes_diff(&d.path, &d.diff));
        let in_drag = drag.is_some_and(|d| d.covers(at));
        let selected = match l.kind {
            LineKind::Add | LineKind::Delete => {
                let s = sel.get(i).copied().unwrap_or(false);
                if in_drag { drag.map(|d| d.on).unwrap_or(s) } else { s }
            }
            LineKind::HunkHeader => {
                let h = text.hunk_of_line(i).and_then(|h| text.hunks.get(h));
                h.map(|h| h.body.clone().filter(|j| text.is_change(*j)).all(|j| sel.get(j).copied().unwrap_or(false))).unwrap_or(false)
            }
            LineKind::Context => false,
        };
        Gutter {
            numbers,
            bar: selected.then_some(p.accent),
            bg: (self.diff_cursor_line() == Some(i)).then(|| p.accent.opacity(0.22)),
            hover_bg: Some(p.s3.opacity(0.6)),
            pick: (l.kind != LineKind::Context).then_some((i, at)),
            plus: None,
        }
    }

    /// True while `path`/`diff` is the Changes diff on screen.
    fn is_changes_diff(&self, path: &str, diff: &Arc<FileDiff>) -> bool {
        self.diff_for(DiffSource::Changes).is_some_and(|ld| ld.path == path && Arc::ptr_eq(&ld.diff, diff))
    }

    pub(crate) fn start_drag(&mut self, i: usize, at: DragPoint, cx: &mut Context<Self>) {
        if self.panel() == Panel::PullRequests {
            return self.start_line_drag(at, cx);
        }
        let Some((ld, text)) = self.changes_text() else { return };
        let Some(sel) = self.line_selection(&ld, &text) else { return };
        let l = &text.lines[i];
        if l.kind == LineKind::HunkHeader {
            self.toggle_hunk(&ld, &text, i);
            return;
        }
        let on = !sel.get(i).copied().unwrap_or(false);
        self.diff_cursor = Some(DiffCursor { path: ld.path.clone(), diff: ld.diff.clone(), line: i });
        self.diff_drag = Some(DiffDrag { path: ld.path.clone(), diff: ld.diff.clone(), split: self.diff_split, anchor: at, last: at, on });
        cx.notify();
    }

    /// The mouse moved over another gutter with the button down.
    pub(crate) fn drag_to(&mut self, at: DragPoint, cx: &mut Context<Self>) {
        let drag = if self.panel() == Panel::PullRequests { &mut self.pr.drag } else { &mut self.diff_drag };
        if let Some(d) = drag.as_mut().filter(|d| d.last != at) {
            d.last = at;
            cx.notify();
        }
    }

    pub fn finish_drag(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.diff_drag.take() else { return };
        cx.notify();
        // R-46: only ever applied to the diff (and layout) it started on.
        let Some((ld, text)) = self.changes_text() else { return };
        if ld.path != d.path || !Arc::ptr_eq(&ld.diff, &d.diff) || d.split != self.diff_split {
            return;
        }
        self.diff_cache.ensure(&ld.diff, &text);
        let split = d.split.then(|| self.diff_cache.split.clone());
        let lines = drag_lines(split.as_deref().map(|v| &v[..]), d.anchor, d.last, |i| text.lines[i].kind);
        if !lines.is_empty() {
            let fingerprint = diff_lines_fingerprint(&text);
            self.send(gh_rustop_state::Action::SetLinesSelected { path: ld.path.clone(), lines, on: d.on, fingerprint });
        }
    }

    /// Word highlights for a row of the diff.
    pub(crate) fn ensure_row_words(&mut self, text: &DiffText, row: usize) {
        let lines = if self.diff_split { self.diff_cache.split.get(row).copied().unwrap_or_default() } else { (Some(row), None) };
        self.diff_cache.ensure_words(text, [lines.0, lines.1].into_iter().flatten());
    }

    fn diff_row(&self, cells: Vec<Option<DiffCell>>, cx: &mut Context<Self>) -> DiffRow {
        let p = self.palette(cx);
        let (view, height) = (cx.weak_entity(), self.metrics().diff_row);
        let (scroll_x, min_width) = (px(0.), px(0.));
        DiffRow { view, height, cells, faint: p.faint, muted: p.muted, blank: p.s2.opacity(0.4), divider: p.border, scroll_x, min_width }
    }

    pub(crate) fn render_unified_row(&self, ld: &LoadedDiff, text: &DiffText, i: usize, sel: Option<&[bool]>, cx: &mut Context<Self>) -> DiffRow {
        let l = text.lines[i];
        let header = l.kind == LineKind::HunkHeader;
        let (line, highlights) = if header { (text.line_str(i).to_string().into(), Vec::new()) } else { self.line_text(ld, text, i, cx) };
        let cell = DiffCell {
            bg: self.line_bg(l.kind, cx),
            gutter: self.gutter(text, i, DragPoint { pos: i, side: Side::Unified }, sel, vec![l.old_no, l.new_no], cx),
            indent: px(14.),
            marker: match l.kind {
                LineKind::Add => "+",
                LineKind::Delete => "-",
                _ => "",
            },
            text: line,
            highlights,
            text_color: header.then(|| self.palette(cx).muted),
            note: if l.no_newline { "⏎̸ no newline at end" } else { "" },
        };
        self.diff_row(vec![Some(cell)], cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_split_row(
        &self,
        ld: &LoadedDiff,
        text: &DiffText,
        ix: usize,
        a: Option<usize>,
        b: Option<usize>,
        sel: Option<&[bool]>,
        cx: &mut Context<Self>,
    ) -> DiffRow {
        // Hunk header spans both columns.
        if let (Some(h), None) = (a, b)
            && text.lines[h].kind == LineKind::HunkHeader
        {
            let cell = DiffCell {
                bg: self.line_bg(LineKind::HunkHeader, cx),
                gutter: self.gutter(text, h, DragPoint { pos: ix, side: Side::Old }, sel, vec![None], cx),
                indent: px(8.),
                text: text.line_str(h).to_string().into(),
                text_color: Some(self.palette(cx).muted),
                ..Default::default()
            };
            return self.diff_row(vec![Some(cell)], cx);
        }
        let cell = |i: usize, side: Side| {
            let l = text.lines[i];
            let no = if side == Side::New { l.new_no } else { l.old_no };
            let sel = sel.filter(|_| l.kind != LineKind::Context);
            let (line, highlights) = self.line_text(ld, text, i, cx);
            DiffCell {
                bg: self.line_bg(l.kind, cx),
                gutter: self.gutter(text, i, DragPoint { pos: ix, side }, sel, vec![no], cx),
                text: line,
                highlights,
                ..Default::default()
            }
        };
        let left = a.filter(|i| text.lines[*i].kind != LineKind::Add).map(|i| cell(i, Side::Old));
        let right = b.filter(|i| text.lines[*i].kind != LineKind::Delete).map(|i| cell(i, Side::New));
        self.diff_row(vec![left, right], cx)
    }
}

/// Links to the diff line right-clicked, when it's in a commit on GitHub.
fn line_menu_links(menu: PopupMenu, view: &WeakEntity<AppView>, src: DiffSource, window: &Window, cx: &App) -> PopupMenu {
    let pos = window.mouse_position();
    match view.read_with(cx, |v, _| v.link_at(src, pos)) {
        Ok(Some((commit, path, line))) => file_menu_links(menu, view, commit, &path, Some(line), cx),
        _ => menu,
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{
        DiffCache, DragPoint, MAX_PREVIEW_PIXELS, Side, drag_lines, expand_tabs, gif_frame_count, linkable_line, preview_fits, remap, split_change_order,
        step_cursor,
    };
    use gh_rustop_state::git::diff::{DiffContent, FileDiff, RawStatus, parse_hunks};
    use std::sync::Arc;

    fn file_diff(patch: &[u8]) -> Arc<FileDiff> {
        Arc::new(FileDiff {
            old_path: "f".into(),
            new_path: "f".into(),
            status: RawStatus::Modified,
            old_mode: 0o100644,
            new_mode: 0o100644,
            content: DiffContent::Text(Arc::new(parse_hunks(patch))),
        })
    }

    // Lines: 0 @@, 1 ctx, 2 -a, 3 -b, 4 -c, 5 +A, 6 +B, 7 ctx.
    const PATCH: &[u8] = b"@@ -1,5 +1,4 @@\n x\n-a\n-b\n-c\n+A\n+B\n y\n";

    fn cache() -> (Arc<FileDiff>, DiffCache) {
        let fd = file_diff(PATCH);
        let mut c = DiffCache::default();
        c.ensure(&fd, fd.text().unwrap());
        (fd, c)
    }

    #[::core::prelude::v1::test]
    fn split_rows_pair_deletes_with_adds() {
        let (_, c) = cache();
        assert_eq!(*c.split, vec![(Some(0), None), (Some(1), Some(1)), (Some(2), Some(5)), (Some(3), Some(6)), (Some(4), None), (Some(7), Some(7))]);
        assert_eq!((c.row_of(2), c.row_of(5), c.row_of(6), c.row_of(4), c.row_of(7)), (2, 2, 3, 4, 5));
    }

    // R-45: a split drag covers the lines shown in the dragged rows, not the
    // unified range between its ends.
    #[::core::prelude::v1::test]
    fn split_drag_selects_the_rows_shown() {
        let (fd, c) = cache();
        let t = fd.text().unwrap().clone();
        let kind = |i: usize| t.lines[i].kind;
        let p = |pos, side| DragPoint { pos, side };
        // Old side of row 2 to new side of row 3: -a +A -b +B, but not -c.
        assert_eq!(drag_lines(Some(&c.split), p(2, Side::Old), p(3, Side::New), kind), vec![2, 3, 5, 6]);
        // Old side only, rows 2..=3: -a -b.
        assert_eq!(drag_lines(Some(&c.split), p(2, Side::Old), p(3, Side::Old), kind), vec![2, 3]);
        // New side only, rows 3..=5: +B (row 4's new side is empty).
        assert_eq!(drag_lines(Some(&c.split), p(5, Side::New), p(3, Side::New), kind), vec![6]);
        // Unified: the index range, changed lines only.
        assert_eq!(drag_lines(None, p(1, Side::Unified), p(5, Side::Unified), kind), vec![2, 3, 4, 5]);
        // Rows past the end are ignored.
        assert_eq!(drag_lines(Some(&c.split), p(4, Side::Old), p(99, Side::Old), kind), vec![4]);
    }

    #[::core::prelude::v1::test]
    fn links_only_to_lines_that_are_in_a_commit() {
        let t = file_diff(PATCH).text().unwrap().clone();
        let link = |i: usize, uncommitted| linkable_line(t.lines[i].kind, t.lines[i].old_no, t.lines[i].new_no, uncommitted);
        // Lines: 0 @@, 1 ctx, 2 -a, 5 +A, 7 ctx (5 before, 4 after).
        assert_eq!([0, 1, 2, 5, 7].map(|i| link(i, false)), [None, Some((false, 1)), Some((true, 2)), Some((false, 2)), Some((false, 4))]);
        assert_eq!([0, 1, 2, 5, 7].map(|i| link(i, true)), [None, Some((true, 1)), Some((true, 2)), None, Some((true, 5))]);
    }

    // R-123: the keyboard cursor walks changed lines in on-screen order.
    #[::core::prelude::v1::test]
    fn cursor_walks_changed_lines_in_visual_order() {
        let (fd, c) = cache();
        let t = fd.text().unwrap().clone();
        let order = split_change_order(&c.split, |i| t.lines[i].kind);
        assert_eq!(order, vec![2, 5, 3, 6, 4]);
        assert_eq!(*c.unified_order, vec![2, 3, 4, 5, 6]);
        assert_eq!(step_cursor(&order, None, true), Some(2));
        assert_eq!(step_cursor(&order, None, false), Some(2));
        assert_eq!(step_cursor(&order, Some(2), true), Some(5));
        assert_eq!(step_cursor(&order, Some(5), false), Some(2));
        assert_eq!(step_cursor(&order, Some(4), true), Some(4));
        assert_eq!(step_cursor(&order, Some(2), false), Some(2));
        assert_eq!(step_cursor(&order, Some(7), true), Some(2));
        assert_eq!(step_cursor(&[], Some(1), true), None);
    }

    // R-117: the layout is built once per diff and kept for that diff only.
    #[::core::prelude::v1::test]
    fn cache_is_kept_per_diff_and_words_are_computed_once() {
        let (fd, mut c) = cache();
        let t = fd.text().unwrap().clone();
        let split = c.split.clone();
        c.ensure(&fd, &t);
        assert!(Arc::ptr_eq(&split, &c.split), "rebuilt for the same diff");
        c.ensure_words(&t, [2]);
        assert!(c.words.contains_key(&2) && c.words.contains_key(&5), "pair computed together");
        assert!(!c.words.contains_key(&4), "unpaired line has no words");
        // Same content, new diff: rebuilt, words dropped.
        let other = file_diff(PATCH);
        c.ensure(&other, other.text().unwrap());
        assert!(c.is_for(&other) && !c.is_for(&fd));
        assert!(!Arc::ptr_eq(&split, &c.split));
        assert!(c.words.is_empty());
    }

    // R-115: huge images (and multi-frame animated GIFs) aren't decoded for the preview.
    #[::core::prelude::v1::test]
    fn huge_images_are_not_previewed() {
        assert!(preview_fits(None, 1));
        assert!(preview_fits(Some((1920, 1080)), 1));
        assert!(preview_fits(Some((4096, 4096)), 1));
        assert!(!preview_fits(Some((5000, 5000)), 1));
        assert!(!preview_fits(Some((u64::MAX, 2)), 1));
        assert!(preview_fits(Some((2048, 2048)), 4));
        assert!(!preview_fits(Some((2048, 2048)), 5));
        assert_eq!(MAX_PREVIEW_PIXELS * 4, 64 * 1024 * 1024);

        // Minimal 3-frame GIF89a (no GCT, 1x1 frames).
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&[1, 0, 1, 0, 0, 0, 0]); // LSD
        for _ in 0..3 {
            gif.push(0x21); // GCE extension
            gif.push(0xF9);
            gif.extend_from_slice(&[4, 0, 0, 0, 0, 0]);
            gif.push(0x2C); // Image descriptor
            gif.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0, 0]);
            gif.extend_from_slice(&[2, 2, 0x4C, 0x01, 0]); // LZW + sub-block + term
        }
        gif.push(0x3B);
        assert_eq!(gif_frame_count(&gif), 3);
    }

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
