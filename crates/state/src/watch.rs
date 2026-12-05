//! Watching the selected repository's git dir and common dir (§5.6).

use std::path::{Path, PathBuf};

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use gh_rustop_git::RepoPaths;
use gh_rustop_git::commit::TEMP_INDEX_PREFIX;

pub struct RepoWatcher {
    _watcher: RecommendedWatcher,
    pub conflict_files: Vec<PathBuf>,
    /// Whether an operation (rebase, merge…) was in progress when the
    /// watches were set up; the controller re-arms when that changes, so
    /// operation folders created later get watched (R-99).
    pub op_active: bool,
}

/// Whether an event path should trigger a refresh. Matches by path
/// components, never by `/` substrings, so it works with Windows `\`
/// separators too (R-99).
pub fn relevant(path: &Path, paths: &RepoPaths) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    if name.starts_with(TEMP_INDEX_PREFIX) || name.ends_with(".lock") {
        return false;
    }
    for base in [&paths.git_dir, &paths.common_dir] {
        if let Ok(rest) = path.strip_prefix(base) {
            let mut parts = rest.components().map(|c| c.as_os_str());
            match (parts.next(), parts.next()) {
                (Some(first), _) if first == "objects" || first == "logs" || first == "gh-rustop" => return false,
                // gh-rustop's own backup refs don't change what's shown.
                (Some(first), Some(second)) if first == "refs" && second == "gh-rustop" => return false,
                _ => {}
            }
        }
    }
    true
}

impl RepoWatcher {
    /// `on_change` is called (from notify's thread) for relevant events; the
    /// controller batches them over 150 ms.
    pub fn start(paths: &RepoPaths, conflict_files: &[PathBuf], op_active: bool, on_change: impl Fn() + Send + 'static) -> notify::Result<Self> {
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
        Ok(Self { _watcher: w, conflict_files: conflict_files.to_vec(), op_active })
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
        // A branch merely named like ours is still relevant.
        assert!(relevant(Path::new("/r/.git/refs/heads/gh-rustop/x"), &paths));
    }

    // R-99: Windows paths (`\` separators) are filtered the same way.
    #[cfg(windows)]
    #[test]
    fn filters_noise_with_backslashes() {
        let paths = RepoPaths { workdir: r"C:\r".into(), git_dir: r"C:\r\.git".into(), common_dir: r"C:\r\.git".into() };
        assert!(relevant(Path::new(r"C:\r\.git\HEAD"), &paths));
        assert!(!relevant(Path::new(r"C:\r\.git\refs\gh-rustop\backup\x"), &paths));
        assert!(!relevant(Path::new(r"C:\r\.git\objects\ab\cd"), &paths));
    }

    // R-99: with a rebase started later, its folder is watched once the
    // watcher is re-armed with the operation active.
    #[test]
    fn rearmed_watcher_sees_operation_folders() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(git_dir.join("rebase-merge")).unwrap();
        let paths = RepoPaths { workdir: dir.path().into(), git_dir: git_dir.clone(), common_dir: git_dir.clone() };
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let w = RepoWatcher::start(&paths, &[], true, move || {
            h.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        assert!(w.op_active);
        std::fs::write(git_dir.join("rebase-merge").join("done"), "pick x\n").unwrap();
        let start = std::time::Instant::now();
        while hits.load(Ordering::SeqCst) == 0 && start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(hits.load(Ordering::SeqCst) > 0, "a change inside rebase-merge is seen");
    }
}
