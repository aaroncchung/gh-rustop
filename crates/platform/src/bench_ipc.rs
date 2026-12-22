//! Feature-gated Bench Control IPC and startup phase telemetry (§3.2).
//!
//! Only compiled when `--features bench` is enabled; shipping binaries carry
//! zero overhead or IPC surface from this module.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

#[cfg(unix)]
use crate::ipc::{Deadline, check_peer_uid};
use crate::ipc::{MAX_HELPER_MSG, read_msg_limited, write_msg};
#[cfg(windows)]
use crate::ipc::{pipe_security, stream_handle};
#[cfg(windows)]
use crate::win_sec;

/// Env var telling a `--features bench` app where to bind its control endpoint.
pub const BENCH_ENDPOINT_ENV: &str = "GH_RUSTOP_BENCH_ENDPOINT";

/// Generous per-command deadline (some commands walk 50k commits or 20k diffs).
pub const BENCH_IO_TIMEOUT: Duration = Duration::from_secs(120);

/// Thread-safe monotonic phase tracer started at `main()` entry.
#[derive(Clone)]
pub struct StartupTrace {
    origin: Instant,
    marks: Arc<Mutex<BTreeMap<String, f64>>>,
}

impl StartupTrace {
    pub fn start(origin: Instant) -> Self {
        Self { origin, marks: Arc::new(Mutex::new(BTreeMap::new())) }
    }

    pub fn origin(&self) -> Instant {
        self.origin
    }

    /// Records the first occurrence of `phase` as ms since process start.
    pub fn mark_once(&self, phase: &str) {
        let ms = self.origin.elapsed().as_secs_f64() * 1000.0;
        let mut g = self.marks.lock();
        g.entry(phase.to_string()).or_insert(ms);
    }

    /// Records a named duration (in ms), keeping the first value if called more than once.
    pub fn record_duration_once(&self, name: &str, d: Duration) {
        let ms = d.as_secs_f64() * 1000.0;
        let mut g = self.marks.lock();
        g.entry(name.to_string()).or_insert(ms);
    }

    pub fn snapshot(&self) -> BTreeMap<String, f64> {
        self.marks.lock().clone()
    }
}

static GLOBAL_TRACE: std::sync::OnceLock<StartupTrace> = std::sync::OnceLock::new();

pub fn install_startup_trace(trace: StartupTrace) {
    let _ = GLOBAL_TRACE.set(trace);
}

pub fn startup_trace() -> Option<&'static StartupTrace> {
    GLOBAL_TRACE.get()
}

pub fn mark_phase(phase: &str) {
    if let Some(t) = GLOBAL_TRACE.get() {
        t.mark_once(phase);
    }
}

pub fn record_phase_duration(name: &str, d: Duration) {
    if let Some(t) = GLOBAL_TRACE.get() {
        t.record_duration_once(name, d);
    }
}

/// Requests sent by `gh-rustop-bench` to drive the live GUI deterministically.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum BenchRequest {
    Ping,
    WaitReady { timeout_ms: u64 },
    AddAndOpenRepo { path: String },
    SelectRepo { repo_id: i64, wait_status: bool },
    FocusRefresh,
    SelectTab { tab: String },
    ScrollList { target: String, steps: usize, step_items: usize },
    LoadHistoryPage { page: usize },
    SearchHistory { query: String },
    OpenDiff { path: String, split: bool, force_large: bool, wait_syntax: bool },
    CloseDiff,
    TypeCommitBox { text: String },
    Redraw { change: String, frames: usize, paced: bool },
    SetWindowFocus { focused: bool },
    ResetFrameStats,
    GetTelemetry,
    Quit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BenchResponse {
    Ok { data: serde_json::Value },
    Err { message: String },
}

impl BenchResponse {
    pub fn ok(data: serde_json::Value) -> Self {
        Self::Ok { data }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self::Err { message: message.into() }
    }
}

pub type BenchHandler = Arc<dyn Fn(BenchRequest) -> BenchResponse + Send + Sync>;

/// Server running inside `gh-rustop --features bench` when `GH_RUSTOP_BENCH_ENDPOINT` is set.
pub struct BenchServer {
    pub endpoint: String,
}

impl BenchServer {
    /// Starts the bench control server if `GH_RUSTOP_BENCH_ENDPOINT` is set.
    pub fn start_from_env(handler: BenchHandler) -> io::Result<Option<Self>> {
        let Ok(endpoint) = std::env::var(BENCH_ENDPOINT_ENV) else {
            return Ok(None);
        };
        if endpoint.is_empty() {
            return Ok(None);
        }
        Self::start(&endpoint, handler).map(Some)
    }

    #[cfg(unix)]
    pub fn start(endpoint: &str, handler: BenchHandler) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;
        let path = std::path::PathBuf::from(endpoint);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        std::thread::Builder::new().name("bench-ipc".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                if check_peer_uid(&s).is_err() {
                    continue;
                }
                let Ok(req) = read_msg_limited::<_, BenchRequest>(&mut Deadline::new(&s, BENCH_IO_TIMEOUT), MAX_HELPER_MSG) else {
                    continue;
                };
                let is_quit = matches!(req, BenchRequest::Quit);
                let resp = handler(req);
                let _ = write_msg(&mut Deadline::new(&s, BENCH_IO_TIMEOUT), &resp);
                if is_quit {
                    break;
                }
            }
        })?;
        Ok(Self { endpoint: endpoint.to_string() })
    }

    #[cfg(windows)]
    pub fn start(endpoint: &str, handler: BenchHandler) -> io::Result<Self> {
        use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName, prelude::*};
        use interprocess::os::windows::local_socket::ListenerOptionsExt;
        let sid = win_sec::current_user_sid()?;
        let listener =
            ListenerOptions::new().name(endpoint.to_string().to_ns_name::<GenericNamespaced>()?).security_descriptor(pipe_security(&sid)?).create_sync()?;
        std::thread::Builder::new().name("bench-ipc".into()).spawn(move || {
            for conn in listener.incoming() {
                let Ok(s) = conn else { continue };
                let h = stream_handle(&s);
                let Ok(req) = win_sec::with_deadline(h, BENCH_IO_TIMEOUT, || read_msg_limited::<_, BenchRequest>(&mut &s, MAX_HELPER_MSG)) else {
                    continue;
                };
                let is_quit = matches!(req, BenchRequest::Quit);
                let resp = handler(req);
                let _ = win_sec::with_deadline(h, BENCH_IO_TIMEOUT, || write_msg(&mut &s, &resp));
                if is_quit {
                    break;
                }
            }
        })?;
        Ok(Self { endpoint: endpoint.to_string() })
    }
}

/// Client call used by `gh-rustop-bench` to send one request and receive its response.
pub fn bench_call(endpoint: &str, req: &BenchRequest) -> io::Result<BenchResponse> {
    #[cfg(unix)]
    {
        let s = std::os::unix::net::UnixStream::connect(endpoint)?;
        check_peer_uid(&s)?;
        let mut io = Deadline::new(&s, BENCH_IO_TIMEOUT);
        write_msg(&mut io, req)?;
        read_msg_limited(&mut io, MAX_HELPER_MSG)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let sid = win_sec::current_user_sid()?;
        let (pipe, _) = win_sec::connect_pipe(endpoint, &sid)?;
        win_sec::with_deadline(pipe.as_raw_handle(), BENCH_IO_TIMEOUT, || {
            let mut p = &pipe;
            write_msg(&mut p, req)?;
            read_msg_limited(&mut p, MAX_HELPER_MSG)
        })
    }
}

/// Generates a unique per-run endpoint identifier appropriate for the current OS.
pub fn make_endpoint(runtime_dir: &std::path::Path, nonce: u64) -> String {
    #[cfg(unix)]
    {
        runtime_dir.join(format!("ghrb-{}-{nonce}.sock", std::process::id())).to_string_lossy().into_owned()
    }
    #[cfg(windows)]
    {
        let _ = runtime_dir;
        format!("gh-rustop-bench-{}-{nonce}", std::process::id())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn bench_ipc_roundtrip() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new().prefix("ghrb-ipc").tempdir_in("/tmp").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let ep = make_endpoint(dir.path(), 1);
        let _srv = BenchServer::start(
            &ep,
            Arc::new(|req| match req {
                BenchRequest::Ping => BenchResponse::ok(serde_json::json!({"pong": true})),
                _ => BenchResponse::err("unexpected"),
            }),
        )
        .unwrap();
        let resp = bench_call(&ep, &BenchRequest::Ping).unwrap();
        match resp {
            BenchResponse::Ok { data } => assert_eq!(data["pong"], true),
            BenchResponse::Err { message } => panic!("unexpected err: {message}"),
        }
    }
}
