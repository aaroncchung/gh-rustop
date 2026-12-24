//! One row of the diff as a single element. Scrolling redraws every row on
//! screen, and laying out each one as nested flex boxes was over half of
//! that work; here the cells sit at fixed offsets, so only text is measured.

use std::ops::Range;

use gpui::*;

use crate::app_view::AppView;
use crate::diff::DragPoint;

const BAR_W: Pixels = px(3.);
const NUMBER_W: Pixels = px(44.);

pub type Highlights = Vec<(Range<usize>, HighlightStyle)>;

/// The line-number gutter of one cell.
#[derive(Default)]
pub struct Gutter {
    /// One column per number; `None` leaves its column empty.
    pub numbers: Vec<Option<u32>>,
    pub bar: Option<Hsla>,
    pub bg: Option<Hsla>,
    pub hover_bg: Option<Hsla>,
    /// A `+` shown while the mouse is over it: its background and colour.
    pub plus: Option<(Hsla, Hsla)>,
    /// The line picked by clicking or dragging over this gutter.
    pub pick: Option<(usize, DragPoint)>,
}

/// One diff line: a whole unified row, or one side of a split row.
#[derive(Default)]
pub struct DiffCell {
    pub bg: Option<Hsla>,
    pub gutter: Gutter,
    /// Space between the gutter and the text; the marker is drawn in it.
    pub indent: Pixels,
    pub marker: &'static str,
    pub text: SharedString,
    pub highlights: Highlights,
    pub text_color: Option<Hsla>,
    /// Shown after the text.
    pub note: &'static str,
}

pub struct DiffRow {
    pub view: WeakEntity<AppView>,
    pub height: Pixels,
    /// One cell, or two halves with a divider. `None` is a side with no line.
    pub cells: Vec<Option<DiffCell>>,
    pub faint: Hsla,
    pub muted: Hsla,
    pub blank: Hsla,
    pub divider: Hsla,
    /// How far it's scrolled sideways, and how wide it is if that's more
    /// than there's room for. A `uniform_list` does this itself.
    pub scroll_x: Pixels,
    pub min_width: Pixels,
}

impl DiffRow {
    fn shape(&self, style: &TextStyle, window: &Window) -> (Vec<CellText>, Pixels) {
        let text: Vec<CellText> = self.cells.iter().map(|c| c.as_ref().map(|c| c.shape(self.faint, self.muted, style, window)).unwrap_or_default()).collect();
        let widths = self.cells.iter().zip(&text).filter_map(|(c, t)| Some(c.as_ref()?.width(t, window)));
        let widest = widths.fold(px(0.), Pixels::max);
        // Two halves are as wide as the wider one, plus the divider.
        let width = if self.cells.len() == 2 { widest * 2. + px(1.) } else { widest };
        (text, width)
    }

    /// The width that shows all of its text in `style`.
    pub fn content_width(&self, style: &TextStyle, window: &Window) -> Pixels {
        self.shape(style, window).1
    }
}

/// A cell's shaped text.
#[derive(Default)]
pub struct CellText {
    numbers: Vec<Option<ShapedLine>>,
    marker: Option<ShapedLine>,
    text: Option<ShapedLine>,
    note: Option<ShapedLine>,
}

impl DiffCell {
    fn gutter_w(&self) -> Pixels {
        BAR_W + NUMBER_W * self.gutter.numbers.len()
    }

    fn shape(&self, faint: Hsla, muted: Hsla, style: &TextStyle, window: &Window) -> CellText {
        let size = style.font_size.to_pixels(window.rem_size());
        let shape = |text: SharedString, color: Hsla, highlights: &Highlights| {
            let base = TextRun { color, ..style.to_run(text.len()) };
            (!text.is_empty()).then(|| window.text_system().shape_line(text, size, &runs(base, highlights), None))
        };
        let plain = Highlights::new();
        CellText {
            numbers: self.gutter.numbers.iter().map(|n| shape(n.map(|n| n.to_string()).unwrap_or_default().into(), faint, &plain)).collect(),
            marker: shape(self.marker.into(), faint, &plain),
            text: shape(self.text.clone(), self.text_color.unwrap_or(style.color), &self.highlights),
            note: shape(self.note.into(), muted, &plain),
        }
    }

    fn width(&self, text: &CellText, window: &Window) -> Pixels {
        let note = text.note.as_ref().map(|n| n.width.ceil() + pad(window)).unwrap_or_default();
        self.gutter_w() + self.indent + line_w(&text.text) + note
    }
}

/// `base` split at the highlights, each with its style applied.
fn runs(base: TextRun, highlights: &Highlights) -> Vec<TextRun> {
    let mut runs = Vec::with_capacity(highlights.len() * 2 + 1);
    let mut at = 0;
    for (range, h) in highlights {
        if at < range.start {
            runs.push(TextRun { len: range.start - at, ..base.clone() });
        }
        let mut run = TextRun { len: range.len(), ..base.clone() };
        run.font.weight = h.font_weight.unwrap_or(run.font.weight);
        run.font.style = h.font_style.unwrap_or(run.font.style);
        run.color = h.color.map(|c| run.color.blend(c)).unwrap_or(run.color);
        run.background_color = h.background_color.or(run.background_color);
        run.underline = h.underline.or(run.underline);
        run.strikethrough = h.strikethrough.or(run.strikethrough);
        runs.push(run);
        at = range.end;
    }
    if at < base.len {
        runs.push(TextRun { len: base.len - at, ..base });
    }
    runs
}

fn line_w(line: &Option<ShapedLine>) -> Pixels {
    line.as_ref().map(|l| l.width.ceil()).unwrap_or_default()
}

/// The padding right of a line number and left of a note.
fn pad(window: &Window) -> Pixels {
    window.rem_size() * 0.5
}

/// Rounds an offset to whole device pixels, as the layout engine does.
fn snap(v: Pixels, window: &Window) -> Pixels {
    let scale = window.scale_factor();
    px((f32::from(v) * scale).round() / scale)
}

impl IntoElement for DiffRow {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl Element for DiffRow {
    type RequestLayoutState = Vec<CellText>;
    /// Each cell's bounds, and its gutter's hitbox when it can be clicked.
    type PrepaintState = Vec<(Bounds<Pixels>, Option<Hitbox>)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let (text, content_w) = self.shape(&style, window);
        let height = self.height;
        let layout = Style { size: size(relative(1.).into(), height.into()), ..Default::default() };
        let id = window.request_measured_layout(layout, move |known, _, _, _| size(known.width.unwrap_or(content_w), height));
        (id, text)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let bounds = Bounds::new(bounds.origin - point(self.scroll_x, px(0.)), size(bounds.size.width.max(self.min_width), bounds.size.height));
        let half = (bounds.size.width - px(1.)) * 0.5;
        let split = self.cells.len() == 2;
        let cells = self.cells.iter().enumerate().map(|(i, cell)| {
            let (x, w) = match (split, i) {
                (false, _) => (px(0.), bounds.size.width),
                (true, 0) => (px(0.), snap(half, window)),
                (true, _) => (snap(half + px(1.), window), bounds.size.width - snap(half + px(1.), window)),
            };
            let area = Bounds::new(bounds.origin + point(x, px(0.)), size(w, bounds.size.height));
            let hitbox = cell.as_ref().filter(|c| c.gutter.pick.is_some()).map(|c| {
                let gutter = Bounds::new(area.origin, size(snap(c.gutter_w(), window), area.size.height));
                window.insert_hitbox(gutter.intersect(&area), HitboxBehavior::Normal)
            });
            (area, hitbox)
        });
        cells.collect()
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        text: &mut Self::RequestLayoutState,
        cells: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let line_h = {
            let style = window.text_style();
            style.line_height.to_pixels(style.font_size, window.rem_size())
        };
        let text_y = bounds.top() + snap((bounds.size.height - line_h) * 0.5, window);
        if let [(left, _), (right, _)] = &cells[..] {
            window.paint_quad(fill(Bounds::from_corners(left.top_right(), right.bottom_left()), self.divider));
        }
        for ((cell, text), (area, hitbox)) in self.cells.iter().zip(text).zip(cells) {
            let Some(cell) = cell else {
                window.paint_quad(fill(*area, self.blank));
                continue;
            };
            window.with_content_mask(Some(ContentMask { bounds: *area }), |window| {
                let line = |line: &Option<ShapedLine>, x: Pixels, window: &mut Window, cx: &mut App| {
                    let Some(line) = line else { return };
                    let at = point(area.left() + x, text_y);
                    // As in gpui's own text: a glyph that can't be drawn is skipped.
                    let _ = line.paint_background(at, line_h, window, cx);
                    let _ = line.paint(at, line_h, window, cx);
                };
                if let Some(bg) = cell.bg {
                    window.paint_quad(fill(*area, bg));
                }
                let gutter_w = cell.gutter_w();
                let strip = |w: Pixels, window: &Window| Bounds::new(area.origin, size(snap(w, window), area.size.height));
                let hovered = hitbox.as_ref().is_some_and(|h| h.is_hovered(window));
                if let Some(bg) = cell.gutter.bg.or(cell.gutter.hover_bg.filter(|_| hovered)) {
                    window.paint_quad(fill(strip(gutter_w, window), bg));
                }
                if let Some(bar) = cell.gutter.bar {
                    window.paint_quad(fill(strip(BAR_W, window), bar));
                }
                for (i, number) in text.numbers.iter().enumerate() {
                    let right = snap(BAR_W + NUMBER_W * i, window) + snap(NUMBER_W - pad(window), window);
                    line(number, right - number.as_ref().map(|n| n.width).unwrap_or_default(), window, cx);
                }
                if let Some((bg, color)) = cell.gutter.plus.filter(|_| hovered) {
                    let side = snap(px(14.), window);
                    let at = point(area.left() + snap(gutter_w, window) - side - px(2.), area.top() + snap((area.size.height - side) * 0.5, window));
                    let mid = at + point(side * 0.5, side * 0.5);
                    window.paint_quad(fill(Bounds::new(at, size(side, side)), bg).corner_radii(px(3.)));
                    for (w, h) in [(px(8.), px(1.5)), (px(1.5), px(8.))] {
                        window.paint_quad(fill(Bounds::new(mid - point(w * 0.5, h * 0.5), size(w, h)), color));
                    }
                }
                line(&text.marker, snap(gutter_w, window) + snap(window.rem_size() * 0.25, window), window, cx);
                let x = gutter_w + cell.indent;
                line(&text.text, snap(x, window), window, cx);
                line(&text.note, snap(x + line_w(&text.text), window) + snap(pad(window), window), window, cx);
            });
            if let (Some(hitbox), Some((i, at))) = (hitbox, cell.gutter.pick) {
                window.set_cursor_style(CursorStyle::PointingHand, hitbox);
                pick_on_mouse(self.view.clone(), i, at, hitbox.clone(), window);
            }
        }
    }
}

/// Picks line `i` when its gutter is clicked or dragged over, and redraws
/// the hover highlight as the mouse enters and leaves.
fn pick_on_mouse(view: WeakEntity<AppView>, i: usize, at: DragPoint, hitbox: Hitbox, window: &mut Window) {
    let was_hovered = hitbox.is_hovered(window);
    let pane = window.current_view();
    let (v, h) = (view.clone(), hitbox.clone());
    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
        let hovered = h.is_hovered(window);
        if phase == DispatchPhase::Capture && hovered != was_hovered {
            cx.notify(pane);
        }
        if phase == DispatchPhase::Bubble && hovered && ev.pressed_button == Some(MouseButton::Left) {
            let _ = v.update(cx, |v, cx| v.drag_to(at, cx));
        }
    });
    window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
        if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left && hitbox.is_hovered(window) {
            let _ = view.update(cx, |v, cx| v.start_drag(i, at, cx));
        }
    });
}
