//! Logging (§10): `tracing` into `<data>/logs/gh-rustop.log`, rolled at
//! 5 MB with 5 files kept. Every line goes through the redaction filter
//! (§8.2) before it is written or kept in memory.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gh_rustop_platform::{logbuf, redact::redact};
use parking_lot::Mutex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

const MAX_BYTES: u64 = 5 * 1024 * 1024;
const KEEP_FILES: usize = 5;
/// The most one event may write (R-136): a huge event (a whole Git output,
/// say) is cut so a single line can't blow past the rotation size.
const MAX_EVENT_BYTES: usize = 16 * 1024;

/// Cuts `line` to at most [`MAX_EVENT_BYTES`] (on a char boundary), noting
/// how much was dropped, and keeps it newline-terminated.
fn truncate_event(line: String) -> String {
    if line.len() <= MAX_EVENT_BYTES {
        return line;
    }
    let mut cut = MAX_EVENT_BYTES;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}… [{} more bytes not logged]\n", &line[..cut], line.len() - cut)
}

struct Inner {
    dir: PathBuf,
    file: Option<File>,
    size: u64,
    stderr: bool,
}

impl Inner {
    fn path(&self, n: usize) -> PathBuf {
        if n == 0 { self.dir.join("gh-rustop.log") } else { self.dir.join(format!("gh-rustop.{n}.log")) }
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(self.path(KEEP_FILES - 1));
        for n in (0..KEEP_FILES - 1).rev() {
            let _ = std::fs::rename(self.path(n), self.path(n + 1));
        }
        self.open();
    }

    fn open(&mut self) {
        let p = self.path(0);
        self.file = OpenOptions::new().create(true).append(true).open(&p).ok();
        self.size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    }

    fn write_line(&mut self, line: &str) {
        if self.size + line.len() as u64 > MAX_BYTES {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut() {
            if f.write_all(line.as_bytes()).is_ok() {
                self.size += line.len() as u64;
            }
        }
        if self.stderr {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
    }
}

/// Shared sink handed to `tracing_subscriber`.
#[derive(Clone)]
pub struct LogSink(Arc<Mutex<Inner>>);

impl LogSink {
    pub fn new(dir: &Path, stderr: bool) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let mut inner = Inner { dir: dir.to_path_buf(), file: None, size: 0, stderr };
        inner.open();
        Self(Arc::new(Mutex::new(inner)))
    }
}

/// Buffers one event; redacts and writes it when dropped.
pub struct EventWriter {
    sink: LogSink,
    buf: Vec<u8>,
}

impl Write for EventWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for EventWriter {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        // Redacted before cutting, so a secret split by the cut can't slip
        // past the filter.
        let line = truncate_event(redact(&String::from_utf8_lossy(&self.buf)));
        logbuf::push(line.trim_end());
        self.sink.0.lock().write_line(&line);
    }
}

impl<'a> MakeWriter<'a> for LogSink {
    type Writer = EventWriter;
    fn make_writer(&'a self) -> Self::Writer {
        EventWriter { sink: self.clone(), buf: Vec::with_capacity(256) }
    }
}

/// Sets up the global subscriber. `GH_RUSTOP_LOG` overrides the level from
/// settings; `GH_RUSTOP_LOG_STDERR=1` mirrors lines to stderr.
pub fn init(dir: &Path, level: &str) {
    let filter = std::env::var("GH_RUSTOP_LOG").ok().and_then(|f| EnvFilter::try_new(f).ok()).unwrap_or_else(|| {
        let lvl = match level {
            "error" | "warn" | "info" | "debug" | "trace" => level,
            _ => "info",
        };
        // Our crates at the chosen level; dependencies stay quieter.
        EnvFilter::new(format!("warn,gh_rustop={lvl},gh_rustop_ui={lvl},gh_rustop_state={lvl},gh_rustop_git={lvl},gh_rustop_github={lvl},gh_rustop_store={lvl},gh_rustop_platform={lvl}"))
    });
    let sink = LogSink::new(dir, std::env::var("GH_RUSTOP_LOG_STDERR").as_deref() == Ok("1"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_ansi(false).with_target(true).with_writer(sink).try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_redacted_and_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let sink = LogSink::new(dir.path(), false);
        {
            let mut w = sink.make_writer();
            w.write_all(b"token ghp_abcdefghijklmnopqrstuvwxyz0123456789 used\n").unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join("gh-rustop.log")).unwrap();
        assert!(text.contains("ghp_[REDACTED]"), "{text}");
        assert!(!text.contains("abcdefghijklmnop"));
        // Force rotations.
        {
            let mut inner = sink.0.lock();
            inner.size = MAX_BYTES;
        }
        sink.make_writer().write_all(b"after rotation\n").unwrap();
        assert!(dir.path().join("gh-rustop.1.log").exists());
        let cur = std::fs::read_to_string(dir.path().join("gh-rustop.log")).unwrap();
        assert_eq!(cur, "after rotation\n");
    }

    // R-136: one huge event is cut, so it can't exceed the file size cap.
    #[test]
    fn oversized_events_are_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let sink = LogSink::new(dir.path(), false);
        let mut huge = "é".repeat(MAX_BYTES as usize);
        huge.push('\n');
        sink.make_writer().write_all(huge.as_bytes()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("gh-rustop.log")).unwrap();
        assert!(text.len() < MAX_EVENT_BYTES + 64, "{}", text.len());
        assert!(text.ends_with("more bytes not logged]\n"));
        assert_eq!(truncate_event("short\n".into()), "short\n");
    }
}
