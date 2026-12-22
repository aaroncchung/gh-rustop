//! `GitRunner`: the one place that starts `git` child processes (§5.4).
//!
//! Every invocation gets the same environment and argument rules:
//! `GIT_TERMINAL_PROMPT=0`, C-locale messages, `core.quotepath=false`, the
//! askpass/editor helpers when configured, `--` before paths and `:(literal)`
//! pathspecs. Callers declare which exit codes count as success.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;

use crate::errors::{GitError, GitErrorKind};
use crate::progress::{Progress, ProgressParser};

#[cfg(windows)]
mod direct;
mod tree;
use tree::ProcessTree;

/// How long [`GitRunner::ref_transaction`] waits for Git to lock the refs.
pub const REF_PREPARE_TIMEOUT: Duration = Duration::from_secs(10);

/// Once Git has exited, how long its output pipes may stay quiet before we
/// stop reading them (R-20). A process Git started that is still running
/// (a hook's background job, an SSH `ControlPersist` master, a credential
/// daemon) holds them open, so EOF may never come.
const DRAIN_IDLE: Duration = Duration::from_millis(200);
/// Upper bound on that drain even while output keeps coming.
const DRAIN_MAX: Duration = Duration::from_secs(2);

/// The exact Git a helper's parent `git` is, set for the helper modes so
/// their config reads use the same Git (R-130).
pub const GIT_EXE_ENV: &str = "GH_RUSTOP_GIT_EXE";

/// Process-wide `git` spawn count and `run()` wall time, read by the perf
/// eval to attribute a scenario's cost to Git (bench builds only).
#[cfg(feature = "bench")]
pub mod bench_counters {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SPAWNS: AtomicU64 = AtomicU64::new(0);
    static WALL_US: AtomicU64 = AtomicU64::new(0);

    pub(super) fn spawned() {
        SPAWNS.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn finished(d: Duration) {
        WALL_US.fetch_add(d.as_micros() as u64, Ordering::Relaxed);
    }

    /// `(spawns, wall_ms)` since process start; `wall_ms` sums `GitCommand::run` calls.
    pub fn snapshot() -> (u64, f64) {
        (SPAWNS.load(Ordering::Relaxed), WALL_US.load(Ordering::Relaxed) as f64 / 1000.0)
    }
}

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
    /// The program behind Git for Windows' `git.exe` wrapper.
    #[cfg(windows)]
    direct: Option<Arc<direct::DirectGit>>,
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
        let git = git.into();
        Self {
            #[cfg(windows)]
            direct: direct::DirectGit::behind(&git).map(Arc::new),
            git,
            helper: None,
            extra_env: Vec::new(),
        }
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
            light: false,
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
        let mut child = cmd.spawn()?;
        // Declared after `child`, so on cancellation it is dropped first and
        // kills the whole tree (R-55); `kill_on_drop` then reaps `git`.
        let mut tree = ProcessTree::attach(&child);
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = tokio::io::BufReader::new(child.stdout.take().expect("piped"));
        let mut stderr = Pipe::spawn(child.stderr.take().expect("piped"), None);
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
                tree.kill();
                let _ = child.start_kill();
                let status = child.wait().await.ok();
                tree.disarm();
                drain(&mut [&mut stderr]).await;
                let err = String::from_utf8_lossy(&stderr.take().0).trim().to_string();
                let mut msg = format!("Git {why} while locking refs, so nothing was changed.");
                if let Some(status) = status {
                    msg.push_str(&format!(" ({})", describe_status(status)));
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
        // The rest of stdout is read alongside `wait` (R-20): a
        // reference-transaction hook's background job may hold it open.
        let mut stdout = Pipe::spawn(stdout, None);
        let status = child.wait().await.map_err(|e| GitError::new(GitErrorKind::Other, format!("couldn't wait for Git: {e}")))?;
        tree.disarm();
        drain(&mut [&mut stdout, &mut stderr]).await;
        let (rest, out_err) = stdout.take();
        let (err, err_err) = stderr.take();
        if let Some(e) = out_err.or(err_err) {
            return Err(read_error(e));
        }
        seen.extend_from_slice(&rest);
        let mut stderr = String::from_utf8_lossy(&err).into_owned();
        let exit_code = exit_code(status, &mut stderr);
        let output = GitOutput { exit_code, stdout: seen, stderr, duration: started.elapsed() };
        match decision {
            None => Err(GitError::from_output(if output.exit_code == 0 { GitOutput { exit_code: 128, ..output } } else { output })),
            Some(Err(e)) => Err(e),
            Some(Ok(false)) => Ok(false),
            Some(Ok(true)) if output.exit_code == 0 => Ok(true),
            Some(Ok(true)) => Err(GitError::from_output(output)),
        }
    }

    pub async fn version(&self) -> Result<GitVersion, GitError> {
        let out = self.cmd(std::env::temp_dir()).light().arg("--version").run().await?;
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
    light: bool,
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

    /// For frequent reads: on Windows, starts only `git` itself. Otherwise
    /// each call also starts Git's wrapper and a hidden console, which costs
    /// more than a typical `git status`. Not for commands that can run hooks
    /// or prompt: their programs may expect a console.
    pub fn light(mut self) -> Self {
        self.light = true;
        self
    }

    fn build(&self) -> tokio::process::Command {
        #[cfg(windows)]
        let direct = self.runner.direct.as_deref().filter(|_| self.light);
        #[cfg(windows)]
        let git = direct.map_or(&self.runner.git, |d| &d.exe);
        #[cfg(not(windows))]
        let git = &self.runner.git;
        let mut cmd = tokio::process::Command::new(git);
        #[cfg(windows)]
        if let Some(path) = direct.and_then(|d| d.search_path()) {
            cmd.env("PATH", path);
        }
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
        // Callers that run a rebase set `GIT_SEQUENCE_EDITOR` themselves;
        // one inherited from the shell that started gh-rustop never applies.
        cmd.env_remove("GIT_SEQUENCE_EDITOR");
        match &self.runner.helper {
            Some(h) => {
                cmd.env("GIT_ASKPASS", &h.exe);
                cmd.env("SSH_ASKPASS", &h.exe);
                cmd.env("GH_RUSTOP_ASKPASS", "1");
                cmd.env("SSH_ASKPASS_REQUIRE", "force");
                cmd.env("GIT_EDITOR", format!("{} editor", sh_quote_path(&h.exe)));
                // The helpers read config with this exact Git (R-130).
                if self.runner.git.is_absolute() {
                    cmd.env(GIT_EXE_ENV, &self.runner.git);
                } else {
                    cmd.env_remove(GIT_EXE_ENV);
                }
            }
            None => {
                // No helper (R-132): never fall back to an editor or askpass
                // inherited from the environment gh-rustop was started in
                // (`vi`, another app's askpass). `GIT_EDITOR` outranks
                // `core.editor`, so it's removed rather than set to `false`:
                // an explicit `core.editor` (config or `-c`) still applies,
                // and `VISUAL=false` replaces Git's built-in `vi` fallback.
                // Removing `GIT_ASKPASS` likewise keeps `core.askPass`.
                // OpenSSH may have a GUI askpass compiled in that it runs
                // without `SSH_ASKPASS` set; `never` rules that out (R-132).
                cmd.env_remove("GIT_EDITOR");
                cmd.env("VISUAL", "false");
                cmd.env("EDITOR", "false");
                cmd.env_remove("GIT_ASKPASS");
                cmd.env_remove("SSH_ASKPASS");
                cmd.env("SSH_ASKPASS_REQUIRE", "never");
                cmd.env_remove("GH_RUSTOP_ASKPASS");
                cmd.env_remove(GIT_EXE_ENV);
            }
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
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
            cmd.creation_flags(if direct.is_some() { DETACHED_PROCESS } else { CREATE_NO_WINDOW });
        }
        ProcessTree::configure(&mut cmd);
        cmd
    }

    /// Starts `git`, telling apart a missing Git from a missing folder (R-80).
    fn spawn(&self) -> Result<tokio::process::Child, GitError> {
        #[cfg(feature = "bench")]
        bench_counters::spawned();
        self.build().spawn().map_err(|e| spawn_error(&self.runner.git, &self.cwd, e))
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
        let mut child = self.spawn()?;
        // Dropped before `child` on cancellation: kills Git's whole process
        // tree (R-55). The pipes below abort their reader tasks on drop, so
        // a cancelled call's progress callback stops too.
        let mut tree = ProcessTree::attach(&child);

        // Errors are ignored: Git may exit without reading all of stdin.
        let _stdin = match (self.stdin, child.stdin.take()) {
            (Some(data), Some(mut pipe)) => Some(AbortOnDrop(tokio::spawn(async move {
                let _ = pipe.write_all(&data).await;
                let _ = pipe.shutdown().await;
            }))),
            _ => None,
        };
        let mut stdout = Pipe::spawn(child.stdout.take().expect("piped"), None);
        let mut stderr = Pipe::spawn(child.stderr.take().expect("piped"), self.progress.clone());
        // Wait for Git itself, not for EOF on its pipes (R-20).
        let status = child.wait().await.map_err(|e| GitError::new(GitErrorKind::Other, format!("couldn't wait for Git: {e}")))?;
        tree.disarm();
        drain(&mut [&mut stdout, &mut stderr]).await;
        let (out, out_err) = stdout.take();
        let (err, err_err) = stderr.take();
        if let Some(e) = out_err.or(err_err) {
            return Err(read_error(e));
        }
        let mut stderr = String::from_utf8_lossy(&err).into_owned();
        let exit_code = exit_code(status, &mut stderr);
        let output = GitOutput { exit_code, stdout: out, stderr, duration: started.elapsed() };
        #[cfg(feature = "bench")]
        bench_counters::finished(output.duration);
        if output.duration > Duration::from_millis(500) {
            tracing::debug!(cmd = %cmdline, ms = output.duration.as_millis() as u64, "slow git call");
        } else {
            tracing::trace!(cmd = %cmdline, code = output.exit_code, "git");
        }
        if self.ok_codes.contains(&output.exit_code) { Ok(output) } else { Err(GitError::from_output(output)) }
    }
}

/// Aborts a task when dropped.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One of Git's output pipes, read by its own task into a shared buffer so
/// what was read survives the task being stopped.
struct Pipe {
    data: Arc<Mutex<Vec<u8>>>,
    task: JoinHandle<io::Result<()>>,
    /// The task's result, once it finished on its own.
    result: Option<io::Result<()>>,
}

impl Pipe {
    fn spawn<R: AsyncRead + Unpin + Send + 'static>(mut reader: R, progress: Option<ProgressFn>) -> Self {
        let data = Arc::new(Mutex::new(Vec::new()));
        let sink = data.clone();
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 16 * 1024];
            let mut parser = ProgressParser::default();
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                sink.lock().extend_from_slice(&buf[..n]);
                if let Some(cb) = &progress {
                    for p in parser.feed(&buf[..n]) {
                        cb(p);
                    }
                }
            }
        });
        Self { data, task, result: None }
    }

    fn len(&self) -> usize {
        self.data.lock().len()
    }

    /// What was read, and the read error if there was one.
    fn take(&mut self) -> (Vec<u8>, Option<io::Error>) {
        let err = match self.result.take() {
            Some(Err(e)) => Some(e),
            _ => None,
        };
        (std::mem::take(&mut *self.data.lock()), err)
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Reads the pipes to EOF after Git exited, giving up on a pipe once it has
/// been quiet for [`DRAIN_IDLE`] (or after [`DRAIN_MAX`]): something Git
/// started still holds it open (R-20). Git's own output is complete by then.
async fn drain(pipes: &mut [&mut Pipe]) {
    async fn one(p: &mut Pipe, until: Instant) {
        loop {
            let before = p.len();
            let wait = DRAIN_IDLE.min(until.saturating_duration_since(Instant::now()));
            match tokio::time::timeout(wait, &mut p.task).await {
                Ok(r) => {
                    p.result = Some(r.unwrap_or_else(|e| Err(io::Error::other(e))));
                    return;
                }
                Err(_) if p.len() == before || Instant::now() >= until => {
                    p.task.abort();
                    tracing::debug!("git exited but its output stayed open; stopped reading");
                    return;
                }
                Err(_) => {}
            }
        }
    }
    let until = Instant::now() + DRAIN_MAX;
    match pipes {
        [a] => one(a, until).await,
        [a, b] => {
            tokio::join!(one(a, until), one(b, until));
        }
        _ => {
            for p in pipes.iter_mut() {
                one(p, until).await;
            }
        }
    }
}

fn read_error(e: io::Error) -> GitError {
    GitError::new(GitErrorKind::Other, format!("couldn't read Git's output: {e}"))
}

/// A spawn failure, by cause (R-80): only a missing Git is `GitNotFound`.
fn spawn_error(git: &Path, cwd: &Path, e: io::Error) -> GitError {
    if !cwd.is_dir() {
        return GitError::new(GitErrorKind::NotARepository, format!("{}: the folder doesn't exist or isn't a folder ({e})", cwd.display()));
    }
    match e.kind() {
        io::ErrorKind::NotFound => GitError::new(GitErrorKind::GitNotFound, format!("Git couldn't be found at {}: {e}", git.display())),
        io::ErrorKind::PermissionDenied => {
            GitError::new(GitErrorKind::Other, format!("couldn't run Git ({}) in {}: permission denied ({e})", git.display(), cwd.display()))
        }
        _ => GitError::new(GitErrorKind::Other, format!("couldn't start Git ({}): {e}", git.display())),
    }
}

/// Git's exit code. Killed by a signal (Unix), it is `128 + signal`, the
/// shell's convention, and the signal is noted in `stderr` (R-80).
fn exit_code(status: ExitStatus, stderr: &mut String) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            if !stderr.is_empty() && !stderr.ends_with('\n') {
                stderr.push('\n');
            }
            stderr.push_str(&format!("git was terminated by signal {sig}"));
            return 128 + sig;
        }
    }
    let _ = stderr;
    -1
}

/// "exit code 1" / "terminated by signal 9".
fn describe_status(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("terminated by signal {sig}");
        }
    }
    "no exit code".into()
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
        return is_executable(p).then(|| p.to_path_buf());
    }
    let exe = if cfg!(windows) { "git.exe" } else { "git" };
    let mut dirs = Vec::new();
    // Windows: the registry `PATH` first, so a Git installed while gh-rustop
    // is running is found, then the process `PATH` too (R-79).
    #[cfg(windows)]
    if let Some(p) = windows_registry_path() {
        dirs.extend(std::env::split_paths(&p));
    }
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p));
    }
    if let Some(found) = find_in(dirs, exe) {
        return Some(found);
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
            if is_executable(&c) {
                return Some(c);
            }
        }
    }
    None
}

/// The first `dirs/exe` that can be run. Empty and relative `PATH` entries
/// (which mean "the current folder") are skipped.
fn find_in(dirs: impl IntoIterator<Item = PathBuf>, exe: &str) -> Option<PathBuf> {
    dirs.into_iter().filter(|d| d.is_absolute()).map(|d| d.join(exe)).find(|c| is_executable(c))
}

/// A regular file (after symlinks) that can be executed: on Unix at least
/// one execute bit must be set, so a stray non-executable `git` earlier in
/// `PATH` doesn't hide the real one (R-79).
fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// System then user `PATH` from the registry, expanded (§5.4). Read with the
/// registry API as UTF-16, so no console code page is involved (R-79).
#[cfg(windows)]
fn windows_registry_path() -> Option<OsString> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    let system = registry_string(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment", "Path");
    let user = registry_string(HKEY_CURRENT_USER, "Environment", "Path");
    let parts: Vec<OsString> = [system, user].into_iter().flatten().filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let mut joined = OsString::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            joined.push(";");
        }
        joined.push(p);
    }
    Some(joined)
}

/// A `REG_SZ`/`REG_EXPAND_SZ` value, with `%VAR%` references expanded.
#[cfg(windows)]
fn registry_string(root: windows_sys::Win32::System::Registry::HKEY, subkey: &str, value: &str) -> Option<OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows_sys::Win32::System::Registry::{RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};

    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (subkey, value) = (wide(subkey), wide(value));
    let mut buf: Vec<u16> = vec![0; 1024];
    let raw = loop {
        let mut bytes = u32::try_from(buf.len() * 2).ok()?;
        // SAFETY: both names are NUL-terminated; `buf` holds `bytes` bytes.
        let rc = unsafe {
            RegGetValueW(
                root,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        match rc {
            ERROR_SUCCESS => {
                let mut units = &buf[..(bytes as usize / 2).min(buf.len())];
                while let [rest @ .., 0] = units {
                    units = rest;
                }
                break units.to_vec();
            }
            ERROR_MORE_DATA if buf.len() < (1 << 20) => buf.resize((bytes as usize).div_ceil(2).max(buf.len() * 2), 0),
            _ => return None,
        }
    };
    let src: Vec<u16> = raw.iter().copied().chain(Some(0)).collect();
    let mut out: Vec<u16> = vec![0; src.len() + 256];
    loop {
        // SAFETY: `src` is NUL-terminated; `out` holds `out.len()` units.
        let n = unsafe { ExpandEnvironmentStringsW(src.as_ptr(), out.as_mut_ptr(), u32::try_from(out.len()).ok()?) } as usize;
        if n == 0 {
            return Some(OsString::from_wide(&raw));
        }
        if n <= out.len() {
            // `n` counts the terminating NUL.
            return Some(OsString::from_wide(&out[..n - 1]));
        }
        out.resize(n, 0);
    }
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
                Err(e) if e.message.contains("busy") => tokio::time::sleep(Duration::from_millis(20)).await,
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

    // R-79: a non-executable `git` earlier in PATH doesn't hide the real
    // one; empty and relative entries (the current folder) are skipped.
    #[cfg(unix)]
    #[test]
    fn find_in_path_needs_an_executable_file() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let (plain, real, folder) = (root.path().join("plain"), root.path().join("real"), root.path().join("folder"));
        for d in [&plain, &real, &folder] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(plain.join("git"), "not a program").unwrap();
        std::fs::set_permissions(plain.join("git"), std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::create_dir(folder.join("git")).unwrap();
        std::fs::write(real.join("git"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(real.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.path().join("link");
        std::fs::create_dir(&link).unwrap();
        std::os::unix::fs::symlink(real.join("git"), link.join("git")).unwrap();

        let dirs = |v: &[&Path]| v.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>();
        assert_eq!(find_in(dirs(&[&plain, &folder, &real]), "git"), Some(real.join("git")));
        assert_eq!(find_in(dirs(&[&plain, &link]), "git"), Some(link.join("git")));
        assert_eq!(find_in(dirs(&[Path::new(""), Path::new("real"), &plain]), "git"), None);
        assert!(!is_executable(&plain.join("git")));
        assert!(find_git(Some(&plain.join("git"))).is_none());
        assert_eq!(find_git(Some(&real.join("git"))), Some(real.join("git")));
    }

    // R-132: what a call gets without and with a helper.
    #[test]
    fn editor_environment_depends_on_the_helper() {
        let env = |r: &GitRunner| -> Vec<(OsString, Option<OsString>)> {
            r.cmd(".").build().as_std().get_envs().map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string()))).collect()
        };
        let get = |e: &[(OsString, Option<OsString>)], k: &str| e.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let plain = env(&GitRunner::new("git"));
        assert_eq!(get(&plain, "GIT_EDITOR"), Some(None), "GIT_EDITOR must be removed");
        assert_eq!(get(&plain, "VISUAL"), Some(Some("false".into())));
        assert_eq!(get(&plain, "EDITOR"), Some(Some("false".into())));
        for k in ["GIT_ASKPASS", "SSH_ASKPASS", "GH_RUSTOP_ASKPASS", "GIT_SEQUENCE_EDITOR", GIT_EXE_ENV] {
            assert_eq!(get(&plain, k), Some(None), "{k} must be removed");
        }
        // R-132: OpenSSH's compiled-in askpass is ruled out too.
        assert_eq!(get(&plain, "SSH_ASKPASS_REQUIRE"), Some(Some("never".into())));
        let helped = env(&GitRunner::new("git").with_helper(HelperConfig { exe: PathBuf::from("/opt/gh-rustop") }));
        assert_eq!(get(&helped, "GIT_EDITOR"), Some(Some("'/opt/gh-rustop' editor".into())));
        assert_eq!(get(&helped, "GH_RUSTOP_ASKPASS"), Some(Some("1".into())));
        assert_eq!(get(&helped, "SSH_ASKPASS_REQUIRE"), Some(Some("force".into())));
        assert_eq!(get(&helped, "VISUAL"), None);
        // R-130: the helpers get this exact Git, but never a relative one.
        assert_eq!(get(&helped, GIT_EXE_ENV), Some(None));
        let git = std::env::current_dir().unwrap().join("bin").join("git");
        let helped = env(&GitRunner::new(&git).with_helper(HelperConfig { exe: PathBuf::from("/opt/gh-rustop") }));
        assert_eq!(get(&helped, GIT_EXE_ENV), Some(Some(git.into_os_string())));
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
