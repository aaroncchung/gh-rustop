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
    let repo = gix::discover(path).map_err(|e| GitError::new(GitErrorKind::NotARepository, format!("{}: {e}", path.display())))?;
    paths_of(&repo)
}

fn paths_of(repo: &gix::Repository) -> Result<RepoPaths, GitError> {
    let workdir = repo.workdir().ok_or_else(|| GitError::new(GitErrorKind::NotARepository, "bare repositories aren't supported"))?;
    let canon = |p: &Path| dunce_canonicalize(p);
    Ok(RepoPaths { workdir: canon(workdir), git_dir: canon(repo.git_dir()), common_dir: canon(repo.common_dir()) })
}

/// `canonicalize` without Windows' `\\?\` prefix where avoidable.
pub fn dunce_canonicalize(p: &Path) -> PathBuf {
    match std::fs::canonicalize(p) {
        Ok(c) => {
            #[cfg(windows)]
            {
                // Long paths keep the prefix: without it Win32 calls fail
                // past MAX_PATH. UNC paths too, as before.
                if let Some(plain) = strip_verbatim(&c) {
                    let s = plain.to_string_lossy();
                    if !s.starts_with(r"\\") && s.len() < 260 {
                        return plain;
                    }
                }
            }
            c
        }
        Err(_) => p.to_path_buf(),
    }
}

/// The plain form of a Windows verbatim path (§R-72):
/// `\\?\UNC\srv\share\x` → `\\srv\share\x` and `\\?\C:\x` → `C:\x` at any
/// length. Other verbatim or device paths (`\\?\GLOBALROOT\…`, `\\?\Volume{…}`,
/// `\\.\…`) have no plain equivalent and give `None`. Anything without a
/// prefix is returned unchanged. Pure string logic, so it runs everywhere.
pub fn strip_verbatim_str(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.get(..4).filter(|p| p.eq_ignore_ascii_case(r"UNC\")).map(|_| &rest[4..]) {
            // `\\?\UNC\server\share…`: needs at least a server name.
            return (!unc.is_empty() && !unc.starts_with('\\')).then(|| format!(r"\\{unc}"));
        }
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return Some(rest.to_string());
        }
        return None;
    }
    if s.starts_with(r"\\.\") || s.starts_with(r"\??\") {
        return None;
    }
    Some(s.to_string())
}

/// [`strip_verbatim_str`] for paths. A non-UTF-8 path is returned as is
/// unless it has a verbatim prefix.
pub fn strip_verbatim(p: &Path) -> Option<PathBuf> {
    match p.to_str() {
        Some(s) => strip_verbatim_str(s).map(PathBuf::from),
        None => {
            let lossy = p.to_string_lossy();
            (!lossy.starts_with(r"\\?\") && !lossy.starts_with(r"\\.\")).then(|| p.to_path_buf())
        }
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
///
/// Like Git, extensions only take effect under `core.repositoryFormatVersion
/// = 1`: a version-0 repo with a stray `extensions.someTool` is a normal repo
/// (R-73). Git still refuses a version-0 repo that sets a v1-only extension,
/// so those (and reftable) are reported either way.
pub fn check_format(paths: &RepoPaths) -> Option<FormatProblem> {
    const V1_ONLY: &[&str] = &["refstorage", "objectformat", "compatobjectformat", "relativeworktrees", "noop-v1"];
    let config = gix::config::File::from_path_no_includes(paths.common_dir.join("config"), gix::config::Source::Local).ok()?;
    if config.string("extensions.refstorage").is_some_and(|v| v.eq_ignore_ascii_case(b"reftable")) {
        return Some(FormatProblem::Reftable);
    }
    // An unparsable version is treated strictly.
    let v0 = matches!(config.integer("core.repositoryformatversion"), Ok(None | Some(0)));
    for section in config.sections_by_name("extensions")? {
        let subsection = section.header().subsection_name();
        for name in section.value_names() {
            let name = name.to_ascii_lowercase();
            if let Some(subsection) = subsection {
                if v0 {
                    continue;
                }
                return Some(FormatProblem::UnknownExtension(format!("{subsection}.{name}")));
            }
            if v0 {
                if V1_ONLY.contains(&name.as_str()) {
                    return Some(FormatProblem::UnknownExtension(name));
                }
                continue;
            }
            match name.as_str() {
                "refstorage" | "objectformat" | "worktreeconfig" | "relativeworktrees" | "noop" | "preciousobjects" | "partialclone" => {}
                _ => return Some(FormatProblem::UnknownExtension(name)),
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_verbatim_prefixes() {
        let long = format!(r"\\?\C:\{}\x", "a".repeat(300));
        let cases: &[(&str, Option<&str>)] = &[
            (r"\\?\C:\x", Some(r"C:\x")),
            (r"\\?\c:\Users\me\repo", Some(r"c:\Users\me\repo")),
            (r"\\?\UNC\srv\share\x", Some(r"\\srv\share\x")),
            (r"\\?\unc\srv\share", Some(r"\\srv\share")),
            (r"\\?\GLOBALROOT\Device\HarddiskVolume1\x", None),
            (r"\\?\Volume{0000}\x", None),
            (r"\\?\C:", None),
            (r"\\?\UNC\", None),
            (r"\\?\UNC\\x", None),
            (r"\\?\UN€x", None),
            (r"\\.\pipe\x", None),
            (r"\\.\C:\x", None),
            (r"\??\C:\x", None),
            (r"C:\x", Some(r"C:\x")),
            (r"\\srv\share", Some(r"\\srv\share")),
            ("/home/me/repo", Some("/home/me/repo")),
        ];
        for (input, want) in cases {
            assert_eq!(strip_verbatim_str(input).as_deref(), *want, "{input:?}");
            assert_eq!(strip_verbatim(Path::new(input)), want.map(PathBuf::from), "{input:?}");
        }
        assert_eq!(strip_verbatim_str(&long).as_deref(), Some(&long[4..]));
    }

    #[test]
    fn checks_repository_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RepoPaths { workdir: dir.path().into(), git_dir: dir.path().into(), common_dir: dir.path().into() };
        let cases = [
            ("[extensions]\n refStorage = reftable\n", Some(FormatProblem::Reftable)),
            ("[Extensions] # Git config\n worktreeConfig\n RefStorage = \"reftable\" ; comment\n", Some(FormatProblem::Reftable)),
            ("[extensions]\n objectFormat = \"sha256\"\n refStorage = files\n worktreeConfig\n relativeWorktrees = true\n", None),
            ("[extensions]\n noop\n unknownOption\n", Some(FormatProblem::UnknownExtension("unknownoption".into()))),
            ("[extensions \"subsection\"]\n noop\n", Some(FormatProblem::UnknownExtension("subsection.noop".into()))),
            ("[extensionsOther]\n unknownOption = true\n", None),
        ];
        for (extensions, problem) in cases {
            std::fs::write(dir.path().join("config"), format!("[core]\n repositoryFormatVersion = 1\n{extensions}")).unwrap();
            assert_eq!(check_format(&paths), problem, "{extensions}");
        }
    }

    #[test]
    fn version_zero_ignores_unknown_extensions() {
        // R-73: Git ignores unknown extensions under format version 0.
        let dir = tempfile::tempdir().unwrap();
        let paths = RepoPaths { workdir: dir.path().into(), git_dir: dir.path().into(), common_dir: dir.path().into() };
        let cases = [
            ("[core]\n repositoryFormatVersion = 0\n[extensions]\n someTool = true\n", None),
            ("[core]\n bare = false\n[extensions]\n someTool = true\n[extensions \"x\"]\n y\n", None),
            ("[core]\n repositoryFormatVersion = 0\n[extensions]\n worktreeConfig\n partialClone = origin\n", None),
            ("[core]\n repositoryFormatVersion = 0\n[extensions]\n refStorage = reftable\n", Some(FormatProblem::Reftable)),
            ("[core]\n repositoryFormatVersion = 0\n[extensions]\n objectFormat = sha256\n", Some(FormatProblem::UnknownExtension("objectformat".into()))),
            ("[core]\n repositoryFormatVersion = 1\n[extensions]\n someTool = true\n", Some(FormatProblem::UnknownExtension("sometool".into()))),
        ];
        for (config, problem) in cases {
            std::fs::write(dir.path().join("config"), config).unwrap();
            assert_eq!(check_format(&paths), problem, "{config}");
        }
    }
}
