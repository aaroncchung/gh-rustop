#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gh_rustop_git::runner::GitRunner;
use gh_rustop_git::{RepoPaths, repo};

struct RepoTemplate {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

fn collect_tree(base: &Path, dir: &Path, dirs: &mut Vec<PathBuf>, files: &mut Vec<(PathBuf, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let rel = path.strip_prefix(base).unwrap().to_path_buf();
        if path.is_dir() {
            dirs.push(rel);
            collect_tree(base, &path, dirs, files);
        } else {
            // Skip `.git/hooks/*.sample` boilerplate that `git init` writes.
            if path.extension().is_some_and(|e| e == "sample") && path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "hooks") {
                continue;
            }
            files.push((rel, std::fs::read(&path).unwrap()));
        }
    }
}

fn empty_repo_template() -> &'static RepoTemplate {
    static TEMPLATE: OnceLock<RepoTemplate> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = home.path().join(".gitconfig");
        std::fs::write(
            &cfg,
            "[user]\n\tname = Test User\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[core]\n\tautocrlf = false\n",
        )
        .unwrap();
        let out = std::process::Command::new("git")
            .current_dir(dir.path())
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &cfg)
            .args(["init", "-q", "-b", "main"])
            .output()
            .unwrap();
        assert!(out.status.success(), "template git init failed: {}", String::from_utf8_lossy(&out.stderr));
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        collect_tree(dir.path(), dir.path(), &mut dirs, &mut files);
        RepoTemplate { dirs, files }
    })
}

fn materialize_template(tpl: &RepoTemplate, dest: &Path) {
    for d in &tpl.dirs {
        std::fs::create_dir_all(dest.join(d)).unwrap();
    }
    for (rel, bytes) in &tpl.files {
        std::fs::write(dest.join(rel), bytes).unwrap();
    }
}

pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub home: tempfile::TempDir,
    pub runner: GitRunner,
    pub paths: RepoPaths,
}

pub fn isolated_runner(home: &Path) -> GitRunner {
    isolated_runner_with(Path::new("git"), home)
}

/// Like [`isolated_runner`], but running `git` (a wrapper script in tests).
pub fn isolated_runner_with(git: &Path, home: &Path) -> GitRunner {
    let cfg = home.join(".gitconfig");
    std::fs::write(
        &cfg,
        "[user]\n\tname = Test User\n\temail = test@example.com\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[core]\n\tautocrlf = false\n",
    )
    .unwrap();
    GitRunner::new(git)
        .with_env("HOME", home.as_os_str())
        .with_env("XDG_CONFIG_HOME", home.join(".config").as_os_str())
        .with_env("GIT_CONFIG_NOSYSTEM", "1")
        .with_env("GIT_CONFIG_GLOBAL", cfg.as_os_str())
        .with_env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .with_env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
}

impl Fixture {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let runner = isolated_runner(home.path());
        materialize_template(empty_repo_template(), dir.path());
        let paths = repo::open(dir.path()).unwrap();
        Self { dir, home, runner, paths }
    }

    pub fn wd(&self) -> &Path {
        &self.paths.workdir
    }

    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let p = self.wd().join(path);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(p, content).unwrap();
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.wd().join(path)).unwrap()
    }

    pub async fn git(&self, args: &[&str]) -> String {
        self.runner.cmd(self.wd()).args(args).run().await.unwrap_or_else(|e| panic!("git {args:?}: {e:?}")).stdout_str()
    }

    pub async fn git_stdin(&self, args: &[&str], stdin: &[u8]) -> String {
        self.runner.cmd(self.wd()).args(args).stdin(stdin.to_vec()).run().await.unwrap().stdout_str()
    }

    pub async fn commit_all(&self, msg: &str) -> String {
        self.git(&["add", "-A"]).await;
        self.git(&["commit", "-q", "-m", msg]).await;
        self.head().await
    }

    pub async fn show(&self, spec: &str) -> Vec<u8> {
        if let Some(path) = spec.strip_prefix("HEAD:")
            && let Ok(repo) = gix::open(self.wd())
            && let Ok(tree) = repo.head_tree()
            && let Ok(Some(entry)) = tree.lookup_entry_by_path(path)
            && let Ok(obj) = entry.object()
        {
            return obj.data.to_vec();
        }
        self.runner.cmd(self.wd()).args(["cat-file", "blob", spec]).run().await.unwrap().stdout
    }

    pub async fn head(&self) -> String {
        if let Ok(repo) = gix::open(self.wd())
            && let Ok(id) = repo.head_id()
        {
            return id.to_string();
        }
        self.git(&["rev-parse", "HEAD"]).await.trim().to_string()
    }

    /// A fake gh-rustop executable implementing the sequence-editor and
    /// editor helpers in sh, mirroring the real ones.
    pub fn helper_script(&self) -> PathBuf {
        let p = self.home.path().join("fake-gh-rustop");
        std::fs::write(
            &p,
            r#"#!/bin/sh
set -e
case "$1" in
  sequence-editor) cp "$2" "$3" ;;
  editor)
    gd=$(git rev-parse --git-dir)
    oid=$(grep -v '^#' "$gd/rebase-merge/done" | grep -v '^$' | tail -n 1 | awk '{print $2}')
    for f in "$GH_RUSTOP_EDITOR_MESSAGES"/*.txt; do
      b=$(basename "$f" .txt)
      case "$b" in "$oid"*) cp "$f" "$2"; exit 0 ;; esac
    done
    ;;
esac
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }
}
