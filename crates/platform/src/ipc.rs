//! Local IPC: the single-instance endpoint (§7.4) and the helper endpoint
//! used by the askpass, editor and credential helpers (§8.3).
//!
//! Messages are length-prefixed JSON (u32 little-endian length), capped per
//! endpoint (R-102). Reading a request and writing a response have
//! deadlines; nothing times out while the UI waits for the user.
//!
//! Who can connect (R-7): on Ubuntu the sockets live in a private runtime
//! folder (see [`crate::dirs::runtime_dir`]) and peers are checked with
//! `SO_PEERCRED`. On Windows the pipes carry a DACL for the user's SID only,
//! the names include the SID, and clients check the pipe's owner before
//! sending anything.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::dirs::AppDirs;
#[cfg(windows)]
use crate::win_sec;

/// Largest forwarded launch (argv and cwd) accepted.
pub const MAX_LAUNCH_MSG: usize = 1 << 20;
/// Largest helper request or response (commit messages, credentials).
pub const MAX_HELPER_MSG: usize = 8 << 20;
/// Deadline for reading a request and for writing a response.
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Deadline for the single-instance server's read and ack.
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Helper connections served at once; more are answered `Denied`.
pub const MAX_HELPER_CONNECTIONS: usize = 16;

pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let data = serde_json::to_vec(msg).map_err(io::Error::other)?;
    let len = u32::try_from(data.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&data)?;
    w.flush()
}

/// [`read_msg_limited`] with the helper cap ([`MAX_HELPER_MSG`]).
pub fn read_msg<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    read_msg_limited(r, MAX_HELPER_MSG)
}

/// Reads one message of at most `max` bytes. Memory grows with the bytes
/// actually received, not the length a peer claims.
pub fn read_msg_limited<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut buf = Vec::with_capacity(n.min(64 << 10));
    r.by_ref().take(n as u64).read_to_end(&mut buf)?;
    if buf.len() != n {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "message cut short"));
    }
    serde_json::from_slice(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A socket with one deadline for a whole exchange (R-102). Socket timeouts
/// apply per `read`/`write` call, so a peer dripping one byte a second would
/// never trip them; this shrinks the timeout before every call to what's
/// left of the deadline and fails with `TimedOut` once it has passed.
#[cfg(unix)]
pub(crate) struct Deadline<'a> {
    s: &'a std::os::unix::net::UnixStream,
    at: Instant,
}

#[cfg(unix)]
impl<'a> Deadline<'a> {
    pub(crate) fn new(s: &'a std::os::unix::net::UnixStream, timeout: Duration) -> Self {
        Self { s, at: Instant::now() + timeout }
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.at.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the peer took too long"))
    }
}

#[cfg(unix)]
impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.s.set_read_timeout(Some(self.remaining()?))?;
        (&mut &*self.s).read(buf)
    }
}

#[cfg(unix)]
impl Write for Deadline<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.s.set_write_timeout(Some(self.remaining()?))?;
        (&mut &*self.s).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Defense in depth on top of the private runtime folder: the peer must run
/// as this user.
#[cfg(target_os = "linux")]
pub(crate) fn check_peer_uid(s: &std::os::unix::net::UnixStream) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: an all-zero ucred is a valid value.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `s` is an open socket; `cred`/`len` describe a writable ucred.
    let rc = unsafe { libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getuid() has no preconditions and can't fail.
    if cred.uid != unsafe { libc::getuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the peer runs as another user"));
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn check_peer_uid(_: &std::os::unix::net::UnixStream) -> io::Result<()> {
    Ok(())
}

/// The raw handle of an accepted pipe, for [`win_sec::with_deadline`].
#[cfg(windows)]
pub(crate) fn stream_handle(s: &interprocess::local_socket::Stream) -> windows_sys::Win32::Foundation::HANDLE {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    let interprocess::local_socket::Stream::NamedPipe(inner) = s;
    inner.as_handle().as_raw_handle()
}

/// The pipe DACL: the current user's SID only (no default DACL).
#[cfg(windows)]
pub(crate) fn pipe_security(sid: &win_sec::UserSid) -> io::Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    let sddl = widestring::U16CString::from_str(win_sec::pipe_sddl(&sid.string)).map_err(io::Error::other)?;
    interprocess::os::windows::security_descriptor::SecurityDescriptor::deserialize(&sddl)
}

// ------------------------------------------------------------ single instance

/// What a later instance forwards to the first one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardedLaunch {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub activation_token: Option<String>,
    pub pid: u32,
}

impl ForwardedLaunch {
    pub fn current() -> Self {
        Self {
            argv: std::env::args().skip(1).collect(),
            cwd: std::env::current_dir().unwrap_or_default(),
            activation_token: std::env::var("XDG_ACTIVATION_TOKEN").ok().or_else(|| std::env::var("DESKTOP_STARTUP_ID").ok()),
            pid: std::process::id(),
        }
    }
}

pub enum InstanceRole {
    /// This process is the first instance and owns the endpoint.
    Primary(PrimaryInstance),
    /// The launch was handed to the running instance; exit now.
    Forwarded,
}

pub struct PrimaryInstance {
    #[cfg(unix)]
    _lock: std::fs::File,
    #[cfg(unix)]
    listener: std::os::unix::net::UnixListener,
    #[cfg(unix)]
    socket_path: PathBuf,
    #[cfg(windows)]
    listener: interprocess::local_socket::Listener,
}

#[cfg(unix)]
fn try_flock(f: &std::fs::File) -> bool {
    use std::os::unix::io::AsRawFd;
    // SAFETY: `f` is an open file.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Opens the lock file without following a symlink planted in its place,
/// and checks (on the open file) that it's ours.
#[cfg(unix)]
fn open_lock(path: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(path)?;
    let meta = f.metadata()?;
    // SAFETY: getuid() has no preconditions and can't fail.
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{} isn't owned by this user", path.display())));
    }
    Ok(f)
}

/// Becomes the first instance, or forwards `launch` to it. On Ubuntu the
/// runtime folder decides which instance is "the" one (§7.4); on Windows
/// the pipe name is also keyed by `dirs.data`, so a separate
/// `GH_RUSTOP_HOME` profile gets its own instance.
#[cfg(unix)]
pub fn acquire_or_forward(launch: &ForwardedLaunch, dirs: &AppDirs) -> io::Result<InstanceRole> {
    let _ = dirs;
    acquire_in(&crate::dirs::runtime_dir()?, launch)
}

#[cfg(unix)]
fn acquire_in(dir: &std::path::Path, launch: &ForwardedLaunch) -> io::Result<InstanceRole> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    let lock_path = dir.join("gh-rustop.lock");
    let socket_path = dir.join("gh-rustop.sock");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let lock = open_lock(&lock_path)?;
        if try_flock(&lock) {
            // Any socket left behind is stale.
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
            return Ok(InstanceRole::Primary(PrimaryInstance { _lock: lock, listener, socket_path }));
        }
        if let Ok(s) = UnixStream::connect(&socket_path) {
            check_peer_uid(&s)?;
            let mut io = Deadline::new(&s, IO_TIMEOUT);
            write_msg(&mut io, launch)?;
            let mut ack = [0u8; 1];
            io.read_exact(&mut ack)?;
            return Ok(InstanceRole::Forwarded);
        }
        // The first instance is still starting.
        if Instant::now() > deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the running instance didn't answer"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(windows)]
pub fn acquire_or_forward(launch: &ForwardedLaunch, dirs: &AppDirs) -> io::Result<InstanceRole> {
    use std::os::windows::io::AsRawHandle;

    use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
    use interprocess::os::windows::local_socket::ListenerOptionsExt;

    let sid = win_sec::current_user_sid()?;
    let name_str = win_sec::instance_pipe_name(&sid.string, &dirs.data);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let name = name_str.clone().to_ns_name::<GenericNamespaced>()?;
        // The first pipe instance is created with FILE_FLAG_FIRST_PIPE_INSTANCE.
        match ListenerOptions::new().name(name).security_descriptor(pipe_security(&sid)?).create_sync() {
            Ok(listener) => return Ok(InstanceRole::Primary(PrimaryInstance { listener })),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse || e.kind() == io::ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
        match win_sec::connect_pipe(&name_str, &sid) {
            Ok((pipe, server_pid)) => {
                // R-103: the running instance may raise its window.
                // SAFETY: plain Win32 call; failure only means no foreground.
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(server_pid) };
                win_sec::with_deadline(pipe.as_raw_handle(), IO_TIMEOUT, || {
                    let mut p = &pipe;
                    write_msg(&mut p, launch)?;
                    let mut ack = [0u8; 1];
                    p.read_exact(&mut ack)
                })?;
                return Ok(InstanceRole::Forwarded);
            }
            // Someone else's pipe under our name: never send it anything.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(_) => {}
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the running instance didn't answer"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl PrimaryInstance {
    /// Accepts forwarded launches on a background thread.
    pub fn serve(self, on_launch: impl Fn(ForwardedLaunch) + Send + 'static) {
        std::thread::Builder::new()
            .name("single-instance".into())
            .spawn(move || {
                #[cfg(unix)]
                for conn in self.listener.incoming() {
                    let Ok(s) = conn else { continue };
                    if check_peer_uid(&s).is_err() {
                        continue;
                    }
                    // One deadline for the read and the ack together.
                    let mut io = Deadline::new(&s, LAUNCH_TIMEOUT);
                    if let Ok(msg) = read_msg_limited::<_, ForwardedLaunch>(&mut io, MAX_LAUNCH_MSG) {
                        let _ = io.write_all(&[1]);
                        on_launch(msg);
                    }
                }
                #[cfg(windows)]
                {
                    use interprocess::local_socket::prelude::*;
                    for conn in self.listener.incoming() {
                        let Ok(s) = conn else { continue };
                        let msg = win_sec::with_deadline(stream_handle(&s), LAUNCH_TIMEOUT, || {
                            let mut r = &s;
                            let msg = read_msg_limited::<_, ForwardedLaunch>(&mut r, MAX_LAUNCH_MSG)?;
                            let _ = r.write_all(&[1]);
                            Ok::<_, io::Error>(msg)
                        });
                        if let Ok(msg) = msg {
                            on_launch(msg);
                        }
                    }
                }
                let _ = &self;
            })
            .expect("spawn single-instance thread");
    }

    #[cfg(unix)]
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }
}

// ------------------------------------------------------------------ helpers

pub const HELPER_ENDPOINT_ENV: &str = "GH_RUSTOP_HELPER_ENDPOINT";
pub const HELPER_TOKEN_ENV: &str = "GH_RUSTOP_HELPER_TOKEN";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperRequest {
    /// SSH passphrases, unknown host keys, non-GitHub HTTPS logins.
    Askpass { prompt: String },
    /// A commit message for Git (rebase/cherry-pick/merge `--continue`).
    /// `initial` is Git's file with comment lines already stripped.
    Editor { initial: String, file_name: String },
    /// `git credential` protocol: action (`get`/`store`/`erase`) and the
    /// key=value input.
    Credential { action: String, input: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperResponse {
    Text(String),
    Cancelled,
    /// The token doesn't allow this helper.
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HelperPermissions {
    pub credential: bool,
    pub askpass: bool,
    pub editor: bool,
}

impl HelperPermissions {
    pub fn allows(&self, req: &HelperRequest) -> bool {
        match req {
            HelperRequest::Askpass { .. } => self.askpass,
            HelperRequest::Editor { .. } => self.editor,
            HelperRequest::Credential { .. } => self.credential,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct HelperEnvelope {
    token: String,
    request: HelperRequest,
}

/// Per-operation tokens (§8.3): each Git operation gets its own token, valid
/// until the operation finishes, allowing only the helpers it needs.
#[derive(Default, Clone)]
pub struct TokenRegistry {
    inner: Arc<Mutex<HashMap<String, HelperPermissions>>>,
}

pub struct TokenGuard {
    pub token: String,
    registry: TokenRegistry,
}

impl Drop for TokenGuard {
    fn drop(&mut self) {
        self.registry.inner.lock().remove(&self.token);
    }
}

impl TokenRegistry {
    pub fn issue(&self, perms: HelperPermissions) -> TokenGuard {
        use rand::RngExt;
        let mut bytes = [0u8; 24];
        rand::rng().fill(&mut bytes);
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.inner.lock().insert(token.clone(), perms);
        TokenGuard { token, registry: self.clone() }
    }

    pub fn check(&self, token: &str, req: &HelperRequest) -> bool {
        self.inner.lock().get(token).map(|p| p.allows(req)).unwrap_or(false)
    }
}

pub type HelperHandler = Arc<dyn Fn(HelperRequest) -> HelperResponse + Send + Sync>;

pub struct HelperServer {
    pub endpoint: String,
    pub tokens: TokenRegistry,
}

/// Deadlines and the connection cap; tests shrink them.
#[derive(Clone, Copy)]
struct HelperLimits {
    io_timeout: Duration,
    max_connections: usize,
}

impl Default for HelperLimits {
    fn default() -> Self {
        Self { io_timeout: IO_TIMEOUT, max_connections: MAX_HELPER_CONNECTIONS }
    }
}

/// One of the helper server's connection slots, released on drop.
struct ConnSlot(Arc<AtomicUsize>);

impl ConnSlot {
    fn try_acquire(active: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        let mut n = active.load(Ordering::Acquire);
        loop {
            if n >= max {
                return None;
            }
            match active.compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self(active.clone())),
                Err(current) => n = current,
            }
        }
    }
}

impl Drop for ConnSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn answer(env: HelperEnvelope, tokens: &TokenRegistry, handler: &HelperHandler) -> HelperResponse {
    if tokens.check(&env.token, &env.request) { handler(env.request) } else { HelperResponse::Denied }
}

impl HelperServer {
    /// Starts the helper endpoint. `handler` may block (it usually waits for
    /// the user); each connection runs on its own thread, at most
    /// [`MAX_HELPER_CONNECTIONS`] at once.
    #[cfg(unix)]
    pub fn start(handler: HelperHandler) -> io::Result<Self> {
        Self::start_in(&crate::dirs::runtime_dir()?, handler, HelperLimits::default())
    }

    #[cfg(unix)]
    fn start_in(dir: &std::path::Path, handler: HelperHandler, limits: HelperLimits) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let path = dir.join(format!("gh-rustop-helper-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let tokens = TokenRegistry::default();
        let t2 = tokens.clone();
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new().name("helper-endpoint".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                if check_peer_uid(&s).is_err() {
                    continue;
                }
                let Some(slot) = ConnSlot::try_acquire(&active, limits.max_connections) else {
                    let _ = write_msg(&mut Deadline::new(&s, limits.io_timeout), &HelperResponse::Denied);
                    continue;
                };
                let (handler, tokens) = (handler.clone(), t2.clone());
                // If the spawn fails the closure, and with it the slot and
                // the connection, is dropped.
                let _ = std::thread::Builder::new().name("helper-conn".into()).spawn(move || {
                    let _slot = slot;
                    // The whole request must arrive within the deadline, not
                    // just each chunk of it (R-102).
                    let Ok(env) = read_msg_limited::<_, HelperEnvelope>(&mut Deadline::new(&s, limits.io_timeout), MAX_HELPER_MSG) else { return };
                    // The handler may wait for the user: no deadline while it runs.
                    let resp = answer(env, &tokens, &handler);
                    let _ = write_msg(&mut Deadline::new(&s, limits.io_timeout), &resp);
                });
            }
        })?;
        Ok(Self { endpoint: path.to_string_lossy().into_owned(), tokens })
    }

    #[cfg(windows)]
    pub fn start(handler: HelperHandler) -> io::Result<Self> {
        use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName, prelude::*};
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        let limits = HelperLimits::default();
        let sid = win_sec::current_user_sid()?;
        let name_str = win_sec::helper_pipe_name(&sid.string);
        let listener =
            ListenerOptions::new().name(name_str.clone().to_ns_name::<GenericNamespaced>()?).security_descriptor(pipe_security(&sid)?).create_sync()?;
        let tokens = TokenRegistry::default();
        let t2 = tokens.clone();
        let active = Arc::new(AtomicUsize::new(0));
        std::thread::Builder::new().name("helper-endpoint".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                let Some(slot) = ConnSlot::try_acquire(&active, limits.max_connections) else {
                    let _ = win_sec::with_deadline(stream_handle(&s), limits.io_timeout, || write_msg(&mut &s, &HelperResponse::Denied));
                    continue;
                };
                let (handler, tokens) = (handler.clone(), t2.clone());
                let _ = std::thread::Builder::new().name("helper-conn".into()).spawn(move || {
                    let _slot = slot;
                    let h = stream_handle(&s);
                    let Ok(env) = win_sec::with_deadline(h, limits.io_timeout, || read_msg_limited::<_, HelperEnvelope>(&mut &s, MAX_HELPER_MSG)) else {
                        return;
                    };
                    // The handler may wait for the user: no deadline while it runs.
                    let resp = answer(env, &tokens, &handler);
                    let _ = win_sec::with_deadline(h, limits.io_timeout, || write_msg(&mut &s, &resp));
                });
            }
        })?;
        Ok(Self { endpoint: name_str, tokens })
    }

    /// Environment for one Git operation.
    pub fn env_for(&self, guard: &TokenGuard) -> Vec<(String, String)> {
        vec![(HELPER_ENDPOINT_ENV.into(), self.endpoint.clone()), (HELPER_TOKEN_ENV.into(), guard.token.clone())]
    }
}

/// Client side, used by the helper subcommands inside Git's child processes.
/// Sending has a deadline; the answer doesn't (it may wait for the user).
pub fn helper_call(request: HelperRequest) -> io::Result<HelperResponse> {
    let endpoint = std::env::var(HELPER_ENDPOINT_ENV).map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no helper endpoint"))?;
    let token = std::env::var(HELPER_TOKEN_ENV).map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no helper token"))?;
    let env = HelperEnvelope { token, request };
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(endpoint)?;
        check_peer_uid(&s)?;
        s.set_write_timeout(Some(IO_TIMEOUT))?;
        write_msg(&mut s, &env)?;
        read_msg_limited(&mut s, MAX_HELPER_MSG)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let sid = win_sec::current_user_sid()?;
        // Checks the pipe's owner before the token is sent.
        let (pipe, _) = win_sec::connect_pipe(&endpoint, &sid)?;
        win_sec::with_deadline(pipe.as_raw_handle(), IO_TIMEOUT, || write_msg(&mut &pipe, &env))?;
        read_msg_limited(&mut &pipe, MAX_HELPER_MSG)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_roundtrip() {
        let mut buf = Vec::new();
        let l = ForwardedLaunch { argv: vec!["open".into(), ".".into()], cwd: "/x".into(), activation_token: None, pid: 1 };
        write_msg(&mut buf, &l).unwrap();
        let back: ForwardedLaunch = read_msg(&mut buf.as_slice()).unwrap();
        assert_eq!(back, l);
        let back: ForwardedLaunch = read_msg_limited(&mut buf.as_slice(), MAX_LAUNCH_MSG).unwrap();
        assert_eq!(back, l);
    }

    /// A reader that claims a huge message but has only a few bytes, and
    /// records the largest read buffer it was handed.
    struct Liar {
        data: Vec<u8>,
        pos: usize,
        largest_read: usize,
    }

    impl Read for Liar {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.largest_read = self.largest_read.max(buf.len());
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn read_msg_limited_rejects_oversized_and_short_messages() {
        // Over the cap: rejected from the prefix alone.
        let mut r = Liar { data: (16u32 << 20).to_le_bytes().to_vec(), pos: 0, largest_read: 0 };
        let e = read_msg_limited::<_, serde_json::Value>(&mut r, MAX_HELPER_MSG).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(r.largest_read, 4);
        let mut r = Liar { data: ((MAX_LAUNCH_MSG + 1) as u32).to_le_bytes().to_vec(), pos: 0, largest_read: 0 };
        assert_eq!(read_msg_limited::<_, serde_json::Value>(&mut r, MAX_LAUNCH_MSG).unwrap_err().kind(), io::ErrorKind::InvalidData);

        // Within the cap but cut short: no buffer of the claimed size.
        let mut data = (MAX_HELPER_MSG as u32).to_le_bytes().to_vec();
        data.extend_from_slice(b"{}");
        let mut r = Liar { data, pos: 0, largest_read: 0 };
        assert_eq!(read_msg_limited::<_, serde_json::Value>(&mut r, MAX_HELPER_MSG).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert!(r.largest_read <= 64 << 10, "read buffer of {} bytes", r.largest_read);
    }

    #[test]
    fn conn_slots_are_capped_and_released() {
        let active = Arc::new(AtomicUsize::new(0));
        let slots: Vec<_> = (0..3).map(|_| ConnSlot::try_acquire(&active, 3).unwrap()).collect();
        assert!(ConnSlot::try_acquire(&active, 3).is_none());
        drop(slots);
        assert_eq!(active.load(Ordering::Acquire), 0);
        assert!(ConnSlot::try_acquire(&active, 3).is_some());
    }

    #[test]
    fn token_permissions() {
        let reg = TokenRegistry::default();
        let g = reg.issue(HelperPermissions { credential: true, askpass: true, editor: false });
        assert!(reg.check(&g.token, &HelperRequest::Askpass { prompt: "x".into() }));
        assert!(!reg.check(&g.token, &HelperRequest::Editor { initial: String::new(), file_name: String::new() }));
        let t = g.token.clone();
        drop(g);
        assert!(!reg.check(&t, &HelperRequest::Askpass { prompt: "x".into() }));
    }

    #[cfg(unix)]
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        // Short path: Unix socket paths are limited to ~100 bytes.
        let d = tempfile::Builder::new().prefix("ghr-ipc").tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn single_instance_forwarding() {
        let dir = private_tempdir();
        let first = acquire_in(dir.path(), &ForwardedLaunch::current()).unwrap();
        let InstanceRole::Primary(p) = first else { panic!("expected primary") };
        let (tx, rx) = std::sync::mpsc::channel();
        p.serve(move |l| tx.send(l).unwrap());
        let launch = ForwardedLaunch {
            argv: vec!["x-github-client://openRepo/https://github.com/o/r".into()],
            cwd: "/".into(),
            activation_token: Some("tok".into()),
            pid: 2,
        };
        let started = Instant::now();
        match acquire_in(dir.path(), &launch).unwrap() {
            InstanceRole::Forwarded => {}
            InstanceRole::Primary(_) => panic!("second instance must forward"),
        }
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), launch);
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_symlink_is_refused() {
        let dir = private_tempdir();
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("gh-rustop.lock")).unwrap();
        assert!(acquire_in(dir.path(), &ForwardedLaunch::current()).is_err());
    }

    #[cfg(unix)]
    fn connect(server: &HelperServer) -> std::os::unix::net::UnixStream {
        let s = std::os::unix::net::UnixStream::connect(&server.endpoint).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s
    }

    #[cfg(unix)]
    #[test]
    fn helper_silent_client_times_out_and_frees_its_slot() {
        let dir = private_tempdir();
        let limits = HelperLimits { io_timeout: Duration::from_millis(200), max_connections: 1 };
        let server = HelperServer::start_in(dir.path(), Arc::new(|_| HelperResponse::Text("ok".into())), limits).unwrap();
        let guard = server.tokens.issue(HelperPermissions { askpass: true, ..Default::default() });

        // Sends nothing: the server gives up after its deadline and hangs up.
        let started = Instant::now();
        let mut silent = connect(&server);
        let mut buf = [0u8; 1];
        assert_eq!(silent.read(&mut buf).unwrap(), 0);
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());

        // Its slot is free again (the release may trail the hang-up slightly).
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut s = connect(&server);
            let env = HelperEnvelope { token: guard.token.clone(), request: HelperRequest::Askpass { prompt: "p".into() } };
            write_msg(&mut s, &env).unwrap();
            match read_msg::<_, HelperResponse>(&mut s).unwrap() {
                HelperResponse::Text(t) => {
                    assert_eq!(t, "ok");
                    break;
                }
                other => assert!(Instant::now() < deadline, "still {other:?}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Writes one byte every `every` until the peer hangs up or 10 s pass.
    #[cfg(unix)]
    fn drip(mut s: std::os::unix::net::UnixStream, first: &[u8], every: Duration) -> std::thread::JoinHandle<()> {
        let first = first.to_vec();
        std::thread::spawn(move || {
            if s.write_all(&first).is_err() {
                return;
            }
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end && s.write_all(b" ").is_ok() {
                std::thread::sleep(every);
            }
        })
    }

    #[cfg(unix)]
    #[test]
    fn deadline_bounds_a_whole_slow_drip_frame() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        // Claims 1000 bytes, then sends one every 20 ms: each read is quick,
        // but the frame would take 20 s.
        let t = drip(b, &1000u32.to_le_bytes(), Duration::from_millis(20));
        let started = Instant::now();
        let err = read_msg_limited::<_, ForwardedLaunch>(&mut Deadline::new(&a, Duration::from_millis(300)), MAX_LAUNCH_MSG).unwrap_err();
        assert!(matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        drop(a);
        t.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn helper_slow_drip_client_times_out() {
        let dir = private_tempdir();
        let limits = HelperLimits { io_timeout: Duration::from_millis(300), max_connections: 1 };
        let server = HelperServer::start_in(dir.path(), Arc::new(|_| HelperResponse::Text("ok".into())), limits).unwrap();
        let s = connect(&server);
        let mut r = s.try_clone().unwrap();
        let started = Instant::now();
        let t = drip(s, &1000u32.to_le_bytes(), Duration::from_millis(20));
        // The server hangs up once the deadline for the whole frame passes.
        let mut buf = [0u8; 1];
        assert!(matches!(r.read(&mut buf), Ok(0) | Err(_)));
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        drop(r);
        t.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn helper_connections_over_the_cap_are_denied() {
        let dir = private_tempdir();
        let limits = HelperLimits { io_timeout: Duration::from_secs(5), max_connections: MAX_HELPER_CONNECTIONS };
        let waiting = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let (w2, r2) = (waiting.clone(), release_rx.clone());
        let handler: HelperHandler = Arc::new(move |_| {
            w2.fetch_add(1, Ordering::AcqRel);
            // Blocks like a prompt waiting for the user.
            let _ = r2.lock().unwrap().recv_timeout(Duration::from_secs(10));
            HelperResponse::Text("ok".into())
        });
        let server = HelperServer::start_in(dir.path(), handler, limits).unwrap();
        let guard = server.tokens.issue(HelperPermissions { askpass: true, ..Default::default() });

        let mut busy = Vec::new();
        for _ in 0..MAX_HELPER_CONNECTIONS {
            let mut s = connect(&server);
            let env = HelperEnvelope { token: guard.token.clone(), request: HelperRequest::Askpass { prompt: "p".into() } };
            write_msg(&mut s, &env).unwrap();
            busy.push(s);
        }
        // One handler runs at a time (the mutex); wait until every
        // connection holds a slot: the first handler is running and the
        // rest are queued on the mutex.
        let deadline = Instant::now() + Duration::from_secs(5);
        while waiting.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < deadline, "handler never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));

        let mut extra = connect(&server);
        assert_eq!(read_msg::<_, HelperResponse>(&mut extra).unwrap(), HelperResponse::Denied);

        for _ in 0..MAX_HELPER_CONNECTIONS {
            release_tx.send(()).unwrap();
        }
        for mut s in busy {
            assert_eq!(read_msg::<_, HelperResponse>(&mut s).unwrap(), HelperResponse::Text("ok".into()));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn peer_credentials_match_this_user() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        check_peer_uid(&a).unwrap();
        check_peer_uid(&b).unwrap();
    }
}
