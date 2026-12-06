//! Where gh-rustop keeps its files (§5.8).
//!
//! `BaseDirs` plus `gh-rustop`: on Windows config goes in `%APPDATA%` and
//! data, cache and logs in `%LOCALAPPDATA%`; on Ubuntu the XDG folders.

use std::ffi::OsString;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct AppDirs {
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl AppDirs {
    pub fn new() -> std::io::Result<Self> {
        Self::with_home_override(std::env::var_os("GH_RUSTOP_HOME"))
    }

    /// `GH_RUSTOP_HOME` (tests and portable setups: everything under one
    /// folder) when it's a non-empty absolute path; ignored otherwise so a
    /// relative value never scatters files into the working directory (R-133).
    ///
    /// The platform folders must be absolute too: a relative `HOME` would
    /// otherwise put settings, the database and logs under the working
    /// directory, so it is an `InvalidInput` error instead.
    fn with_home_override(home: Option<OsString>) -> std::io::Result<Self> {
        if let Some(root) = absolute(home) {
            return Ok(Self { config: root.join("config"), data: root.join("data"), cache: root.join("cache") });
        }
        let b = directories::BaseDirs::new().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "couldn't find the home folder"))?;
        #[cfg(windows)]
        let (config, data, cache) =
            (b.config_dir().join("gh-rustop"), b.data_local_dir().join("gh-rustop"), b.data_local_dir().join("gh-rustop").join("cache"));
        #[cfg(not(windows))]
        let (config, data, cache) = (b.config_dir().join("gh-rustop"), b.data_dir().join("gh-rustop"), b.cache_dir().join("gh-rustop"));
        Self::checked(config, data, cache)
    }

    /// Refuses relative folders (R-133).
    fn checked(config: PathBuf, data: PathBuf, cache: PathBuf) -> std::io::Result<Self> {
        for (what, p) in [("config", &config), ("data", &data), ("cache", &cache)] {
            if !p.is_absolute() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("the {what} folder ({}) isn't an absolute path; check HOME", p.display()),
                ));
            }
        }
        Ok(Self { config, data, cache })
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
    pub fn updates(&self) -> PathBuf {
        self.cache.join("updates")
    }

    pub fn ensure(&self) -> std::io::Result<()> {
        for d in [&self.config, &self.data, &self.cache, &self.logs(), &self.crashes(), &self.discarded()] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }
}

/// `value` as a path if it's non-empty and absolute (R-133). Empty or
/// relative values of `GH_RUSTOP_HOME`, `XDG_*` and friends are ignored.
pub(crate) fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Runtime folder for the single-instance socket and lock (§7.4, R-54).
///
/// Every candidate must be a real directory (not a symlink) owned by this
/// user with no group/other permissions:
/// 1. `GH_RUSTOP_RUNTIME_DIR` — an error if it fails the check;
/// 2. `$XDG_RUNTIME_DIR` — skipped if it fails;
/// 3. `/tmp/gh-rustop-<uid>/`, created `0700` (never `chmod`ed: a folder
///    someone else made or opened up is refused instead).
#[cfg(unix)]
pub fn runtime_dir() -> std::io::Result<PathBuf> {
    runtime_dir_from(std::env::var_os("GH_RUSTOP_RUNTIME_DIR"), std::env::var_os("XDG_RUNTIME_DIR"), Path::new("/tmp"))
}

#[cfg(unix)]
fn runtime_dir_from(explicit: Option<OsString>, xdg: Option<OsString>, tmp: &Path) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::DirBuilderExt;
    if let Some(p) = absolute(explicit) {
        validate_private_dir(&p).map_err(|e| Error::new(e.kind(), format!("GH_RUSTOP_RUNTIME_DIR: {e}")))?;
        return Ok(p);
    }
    if let Some(p) = absolute(xdg) {
        if validate_private_dir(&p).is_ok() {
            return Ok(p);
        }
    }
    // SAFETY: getuid() has no preconditions and can't fail.
    let uid = unsafe { libc::getuid() };
    let p = tmp.join(format!("gh-rustop-{uid}"));
    // Create unconditionally: two first launches racing both succeed here.
    match std::fs::DirBuilder::new().mode(0o700).create(&p) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    validate_private_dir(&p)?;
    Ok(p)
}

/// Checks that `p` is a directory (not a symlink to one) owned by this user
/// and closed to group and others (mode `& 0o077 == 0`).
#[cfg(unix)]
pub fn validate_private_dir(p: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(p)?;
    let refuse = |why: &str| Err(Error::new(ErrorKind::PermissionDenied, format!("{} {why}", p.display())));
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return refuse("isn't a directory");
    }
    // SAFETY: getuid() has no preconditions and can't fail.
    if meta.uid() != unsafe { libc::getuid() } {
        return refuse("isn't owned by this user");
    }
    if meta.mode() & 0o077 != 0 {
        return refuse("is accessible to other users");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_empty_and_relative_home() {
        // Same as no override at all: the platform folders.
        let default = AppDirs::with_home_override(None).ok().map(|d| d.data);
        for bad in ["", "relative/home", "."] {
            assert_eq!(AppDirs::with_home_override(Some(bad.into())).ok().map(|d| d.data), default, "{bad:?}");
        }
        let root = std::env::temp_dir().join("gh-rustop-home");
        let d = AppDirs::with_home_override(Some(root.clone().into_os_string())).unwrap();
        assert_eq!(d.data, root.join("data"));
        assert_eq!(absolute(Some("".into())), None);
        assert_eq!(absolute(Some("rel".into())), None);
        assert_eq!(absolute(None), None);
    }

    #[test]
    fn relative_platform_dirs_are_refused() {
        let abs = std::env::temp_dir();
        let ok = AppDirs::checked(abs.join("c"), abs.join("d"), abs.join("e")).unwrap();
        assert_eq!(ok.data, abs.join("d"));
        // What BaseDirs gives back when HOME is relative; "" stands for an
        // absolute folder.
        let path = |p: &str| if p.is_empty() { abs.join("x") } else { PathBuf::from(p) };
        for (c, d, e) in [("rel/.config/x", "", ""), ("", ".local/share/x", ""), ("", "", "cache/x")] {
            assert_eq!(AppDirs::checked(path(c), path(d), path(e)).unwrap_err().kind(), std::io::ErrorKind::InvalidInput, "{c:?} {d:?} {e:?}");
        }
    }

    #[cfg(unix)]
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn validate_private_dir_rejects_unsafe_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let d = private_tempdir();
        validate_private_dir(d.path()).unwrap();

        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(validate_private_dir(&open).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);

        let private = d.path().join("private");
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert_eq!(validate_private_dir(&link).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);

        let file = d.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert!(validate_private_dir(&file).is_err());

        // Owned by root (and 0755 even when the tests run as root).
        assert!(validate_private_dir(Path::new("/")).is_err());
        assert!(validate_private_dir(&d.path().join("missing")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_candidates_are_validated() {
        use std::os::unix::fs::PermissionsExt;
        let d = private_tempdir();
        let good = d.path().join("good");
        std::fs::create_dir(&good).unwrap();
        std::fs::set_permissions(&good, std::fs::Permissions::from_mode(0o700)).unwrap();
        let open = d.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        let tmp = d.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let uid = unsafe { libc::getuid() };
        let fallback = tmp.join(format!("gh-rustop-{uid}"));

        // An explicit folder that fails the check is an error, never skipped.
        assert_eq!(runtime_dir_from(Some(open.clone().into()), Some(good.clone().into()), &tmp).unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(runtime_dir_from(Some(good.clone().into()), None, &tmp).unwrap(), good);
        // Empty or relative values are ignored.
        assert_eq!(runtime_dir_from(Some("".into()), Some(good.clone().into()), &tmp).unwrap(), good);
        assert_eq!(runtime_dir_from(Some("rel".into()), Some("".into()), &tmp).unwrap(), fallback);
        // A shared XDG_RUNTIME_DIR falls back to the private /tmp folder.
        assert_eq!(runtime_dir_from(None, Some(open.clone().into()), &tmp).unwrap(), fallback);
        assert_eq!(std::fs::metadata(&fallback).unwrap().permissions().mode() & 0o777, 0o700);
        // An existing fallback opened up by someone is refused, not chmod-ed.
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runtime_dir_from(None, None, &tmp).is_err());
        assert_eq!(std::fs::metadata(&fallback).unwrap().permissions().mode() & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_runtime_dir_creation_succeeds() {
        let d = private_tempdir();
        let tmp = d.path().to_path_buf();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (tmp, barrier) = (tmp.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    runtime_dir_from(None, None, &tmp)
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
    }
}
