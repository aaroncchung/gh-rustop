//! `GitRunner`: the one place that starts `git` child processes (§5.4).
//!
//! Every invocation gets the same environment and argument rules:
//! `GIT_TERMINAL_PROMPT=0`, C-locale messages, `core.quotepath=false`, the
//! askpass/editor helpers when configured, `--` before paths and `:(literal)`
//! pathspecs. Callers declare which exit codes count as success.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::errors::{GitError, GitErrorKind};
use crate::progress::{Progress, ProgressParser};

/// How long [`GitRunner::ref_transaction`] waits for Git to lock the refs.
pub const REF_PREPARE_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum supported Git version (§4).
pub const MIN_GIT_VERSION: GitVersion = GitVersion { major: 2, minor: 43, patch: 0 };

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl GitVersion {
    /// Parses `git version 2.43.0` / `git version 2.45.1.windows.1`.
    pub fn parse(s: &str) -> Option<Self> {
        let rest = s.trim().strip_prefix("git version ")?;
        let mut it = rest.split(|c: char| c == '.' || c.is_whitespace());
        let major = it.next()?.parse().ok()?;
        let minor = it.next()?.parse().ok()?;
        let patch = it.next().and_then(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()).unwrap_or(0);
        Some(Self { major, minor, patch })
    }
}

impl std::fmt::Display for GitVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// How the helper subcommands (§8.3) are wired into Git.
#[derive(Debug, Clone)]
pub struct HelperConfig {
    /// Absolute path of the gh-rustop executable.
    pub exe: PathBuf,
}

/// Output of one `git` invocation.
#[derive(Debug, Clone, Default)]
pub struct GitOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub duration: Duration,
}

impl GitOutput {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stdout_trimmed(&self) -> String {
        self.stdout_str().trim().to_string()
    }
}

#[derive(Clone)]
pub struct GitRunner {
    git: PathBuf,
    helper: Option<HelperConfig>,
    /// Extra environment applied to every call (tests use this to isolate config).
    extra_env: Vec<(OsString, OsString)>,
}

impl std::fmt::Debug for GitRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRunner").field("git", &self.git).finish()
    }
}

impl GitRunner {
    pub fn new(git: impl Into<PathBuf>) -> Self {
        Self { git: git.into(), helper: None, extra_env: Vec::new() }
    }

    /// Finds Git: the configured path wins, then `PATH`, then (Windows) the
    /// standard install locations (§5.4).
    pub fn find(configured: Option<&Path>) -> Option<Self> {
        find_git(configured).map(Self::new)
    }

    pub fn with_helper(mut self, helper: HelperConfig) -> Self {
        self.helper = Some(helper);
        self
    }

    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.extra_env.push((key.into(), value.into()));
        self
    }

    pub fn git_path(&self) -> &Path {
        &self.git
    }

    pub fn helper(&self) -> Option<&HelperConfig> {
        self.helper.as_ref()
    }

    pub fn cmd(&self, cwd: impl AsRef<Path>) -> GitCommand {
        GitCommand {
            runner: self.clone(),
            cwd: cwd.as_ref().to_path_buf(),
            config: Vec::new(),
            args: Vec::new(),
            env: Vec::new(),
            stdin: None,
            ok_codes: vec![0],
            progress: None,
        }
    }

    /// Runs `git update-ref --stdin` as an interactive transaction: sends
    /// `start`, `commands` (one per line) and `prepare`. Once Git reports
    /// `prepare: ok` every ref in the transaction is locked, so nothing else
    /// can change them while `check` runs; the transaction is committed only
    /// when `check` returns `Ok(true)` and aborted otherwise. Returns whether
    /// it was committed. A failed `prepare` (for example an old value that
    /// no longer matches) is returned as the error Git printed.
    ///
    /// Git has [`REF_PREPARE_TIMEOUT`] to answer `prepare` (R-145); after that,
    /// or on a broken pipe, it is killed and an error returned.
    pub async fn ref_transaction<F, Fut>(&self, cwd: impl AsRef<Path>, commands: &str, check: F) -> Result<bool, GitError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, GitError>>,
    {
        self.ref_transaction_within(cwd, commands, REF_PREPARE_TIMEOUT, check).await
    }

    async fn ref_transaction_within<F, Fut>(&self, cwd: impl AsRef<Path>, commands: &str, prepare_timeout: Duration, check: F) -> Result<bool, GitError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, GitError>>,
    {
        use tokio::io::AsyncBufReadExt;
        let started = Instant::now();
        let cmd = self.cmd(cwd).args(["update-ref", "--stdin"]).stdin(Vec::new());
        let mut child = cmd.build().spawn().map_err(|e| GitError::new(GitErrorKind::GitNotFound, format!("could not start git: {e}")))?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("piped"));
        let mut stderr = child.stderr.take().expect("piped");
        let stderr_task = tokio::spawn(async move {
            let mut all = Vec::new();
            let _ = stderr.read_to_end(&mut all).await;
            all
        });
        let mut script = String::from("start\n");
        for line in commands.lines().filter(|l| !l.trim().is_empty()) {
            script.push_str(line);
            script.push('\n');
        }
        script.push_str("prepare\n");
        let _ = stdin.write_all(script.as_bytes()).await;
        let _ = stdin.flush().await;
        let mut seen = Vec::new();
        // Ok(true): prepared; Ok(false): Git exited (its error follows).
        let handshake = tokio::time::timeout(prepare_timeout, async {
            loop {
                let mut line = String::new();
                if stdout.read_line(&mut line).await? == 0 {
                    return Ok::<bool, std::io::Error>(false);
                }
                seen.extend_from_slice(line.as_bytes());
                if line.trim() == "prepare: ok" {
                    return Ok(true);
                }
            }
        })
        .await;
        let prepared = match handshake {
            Ok(Ok(p)) => p,
            Ok(Err(_)) | Err(_) => {
                let why = if handshake.is_err() { "didn't answer in time" } else { "stopped responding" };
                drop(stdin);
                let _ = child.start_kill();
                let status = child.wait().await.ok();
                let err = String::from_utf8_lossy(&stderr_task.await.unwrap_or_default()).trim().to_string();
                let mut msg = format!("Git {why} while locking refs, so nothing was changed.");
                if let Some(code) = status.and_then(|s| s.code()) {
                    msg.push_str(&format!(" (exit code {code})"));
                }
                if !err.is_empty() {
                    msg.push_str(&format!("\n{err}"));
                }
                return Err(GitError::new(GitErrorKind::Other, msg));
            }
        };
        let decision = if prepared { Some(check().await) } else { None };
        let commit = matches!(decision, Some(Ok(true)));
        let _ = stdin.write_all(if commit { b"commit\n" } else { b"abort\n" }).await;
        let _ = stdin.shutdown().await;
        drop(stdin);
        let mut rest = Vec::new();
        let _ = stdout.read_to_end(&mut rest).await;
        seen.extend_from_slice(&rest);
        let status = child.wait().await.map_err(|e| GitError::new(GitErrorKind::Other, e.to_string()))?;
        let err = stderr_task.await.unwrap_or_default();
        let output =
            GitOutput { exit_code: status.code().unwrap_or(-1), stdout: seen, stderr: String::from_utf8_lossy(&err).into_owned(), duration: started.elapsed() };
        match decision {
            None => Err(GitError::from_output(if output.exit_code == 0 { GitOutput { exit_code: 128, ..output } } else { output })),
            Some(Err(e)) => Err(e),
            Some(Ok(false)) => Ok(false),
            Some(Ok(true)) if output.exit_code == 0 => Ok(true),
            Some(Ok(true)) => Err(GitError::from_output(output)),
        }
    }

    pub async fn version(&self) -> Result<GitVersion, GitError> {
        let out = self.cmd(std::env::temp_dir()).arg("--version").run().await?;
        GitVersion::parse(&out.stdout_str()).ok_or_else(|| GitError::new(GitErrorKind::Other, format!("unrecognised version: {}", out.stdout_str())))
    }
}

pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;

/// Builder for a single `git` invocation.
pub struct GitCommand {
    runner: GitRunner,
    cwd: PathBuf,
    config: Vec<String>,
    args: Vec<OsString>,
    env: Vec<(OsString, Option<OsString>)>,
    stdin: Option<Vec<u8>>,
    ok_codes: Vec<i32>,
    progress: Option<ProgressFn>,
}

impl GitCommand {
    pub fn arg(mut self, a: impl AsRef<OsStr>) -> Self {
        self.args.push(a.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args.extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    /// Adds `-c key=value` before the subcommand.
    pub fn config(mut self, key: &str, value: &str) -> Self {
        self.config.push(format!("{key}={value}"));
        self
    }

    pub fn env(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Self {
        self.env.push((k.into(), Some(v.into())));
        self
    }

    pub fn env_remove(mut self, k: impl Into<OsString>) -> Self {
        self.env.push((k.into(), None));
        self
    }

    /// Runs against a different index file (§5.5 temporary index).
    pub fn index_file(self, path: &Path) -> Self {
        self.env("GIT_INDEX_FILE", path.as_os_str())
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    /// Paths passed on stdin with `--pathspec-from-file=- --pathspec-file-nul`,
    /// each as a `:(literal)` pathspec (§5.4).
    pub fn pathspecs_stdin<P: AsRef<str>>(self, paths: &[P]) -> Self {
        let mut buf = Vec::new();
        for p in paths {
            buf.extend_from_slice(literal_pathspec(p.as_ref()).as_bytes());
            buf.push(0);
        }
        self.arg("--pathspec-from-file=-").arg("--pathspec-file-nul").stdin(buf)
    }

    pub fn ok_codes(mut self, codes: &[i32]) -> Self {
        self.ok_codes = codes.to_vec();
        self
    }

    pub fn progress(mut self, f: ProgressFn) -> Self {
        self.progress = Some(f);
        self
    }

    fn build(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.runner.git);
        cmd.current_dir(&self.cwd);
        cmd.arg("-c").arg("core.quotepath=false");
        for c in &self.config {
            cmd.arg("-c").arg(c);
        }
        cmd.args(&self.args);
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env("LANGUAGE", "C");
        cmd.env("LC_MESSAGES", "C");
        cmd.env_remove("LC_ALL");
        if let Some(h) = &self.runner.helper {
            cmd.env("GIT_ASKPASS", &h.exe);
            cmd.env("SSH_ASKPASS", &h.exe);
            cmd.env("GH_RUSTOP_ASKPASS", "1");
            cmd.env("SSH_ASKPASS_REQUIRE", "force");
            cmd.env("GIT_EDITOR", format!("{} editor", sh_quote_path(&h.exe)));
        }
        for (k, v) in &self.runner.extra_env {
            cmd.env(k, v);
        }
        for (k, v) in &self.env {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        cmd.stdin(if self.stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }

    /// A printable command line for logs (the caller must redact it if it
    /// could contain secrets; Git arguments never contain tokens here).
    pub fn display(&self) -> String {
        let mut s = String::from("git");
        for c in &self.config {
            s.push_str(" -c ");
            s.push_str(c);
        }
        for a in &self.args {
            s.push(' ');
            s.push_str(&a.to_string_lossy());
        }
        s
    }

    /// Runs the command. Dropping the returned future kills the process,
    /// which is how outdated reads are cancelled (§5.3).
    pub async fn run(self) -> Result<GitOutput, GitError> {
        let cmdline = self.display();
        let started = Instant::now();
        let mut child = self.build().spawn().map_err(|e| GitError::new(GitErrorKind::GitNotFound, format!("could not start git: {e}")))?;

        let stdin_task = match (self.stdin, child.stdin.take()) {
            (Some(data), Some(mut pipe)) => Some(tokio::spawn(async move {
                let _ = pipe.write_all(&data).await;
                let _ = pipe.shutdown().await;
            })),
            _ => None,
        };

        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let progress = self.progress.clone();
        let stderr_task = tokio::spawn(async move {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            let mut parser = ProgressParser::default();
            loop {
                match stderr.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        all.extend_from_slice(&buf[..n]);
                        if let Some(cb) = &progress {
                            for p in parser.feed(&buf[..n]) {
                                cb(p);
                            }
                        }
                    }
                }
            }
            all
        });
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).await.ok();
        let status = child.wait().await.map_err(|e| GitError::new(GitErrorKind::Other, e.to_string()))?;
        if let Some(t) = stdin_task {
            let _ = t.await;
        }
        let err = stderr_task.await.unwrap_or_default();
        let output =
            GitOutput { exit_code: status.code().unwrap_or(-1), stdout: out, stderr: String::from_utf8_lossy(&err).into_owned(), duration: started.elapsed() };
        if output.duration > Duration::from_millis(500) {
            tracing::debug!(cmd = %cmdline, ms = output.duration.as_millis() as u64, "slow git call");
        } else {
            tracing::trace!(cmd = %cmdline, code = output.exit_code, "git");
        }
        if self.ok_codes.contains(&output.exit_code) { Ok(output) } else { Err(GitError::from_output(output)) }
    }
}

/// Prefixes a repository-relative path with `:(literal)` (§5.4).
pub fn literal_pathspec(path: &str) -> String {
    format!(":(literal){path}")
}

/// Rejects user-supplied values that Git could read as an option.
pub fn reject_option_like(value: &str) -> Result<&str, GitError> {
    if value.starts_with('-') { Err(GitError::new(GitErrorKind::InvalidArgument, format!("value may not start with '-': {value}"))) } else { Ok(value) }
}

/// Quotes a path for POSIX `sh` (§8.3): wrap in `'…'`, write `'` as `'\''`,
/// and use forward slashes on Windows.
pub fn sh_quote_path(p: &Path) -> String {
    #[cfg(windows)]
    {
        // `\\?\C:\x` would become `//?/C:/x`, which Git's sh can't run (R-72).
        let plain = crate::repo::strip_verbatim(p).unwrap_or_else(|| p.to_path_buf());
        sh_quote_windows(&plain.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        sh_quote(&p.to_string_lossy())
    }
}

/// The Windows half of [`sh_quote_path`] on a string, so it's testable
/// everywhere: strip a verbatim prefix, then use forward slashes.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn sh_quote_windows(s: &str) -> String {
    let plain = crate::repo::strip_verbatim_str(s).unwrap_or_else(|| s.to_string());
    sh_quote(&plain.replace('\\', "/"))
}

pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn find_git(configured: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = configured {
        return p.is_file().then(|| p.to_path_buf());
    }
    let exe = if cfg!(windows) { "git.exe" } else { "git" };
    #[cfg(windows)]
    let path_var = windows_registry_path().or_else(|| std::env::var_os("PATH"));
    #[cfg(not(windows))]
    let path_var = std::env::var_os("PATH");
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(exe);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(windows)]
    {
        let mut cands = Vec::new();
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            cands.push(PathBuf::from(pf).join("Git\\cmd\\git.exe"));
        }
        if let Some(la) = std::env::var_os("LOCALAPPDATA") {
            cands.push(PathBuf::from(la).join("Programs\\Git\\cmd\\git.exe"));
        }
        for c in cands {
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// Re-reads `PATH` from the registry so a Git installed while gh-rustop is
/// running is found (§5.4). Falls back to the process environment.
#[cfg(windows)]
fn windows_registry_path() -> Option<OsString> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let read = |args: &[&str]| -> Option<String> {
        let out = std::process::Command::new("reg").args(args).creation_flags(CREATE_NO_WINDOW).output().ok()?;
        let s = String::from_utf8_lossy(&out.stdout).into_owned();
        s.lines().find_map(|l| l.split_once("REG_EXPAND_SZ").or_else(|| l.split_once("REG_SZ")).map(|(_, v)| v.trim().to_string()))
    };
    let system = read(&["query", r"HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment", "/v", "Path"]);
    let user = read(&["query", r"HKCU\Environment", "/v", "Path"]);
    match (system, user) {
        (None, None) => None,
        (s, u) => {
            let joined = [s, u].into_iter().flatten().collect::<Vec<_>>().join(";");
            Some(expand_env(&joined).into())
        }
    }
}

#[cfg(windows)]
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find('%') {
            let name = &after[..j];
            out.push_str(&std::env::var(name).unwrap_or_else(|_| format!("%{name}%")));
            rest = &after[j + 1..];
        } else {
            out.push_str(&rest[i..]);
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // R-145: a `git update-ref --stdin` that never answers `prepare` is
    // killed after the timeout instead of hanging the write queue.
    #[cfg(unix)]
    #[tokio::test]
    async fn ref_transaction_times_out_and_kills_git() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("hanging-git");
        let pid_file = dir.path().join("pid");
        std::fs::write(&fake, format!("#!/bin/sh\necho $$ > '{}'\necho stuck >&2\nexec sleep 60\n", pid_file.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner = GitRunner::new(&fake);
        let started = Instant::now();
        let mut r = Err(GitError::other("not run"));
        // A parallel test's fork can briefly hold the script open (ETXTBSY).
        for _ in 0..100 {
            r = runner.ref_transaction_within(dir.path(), "update HEAD 0 0", Duration::from_millis(300), || async { Ok(true) }).await;
            match &r {
                Err(e) if e.kind == GitErrorKind::GitNotFound => tokio::time::sleep(Duration::from_millis(20)).await,
                _ => break,
            }
        }
        let err = r.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(30), "waited for the hung child");
        assert!(err.message.contains("didn't answer in time"), "{}", err.message);
        assert!(err.message.contains("stuck"), "stderr not surfaced: {}", err.message);
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().parse::<i32>().unwrap();
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "the child is still running");
    }

    #[test]
    fn sh_quotes_windows_verbatim_paths() {
        assert_eq!(sh_quote_windows(r"\\?\C:\Program Files\gh-rustop.exe"), "'C:/Program Files/gh-rustop.exe'");
        assert_eq!(sh_quote_windows(r"\\?\UNC\srv\share\it's\gh-rustop.exe"), "'//srv/share/it'\\''s/gh-rustop.exe'");
        assert_eq!(sh_quote_windows(r"C:\x\gh-rustop.exe"), "'C:/x/gh-rustop.exe'");
        // No plain form: left as is rather than mangled further.
        assert_eq!(sh_quote_windows(r"\\?\GLOBALROOT\x"), "'//?/GLOBALROOT/x'");
    }

    #[test]
    fn parses_versions() {
        assert_eq!(GitVersion::parse("git version 2.43.0\n"), Some(GitVersion { major: 2, minor: 43, patch: 0 }));
        assert_eq!(GitVersion::parse("git version 2.45.1.windows.1"), Some(GitVersion { major: 2, minor: 45, patch: 1 }));
        assert_eq!(GitVersion::parse("git version 2.50.0-rc1").map(|v| v.patch), Some(0));
        assert!(GitVersion::parse("git version 2.42.9").unwrap() < MIN_GIT_VERSION);
        assert!(GitVersion::parse("nope").is_none());
    }

    #[test]
    fn quotes_for_sh() {
        assert_eq!(sh_quote("/a b/c"), "'/a b/c'");
        assert_eq!(sh_quote("C:/Users/O'Brien/x"), "'C:/Users/O'\\''Brien/x'");
    }

    #[test]
    fn literal_prefix() {
        assert_eq!(literal_pathspec("notes[1].txt"), ":(literal)notes[1].txt");
        assert!(reject_option_like("-rf").is_err());
        assert!(reject_option_like("main").is_ok());
    }
}
