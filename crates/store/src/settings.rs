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
    /// Changes as a flat list instead of a folder tree.
    pub flat_file_list: bool,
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
    /// Download verified updates automatically in the background when found.
    pub auto_download_updates: bool,
    pub log_level: String,
}

impl Default for AdvancedSettings {
    fn default() -> Self {
        Self { handle_links: true, link_notice_dismissed: false, check_for_updates: true, auto_download_updates: false, log_level: "info".into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SummaryProvider {
    OpenAi,
    Anthropic,
    Google,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SummarySettings {
    /// Unset until the user chooses where to send checked changes.
    pub provider: Option<SummaryProvider>,
    pub use_api_key: bool,
    /// Empty selects the signed-in CLI's default model.
    pub model: String,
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
    pub summaries: SummarySettings,
}

impl Settings {
    /// Loads settings. Only a missing file silently gives defaults; a file
    /// that can't be read or parsed gives defaults plus the error, so the UI
    /// can say so (R-98). [`Settings::save`] backs such a file up before it
    /// overwrites it.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(s) => match toml::from_str(&s) {
                Ok(v) => (v, None),
                Err(e) => (Self::default(), Some(format!("{e} (the file will be backed up before settings are saved)"))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), None),
            Err(e) => (Self::default(), Some(format!("couldn't read {}: {e}", path.display()))),
        }
    }

    /// Writes the settings. An existing file that doesn't parse is first
    /// copied to a backup next to it (never replacing an earlier backup);
    /// one that can't be read at all isn't overwritten (R-98).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                let parses = std::str::from_utf8(&bytes).ok().is_some_and(|s| toml::from_str::<Settings>(s).is_ok());
                if !parses {
                    backup_unparseable(path, &bytes)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(std::io::Error::new(e.kind(), format!("{} couldn't be read, so it wasn't replaced: {e}", path.display())));
            }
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

/// Copies an unparseable settings file to `<name>.bak` (or `<name>.bak.N`
/// when that exists), creating the backup exclusively so an earlier one is
/// never overwritten.
fn backup_unparseable(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "settings.toml".into());
    for n in 0..1000u32 {
        let candidate = if n == 0 { path.with_file_name(format!("{name}.bak")) } else { path.with_file_name(format!("{name}.bak.{n}")) };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(mut f) => {
                f.write_all(bytes)?;
                f.sync_all()?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "too many settings backups; remove some settings.toml.bak files"))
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

    // R-98: a broken file is reported and backed up before it's replaced;
    // earlier backups are kept.
    #[test]
    fn broken_file_is_backed_up_before_save() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.toml");
        assert_eq!(Settings::load(&p), (Settings::default(), None), "a missing file is silently the defaults");
        std::fs::write(&p, "[git\npath = 1").unwrap();
        let (s, err) = Settings::load(&p);
        assert!(err.is_some());
        s.save(&p).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.toml.bak")).unwrap(), "[git\npath = 1");
        assert_eq!(Settings::load(&p), (Settings::default(), None));
        // A second broken file gets its own backup.
        std::fs::write(&p, "also broken [").unwrap();
        Settings::default().save(&p).unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.toml.bak")).unwrap(), "[git\npath = 1");
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.toml.bak.1")).unwrap(), "also broken [");
        // A valid file is replaced without a backup.
        Settings::default().save(&p).unwrap();
        assert!(!dir.path().join("settings.toml.bak.2").exists());
    }

    // R-98: a file that exists but can't be read is reported, not treated
    // as missing, and isn't overwritten.
    #[test]
    fn unreadable_file_is_reported_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be: reading fails, not NotFound.
        let p = dir.path().join("settings.toml");
        std::fs::create_dir(&p).unwrap();
        let (_, err) = Settings::load(&p);
        assert!(err.is_some_and(|e| e.contains("couldn't read")));
        assert!(Settings::default().save(&p).is_err());
        assert!(p.is_dir());
    }
}
