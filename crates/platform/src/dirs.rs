//! Where gh-rustop keeps its files (§5.8).
//!
//! `BaseDirs` plus `gh-rustop`: on Windows config goes in `%APPDATA%` and
//! data, cache and logs in `%LOCALAPPDATA%`; on Ubuntu the XDG folders.

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AppDirs {
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl AppDirs {
    pub fn new() -> Option<Self> {
        if let Some(root) = std::env::var_os("GH_RUSTOP_HOME") {
            // Tests and portable setups: everything under one folder.
            let root = PathBuf::from(root);
            return Some(Self { config: root.join("config"), data: root.join("data"), cache: root.join("cache") });
        }
        let b = directories::BaseDirs::new()?;
        #[cfg(windows)]
        let (config, data, cache) =
            (b.config_dir().join("gh-rustop"), b.data_local_dir().join("gh-rustop"), b.data_local_dir().join("gh-rustop").join("cache"));
        #[cfg(not(windows))]
        let (config, data, cache) =
            (b.config_dir().join("gh-rustop"), b.data_dir().join("gh-rustop"), b.cache_dir().join("gh-rustop"));
        Some(Self { config, data, cache })
    }

    pub fn settings_file(&self) -> PathBuf {
        self.config.join("settings.toml")
    }
    pub fn keymap_file(&self) -> PathBuf {
        self.config.join("keymap.toml")
    }
    pub fn database(&self) -> PathBuf {
        self.data.join("gh-rustop.db")
    }
    pub fn logs(&self) -> PathBuf {
        self.data.join("logs")
    }
    pub fn crashes(&self) -> PathBuf {
        self.data.join("crashes")
    }
    pub fn discarded(&self) -> PathBuf {
        self.data.join("discarded")
    }
    pub fn avatars(&self) -> PathBuf {
        self.cache.join("avatars")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        for d in [&self.config, &self.data, &self.cache, &self.logs(), &self.crashes(), &self.discarded()] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }
}

/// Runtime folder for the single-instance socket and lock (§7.4):
/// `$XDG_RUNTIME_DIR`, or `/tmp/gh-rustop-<uid>/` created `0700` and checked
/// to be owned by the user.
#[cfg(unix)]
pub fn runtime_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if let Some(d) = std::env::var_os("GH_RUSTOP_RUNTIME_DIR").or_else(|| std::env::var_os("XDG_RUNTIME_DIR")) {
        let p = PathBuf::from(d);
        if p.is_dir() {
            return Ok(p);
        }
    }
    let uid = unsafe { libc::getuid() };
    let p = PathBuf::from(format!("/tmp/gh-rustop-{uid}"));
    if !p.exists() {
        std::fs::DirBuilder::new().mode(0o700).create(&p)?;
    }
    let meta = std::fs::symlink_metadata(&p)?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{} isn't owned by this user", p.display())));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(p)
}
