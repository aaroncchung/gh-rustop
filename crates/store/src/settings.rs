//! `settings.toml`: readable, hand-editable user settings (§5.8, F9).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SwitchChanges {
    /// "Leave my changes on <current>" (an automatic stash).
    #[default]
    Leave,
    /// "Bring my changes to <new>".
    Bring,
    /// Ask each time.
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PullStrategy {
    /// Ask when branches have diverged and `pull.rebase` isn't set.
    #[default]
    Ask,
    Merge,
    Rebase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiffLayout {
    #[default]
    Unified,
    Split,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitSettings {
    /// Path to git; empty means "find it".
    pub path: Option<PathBuf>,
    pub default_branch: String,
    pub clone_folder: Option<PathBuf>,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self { path: None, default_branch: "main".into(), clone_folder: None }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationSettings {
    /// Detected editor id, or "custom".
    pub editor: Option<String>,
    pub editor_command: Option<String>,
    pub terminal: Option<String>,
    pub terminal_command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceSettings {
    pub theme: Theme,
    pub density: Density,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviourSettings {
    /// Background fetch interval in minutes; 0 turns it off (§5.6).
    pub fetch_interval_minutes: u32,
    pub confirm_discard: bool,
    pub confirm_force_push: bool,
    pub confirm_remove_repo: bool,
    pub switch_changes: SwitchChanges,
    pub pull_strategy: PullStrategy,
}

impl Default for BehaviourSettings {
    fn default() -> Self {
        Self {
            fetch_interval_minutes: 30,
            confirm_discard: true,
            confirm_force_push: true,
            confirm_remove_repo: true,
            switch_changes: SwitchChanges::Leave,
            pull_strategy: PullStrategy::Ask,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffSettings {
    pub layout: DiffLayout,
    pub hide_whitespace: bool,
    pub tab_width: u8,
    /// Large-diff threshold in lines (§5.7).
    pub large_diff_lines: u32,
}

impl Default for DiffSettings {
    fn default() -> Self {
        Self { layout: DiffLayout::Unified, hide_whitespace: false, tab_width: 4, large_diff_lines: 20_000 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedSettings {
    /// "Handle 'Open in GitHub Desktop' links" (§7), on by default.
    pub handle_links: bool,
    /// "Don't ask again" for the scheme-ownership notice.
    pub link_notice_dismissed: bool,
    pub check_for_updates: bool,
    pub log_level: String,
}

impl Default for AdvancedSettings {
    fn default() -> Self {
        Self { handle_links: true, link_notice_dismissed: false, check_for_updates: true, log_level: "info".into() }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub git: GitSettings,
    pub integrations: IntegrationSettings,
    pub appearance: AppearanceSettings,
    pub behaviour: BehaviourSettings,
    pub diffs: DiffSettings,
    pub advanced: AdvancedSettings,
}

impl Settings {
    /// Loads settings; a missing file gives defaults, a broken file gives
    /// defaults plus the parse error (so the UI can say so).
    pub fn load(path: &Path) -> (Self, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(s) => match toml::from_str(&s) {
                Ok(v) => (v, None),
                Err(e) => (Self::default(), Some(e.to_string())),
            },
            Err(_) => (Self::default(), None),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let s = toml::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(tmp, path)
    }

    /// Settings as text for "Copy diagnostics" (nothing secret lives here).
    pub fn to_diagnostics(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.toml");
        let mut s = Settings::default();
        s.appearance.theme = Theme::Dark;
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p).0, s);
        std::fs::write(&p, "[diffs]\ntab_width = 8\n").unwrap();
        let (l, err) = Settings::load(&p);
        assert!(err.is_none());
        assert_eq!(l.diffs.tab_width, 8);
        assert!(l.advanced.handle_links);
        std::fs::write(&p, "not = [toml").unwrap();
        assert!(Settings::load(&p).1.is_some());
    }
}
