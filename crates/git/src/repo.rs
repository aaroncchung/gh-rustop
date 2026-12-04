//! Opening repositories and resolving their directories (§5.1).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::{GitError, GitErrorKind};

/// The three directories of a repository. `<repo>/.git` is never assumed to
/// be a directory: in linked worktrees and submodules it's a file (§5.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RepoPaths {
    pub workdir: PathBuf,
    /// Holds `HEAD`, `index`, `MERGE_HEAD`, `rebase-*` and temporary indexes.
    pub git_dir: PathBuf,
    /// Holds refs, `packed-refs` and `config`.
    pub common_dir: PathBuf,
}

impl RepoPaths {
    pub fn is_linked_worktree(&self) -> bool {
        self.git_dir != self.common_dir
    }

    pub fn open_gix(&self) -> Result<gix::Repository, GitError> {
        open_gix(&self.workdir)
    }

    /// Whether `<common dir>/objects/info/commit-graph(s)` exists (§5.7).
    pub fn has_commit_graph(&self) -> bool {
        let info = self.common_dir.join("objects").join("info");
        info.join("commit-graph").is_file() || info.join("commit-graphs").join("commit-graph-chain").is_file()
    }
}

pub fn open_gix(path: &Path) -> Result<gix::Repository, GitError> {
    crate::guard::assert_not_ui_thread("gix");
    let opts = gix::open::Options::isolated().strict_config(false);
    let repo = gix::open_opts(path, opts).or_else(|_| gix::open(path)).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("not a git repository") || msg.contains("Could not find") || msg.contains("does not appear") {
            GitError::new(GitErrorKind::NotARepository, format!("{}: {msg}", path.display()))
        } else {
            GitError::new(GitErrorKind::Other, format!("could not open {}: {msg}", path.display()))
        }
    })?;
    Ok(repo)
}

/// Opens the repository at `path` (its working tree root or any folder
/// inside it with `discover`).
pub fn open(path: &Path) -> Result<RepoPaths, GitError> {
    let repo = open_gix(path)?;
    paths_of(&repo)
}

pub fn discover(path: &Path) -> Result<RepoPaths, GitError> {
    let repo = gix::discover(path)
        .map_err(|e| GitError::new(GitErrorKind::NotARepository, format!("{}: {e}", path.display())))?;
    paths_of(&repo)
}

fn paths_of(repo: &gix::Repository) -> Result<RepoPaths, GitError> {
    let workdir = repo
        .workdir()
        .ok_or_else(|| GitError::new(GitErrorKind::NotARepository, "bare repositories aren't supported"))?;
    let canon = |p: &Path| dunce_canonicalize(p);
    Ok(RepoPaths {
        workdir: canon(workdir),
        git_dir: canon(repo.git_dir()),
        common_dir: canon(repo.common_dir()),
    })
}

/// `canonicalize` without Windows' `\\?\` prefix where avoidable.
pub fn dunce_canonicalize(p: &Path) -> PathBuf {
    match std::fs::canonicalize(p) {
        Ok(c) => {
            #[cfg(windows)]
            {
                let s = c.to_string_lossy();
                if let Some(rest) = s.strip_prefix(r"\\?\") {
                    if !rest.starts_with("UNC\\") && rest.len() < 260 {
                        return PathBuf::from(rest);
                    }
                }
            }
            c
        }
        Err(_) => p.to_path_buf(),
    }
}

/// Repository formats gh-rustop can't read correctly yet (§5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatProblem {
    Reftable,
    UnknownExtension(String),
}

/// Reads `extensions.*` from the repo config and reports anything the gix
/// read path doesn't support.
pub fn check_format(paths: &RepoPaths) -> Option<FormatProblem> {
    let config = std::fs::read_to_string(paths.common_dir.join("config")).ok()?;
    let mut in_ext = false;
    for line in config.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_ext = t.to_ascii_lowercase().starts_with("[extensions");
            continue;
        }
        if !in_ext || t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        let (k, v) = t.split_once('=').map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))?;
        match k.as_str() {
            "refstorage" if v.eq_ignore_ascii_case("reftable") => return Some(FormatProblem::Reftable),
            "refstorage" | "objectformat" | "worktreeconfig" | "noop" | "preciousobjects" | "partialclone" => {}
            other => return Some(FormatProblem::UnknownExtension(other.to_string())),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_reftable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config"),
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefStorage = reftable\n",
        )
        .unwrap();
        let paths = RepoPaths {
            workdir: dir.path().into(),
            git_dir: dir.path().into(),
            common_dir: dir.path().into(),
        };
        assert_eq!(check_format(&paths), Some(FormatProblem::Reftable));
        std::fs::write(dir.path().join("config"), "[extensions]\n\tobjectFormat = sha256\n").unwrap();
        assert_eq!(check_format(&paths), None);
    }
}
