//! Colour tokens. One `Copy` palette per mode, read once per render instead
//! of cloning the toolkit's theme, and copied into gpui-component's theme so
//! its inputs, menus and tooltips match.

use gh_rustop_state::store::settings::Theme;
use gpui::*;
use gpui_component::{ActiveTheme, Theme as UiTheme, ThemeMode};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub dark: bool,
    /// Main area and diff.
    pub s0: Hsla,
    /// Title bar, panels, popovers.
    pub s1: Hsla,
    /// Hover.
    pub s2: Hsla,
    /// Pills and chips.
    pub s3: Hsla,
    /// Selected row.
    pub sel: Hsla,
    pub border: Hsla,
    /// Control outlines.
    pub border_strong: Hsla,
    pub fg: Hsla,
    pub muted: Hsla,
    pub faint: Hsla,
    pub accent: Hsla,
    /// Text on `accent`.
    pub accent_fg: Hsla,
    pub ok: Hsla,
    pub bad: Hsla,
    pub warn: Hsla,
    pub diff_add_bg: Hsla,
    pub diff_add_word: Hsla,
    pub diff_del_bg: Hsla,
    pub diff_del_word: Hsla,
    pub diff_hunk_bg: Hsla,
    /// Graph lane colours.
    pub lanes: [Hsla; 8],
    /// Controls.
    pub radius: Pixels,
    /// Popovers and dialogs.
    pub radius_lg: Pixels,
}

impl Global for Palette {}

fn hex(c: u32) -> Hsla {
    rgb(c).into()
}

/// Lighter (positive) or darker (negative) by `dl` lightness.
fn lift(c: Hsla, dl: f32) -> Hsla {
    hsla(c.h, c.s, (c.l + dl).clamp(0., 1.), c.a)
}

impl Palette {
    pub fn dark() -> Self {
        let (ok, bad, accent) = (hex(0x3fb67b), hex(0xf0645a), hex(0x4c8dff));
        Palette {
            dark: true,
            s0: hex(0x16181c),
            s1: hex(0x1b1e23),
            s2: hex(0x23272d),
            s3: hex(0x2b3038),
            sel: hex(0x243248),
            border: hex(0x2a2e35),
            border_strong: hex(0x363b44),
            fg: hex(0xe6e8eb),
            muted: hex(0x9aa1ab),
            faint: hex(0x6b727d),
            accent,
            accent_fg: hex(0xffffff),
            ok,
            bad,
            warn: hex(0xd9a23b),
            diff_add_bg: ok.opacity(0.11),
            diff_add_word: ok.opacity(0.34),
            diff_del_bg: bad.opacity(0.11),
            diff_del_word: bad.opacity(0.34),
            diff_hunk_bg: accent.opacity(0.07),
            lanes: [0x4c8dff, 0x36c2b4, 0xe6c35c, 0xf78c6c, 0xff7eb6, 0xa5d66f, 0xb48cff, 0x5fb3e8].map(hex),
            radius: px(4.),
            radius_lg: px(8.),
        }
    }

    pub fn light() -> Self {
        Palette {
            dark: false,
            s0: hex(0xffffff),
            s1: hex(0xf6f7f9),
            s2: hex(0xeceef1),
            s3: hex(0xe2e5e9),
            sel: hex(0xdde8fb),
            border: hex(0xdfe2e6),
            border_strong: hex(0xcdd2d8),
            fg: hex(0x1d2127),
            muted: hex(0x5b636e),
            faint: hex(0x8a929c),
            accent: hex(0x2f6fde),
            accent_fg: hex(0xffffff),
            ok: hex(0x1f8a52),
            bad: hex(0xcf3b30),
            warn: hex(0xa86f08),
            diff_add_bg: hex(0xeaf7ef),
            diff_add_word: hex(0xbfe7cf),
            diff_del_bg: hex(0xfdeeec),
            diff_del_word: hex(0xf7c6c1),
            diff_hunk_bg: hex(0xf0f5fd),
            lanes: [0x2f6fde, 0x13887d, 0x9a7a0c, 0xc8542e, 0xc4327a, 0x4c861c, 0x7c4fd6, 0x1f7fb8].map(hex),
            radius: px(4.),
            radius_lg: px(8.),
        }
    }

    /// Copies the tokens into gpui-component's theme colours.
    fn apply_to(&self, t: &mut UiTheme) {
        let hover = if self.dark { 0.05 } else { -0.05 };
        let on_status = hex(0xffffff);
        t.radius = self.radius;
        t.radius_lg = self.radius_lg;
        let c = &mut t.colors;
        c.background = self.s0;
        c.foreground = self.fg;
        c.border = self.border;
        c.input = self.border_strong;
        c.ring = self.accent;
        c.caret = self.accent;
        c.selection = self.accent.opacity(0.3);
        c.muted = self.s2;
        c.muted_foreground = self.muted;
        c.accent = self.s2;
        c.accent_foreground = self.fg;
        c.primary = self.accent;
        c.primary_hover = lift(self.accent, hover);
        c.primary_active = lift(self.accent, -hover);
        c.primary_foreground = self.accent_fg;
        c.secondary = self.s2;
        c.secondary_hover = self.s3;
        c.secondary_active = self.s3;
        c.secondary_foreground = self.fg;
        c.danger = self.bad;
        c.danger_hover = lift(self.bad, hover);
        c.danger_active = lift(self.bad, -hover);
        c.danger_foreground = on_status;
        c.success = self.ok;
        c.success_hover = lift(self.ok, hover);
        c.success_active = lift(self.ok, -hover);
        c.success_foreground = on_status;
        c.warning = self.warn;
        c.warning_hover = lift(self.warn, hover);
        c.warning_active = lift(self.warn, -hover);
        c.warning_foreground = hex(0x16181c);
        c.info = self.accent;
        c.info_hover = lift(self.accent, hover);
        c.info_active = lift(self.accent, -hover);
        c.info_foreground = self.accent_fg;
        c.link = self.accent;
        c.link_hover = lift(self.accent, hover);
        c.link_active = lift(self.accent, -hover);
        c.list = self.s0;
        c.list_even = self.s0;
        c.list_head = self.s1;
        c.list_hover = self.s2;
        c.list_active = self.sel;
        c.list_active_border = self.accent;
        c.table = self.s0;
        c.table_even = self.s0;
        c.table_head = self.s1;
        c.table_head_foreground = self.muted;
        c.table_hover = self.s2;
        c.table_active = self.sel;
        c.table_active_border = self.accent;
        c.table_row_border = self.border;
        c.popover = self.s1;
        c.popover_foreground = self.fg;
        c.sidebar = self.s1;
        c.sidebar_foreground = self.fg;
        c.sidebar_border = self.border;
        c.sidebar_accent = self.sel;
        c.sidebar_accent_foreground = self.fg;
        c.sidebar_primary = self.accent;
        c.sidebar_primary_foreground = self.accent_fg;
        c.title_bar = self.s1;
        c.title_bar_border = self.border;
        c.tab_bar = self.s1;
        c.tab = gpui::transparent_black();
        c.tab_active = self.s0;
        c.tab_foreground = self.muted;
        c.tab_active_foreground = self.fg;
        c.tab_bar_segmented = self.s2;
        c.scrollbar = gpui::transparent_black();
        c.scrollbar_thumb = self.fg.opacity(0.18);
        c.scrollbar_thumb_hover = self.fg.opacity(0.32);
        c.overlay = gpui::black().opacity(if self.dark { 0.4 } else { 0.22 });
        c.window_border = self.border_strong;
        c.drag_border = self.accent;
        c.drop_target = self.accent.opacity(0.12);
        c.progress_bar = self.accent;
        c.skeleton = self.s2;
        c.group_box = self.s1;
        c.group_box_foreground = self.fg;
        c.accordion = self.s1;
        c.accordion_hover = self.s2;
        c.description_list_label = self.s1;
        c.description_list_label_foreground = self.muted;
        c.tiles = self.s0;
    }
}

/// The current palette. Falls back to dark before the first window opens.
pub fn palette(cx: &App) -> Palette {
    cx.try_global::<Palette>().copied().unwrap_or_else(Palette::dark)
}

/// Switches light/dark (or follows the system) and applies the palette.
pub fn apply_theme(theme: Theme, window: &mut Window, cx: &mut App) {
    match theme {
        Theme::Light => UiTheme::change(ThemeMode::Light, None, cx),
        Theme::Dark => UiTheme::change(ThemeMode::Dark, None, cx),
        Theme::System => UiTheme::sync_system_appearance(Some(window), cx),
    }
    let p = if cx.theme().mode.is_dark() { Palette::dark() } else { Palette::light() };
    p.apply_to(UiTheme::global_mut(cx));
    cx.set_global(p);
    window.refresh();
}
