//! Git for Windows' `cmd\git.exe` only sets up the environment and starts
//! the real `git.exe`. [`DirectGit`] finds that one, so frequent reads can
//! skip the extra process.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub(super) struct DirectGit {
    pub(super) exe: PathBuf,
    /// What the wrapper puts first in `PATH`: filters and hooks find `sh`
    /// and `git-lfs` there.
    dirs: Vec<PathBuf>,
}

impl DirectGit {
    /// The real Git behind `git` when that is Git for Windows' wrapper.
    pub(super) fn behind(git: &Path) -> Option<Self> {
        let dir = git.parent()?;
        if !["cmd", "bin"].iter().any(|n| dir.file_name().is_some_and(|d| d.eq_ignore_ascii_case(n))) {
            return None;
        }
        let root = dir.parent()?;
        let system = ["ucrt64", "clangarm64", "mingw64", "mingw32"].into_iter().map(|s| root.join(s).join("bin")).find(|b| b.join("git.exe").is_file())?;
        let mut dirs = vec![system.clone(), root.join("usr").join("bin")];
        dirs.extend(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(|h| PathBuf::from(h).join("bin")));
        Some(Self { exe: system.join("git.exe"), dirs })
    }

    pub(super) fn search_path(&self) -> Option<OsString> {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        std::env::join_paths(self.dirs.iter().cloned().chain(std::env::split_paths(&inherited))).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::DirectGit;

    #[test]
    fn finds_the_git_behind_the_wrapper_only() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| {
            let exe = dir.path().join(p).join("git.exe");
            std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
            std::fs::write(&exe, "").unwrap();
            exe
        };
        let wrapper = at("cmd");
        assert!(DirectGit::behind(&wrapper).is_none(), "nothing behind it");
        let real = at("mingw64/bin");
        let direct = DirectGit::behind(&wrapper).unwrap();
        assert_eq!(direct.exe.canonicalize().unwrap(), real.canonicalize().unwrap());
        let path = direct.search_path().unwrap();
        assert_eq!(std::env::split_paths(&path).next().unwrap(), direct.dirs[0]);
        assert!(DirectGit::behind(&at("elsewhere")).is_none(), "not a wrapper");
    }
}
