//! Small shared helpers: colours, time formatting.

use gh_rustop_state::git::status::ChangeKind;
use gpui::*;

/// Diff colours from the palette.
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
    let p = crate::kit::palette(cx);
    DiffColors {
        add_bg: p.diff_add_bg,
        add_word: p.diff_add_word,
        del_bg: p.diff_del_bg,
        del_word: p.diff_del_word,
        hunk_bg: p.diff_hunk_bg,
        gutter: hsla(0., 0., 0.5, if p.dark { 0.15 } else { 0.10 }),
        selected_gutter: p.accent,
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
    let t = crate::kit::palette(cx);
    match k {
        ChangeKind::Added | ChangeKind::Untracked => t.ok,
        ChangeKind::Deleted => t.bad,
        ChangeKind::Conflicted => t.warn,
        ChangeKind::Renamed | ChangeKind::Copied => t.accent,
        _ => t.muted,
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
