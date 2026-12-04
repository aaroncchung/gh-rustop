//! Local IPC: the single-instance endpoint (§7.4) and the helper endpoint
//! used by the askpass, editor and credential helpers (§8.3).
//!
//! Messages are length-prefixed JSON (u32 little-endian length).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub fn write_msg<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let data = serde_json::to_vec(msg).map_err(io::Error::other)?;
    w.write_all(&(data.len() as u32).to_le_bytes())?;
    w.write_all(&data)?;
    w.flush()
}

pub fn read_msg<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n > 16 * 1024 * 1024 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(io::Error::other)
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
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Becomes the first instance, or forwards `launch` to it.
#[cfg(unix)]
pub fn acquire_or_forward(launch: &ForwardedLaunch) -> io::Result<InstanceRole> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = crate::dirs::runtime_dir()?;
    let lock_path = dir.join("gh-rustop.lock");
    let socket_path = dir.join("gh-rustop.sock");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&lock_path)?;
        if try_flock(&lock) {
            // Any socket left behind is stale.
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path)?;
            std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
            return Ok(InstanceRole::Primary(PrimaryInstance { _lock: lock, listener, socket_path }));
        }
        if let Ok(mut s) = UnixStream::connect(&socket_path) {
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            write_msg(&mut s, launch)?;
            let mut ack = [0u8; 1];
            s.read_exact(&mut ack)?;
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
pub fn acquire_or_forward(launch: &ForwardedLaunch) -> io::Result<InstanceRole> {
    use interprocess::local_socket::{GenericNamespaced, ListenerOptions, Stream, ToNsName, prelude::*};
    let user = std::env::var("USERNAME").unwrap_or_default();
    let name_str = format!("gh-rustop-{user}");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let name = name_str.clone().to_ns_name::<GenericNamespaced>()?;
        match ListenerOptions::new().name(name).create_sync() {
            Ok(listener) => return Ok(InstanceRole::Primary(PrimaryInstance { listener })),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse || e.kind() == io::ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
        let name = name_str.clone().to_ns_name::<GenericNamespaced>()?;
        if let Ok(mut s) = Stream::connect(name) {
            write_msg(&mut s, launch)?;
            let mut ack = [0u8; 1];
            s.read_exact(&mut ack)?;
            return Ok(InstanceRole::Forwarded);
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
                    let Ok(mut s) = conn else { continue };
                    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok(msg) = read_msg::<_, ForwardedLaunch>(&mut s) {
                        let _ = s.write_all(&[1]);
                        on_launch(msg);
                    }
                }
                #[cfg(windows)]
                {
                    use interprocess::local_socket::prelude::*;
                    for conn in self.listener.incoming() {
                        let Ok(mut s) = conn else { continue };
                        if let Ok(msg) = read_msg::<_, ForwardedLaunch>(&mut s) {
                            let _ = s.write_all(&[1]);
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

impl HelperServer {
    /// Starts the helper endpoint. `handler` may block (it usually waits for
    /// the user); each connection runs on its own thread.
    #[cfg(unix)]
    pub fn start(handler: HelperHandler) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let dir = crate::dirs::runtime_dir()?;
        let path = dir.join(format!("gh-rustop-helper-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let tokens = TokenRegistry::default();
        let t2 = tokens.clone();
        std::thread::Builder::new().name("helper-endpoint".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                let handler = handler.clone();
                let tokens = t2.clone();
                std::thread::spawn(move || {
                    if let Ok(env) = read_msg::<_, HelperEnvelope>(&mut s) {
                        let resp = if tokens.check(&env.token, &env.request) { handler(env.request) } else { HelperResponse::Denied };
                        let _ = write_msg(&mut s, &resp);
                    }
                });
            }
        })?;
        Ok(Self { endpoint: path.to_string_lossy().into_owned(), tokens })
    }

    #[cfg(windows)]
    pub fn start(handler: HelperHandler) -> io::Result<Self> {
        use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName, prelude::*};
        let name_str = format!("gh-rustop-helper-{}", std::process::id());
        let listener = ListenerOptions::new().name(name_str.clone().to_ns_name::<GenericNamespaced>()?).create_sync()?;
        let tokens = TokenRegistry::default();
        let t2 = tokens.clone();
        std::thread::Builder::new().name("helper-endpoint".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { continue };
                let handler = handler.clone();
                let tokens = t2.clone();
                std::thread::spawn(move || {
                    if let Ok(env) = read_msg::<_, HelperEnvelope>(&mut s) {
                        let resp = if tokens.check(&env.token, &env.request) { handler(env.request) } else { HelperResponse::Denied };
                        let _ = write_msg(&mut s, &resp);
                    }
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
pub fn helper_call(request: HelperRequest) -> io::Result<HelperResponse> {
    let endpoint = std::env::var(HELPER_ENDPOINT_ENV).map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no helper endpoint"))?;
    let token = std::env::var(HELPER_TOKEN_ENV).map_err(|_| io::Error::new(io::ErrorKind::NotFound, "no helper token"))?;
    let env = HelperEnvelope { token, request };
    #[cfg(unix)]
    {
        let mut s = std::os::unix::net::UnixStream::connect(endpoint)?;
        write_msg(&mut s, &env)?;
        read_msg(&mut s)
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, Stream, ToNsName, prelude::*};
        let mut s = Stream::connect(endpoint.to_ns_name::<GenericNamespaced>()?)?;
        write_msg(&mut s, &env)?;
        read_msg(&mut s)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn framing_roundtrip() {
        let mut buf = Vec::new();
        let l = ForwardedLaunch { argv: vec!["open".into(), ".".into()], cwd: "/x".into(), activation_token: None, pid: 1 };
        write_msg(&mut buf, &l).unwrap();
        let back: ForwardedLaunch = read_msg(&mut buf.as_slice()).unwrap();
        assert_eq!(back, l);
    }

    #[test]
    fn single_instance_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: test-only; the env var is read by runtime_dir().
        unsafe { std::env::set_var("GH_RUSTOP_RUNTIME_DIR", dir.path()) };
        let first = acquire_or_forward(&ForwardedLaunch::current()).unwrap();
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
        match acquire_or_forward(&launch).unwrap() {
            InstanceRole::Forwarded => {}
            InstanceRole::Primary(_) => panic!("second instance must forward"),
        }
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), launch);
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
}
