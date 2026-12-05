//! Small shared helpers: theme, colours, time formatting.

use gh_rustop_state::git::status::ChangeKind;
use gh_rustop_state::store::settings::Theme;
use gpui::*;
use gpui_component::{ActiveTheme, ThemeMode};

pub fn apply_theme(theme: Theme, window: &mut Window, cx: &mut App) {
    match theme {
        Theme::Light => gpui_component::Theme::change(ThemeMode::Light, Some(window), cx),
        Theme::Dark => gpui_component::Theme::change(ThemeMode::Dark, Some(window), cx),
        Theme::System => gpui_component::Theme::sync_system_appearance(Some(window), cx),
    }
}

pub fn is_dark(cx: &App) -> bool {
    cx.theme().mode.is_dark()
}

/// Diff colours that work on both themes.
pub struct DiffColors {
    pub add_bg: Hsla,
    pub add_word: Hsla,
    pub del_bg: Hsla,
    pub del_word: Hsla,
    pub hunk_bg: Hsla,
    pub gutter: Hsla,
    pub selected_gutter: Hsla,
}

pub fn diff_colors(cx: &App) -> DiffColors {
    if is_dark(cx) {
        DiffColors {
            add_bg: hsla(140. / 360., 0.45, 0.20, 0.55),
            add_word: hsla(140. / 360., 0.55, 0.32, 0.9),
            del_bg: hsla(0., 0.50, 0.24, 0.55),
            del_word: hsla(0., 0.60, 0.38, 0.9),
            hunk_bg: hsla(210. / 360., 0.30, 0.22, 0.7),
            gutter: hsla(0., 0., 0.5, 0.15),
            selected_gutter: hsla(210. / 360., 0.75, 0.55, 0.9),
        }
    } else {
        DiffColors {
            add_bg: hsla(140. / 360., 0.60, 0.92, 1.0),
            add_word: hsla(140. / 360., 0.60, 0.78, 1.0),
            del_bg: hsla(0., 0.80, 0.95, 1.0),
            del_word: hsla(0., 0.75, 0.85, 1.0),
            hunk_bg: hsla(210. / 360., 0.60, 0.95, 1.0),
            gutter: hsla(0., 0., 0.5, 0.10),
            selected_gutter: hsla(210. / 360., 0.85, 0.55, 1.0),
        }
    }
}

pub fn kind_letter(k: ChangeKind) -> (&'static str, &'static str) {
    match k {
        ChangeKind::Added | ChangeKind::Untracked => ("A", "Added"),
        ChangeKind::Modified | ChangeKind::TypeChanged => ("M", "Modified"),
        ChangeKind::Deleted => ("D", "Deleted"),
        ChangeKind::Renamed => ("R", "Renamed"),
        ChangeKind::Copied => ("C", "Copied"),
        ChangeKind::Conflicted => ("!", "Conflicted"),
        ChangeKind::IndexOnly => ("S", "Staged elsewhere"),
    }
}

pub fn kind_color(k: ChangeKind, cx: &App) -> Hsla {
    let t = cx.theme().clone();
    match k {
        ChangeKind::Added | ChangeKind::Untracked => t.success,
        ChangeKind::Deleted => t.danger,
        ChangeKind::Conflicted => t.warning,
        ChangeKind::Renamed | ChangeKind::Copied => t.info,
        _ => t.muted_foreground,
    }
}

pub fn relative_time(ts: i64) -> String {
    let now = chrono::Utc::now().timestamp();
    let d = (now - ts).max(0);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        86400..=2_591_999 => format!("{}d ago", d / 86400),
        _ => chrono::DateTime::from_timestamp(ts, 0).map(|t| t.format("%Y-%m-%d").to_string()).unwrap_or_default(),
    }
}

pub fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

pub fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn dir_name(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i + 1],
        None => "",
    }
}

/// Validates an HTTPS URL before opening it in the system browser (R-101).
pub fn open_safe_url(cx: &mut App, url: &str) {
    if gh_rustop_state::platform::launch::valid_https_url(url) {
        cx.open_url(url);
    } else {
        tracing::warn!("refused to open non-HTTPS or malformed URL");
    }
}
