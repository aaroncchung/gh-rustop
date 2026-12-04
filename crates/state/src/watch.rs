//! Watching the selected repository's git dir and common dir (§5.6).

use std::path::{Path, PathBuf};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use gh_rustop_git::RepoPaths;
use gh_rustop_git::commit::TEMP_INDEX_PREFIX;

pub struct RepoWatcher {
    _watcher: RecommendedWatcher,
    pub conflict_files: Vec<PathBuf>,
}

/// Whether an event path should trigger a refresh.
pub fn relevant(path: &Path, paths: &RepoPaths) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    if name.starts_with(TEMP_INDEX_PREFIX) || name.ends_with(".lock") {
        return false;
    }
    for base in [&paths.git_dir, &paths.common_dir] {
        if let Ok(rest) = path.strip_prefix(base) {
            let first = rest.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
            if first == "objects" || first == "logs" || first == "gh-rustop" {
                return false;
            }
        }
    }
    // gh-rustop's own backup refs don't change what's shown.
    !path.to_string_lossy().contains("refs/gh-rustop/")
}

impl RepoWatcher {
    /// `on_change` is called (from notify's thread) for relevant events; the
    /// controller batches them over 150 ms.
    pub fn start(paths: &RepoPaths, conflict_files: &[PathBuf], on_change: impl Fn() + Send + 'static) -> notify::Result<Self> {
        let p2 = paths.clone();
        let mut w = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                if matches!(ev.kind, notify::EventKind::Access(_)) {
                    return;
                }
                if ev.paths.iter().any(|p| relevant(p, &p2)) {
                    on_change();
                }
            }
        })?;
        w.watch(&paths.git_dir, RecursiveMode::NonRecursive)?;
        if paths.common_dir != paths.git_dir {
            w.watch(&paths.common_dir, RecursiveMode::NonRecursive)?;
        }
        let refs = paths.common_dir.join("refs");
        if refs.is_dir() {
            let _ = w.watch(&refs, RecursiveMode::Recursive);
        }
        for d in ["rebase-merge", "rebase-apply"] {
            let p = paths.git_dir.join(d);
            if p.is_dir() {
                let _ = w.watch(&p, RecursiveMode::NonRecursive);
            }
        }
        for f in conflict_files {
            let _ = w.watch(f, RecursiveMode::NonRecursive);
        }
        Ok(Self { _watcher: w, conflict_files: conflict_files.to_vec() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_noise() {
        let paths = RepoPaths { workdir: "/r".into(), git_dir: "/r/.git".into(), common_dir: "/r/.git".into() };
        assert!(relevant(Path::new("/r/.git/HEAD"), &paths));
        assert!(relevant(Path::new("/r/.git/refs/heads/feature/x"), &paths));
        assert!(!relevant(Path::new("/r/.git/index.lock"), &paths));
        assert!(!relevant(Path::new("/r/.git/gh-rustop-index-abc"), &paths));
        assert!(!relevant(Path::new("/r/.git/objects/ab/cdef"), &paths));
        assert!(!relevant(Path::new("/r/.git/refs/gh-rustop/backup/x/refs/heads/main"), &paths));
    }
}
