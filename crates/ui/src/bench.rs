//! Feature-gated (`--features bench`) live UI instrumentation and Bench IPC
//! command handler. Compiled out completely in normal shipping builds.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use gh_rustop_state::git::diff::DiffContent;
use gh_rustop_state::platform::bench_alloc;
use gh_rustop_state::platform::bench_ipc::{self, BenchRequest, BenchResponse, BenchServer};
use gh_rustop_state::{Action, Tab};
use gpui::*;
use serde_json::json;

use crate::app_view::AppView;

pub type BenchEnvelope = (BenchRequest, std::sync::mpsc::SyncSender<BenchResponse>);

/// Per-window render and frame-interval metrics collected in bench builds.
#[derive(Default)]
pub struct FrameTelemetry {
    pub render_count: u64,
    pub last_render: Option<Instant>,
    pub render_ms: Vec<f64>,
    pub frame_interval_ms: Vec<f64>,
}

impl FrameTelemetry {
    pub fn record_render(&mut self, duration: Duration) {
        self.render_count += 1;
        let now = Instant::now();
        if let Some(prev) = self.last_render {
            let dt = now.duration_since(prev).as_secs_f64() * 1000.0;
            if self.frame_interval_ms.len() < 4096 {
                self.frame_interval_ms.push(dt);
            }
        }
        self.last_render = Some(now);
        if self.render_ms.len() < 4096 {
            self.render_ms.push(duration.as_secs_f64() * 1000.0);
        }
    }

    pub fn reset(&mut self) {
        self.render_count = 0;
        self.last_render = None;
        self.render_ms.clear();
        self.frame_interval_ms.clear();
    }
}

/// Starts the Bench Control IPC server if `GH_RUSTOP_BENCH_ENDPOINT` is set.
pub fn start_server() -> (Option<BenchServer>, futures::channel::mpsc::UnboundedReceiver<BenchEnvelope>) {
    let (tx, rx) = futures::channel::mpsc::unbounded::<BenchEnvelope>();
    let srv = BenchServer::start_from_env(Arc::new(move |req| {
        let (rtx, rrx) = std::sync::mpsc::sync_channel(1);
        if tx.unbounded_send((req, rtx)).is_err() {
            return BenchResponse::err("ui loop closed");
        }
        rrx.recv_timeout(Duration::from_secs(115)).unwrap_or_else(|_| BenchResponse::err("ui handler timed out"))
    }))
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "failed to start bench IPC server");
        None
    });
    (srv, rx)
}

async fn sleep(cx: &AsyncWindowContext, d: Duration) {
    cx.background_executor().timer(d).await;
}

/// Waits for gpui to execute one real draw/frame cycle on the window.
async fn wait_next_frame(cx: &mut AsyncWindowContext) -> bool {
    let (tx, rx) = futures::channel::oneshot::channel::<()>();
    let ok = cx
        .update(|window, _| {
            window.on_next_frame(move |_, _| {
                let _ = tx.send(());
            });
            window.refresh();
        })
        .is_ok();
    if !ok {
        return false;
    }
    let _ = rx.await;
    true
}

async fn wait_until<F>(this: &WeakEntity<AppView>, cx: &mut AsyncWindowContext, timeout: Duration, mut pred: F) -> bool
where
    F: FnMut(&AppView) -> bool,
{
    let start = Instant::now();
    while start.elapsed() < timeout {
        match this.read_with(cx, |v, _| pred(v)) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        sleep(cx, Duration::from_millis(4)).await;
    }
    this.read_with(cx, |v, _| pred(v)).unwrap_or(false)
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

fn telemetry_json(v: &AppView) -> serde_json::Value {
    let phases = bench_ipc::startup_trace().map(|t| t.snapshot()).unwrap_or_default();
    let repo = v.repo();
    let diff_lines = repo.and_then(|r| r.diff.as_ref()).and_then(|d| d.diff.text()).map(|t| t.lines.len()).unwrap_or(0);
    let syntax_styled_lines = repo.and_then(|r| r.diff.as_ref()).and_then(|d| v.syntax.get(&d.path, &d.diff)).map(|m| m.len()).unwrap_or(0);
    let history_known = repo.and_then(|r| r.history.as_ref()).map(|h| h.known.max(h.walk.known())).unwrap_or(0);
    let (git_spawns, git_wall_ms) = gh_rustop_state::git::runner::bench_counters::snapshot();
    let (ui_allocs, ui_alloc_bytes) = bench_alloc::thread_counts();
    json!({
        "phases": phases,
        "render_count": v.bench_frames.render_count,
        "render_times_ms": v.bench_frames.render_ms,
        "frame_intervals_ms": v.bench_frames.frame_interval_ms,
        "repo_count": v.state.repos.len(),
        "selected_repo": v.state.selected,
        "status_loaded": repo.is_some_and(|r| r.status_loaded),
        "file_count": repo.map(|r| r.status.files.len()).unwrap_or(0),
        "history_known": history_known,
        "diff_lines": diff_lines,
        "syntax_styled_lines": syntax_styled_lines,
        "git_spawns": git_spawns,
        "git_wall_ms": git_wall_ms,
        "ui_allocs": ui_allocs,
        "ui_alloc_bytes": ui_alloc_bytes,
    })
}

/// Runs inside `AppView`'s foreground task, serving each Bench IPC command sequentially.
pub async fn run_loop(this: WeakEntity<AppView>, mut rx: futures::channel::mpsc::UnboundedReceiver<BenchEnvelope>, cx: &mut AsyncWindowContext) {
    while let Some((req, reply)) = rx.next().await {
        let is_quit = matches!(req, BenchRequest::Quit);
        let resp = handle_request(&this, req, cx).await;
        let _ = reply.send(resp);
        if is_quit {
            let _ = cx.update(|_, cx| cx.quit());
            break;
        }
    }
}

async fn handle_request(this: &WeakEntity<AppView>, req: BenchRequest, cx: &mut AsyncWindowContext) -> BenchResponse {
    match req {
        BenchRequest::Ping => BenchResponse::ok(json!({ "pong": true })),
        BenchRequest::Quit => BenchResponse::ok(json!({ "quitting": true })),
        BenchRequest::ResetFrameStats => {
            let _ = this.update(cx, |v, _| v.bench_frames.reset());
            BenchResponse::ok(json!({ "reset": true }))
        }
        BenchRequest::GetTelemetry => match this.read_with(cx, |v, _| telemetry_json(v)) {
            Ok(data) => BenchResponse::ok(data),
            Err(_) => BenchResponse::err("view dropped"),
        },
        BenchRequest::SetWindowFocus { focused } => {
            let _ = this.update(cx, |v, _| v.send(Action::WindowFocus(focused)));
            wait_next_frame(cx).await;
            BenchResponse::ok(json!({ "focused": focused }))
        }
        BenchRequest::WaitReady { timeout_ms } => {
            let ok = wait_until(this, cx, Duration::from_millis(timeout_ms), |v| v.ready_sent || v.repo().is_some_and(|r| r.status_loaded)).await;
            if !ok {
                return BenchResponse::err("timed out waiting for ready");
            }
            wait_next_frame(cx).await;
            match this.read_with(cx, |v, _| {
                let mut data = telemetry_json(v);
                if let Some(ms) = v.ready_ms {
                    data["ready_ms"] = json!(ms);
                }
                data
            }) {
                Ok(data) => BenchResponse::ok(data),
                Err(_) => BenchResponse::err("view dropped"),
            }
        }
        BenchRequest::AddAndOpenRepo { path } => {
            let target = PathBuf::from(&path);
            let t0 = Instant::now();
            if this.update(cx, |v, _| v.send(Action::AddLocalRepo(target.clone()))).is_err() {
                return BenchResponse::err("view dropped");
            }
            let ok =
                wait_until(this, cx, Duration::from_secs(60), |v| v.repo().is_some_and(|r| paths_match(&r.paths.workdir, &target) && r.status_loaded)).await;
            if !ok {
                return BenchResponse::err(format!("timed out opening repo {path}"));
            }
            wait_next_frame(cx).await;
            let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
            match this.read_with(cx, |v, _| {
                let r = v.repo().unwrap();
                json!({
                    "repo_id": r.id,
                    "open_ms": open_ms,
                    "file_count": r.status.files.len(),
                })
            }) {
                Ok(data) => BenchResponse::ok(data),
                Err(_) => BenchResponse::err("view dropped"),
            }
        }
        BenchRequest::SelectRepo { repo_id, wait_status } => {
            let t0 = Instant::now();
            if this.update(cx, |v, _| v.send(Action::SelectRepo(repo_id))).is_err() {
                return BenchResponse::err("view dropped");
            }
            let ok_header = wait_until(this, cx, Duration::from_secs(30), |v| v.repo().is_some_and(|r| r.id == repo_id)).await;
            if !ok_header {
                return BenchResponse::err(format!("timed out selecting repo {repo_id}"));
            }
            wait_next_frame(cx).await;
            let header_paint_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let mut status_ms = header_paint_ms;
            if wait_status {
                let ok_st = wait_until(this, cx, Duration::from_secs(60), |v| v.repo().is_some_and(|r| r.id == repo_id && r.status_loaded)).await;
                if !ok_st {
                    return BenchResponse::err(format!("timed out loading status for repo {repo_id}"));
                }
                wait_next_frame(cx).await;
                status_ms = t0.elapsed().as_secs_f64() * 1000.0;
            }
            match this.read_with(cx, |v, _| {
                let r = v.repo().unwrap();
                json!({
                    "repo_id": r.id,
                    "header_paint_ms": header_paint_ms,
                    "status_ms": status_ms,
                    "file_count": r.status.files.len(),
                })
            }) {
                Ok(data) => BenchResponse::ok(data),
                Err(_) => BenchResponse::err("view dropped"),
            }
        }
        BenchRequest::FocusRefresh => {
            let applied = || gh_rustop_state::STATUS_APPLIED.load(std::sync::atomic::Ordering::Relaxed);
            let before = applied();
            let _ = this.update(cx, |v, _| v.send(Action::WindowFocus(false)));
            sleep(cx, Duration::from_millis(15)).await;
            let t0 = Instant::now();
            let _ = this.update(cx, |v, _| v.send(Action::WindowFocus(true)));
            let ok = wait_until(this, cx, Duration::from_secs(60), |v| applied() != before && v.repo().is_some_and(|r| r.status_loaded)).await;
            if !ok {
                return BenchResponse::err("timed out waiting for focus status refresh");
            }
            wait_next_frame(cx).await;
            let focus_refresh_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let file_count = this.read_with(cx, |v, _| v.repo().map(|r| r.status.files.len()).unwrap_or(0)).unwrap_or(0);
            BenchResponse::ok(json!({
                "focus_refresh_ms": focus_refresh_ms,
                "file_count": file_count,
            }))
        }
        BenchRequest::SelectTab { tab } => {
            let target = match tab.as_str() {
                "changes" => Tab::Changes,
                "history" => Tab::History,
                "prs" => Tab::PullRequests,
                other => return BenchResponse::err(format!("unknown tab {other}")),
            };
            let t0 = Instant::now();
            if this.update(cx, |v, _| v.send(Action::SelectTab(target))).is_err() {
                return BenchResponse::err("view dropped");
            }
            let ok = wait_until(this, cx, Duration::from_secs(60), |v| {
                if v.state.tab != target {
                    return false;
                }
                if target == Tab::History { v.repo().and_then(|r| r.history.as_ref()).is_some_and(|h| h.pages.pages.contains_key(&0) || h.done) } else { true }
            })
            .await;
            if !ok {
                return BenchResponse::err(format!("timed out switching to tab {tab}"));
            }
            wait_next_frame(cx).await;
            let tab_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let history_known =
                this.read_with(cx, |v, _| v.repo().and_then(|r| r.history.as_ref()).map(|h| h.known.max(h.walk.known())).unwrap_or(0)).unwrap_or(0);
            BenchResponse::ok(json!({
                "tab": tab,
                "tab_ms": tab_ms,
                "history_known": history_known,
            }))
        }
        BenchRequest::LoadHistoryPage { page } => {
            let t0 = Instant::now();
            let _ = this.update(cx, |v, _| {
                if v.state.tab != Tab::History {
                    v.send(Action::SelectTab(Tab::History));
                }
                v.send(Action::LoadHistoryPage(page));
            });
            let ok = wait_until(this, cx, Duration::from_secs(90), |v| {
                v.repo().and_then(|r| r.history.as_ref()).is_some_and(|h| h.pages.pages.contains_key(&page) || h.done)
            })
            .await;
            if !ok {
                return BenchResponse::err(format!("timed out loading history page {page}"));
            }
            wait_next_frame(cx).await;
            let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
            match this.read_with(cx, |v, _| {
                let h = v.repo().and_then(|r| r.history.as_ref()).unwrap();
                let rows = h.pages.pages.get(&page).map(|p| p.rows.len()).unwrap_or(0);
                json!({
                    "page": page,
                    "load_ms": load_ms,
                    "known_commits": h.known.max(h.walk.known()),
                    "page_rows": rows,
                    "done": h.done,
                })
            }) {
                Ok(data) => BenchResponse::ok(data),
                Err(_) => BenchResponse::err("view dropped"),
            }
        }
        BenchRequest::SearchHistory { query } => {
            let t0 = Instant::now();
            let q = query.clone();
            let _ = this.update(cx, |v, _| {
                if v.state.tab != Tab::History {
                    v.send(Action::SelectTab(Tab::History));
                }
                v.send(Action::SearchHistory(q));
            });
            let ok = wait_until(this, cx, Duration::from_secs(90), |v| {
                v.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.search.as_ref()).is_some_and(|s| s.query == query && s.done)
            })
            .await;
            if !ok {
                return BenchResponse::err("timed out searching history");
            }
            wait_next_frame(cx).await;
            let search_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let matches = this
                .read_with(cx, |v, _| v.repo().and_then(|r| r.history.as_ref()).and_then(|h| h.search.as_ref()).map(|s| s.results.len()).unwrap_or(0))
                .unwrap_or(0);
            BenchResponse::ok(json!({
                "search_ms": search_ms,
                "matches": matches,
            }))
        }
        BenchRequest::OpenDiff { path, split, force_large, wait_syntax } => {
            let _ = this.update(cx, |v, _| {
                v.diff_split = split;
                v.syntax.clear();
                v.send(Action::SelectFile(None));
            });
            sleep(cx, Duration::from_millis(10)).await;
            let t0 = Instant::now();
            let p = path.clone();
            if this.update(cx, |v, _| v.send(Action::SelectFile(Some(p)))).is_err() {
                return BenchResponse::err("view dropped");
            }
            let mut forced = false;
            let ok = wait_until(this, cx, Duration::from_secs(60), |v| {
                let Some(d) = v.repo().and_then(|r| r.diff.as_ref()) else {
                    return false;
                };
                if d.path != path {
                    return false;
                }
                match &d.diff.content {
                    DiffContent::Text(_) => true,
                    DiffContent::TooLarge { .. } if force_large && !forced => {
                        forced = true;
                        v.send(Action::LoadLargeDiff);
                        false
                    }
                    DiffContent::TooLarge { .. } => !force_large,
                    _ => true,
                }
            })
            .await;
            if !ok {
                return BenchResponse::err(format!("timed out opening diff {path}"));
            }
            wait_next_frame(cx).await;
            let plain_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let mut syntax_ms: Option<f64> = None;
            if wait_syntax {
                let ok_syn = wait_until(this, cx, Duration::from_secs(30), |v| {
                    v.repo().and_then(|r| r.diff.as_ref()).is_some_and(|d| d.path == path && v.syntax.is_done(&d.path, &d.diff))
                })
                .await;
                if ok_syn {
                    wait_next_frame(cx).await;
                    syntax_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
            }

            match this.read_with(cx, |v, _| {
                let d = v.repo().and_then(|r| r.diff.as_ref());
                let lines = d.and_then(|d| d.diff.text()).map(|t| t.lines.len()).unwrap_or(0);
                let styled = d.and_then(|d| v.syntax.get(&d.path, &d.diff)).map(|m| m.len()).unwrap_or(0);
                json!({
                    "path": path,
                    "split": split,
                    "plain_ms": plain_ms,
                    "syntax_ms": syntax_ms,
                    "diff_lines": lines,
                    "syntax_styled_lines": styled,
                })
            }) {
                Ok(data) => BenchResponse::ok(data),
                Err(_) => BenchResponse::err("view dropped"),
            }
        }
        BenchRequest::CloseDiff => {
            let _ = this.update(cx, |v, _| {
                v.send(Action::SelectFile(None));
                v.syntax.clear();
            });
            wait_next_frame(cx).await;
            BenchResponse::ok(json!({ "closed": true }))
        }
        BenchRequest::ScrollList { target, steps, step_items } => {
            let _ = this.update(cx, |v, _| v.bench_frames.reset());
            let mut frame_times_ms = Vec::with_capacity(steps);
            let mut allocs_per_frame = Vec::with_capacity(steps);
            for i in 0..steps {
                let (a0, _) = bench_alloc::thread_counts();
                let t0 = Instant::now();
                let res = this.update(cx, |v, cx| {
                    let count = match target.as_str() {
                        "changes" => v.repo().map(|r| r.status.files.len()).unwrap_or(0),
                        "history" => v.repo().and_then(|r| r.history.as_ref()).map(|h| h.known.max(h.walk.known())).unwrap_or(0),
                        "diff" => v.repo().and_then(|r| r.diff.as_ref()).and_then(|d| d.diff.text()).map(|t| t.lines.len()).unwrap_or(0),
                        _ => 0,
                    };
                    if count > 0 {
                        let idx = (i * step_items) % count;
                        match target.as_str() {
                            "changes" => v.changes_scroll.scroll_to_item(idx, ScrollStrategy::Top),
                            "history" => v.history_scroll.scroll_to_item(idx, ScrollStrategy::Top),
                            "diff" => v.diff_scroll.scroll_to_item(idx, ScrollStrategy::Top),
                            _ => {}
                        }
                    }
                    cx.notify();
                });
                if res.is_err() {
                    return BenchResponse::err("view dropped");
                }
                wait_next_frame(cx).await;
                frame_times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                allocs_per_frame.push(bench_alloc::thread_counts().0 - a0);
            }
            let render_times_ms = this.read_with(cx, |v, _| v.bench_frames.render_ms.clone()).unwrap_or_default();
            BenchResponse::ok(json!({
                "target": target,
                "steps": steps,
                "frame_times_ms": frame_times_ms,
                "render_times_ms": render_times_ms,
                "allocs_per_frame": allocs_per_frame,
            }))
        }
        // One change per redraw: the commit box cursor blinks or a key is
        // typed, or a list scrolls by one wheel notch. `paced` waits for the
        // display like real use; otherwise redraws run back to back without
        // presenting, which times the work itself at full clock speed.
        BenchRequest::Redraw { change, frames, paced } => {
            let t0 = Instant::now();
            for i in 0..frames {
                let res = this.update_in(cx, |v, window, cx| match change.as_str() {
                    "blink" => v.summary.update(cx, |_, cx| cx.notify()),
                    "type" => v.summary.update(cx, |st, cx| st.set_value("x".repeat(i % 40 + 1), window, cx)),
                    _ => {
                        let (list, pane) = if change == "history" { (&v.history_scroll, &v.panes.side) } else { (&v.diff_scroll, &v.panes.main) };
                        let list = &list.0.borrow().base_handle;
                        // What gpui's wheel handler does for one notch.
                        list.set_offset(list.offset() - point(px(0.), window.line_height() * 3.));
                        App::notify(cx, pane.entity_id());
                    }
                });
                if res.is_err() {
                    return BenchResponse::err("view dropped");
                }
                if paced {
                    let (tx, rx) = futures::channel::oneshot::channel::<()>();
                    let _ = cx.update(|window, _| {
                        window.on_next_frame(move |_, _| {
                            let _ = tx.send(());
                        })
                    });
                    let _ = rx.await;
                } else {
                    let _ = cx.update(|window, cx| window.draw(cx).clear());
                }
            }
            BenchResponse::ok(json!({ "frame_ms": t0.elapsed().as_secs_f64() * 1000.0 / frames.max(1) as f64 }))
        }
        BenchRequest::TypeCommitBox { text } => {
            let _ = this.update_in(cx, |v, window, cx| {
                v.summary.update(cx, |st, cx| st.set_value("", window, cx));
            });
            wait_next_frame(cx).await;
            let _ = this.update(cx, |v, _| v.bench_frames.reset());
            let mut samples_ms = Vec::with_capacity(text.chars().count());
            let mut allocs_per_key = Vec::with_capacity(text.chars().count());
            let mut cur = String::with_capacity(text.len());
            for ch in text.chars() {
                cur.push(ch);
                let val = cur.clone();
                let (a0, _) = bench_alloc::thread_counts();
                let t0 = Instant::now();
                let res = this.update_in(cx, |v, window, cx| {
                    v.summary.update(cx, |st, cx| st.set_value(val, window, cx));
                });
                if res.is_err() {
                    return BenchResponse::err("view dropped");
                }
                wait_next_frame(cx).await;
                samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                allocs_per_key.push(bench_alloc::thread_counts().0 - a0);
            }
            let render_times_ms = this.read_with(cx, |v, _| v.bench_frames.render_ms.clone()).unwrap_or_default();
            let final_text = this.read_with(cx, |v, cx| v.summary.read(cx).value().to_string()).unwrap_or_default();
            BenchResponse::ok(json!({
                "samples_ms": samples_ms,
                "render_times_ms": render_times_ms,
                "allocs_per_key": allocs_per_key,
                "final_text": final_text,
            }))
        }
    }
}
