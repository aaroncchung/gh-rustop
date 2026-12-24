//! Small building blocks shared by every screen. Each one lays its content
//! out to fit its fixed height and truncates single-line text.

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Icon, Sizable, h_flex, v_flex};

use super::{Ico, Metrics, Palette};

pub fn icon(i: Ico) -> Icon {
    Icon::new(i)
}

/// A ghost, icon-only button. Pass `tip` as None while an overlay is open
/// (see `AppView::tip`), so a tooltip never draws over a dialog.
pub fn icon_button(id: impl Into<ElementId>, i: Ico, tip: Option<SharedString>) -> Button {
    let b = Button::new(id).ghost().xsmall().icon(Icon::new(i));
    match tip {
        Some(t) => b.tooltip(t),
        None => b,
    }
}

/// A small button that only shows its label.
pub fn text_button(id: impl Into<ElementId>, label: &'static str) -> Button {
    Button::new(id).ghost().xsmall().label(label)
}

/// A side panel's header: a small-caps title, then the caller's actions.
pub fn panel_header(title: &'static str, p: Palette, m: Metrics) -> Div {
    h_flex()
        .flex_none()
        .w_full()
        .h(m.panel_header)
        .pl_3()
        .pr_1()
        .gap_0p5()
        .border_b_1()
        .border_color(p.border)
        .child(div().flex_1().min_w_0().truncate().text_size(m.caption).font_weight(FontWeight::SEMIBOLD).text_color(p.muted).child(title.to_uppercase()))
}

/// A full-width, fixed-height list row.
pub fn list_row(id: impl Into<ElementId>, selected: bool, p: Palette, m: Metrics) -> Stateful<Div> {
    h_flex()
        .id(id)
        .w_full()
        .h(m.row)
        .flex_none()
        .px_2()
        .gap_2()
        .text_size(m.body)
        .cursor_pointer()
        .when(selected, |el| el.bg(p.sel))
        .when(!selected, |el| el.hover(|s| s.bg(p.s2)))
}

/// Tri-state checkbox: Some(true) ticked, Some(false) empty, None mixed.
pub fn tri_check(state: Option<bool>, p: Palette) -> Div {
    let filled = state != Some(false);
    div()
        .size(px(14.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .border_1()
        .border_color(if filled { p.accent } else { p.border_strong })
        .when(filled, |el| el.bg(p.accent))
        .text_color(p.accent_fg)
        .when_some(
            match state {
                Some(true) => Some(Ico::Check),
                None => Some(Ico::Dash),
                Some(false) => None,
            },
            |el, i| el.child(icon(i).size(px(10.))),
        )
}

/// One-letter file status (M, A, D, R, C, !).
pub fn status_badge(letter: &'static str, color: Hsla, m: Metrics) -> Div {
    div().w(px(14.)).flex_none().text_center().text_size(m.caption).font_weight(FontWeight::BOLD).text_color(color).child(letter)
}

/// A branch or tag name on a commit row.
pub fn ref_tag(name: impl Into<SharedString>, color: Hsla, m: Metrics) -> Div {
    div()
        .flex_none()
        .max_w(px(140.))
        .h(px(16.))
        .px_1()
        .flex()
        .items_center()
        .rounded(px(3.))
        .border_1()
        .border_color(color.opacity(0.6))
        .text_color(color)
        .text_size(m.caption)
        .child(div().min_w_0().truncate().child(name.into()))
}

/// Up to two initials of a name: "Ada Lovelace" → "AL".
pub fn initials(name: &str) -> String {
    let mut words = name.split(|c: char| c.is_whitespace() || c == '.' || c == '-' || c == '_').filter(|w| !w.is_empty());
    let first = words.next().and_then(|w| w.chars().next());
    let second = words.next_back().and_then(|w| w.chars().next());
    first.into_iter().chain(second).flat_map(char::to_uppercase).collect()
}

/// A round avatar with initials, coloured from the name.
pub fn initials_avatar(name: &str, size: f32, p: Palette) -> Div {
    let hash = name.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
    let hue = (hash % 360) as f32 / 360.;
    let bg = if p.dark { hsla(hue, 0.42, 0.38, 1.) } else { hsla(hue, 0.50, 0.55, 1.) };
    div()
        .size(px(size))
        .flex_none()
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .justify_center()
        .text_color(gpui::white())
        .text_size(px((size * 0.42).round()))
        .font_weight(FontWeight::SEMIBOLD)
        .child(initials(name))
}

/// "ctrl-shift-p" → ["Ctrl", "Shift", "P"].
pub fn key_labels(keys: &str) -> Vec<String> {
    // A trailing "-" is the minus key itself ("ctrl--").
    let mut parts: Vec<&str> = keys.split('-').collect();
    if keys.ends_with("--") {
        parts.truncate(parts.len().saturating_sub(2));
        parts.push("-");
    }
    parts
        .into_iter()
        .filter(|k| !k.is_empty())
        .map(|k| match k {
            "ctrl" => "Ctrl".to_string(),
            "shift" => "Shift".to_string(),
            "alt" => "Alt".to_string(),
            "cmd" | "platform" => "Cmd".to_string(),
            "space" => "Space".to_string(),
            "enter" => "Enter".to_string(),
            "escape" => "Esc".to_string(),
            "up" => "↑".to_string(),
            "down" => "↓".to_string(),
            "left" => "←".to_string(),
            "right" => "→".to_string(),
            k => k.to_uppercase(),
        })
        .collect()
}

/// A shortcut drawn as keycaps.
pub fn kbd(keys: &str, p: Palette) -> Div {
    h_flex().flex_none().gap_0p5().children(key_labels(keys).into_iter().map(move |k| {
        div()
            .h(px(16.))
            .min_w(px(16.))
            .px_1()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(3.))
            .border_1()
            .border_color(p.border_strong)
            .bg(p.s2)
            .text_size(px(10.))
            .text_color(p.muted)
            .child(k)
    }))
}

/// A row of mutually exclusive options.
pub fn segmented(
    id: &'static str,
    options: &[&'static str],
    selected: usize,
    p: Palette,
    m: Metrics,
    on: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> Div {
    let on = Rc::new(on);
    h_flex().flex_none().p(px(2.)).gap(px(2.)).rounded(p.radius).border_1().border_color(p.border).children(options.iter().enumerate().map(|(i, label)| {
        let on = on.clone();
        let active = i == selected;
        div()
            .id((id, i))
            .h(px(20.))
            .px_2()
            .flex()
            .items_center()
            .rounded(px(3.))
            .text_size(m.small)
            .cursor_pointer()
            .when(active, |el| el.bg(p.s3).text_color(p.fg))
            .when(!active, |el| el.text_color(p.muted).hover(|s| s.text_color(p.fg)))
            .on_click(move |_, window, cx| on(i, window, cx))
            .child(*label)
    }))
}

/// A centred message for an empty pane, with room for actions below.
pub fn empty_state(i: Ico, title: impl Into<SharedString>, detail: Option<SharedString>, p: Palette, m: Metrics) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .px_6()
        .child(icon(i).size(px(28.)).text_color(p.faint))
        .child(div().text_size(m.body).font_weight(FontWeight::SEMIBOLD).text_color(p.fg).child(title.into()))
        .when_some(detail, |el, d| el.child(div().max_w(px(420.)).text_center().text_size(m.small).text_color(p.muted).child(d)))
}

/// A status bar entry.
pub fn status_item(id: impl Into<ElementId>, p: Palette, m: Metrics) -> Stateful<Div> {
    h_flex().id(id).flex_none().h_full().px_2().gap_1().text_size(m.caption).text_color(p.muted).cursor_pointer().hover(|s| s.bg(p.s2).text_color(p.fg))
}

#[cfg(test)]
mod tests {
    use super::{initials, key_labels};

    #[::core::prelude::v1::test]
    fn initials_and_keys() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("grace"), "G");
        assert_eq!(initials("  "), "");
        assert_eq!(key_labels("ctrl-shift-p"), ["Ctrl", "Shift", "P"]);
        assert_eq!(key_labels("ctrl-`"), ["Ctrl", "`"]);
        assert_eq!(key_labels("ctrl--"), ["Ctrl", "-"]);
    }
}
