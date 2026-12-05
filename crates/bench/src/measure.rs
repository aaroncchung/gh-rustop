//! Measurements: in-process Git work (P7, P8, P10), app startup through the
//! ready signal (P1, P2) and process-tree memory (P3).

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gh_rustop_git::diff::{DiffOptions, working_tree_diff};
use gh_rustop_git::history::HistoryWalk;
use gh_rustop_git::{GitRunner, repo};

pub fn median(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f64::total_cmp);
    Some(v[v.len() / 2])
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime")
}

/// P7 (approx.): `git status` as the app runs it, on a clean or dirty tree.
pub fn status_ms(path: &Path, runs: usize) -> Result<f64, String> {
    let rt = runtime();
    let runner = GitRunner::find(None).ok_or("git not found")?;
    let mut v = Vec::new();
    for _ in 0..runs {
        let t = Instant::now();
        rt.block_on(gh_rustop_git::status::status(&runner, path)).map_err(|e| e.to_string())?;
        v.push(ms(t.elapsed()));
    }
    median(v).ok_or_else(|| "no runs".into())
}

/// P8: first page of history from HEAD.
pub fn history_first_page_ms(path: &Path, runs: usize) -> Result<f64, String> {
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?;
    let oid = head.oid().ok_or("no commits")?.to_string();
    let oid = gh_rustop_git::ObjectId::from_hex(oid.as_bytes()).map_err(|e| e.to_string())?;
    let mut v = Vec::new();
    for _ in 0..runs {
        let t = Instant::now();
        let walk = HistoryWalk::start(&paths, vec![oid]).map_err(|e| e.to_string())?;
        let page = walk.page(0).map_err(|e| e.to_string())?;
        v.push(ms(t.elapsed()));
        if page.rows.is_empty() {
            return Err("empty first page".into());
        }
    }
    median(v).ok_or_else(|| "no runs".into())
}

/// P10 (plain text part): load and parse the diff of one changed file.
pub fn diff_ms(path: &Path, file: &str, runs: usize) -> Result<(f64, usize), String> {
    let rt = runtime();
    let runner = GitRunner::find(None).ok_or("git not found")?;
    let paths = repo::open(path).map_err(|e| e.to_string())?;
    let head = gh_rustop_git::refs::head(&paths).map_err(|e| e.to_string())?.oid().map(String::from);
    let mut v = Vec::new();
    let mut lines = 0;
    for _ in 0..runs {
        let t = Instant::now();
        let d = rt.block_on(working_tree_diff(&runner, path, head.as_deref(), file, None, false, DiffOptions::default())).map_err(|e| e.to_string())?;
        v.push(ms(t.elapsed()));
        lines = d.text().map(|t| t.lines.len()).unwrap_or(0);
    }
    Ok((median(v).ok_or("no runs")?, lines))
}

// ------------------------------------------------------------ the app

pub struct AppRun {
    pub ready_ms: Option<f64>,
    pub pss_kb: Option<u64>,
    pub rss_kb: Option<u64>,
}

/// A short runtime folder: Unix socket paths are limited to ~100 bytes.
fn short_runtime_dir() -> Result<tempfile::TempDir, String> {
    let base = if cfg!(unix) { PathBuf::from("/tmp") } else { std::env::temp_dir() };
    let d = tempfile::Builder::new().prefix("ghrb").tempdir_in(base).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700));
    }
    Ok(d)
}

fn spawn_app(app: &Path, home: &Path, runtime: &Path, repo: &Path) -> Result<Child, String> {
    let mut cmd = Command::new(app);
    cmd.arg("open").arg(repo).env("GH_RUSTOP_HOME", home).env("GH_RUSTOP_NO_OS_INTEGRATION", "1").stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        // The single-instance socket goes in XDG_RUNTIME_DIR; keep Wayland
        // reachable by giving it an absolute socket path.
        if let (Ok(xdg), Ok(wl)) = (std::env::var("XDG_RUNTIME_DIR"), std::env::var("WAYLAND_DISPLAY")) {
            if !wl.starts_with('/') {
                cmd.env("WAYLAND_DISPLAY", Path::new(&xdg).join(wl));
            }
        }
        cmd.env("XDG_RUNTIME_DIR", runtime);
    }
    // On Windows the single-instance pipe is keyed by the data folder under
    // GH_RUSTOP_HOME (an absolute temp path), so the bench's profile never
    // forwards fixture paths into a gh-rustop the user has open (R-7).
    let _ = runtime;
    cmd.spawn().map_err(|e| format!("couldn't start {}: {e}", app.display()))
}

/// Starts the app on `repo`, waits for `GH_RUSTOP_READY <ms>`, optionally
/// idles `idle` and samples memory, then stops it.
pub fn run_app(app: &Path, home: &Path, repo: &Path, idle: Option<Duration>) -> Result<AppRun, String> {
    let rt = short_runtime_dir()?;
    let mut child = spawn_app(app, home, rt.path(), repo)?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(v) = line.strip_prefix("GH_RUSTOP_READY ") {
                let _ = tx.send(v.trim().parse::<f64>().ok());
                break;
            }
        }
    });
    let ready_ms = rx.recv_timeout(Duration::from_secs(30)).ok().flatten();
    let (mut pss_kb, mut rss_kb) = (None, None);
    if let Some(idle) = idle {
        std::thread::sleep(idle);
        if let Some((p, r)) = tree_memory_kb(child.id()) {
            pss_kb = Some(p);
            rss_kb = Some(r);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(AppRun { ready_ms, pss_kb, rss_kb })
}

/// PSS and RSS summed over the process and all its descendants (§3.2).
#[cfg(target_os = "linux")]
pub fn tree_memory_kb(root: u32) -> Option<(u64, u64)> {
    fn children(pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            for t in tasks.flatten() {
                if let Ok(s) = std::fs::read_to_string(t.path().join("children")) {
                    out.extend(s.split_whitespace().filter_map(|x| x.parse::<u32>().ok()));
                }
            }
        }
        out
    }
    fn rollup(pid: u32) -> Option<(u64, u64)> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup")).ok()?;
        let field = |name: &str| s.lines().find(|l| l.starts_with(name)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok());
        Some((field("Pss:")?, field("Rss:")?))
    }
    let mut stack = vec![root];
    let (mut pss, mut rss) = (0, 0);
    let mut seen = 0;
    while let Some(p) = stack.pop() {
        if let Some((a, b)) = rollup(p) {
            pss += a;
            rss += b;
            seen += 1;
        }
        stack.extend(children(p));
    }
    (seen > 0).then_some((pss, rss))
}

#[cfg(not(target_os = "linux"))]
pub fn tree_memory_kb(_root: u32) -> Option<(u64, u64)> {
    // Windows: Private Working Set via PDH is not implemented yet.
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn median_picks_the_middle() {
        assert_eq!(super::median(vec![3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(super::median(vec![]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn memory_of_this_process() {
        let (pss, rss) = super::tree_memory_kb(std::process::id()).unwrap();
        assert!(pss > 0 && rss >= pss);
    }
}
