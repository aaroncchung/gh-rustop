//! Startup, the repository list, selection and refreshing (F1, §5.6).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_git::backup::Backup;
use gh_rustop_git::conflict::{self, OperationKind};
use gh_rustop_git::errors::GitError;
use gh_rustop_git::refs::{Branch, Head, RefLabels, Remote, Tag};
use gh_rustop_git::status::WorkingStatus;
use gh_rustop_git::{RepoPaths, commit, ops, refs, repo};
use gh_rustop_platform::{launch, url};
use gh_rustop_store::{RepoId, RepoRecord, RepoSummary};

use crate::Action;
use crate::controller::{Engine, Msg, OnRepoOpen, QueueKey, now, other};
use crate::model::*;
use crate::stashes;

impl RepoState {
    pub fn new(id: RepoId, paths: RepoPaths, name: String) -> Self {
        Self {
            id,
            paths,
            name,
            status: Arc::new(WorkingStatus::default()),
            status_loaded: false,
            head: None,
            default_branch: None,
            branches: Arc::new(Vec::new()),
            tags: Arc::new(Vec::new()),
            remotes: Arc::new(Vec::new()),
            stashes: Arc::new(Vec::new()),
            selection: Arc::new(HashMap::new()),
            selected_file: None,
            diff: None,
            history: None,
            file_read: None,
            graph: None,
            graph_options: GraphOptions::default(),
            graph_error: None,
            graph_build: None,
            stash_view: None,
            conflicts: None,
            compare: None,
            prs: PrState::default(),
            backups: Arc::new(Vec::new()),
            undo: None,
            busy: None,
            co_author_candidates: Arc::new(Vec::new()),
            message_restore: None,
            draft: (String::new(), String::new()),
            last_fetch: None,
            fetch_failures: 0,
            staged_notice_shown: false,
            protected_branch: None,
            is_github: false,
            format_problem: None,
            diff_context: 3,
        }
    }
}

/// Group (GitHub owner) and normalised remote keys for the sidebar (F1).
pub(crate) fn group_and_keys(remotes: &[Remote]) -> (Option<String>, Vec<String>) {
    let mut keys = Vec::new();
    let mut group = None;
    let mut ordered: Vec<&Remote> = remotes.iter().collect();
    ordered.sort_by_key(|r| if r.name == "origin" { 0 } else { 1 });
    for r in ordered {
        if let Some(u) = &r.fetch_url {
            if let Some(k) = url::normalize_remote(u) {
                if group.is_none() {
                    if let Some((owner, _)) = url::owner_repo_of(u) {
                        group = Some(owner);
                    }
                }
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
    }
    (group, keys)
}

/// Status reads applied so far, for the perf eval: an unchanged status
/// leaves nothing else to see.
#[cfg(feature = "bench")]
pub static STATUS_APPLIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What one refresh of refs reads (blocking, via gix).
pub(crate) struct RefsSnapshot {
    head: Option<Head>,
    branches: Vec<Branch>,
    tags: Vec<Tag>,
    remotes: Vec<Remote>,
    labels: RefLabels,
}

impl Engine {
    // ------------------------------------------------------------ startup

    pub fn startup(&mut self) {
        #[cfg(feature = "bench")]
        gh_rustop_platform::bench_ipc::mark_phase("controller_startup_begin_ms");
        // R-93: launch links wait for the repo list below.
        self.startup_pending = true;
        self.check_git();
        let store = self.store.clone();
        let discarded = self.dirs.discarded();
        self.spawn_blocking(
            move || {
                #[cfg(feature = "bench")]
                let t_db = Instant::now();
                let repos = store.repos().unwrap_or_default();
                let summaries: HashMap<RepoId, RepoSummary> = store.summaries().unwrap_or_default().into_iter().collect();
                let last: Option<RepoId> = store.ui("selected_repo").ok().flatten();
                let tab: Option<Tab> = store.ui("tab").ok().flatten();
                // Prune discard backups older than 14 days (§9.3).
                let cutoff = now() - 14 * 86400;
                for d in store.discards().unwrap_or_default() {
                    if d.created_at < cutoff {
                        let _ = std::fs::remove_dir_all(&d.folder);
                        let _ = store.delete_discard(&d.id);
                    }
                }
                let _ = discarded;
                let entries: Vec<RepoEntry> = repos
                    .into_iter()
                    .map(|r| RepoEntry { missing: !r.path.is_dir(), summary: summaries.get(&r.id).cloned().unwrap_or_default(), record: r })
                    .collect();
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::record_phase_duration("dur_startup_db_ms", t_db.elapsed());
                (entries, last, tab)
            },
            |e, (entries, last, tab)| {
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::mark_phase("controller_startup_done_ms");
                // Keep anything added while the list was loading.
                let mut entries = entries;
                for r in e.state.repos.iter() {
                    if !entries.iter().any(|x| x.record.id == r.record.id) {
                        entries.push(r.clone());
                    }
                }
                e.state.repos = Arc::new(entries);
                e.state.ready = true;
                if let Some(t) = tab {
                    e.state.tab = t;
                }
                // R-93: launch arguments and links that arrived while the
                // list loaded, now that known repos can be recognised. They
                // go before restoring the last selection, which they replace.
                e.startup_pending = false;
                for a in std::mem::take(&mut e.deferred_launch) {
                    e.handle(a);
                }
                let select = last.filter(|id| e.state.repo_entry(*id).is_some()).or_else(|| e.state.repos.first().map(|r| r.record.id));
                if let (Some(id), None) = (select, e.state.selected) {
                    e.select_repo(id);
                }
                // Detect editors & terminals off the startup critical path.
                e.spawn_blocking(
                    || {
                        #[cfg(feature = "bench")]
                        let t_ed = Instant::now();
                        let editors = launch::detect_editors();
                        #[cfg(feature = "bench")]
                        gh_rustop_platform::bench_ipc::record_phase_duration("dur_detect_editors_ms", t_ed.elapsed());
                        #[cfg(feature = "bench")]
                        let t_term = Instant::now();
                        let terminals = launch::detect_terminals();
                        #[cfg(feature = "bench")]
                        gh_rustop_platform::bench_ipc::record_phase_duration("dur_detect_terminals_ms", t_term.elapsed());
                        (editors, terminals)
                    },
                    |e, (editors, terminals)| {
                        e.state.editors = Arc::new(editors);
                        e.state.terminals = Arc::new(terminals);
                    },
                );
                if e.os_integration {
                    e.restore_account();
                    e.check_scheme(false);
                    e.check_updates(false);
                }
                e.check_crash_reports();
                e.refresh_other_summaries();
            },
        );
        self.schedule_tick();
    }

    pub fn check_git(&mut self) {
        let configured = self.state.settings.git.path.clone();
        let env = self.git_env.clone();
        self.spawn(
            async move {
                #[cfg(feature = "bench")]
                let t_git = Instant::now();
                let runner = gh_rustop_git::GitRunner::find(configured.as_deref())?;
                let mut r = runner;
                for (k, v) in &env {
                    r = r.with_env(k, v);
                }
                let v = r.version().await.ok();
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::record_phase_duration("dur_check_git_ms", t_git.elapsed());
                Some((r, v))
            },
            |e, found| {
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::mark_phase("check_git_done_ms");
                e.state.git.checked = true;
                match found {
                    Some((runner, v)) => {
                        e.state.git.path = Some(runner.git_path().to_path_buf());
                        e.state.git.version = v.map(|v| v.to_string());
                        e.state.git.ok = v.map(|v| v >= gh_rustop_git::runner::MIN_GIT_VERSION).unwrap_or(false);
                        e.runner = runner;
                    }
                    None => {
                        e.state.git.ok = false;
                        e.state.git.path = None;
                        e.state.git.version = None;
                    }
                }
            },
        );
    }

    /// §10 / R-114: crash reports from earlier runs that haven't been seen
    /// yet are offered in a notice. They count as seen only once the user
    /// opens or dismisses them, so closing the app first offers them again.
    fn check_crash_reports(&mut self) {
        let dir = self.dirs.crashes();
        self.spawn_blocking(
            move || unseen_crash_reports(&dir),
            |e, reports: Vec<PathBuf>| {
                let Some(newest) = reports.last().cloned() else { return };
                let text = match reports.len() {
                    1 => "gh-rustop closed unexpectedly last time. A crash report was saved on this computer; nothing was sent.".to_string(),
                    n => format!("gh-rustop closed unexpectedly {n} times. Crash reports were saved on this computer; nothing was sent."),
                };
                e.notice(
                    text,
                    vec![
                        ("Show report".into(), Action::ShowCrashReport { report: newest, all: reports.clone() }),
                        ("Don't show again".into(), Action::AcknowledgeCrashReports(reports)),
                    ],
                );
            },
        );
    }

    pub fn show_crash_report(&mut self, report: PathBuf, all: Vec<PathBuf>) {
        let dir = self.dirs.crashes();
        if !is_crash_report(&dir, &report) {
            return;
        }
        if let Err(e) = launch::show_in_file_manager(&report) {
            self.error_text("Couldn't open the file manager", &e.to_string(), None);
        }
        self.acknowledge_crash_reports(all);
    }

    pub fn acknowledge_crash_reports(&mut self, reports: Vec<PathBuf>) {
        let dir = self.dirs.crashes();
        self.spawn_blocking(
            move || {
                for p in reports.iter().filter(|p| is_crash_report(&dir, p)) {
                    if let Err(e) = std::fs::write(p.with_extension("seen"), b"") {
                        tracing::warn!(error = %e, "couldn't mark a crash report as seen");
                    }
                }
            },
            |_, ()| {},
        );
    }

    // ------------------------------------------------------- repo list

    pub fn reload_repo_list(&mut self) {
        let store = self.store.clone();
        let current: HashMap<RepoId, bool> = self.state.repos.iter().map(|r| (r.record.id, r.missing)).collect();
        self.repo_list_gen += 1;
        let generation = self.repo_list_gen;
        self.spawn_blocking(
            move || {
                let repos = store.repos().unwrap_or_default();
                let summaries: HashMap<RepoId, RepoSummary> = store.summaries().unwrap_or_default().into_iter().collect();
                repos
                    .into_iter()
                    .map(|r| RepoEntry {
                        missing: current.get(&r.id).copied().unwrap_or(false) && !r.path.is_dir(),
                        summary: summaries.get(&r.id).cloned().unwrap_or_default(),
                        record: r,
                    })
                    .collect::<Vec<_>>()
            },
            move |e, mut entries: Vec<RepoEntry>| {
                // R-155: the list changed since this read started (a repo was
                // removed, say); it would put back what changed.
                if e.repo_list_gen != generation {
                    return;
                }
                // A summary set since the read started is newer than the row.
                for ent in entries.iter_mut() {
                    if let Some(cur) = e.state.repo_entry(ent.record.id) {
                        if cur.summary.updated_at > ent.summary.updated_at {
                            ent.summary = cur.summary.clone();
                        }
                    }
                }
                e.state.repos = Arc::new(entries)
            },
        );
    }

    /// Adds a repo (explicit user action only, §9.1) and optionally selects it.
    pub fn add_local_repo(&mut self, path: PathBuf, select: bool) {
        self.add_local_repo_then(path, select, |_, _| {});
    }

    pub fn add_local_repo_then(&mut self, path: PathBuf, select: bool, then: impl FnOnce(&mut Engine, RepoId) + Send + 'static) {
        let store = self.store.clone();
        let removing = self.removing_paths.clone();
        self.spawn_blocking(
            move || -> Result<RepoRecord, GitError> {
                let paths = repo::discover(&path)?;
                // R-155: held across the check and the database write, so a
                // removal either finished queueing before (refused here) or
                // starts after (and the completion below refuses).
                let removing = removing.lock();
                if removing.contains(&canonical_or_raw(&paths.workdir)) {
                    return Err(still_removing());
                }
                if let Some(r) = store.repo_by_path(&paths.workdir).map_err(other)? {
                    return Ok(r);
                }
                let remotes = refs::remotes(&paths).unwrap_or_default();
                let (group, keys) = group_and_keys(&remotes);
                let name = paths.workdir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
                let id = store.add_repo(&paths.workdir, &name, group.as_deref(), &keys).map_err(other)?;
                store.repo_by_path(&paths.workdir).map_err(other)?.ok_or_else(|| GitError::other(format!("repo {id} vanished")))
            },
            move |e, r| match r {
                Ok(rec) if e.removing_paths.lock().contains(&canonical_or_raw(&rec.path)) => {
                    e.error("Couldn't add this repository", &still_removing());
                }
                // R-155: the row this read was removed meanwhile (ids are
                // never reused, so a re-add gets a new one).
                Ok(rec) if e.removed_ids.contains(&rec.id) => {
                    tracing::info!(id = rec.id, "dropped an add for a repo removed meanwhile");
                }
                Ok(rec) => {
                    let id = rec.id;
                    e.repo_list_gen += 1;
                    if !e.state.repos.iter().any(|x| x.record.id == id) {
                        let mut v = (*e.state.repos).clone();
                        v.push(RepoEntry { record: rec, summary: RepoSummary::default(), missing: false });
                        v.sort_by_key(|a| a.record.name.to_lowercase());
                        e.state.repos = Arc::new(v);
                    }
                    e.refresh_summary_of(id);
                    if select {
                        e.select_repo_then(id, Some(Box::new(then)));
                    } else {
                        then(e, id);
                    }
                }
                Err(err) => e.error("Couldn't add this repository", &err),
            },
        );
    }

    /// "Add all repos in folder…": scans up to 3 levels deep (F1).
    pub fn add_repos_in_folder(&mut self, root: PathBuf) {
        let store = self.store.clone();
        let removing = self.removing_paths.clone();
        self.spawn_blocking(
            move || {
                let mut found = Vec::new();
                scan(&root, 0, &mut found);
                let mut added = 0;
                for p in found {
                    let Ok(paths) = repo::open(&p) else { continue };
                    // R-155: a repo still being removed is skipped.
                    let removing = removing.lock();
                    if removing.contains(&canonical_or_raw(&paths.workdir)) {
                        continue;
                    }
                    if store.repo_by_path(&paths.workdir).ok().flatten().is_some() {
                        continue;
                    }
                    let remotes = refs::remotes(&paths).unwrap_or_default();
                    let (group, keys) = group_and_keys(&remotes);
                    let name = paths.workdir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if store.add_repo(&paths.workdir, &name, group.as_deref(), &keys).is_ok() {
                        added += 1;
                    }
                }
                added
            },
            |e, added: usize| {
                e.repo_list_gen += 1;
                e.toast(match added {
                    0 => "No new repositories found".to_string(),
                    1 => "Added 1 repository".to_string(),
                    n => format!("Added {n} repositories"),
                });
                e.reload_repo_list();
                e.refresh_other_summaries();
            },
        );
    }

    pub fn remove_repo(&mut self, id: RepoId, move_to_trash: bool) {
        let Some(entry) = self.state.repo_entry(id).cloned() else { return };
        let common_dir = self.common_dir_of(id);
        // R-155: marked as being removed (under the lock the add-repo workers
        // hold) until the queued cleanup has run, so re-adding the folder
        // meanwhile is refused rather than trashed. The database row goes
        // first and synchronously, so reload_repo_list or a re-add can't
        // resurrect it; if that fails nothing else is touched.
        let removing_key = canonical_or_raw(&entry.record.path);
        {
            let mut removing = self.removing_paths.lock();
            let inserted = removing.insert(removing_key.clone());
            if let Err(err) = self.store.remove_repo(id) {
                if inserted {
                    removing.remove(&removing_key);
                }
                drop(removing);
                self.error_text("Couldn't remove the repository", &err.to_string(), None);
                return;
            }
        }
        self.removed_ids.insert(id);
        self.fetch_schedule.remove(&id);
        self.summary_refreshed.remove(&id);
        self.followup_attempts.remove(&id);
        self.repo_common_dirs.remove(&id);
        if self.state.selected == Some(id) {
            self.deselect_repo();
        }
        let mut v = (*self.state.repos).clone();
        v.retain(|r| r.record.id != id);
        self.state.repos = Arc::new(v);
        self.repo_list_gen += 1;
        let next = self.state.repos.first().map(|r| r.record.id);
        if self.state.selected.is_none() {
            if let Some(n) = next {
                self.select_repo(n);
            }
        }
        let discarded = self.dirs.discarded().join(id.to_string());
        // Behind any running write to this repo, so the folder isn't trashed
        // under a commit or rebase.
        self.write_blocking(
            common_dir.map(QueueKey::Repo),
            Some(id),
            None,
            move || {
                match std::fs::remove_dir_all(&discarded) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => tracing::warn!(error = %err, "couldn't delete the repo's discard backups"),
                }
                if move_to_trash { launch::move_to_trash(&entry.record.path).map_err(|e| e.to_string()) } else { Ok(()) }
            },
            move |e, r| {
                e.removing_paths.lock().remove(&removing_key);
                if let Err(msg) = r {
                    e.error_text("Couldn't move the folder to the Trash", &msg, None);
                }
            },
        );
    }

    fn deselect_repo(&mut self) {
        if let Some(id) = self.state.selected {
            self.followup_attempts.remove(&id);
        }
        self.state.repo = None;
        self.state.selected = None;
        // R-120: cached identity holds the previous repo's local name/email.
        self.state.identity = None;
        self.opening_repo = None;
        self.pending_open_callbacks.clear();
        self.open_gen += 1;
        self.refs_gen += 1;
        self.status_gen += 1;
        self.diff_gen += 1;
        self.history_diff_gen += 1;
        self.backups_gen += 1;
        self.identity_gen += 1;
        self.co_authors_gen += 1;
        self.compare_gen += 1;
        self.fetch_after_refs = None;
        self.cancel_history_background();
        self.cancel_graph_search();
        self.prompt_queue.retain(|(_, repo_id)| repo_id.is_none());
        if self.state.prompt_repo.is_some() {
            self.take_prompt();
        }
        self.clear_repo_feedback();
        self.watcher = None;
        self.refresh_scheduled = false;
        for t in [
            self.status_task.take(),
            self.file_read_task.take(),
            self.diff_task.take(),
            self.history_diff_task.take(),
            self.signature_task.take(),
            self.stash_task.take(),
            self.refs_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            t.abort();
        }
    }

    pub fn select_repo(&mut self, id: RepoId) {
        self.select_repo_then(id, None);
    }

    pub fn select_repo_then(&mut self, id: RepoId, on_open: Option<OnRepoOpen>) {
        if self.state.selected == Some(id) {
            if self.state.repo.is_some() {
                if let Some(on_open) = on_open {
                    on_open(self, id);
                }
                return;
            }
            if self.opening_repo == Some(id) {
                if let Some(on_open) = on_open {
                    self.pending_open_callbacks.push(on_open);
                }
                return;
            }
        }
        let Some(entry) = self.state.repo_entry(id).cloned() else { return };
        self.deselect_repo();
        self.state.selected = Some(id);
        self.opening_repo = Some(id);
        if let Some(on_open) = on_open {
            self.pending_open_callbacks.push(on_open);
        }
        let generation = self.open_gen;
        let store = self.store.clone();
        let path = entry.record.path.clone();
        let _ = store.set_ui("selected_repo", &id);
        self.spawn_blocking(
            move || -> Result<(RepoPaths, Option<repo::FormatProblem>), GitError> {
                if !path.is_dir() {
                    return Err(GitError::new(
                        gh_rustop_git::GitErrorKind::NotARepository,
                        format!("{} can't be found. It may have been moved or deleted.", path.display()),
                    ));
                }
                let paths = repo::open(&path)?;
                let _ = store.touch_repo(id);
                let problem = repo::check_format(&paths);
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::mark_phase("first_repo_open_ms");
                Ok((paths, problem))
            },
            move |e, r| {
                if e.state.selected != Some(id) || e.open_gen != generation {
                    return;
                }
                e.opening_repo = None;
                let callbacks: Vec<OnRepoOpen> = std::mem::take(&mut e.pending_open_callbacks);
                match r {
                    Ok((paths, problem)) => {
                        set_missing(e, id, false);
                        let common_dir = paths.common_dir.clone();
                        let git_dir = paths.git_dir.clone();
                        e.repo_common_dirs.insert(id, common_dir.clone());
                        let mut rs = RepoState::new(id, paths, entry.record.name.clone());
                        let sched = e.fetch_schedule.get(&id).copied().unwrap_or_default();
                        rs.last_fetch = sched.last;
                        rs.fetch_failures = sched.failures;
                        rs.is_github = entry.record.remote_keys.iter().any(|k| k.starts_with("github.com/"));
                        rs.format_problem = problem.map(|p| match p {
                            repo::FormatProblem::Reftable => "This repository uses the reftable format, which gh-rustop can't read yet.".to_string(),
                            repo::FormatProblem::UnknownExtension(x) => format!("This repository uses a Git extension gh-rustop doesn't support yet ({x})."),
                        });
                        let read_only = rs.format_problem.is_some();
                        e.state.repo = Some(Box::new(rs));
                        // Writes still queued from before a reselect stay visible.
                        e.sync_busy();
                        // Leftover temp indexes from a crash: once per session,
                        // behind any running write that may own one (R-8).
                        if e.cleaned_git_dirs.insert(git_dir.clone()) {
                            e.enqueue_write(
                                QueueKey::Repo(common_dir),
                                Some(id),
                                None,
                                async move {
                                    let _ = tokio::task::spawn_blocking(move || commit::cleanup_temp_indexes(&git_dir)).await;
                                },
                                |_, ()| {},
                            );
                        }
                        if read_only {
                            return;
                        }
                        e.load_backups();
                        e.refresh_status();
                        e.refresh_refs();
                        e.retry_pending_sync(false);
                        e.start_watching();
                        if e.state.tab == Tab::PullRequests {
                            e.refresh_pull_requests(false);
                        }
                        // R-95: the scheduled fetch needs the remotes, which
                        // come with the refs: it runs once they've loaded.
                        e.fetch_after_refs = Some(id);
                        for on_open in callbacks {
                            on_open(e, id);
                        }
                    }
                    Err(err) => {
                        set_missing(e, id, true);
                        e.state.selected = Some(id);
                        e.error("Couldn't open this repository", &err);
                    }
                }
            },
        );
    }

    pub fn select_tab(&mut self, t: Tab) {
        self.state.tab = t;
        let _ = self.store.set_ui("tab", &t);
        match t {
            Tab::History => self.ensure_history(),
            Tab::PullRequests => self.refresh_pull_requests(false),
            Tab::Changes => {
                if let Some(path) = self.repo().filter(|r| r.diff.is_none()).and_then(|r| r.selected_file.clone()) {
                    self.load_diff(path, false);
                }
            }
        }
    }

    // ------------------------------------------------------------ status

    pub fn refresh_status(&mut self) {
        let Some(r) = self.repo() else { return };
        if r.format_problem.is_some() {
            return;
        }
        let runner = self.runner.clone();
        let paths = r.paths.clone();
        let repo_id = r.id;
        let store = self.store.clone();
        self.status_gen += 1;
        let generation = self.status_gen;
        if let Some(t) = self.status_task.take() {
            t.abort();
        }
        self.status_task = Some(self.spawn(
            async move {
                #[cfg(feature = "bench")]
                let t_st = Instant::now();
                let status = gh_rustop_git::status::status(&runner, &paths.workdir).await?;
                #[cfg(feature = "bench")]
                gh_rustop_platform::bench_ipc::record_phase_duration("dur_first_status_git_ms", t_st.elapsed());
                let saved: Option<OperationKind> = store.operation(repo_id).ok().flatten();
                let op = conflict::detect_operation(&paths, status.has_conflicts(), saved.as_ref());
                let fingerprint = op.as_ref().and_then(|op| conflict::operation_fingerprint(&paths, op));
                if saved.is_some() && op.is_none() {
                    let _ = store.set_operation::<OperationKind>(repo_id, None);
                }
                // R-154: a squash merge started outside gh-rustop is only
                // recognisable while it has conflicts; recorded, it stays in
                // progress (while SQUASH_MSG exists) once they're resolved.
                if saved.is_none() && matches!(op, Some(OperationKind::SquashMerge)) {
                    let _ = store.set_operation(repo_id, Some(&OperationKind::SquashMerge));
                }
                // R-153: metadata recorded for an operation that isn't this one.
                let stale_pending = op.as_ref().is_some_and(|op| crate::changes::pending_is_stale(&store, &paths, repo_id, op));
                let mut scans = Vec::new();
                if op.is_some() {
                    for f in status.files.iter().filter(|f| f.conflict.is_some()) {
                        let delete_modify = f.conflict.is_some_and(|c| c.is_delete_modify());
                        let res = if delete_modify {
                            // Delete/modify conflicts have no conflict markers on
                            // disk, so require picking Keep or Delete explicitly.
                            gh_rustop_git::conflict::Resolution::NeedsSide
                        } else {
                            conflict::scan_conflicted_file(&runner, &paths.workdir, &f.path).await.unwrap_or(gh_rustop_git::conflict::Resolution::Unresolved)
                        };
                        scans.push((f.path.clone(), res, delete_modify));
                    }
                }
                let other = match &op {
                    Some(OperationKind::Merge { merge_head }) => name_rev(&runner, &paths.workdir, merge_head).await,
                    Some(OperationKind::Rebase { stopped_at: Some(s), .. }) => gh_rustop_git::history::commit_info(&paths, s).ok().map(|c| c.summary),
                    Some(OperationKind::CherryPick { head }) => gh_rustop_git::history::commit_info(&paths, head).ok().map(|c| c.summary),
                    _ => None,
                };
                let head = refs::head(&paths).ok();
                Ok::<_, GitError>((status, op, fingerprint, scans, other, head, stale_pending))
            },
            move |e, r| {
                if !e.is_current(repo_id) || e.status_gen != generation {
                    return;
                }
                match r {
                    Ok((status, op, fingerprint, scans, other, head, stale_pending)) => {
                        e.apply_status(status, op.map(|op| (op, fingerprint)), scans, other, head);
                        if stale_pending {
                            e.reconcile_pending_metadata(repo_id);
                        }
                    }
                    Err(err) => {
                        if matches!(err.kind, gh_rustop_git::GitErrorKind::DubiousOwnership | gh_rustop_git::GitErrorKind::NotARepository) {
                            e.error("Couldn't read this repository", &err);
                        } else {
                            tracing::warn!(error = %err.message, "status failed");
                        }
                    }
                }
            },
        ));
    }

    pub(crate) fn apply_status(
        &mut self,
        status: WorkingStatus,
        op: Option<(OperationKind, Option<String>)>,
        scans: Vec<(String, gh_rustop_git::conflict::Resolution, bool)>,
        other: Option<String>,
        head: Option<Head>,
    ) {
        let staged_elsewhere = status.has_staged() && op.is_none();
        let nothing_in_progress = op.is_none();
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        let head_changed = head.as_ref().and_then(|h| h.oid()) != r.head.as_ref().and_then(|h| h.oid())
            || head.as_ref().and_then(|h| h.branch()) != r.head.as_ref().and_then(|h| h.branch());
        let branch_changed = head.as_ref().and_then(|h| h.branch()) != r.head.as_ref().and_then(|h| h.branch());
        if head.is_some() {
            r.head = head;
        }
        // Forget selections for files that are gone (skip building the HashSet when nothing is selected).
        if !r.selection.is_empty() || r.selected_file.is_some() {
            let present: HashSet<&str> = status.files.iter().map(|f| f.path.as_str()).collect();
            if r.selection.keys().any(|p| !present.contains(p.as_str())) {
                Arc::make_mut(&mut r.selection).retain(|p, _| present.contains(p.as_str()));
            }
            if let Some(sel) = &r.selected_file {
                if !present.contains(sel.as_str()) {
                    r.selected_file = None;
                    r.diff = None;
                }
            }
        }
        set_if_changed(&mut r.status, status);
        r.status_loaded = true;
        #[cfg(feature = "bench")]
        STATUS_APPLIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "bench")]
        gh_rustop_platform::bench_ipc::mark_phase("first_status_applied_ms");
        // Conflicts.
        r.conflicts = op.map(|(op, fingerprint)| {
            // R-153: "marked resolved" belongs to one operation instance (and
            // one rebase step); a new one starts unmarked.
            let prev: HashMap<String, bool> = r
                .conflicts
                .as_ref()
                .filter(|c| c.op == op && c.fingerprint == fingerprint)
                .map(|c| c.files.iter().map(|f| (f.path.clone(), f.marked_resolved)).collect())
                .unwrap_or_default();
            let sides = conflict::side_names(&op, r.head.as_ref().and_then(|h| h.branch()), other.as_deref());
            ConflictState {
                files: scans
                    .into_iter()
                    .map(|(path, resolution, delete_modify)| ConflictFile {
                        marked_resolved: prev.get(&path).copied().unwrap_or(false),
                        path,
                        resolution,
                        delete_modify,
                    })
                    .collect(),
                op,
                sides,
                fingerprint,
            }
        });
        let show_staged_notice = staged_elsewhere && !r.staged_notice_shown;
        if show_staged_notice {
            r.staged_notice_shown = true;
        }
        let selected = r.selected_file.clone();
        let repo_id = r.id;
        if show_staged_notice {
            let key = "staged_notice";
            if self.store.answer(repo_id, key).ok().flatten().is_none() {
                let _ = self.store.set_answer(repo_id, key, Some("1"));
                self.notice("gh-rustop commits what's checked. Changes you staged elsewhere stay staged but aren't included unless they're checked.", vec![]);
            }
        }
        // Reload the open diff (selection survives only while unchanged).
        if self.state.tab == Tab::Changes {
            if let Some(p) = selected {
                self.load_diff(p, false);
            }
        }
        if branch_changed {
            self.on_branch_changed();
        }
        if head_changed {
            self.on_head_changed();
        }
        self.update_selected_summary();
        self.update_conflict_watch();
        self.update_undo_moved();
        // R-12: line selections on files whose diff wasn't reloaded above.
        self.revalidate_line_selections();
        if nothing_in_progress {
            self.reconcile_pending_metadata(repo_id);
        }
        // R-66: §5.5 retries a pending index sync on every refresh.
        self.retry_pending_sync_on_refresh(repo_id);
    }

    /// A paused operation's metadata is still recorded, but nothing is in
    /// progress, or another operation is (R-153): it finished or was aborted
    /// outside gh-rustop. Unless a write is queued or running (which may be
    /// that operation), reconcile it in a silent queued write that re-checks
    /// the live state first (R-25/R-26).
    fn reconcile_pending_metadata(&mut self, repo_id: RepoId) {
        if !crate::changes::has_pending_metadata(&self.store, repo_id) {
            return;
        }
        let Some(ctx) = self.op_ctx().filter(|c| c.repo_id == repo_id) else { return };
        let key = QueueKey::Repo(ctx.paths.common_dir.clone());
        if self.has_queued_write(&key) {
            return;
        }
        self.enqueue_write(key, Some(repo_id), None, async move { crate::changes::reconcile_pending(&ctx).await }, move |e, ()| {
            if e.is_current(repo_id) {
                e.load_backups();
            }
        });
    }

    /// Branch switched: load its draft and look up the PR/protection.
    fn on_branch_changed(&mut self) {
        let Some(r) = self.repo() else { return };
        let id = r.id;
        let branch = r.current_branch().unwrap_or("").to_string();
        let draft = self.store.draft(id, &branch).ok().flatten().unwrap_or_default();
        if let Some(r) = self.repo_mut() {
            r.draft = (draft.summary, draft.description);
            r.protected_branch = None;
            r.compare = None;
        }
        self.check_protected_branch();
    }

    pub fn on_head_changed(&mut self) {
        self.compare_gen += 1;
        self.co_authors_gen += 1;
        self.cancel_history_background();
        let compare_branch = self.repo_mut().and_then(|r| {
            r.history = None;
            r.compare.take().map(|c| (c.branch, c.other_is_remote))
        });
        if self.state.tab == Tab::History {
            self.ensure_history();
        }
        if let Some((branch, is_remote)) = compare_branch {
            self.compare_kind(Some(branch), Some(is_remote));
        }
    }

    pub fn refresh_refs(&mut self) {
        let Some(r) = self.repo() else { return };
        if r.format_problem.is_some() {
            return;
        }
        let paths = r.paths.clone();
        let repo_id = r.id;
        let runner = self.runner.clone();
        let store = self.store.clone();
        self.refs_gen += 1;
        let generation = self.refs_gen;
        if let Some(task) = self.refs_task.take() {
            task.abort();
        }
        self.refs_task = Some(self.spawn(
            async move {
                let p2 = paths.clone();
                let raw = tokio::task::spawn_blocking(move || refs::read_all(&p2)).await.map_err(other)??;
                let has_stash = raw.has_stash;
                let snap = RefsSnapshot { head: raw.head, branches: raw.branches, tags: raw.tags, remotes: raw.remotes, labels: raw.labels };
                let stashes = if has_stash { stashes::list(&runner, &paths.workdir, &store, repo_id).await.unwrap_or_default() } else { Vec::new() };
                Ok::<_, GitError>((snap, stashes))
            },
            move |e, r| {
                if !e.is_current(repo_id) || e.refs_gen != generation {
                    return;
                }
                match r {
                    Ok((snap, stashes)) => e.apply_refs(snap, stashes),
                    Err(err) => tracing::warn!(error = %err.message, "reading refs failed"),
                }
            },
        ));
    }

    fn apply_refs(&mut self, snap: RefsSnapshot, stashes: Vec<ops::StashEntry>) {
        let store = self.store.clone();
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        let labels_changed = r.history.as_ref().map(|h| *h.labels != snap.labels).unwrap_or(false);
        let head_changed = snap.head.as_ref().and_then(|h| h.oid()) != r.head.as_ref().and_then(|h| h.oid());
        let branch_changed = snap.head.as_ref().and_then(|h| h.branch()) != r.head.as_ref().and_then(|h| h.branch());
        let (group, keys) = group_and_keys(&snap.remotes);
        let remotes_changed = *r.remotes != snap.remotes;
        r.is_github = keys.iter().any(|k| k.starts_with("github.com/"));
        if snap.head.is_some() {
            r.head = snap.head;
        }
        set_if_changed(&mut r.branches, snap.branches);
        set_if_changed(&mut r.tags, snap.tags);
        set_if_changed(&mut r.remotes, snap.remotes);
        set_if_changed(&mut r.stashes, stashes);
        let labels = Arc::new(snap.labels);
        if labels_changed || head_changed {
            r.graph_error = None;
        }
        if let Some(h) = r.history.as_mut() {
            h.labels = labels.clone();
        }
        let id = r.id;
        let unpushed_dirty = labels_changed || head_changed;
        let def_branch = self.default_branch();
        if let Some(r) = self.state.repo.as_deref_mut() {
            r.default_branch = def_branch;
            // M-32: compare against labels filtered with the graph's own
            // options so an active filter (e.g. tags/remotes off or Current
            // only) doesn't trigger a rebuild from chunk 0 on every refresh.
            if let Some(options) = r.graph.as_ref().map(|g| g.options) {
                let keep = options.current_only.then(|| r.graph_current_names());
                let filtered = crate::graph::filter_labels(&labels, options, keep.as_deref());
                if let Some(g) = r.graph.as_mut() {
                    g.stale |= head_changed || *g.labels != filtered || g.default_branch != r.default_branch;
                }
            }
        }
        if remotes_changed {
            let _ = store.update_repo_remotes(id, group.as_deref(), &keys);
            let mut v = (*self.state.repos).clone();
            if let Some(ent) = v.iter_mut().find(|x| x.record.id == id) {
                ent.record.group = group;
                ent.record.remote_keys = keys;
            }
            self.state.repos = Arc::new(v);
        }
        if branch_changed {
            self.on_branch_changed();
        }
        if head_changed {
            self.on_head_changed();
        } else {
            if unpushed_dirty {
                self.refresh_unpushed();
            }
            // HEAD changes recompute the comparison already.
            self.refresh_compare_if_moved();
        }
        self.update_selected_summary();
        self.update_undo_moved();
        if self.fetch_after_refs == Some(id) {
            self.fetch_after_refs = None;
            self.background_fetch_if_due(Duration::from_secs(600));
        }
    }

    /// R-162: the compared branch moved or was deleted since the comparison
    /// was computed: recompute it for the new tip, or close it. Either way
    /// results still in flight for the old pair are dropped.
    pub(crate) fn refresh_compare_if_moved(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(c) = r.compare.as_ref() else { return };
        match r.branches.iter().find(|b| b.name == c.branch && b.is_remote == c.other_is_remote).map(|b| b.oid.clone()) {
            None => {
                if let Some(r) = self.repo_mut() {
                    r.compare = None;
                }
                self.compare_gen += 1;
            }
            Some(oid) if oid != c.other_oid => {
                let (branch, is_remote) = (c.branch.clone(), c.other_is_remote);
                self.compare_kind(Some(branch), Some(is_remote));
            }
            Some(_) => {}
        }
    }

    /// R-87: Undo is disabled once a ref it would move has changed since
    /// (another commit, a switch, an external tool). Refs whose value isn't
    /// loaded (e.g. `refs/stash`) never disable it.
    pub(crate) fn update_undo_moved(&mut self) {
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        let head_oid = r.head.as_ref().and_then(|h| h.oid()).map(String::from);
        let current_ref = r.head.as_ref().and_then(|h| h.branch()).map(|b| format!("refs/heads/{b}"));
        let loaded = |name: &str| -> Option<Option<String>> {
            if name == "HEAD" || current_ref.as_deref() == Some(name) {
                return Some(head_oid.clone());
            }
            if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/") {
                return Some(r.branches.iter().find(|b| b.full_name == name).map(|b| b.oid.clone()));
            }
            if let Some(t) = name.strip_prefix("refs/tags/") {
                return Some(r.tags.iter().find(|x| x.name == t).map(|x| x.oid.clone()));
            }
            None
        };
        let undo = match &r.undo {
            // R-23/R-87: a switch to another branch (or detaching) at the
            // same commit counts as moved too.
            Some(UndoBanner::Commit { summary, oid, branch, .. }) => Some(UndoBanner::Commit {
                summary: summary.clone(),
                oid: oid.clone(),
                branch: branch.clone(),
                moved: head_oid.as_deref() != Some(oid.as_str()) || current_ref != *branch,
            }),
            Some(UndoBanner::Rewrite { backup_id, label, moved_ref }) => {
                let moved_ref = match r.backups.iter().find(|b| &b.id == backup_id) {
                    Some(b) => b.refs.iter().find(|br| loaded(&br.name).is_some_and(|now| now != br.new)).map(|br| display_ref(&br.name).to_string()),
                    // Not loaded yet: keep what we had.
                    None => moved_ref.clone(),
                };
                Some(UndoBanner::Rewrite { backup_id: backup_id.clone(), label: label.clone(), moved_ref })
            }
            None => None,
        };
        r.undo = undo;
    }

    /// Updates the selected repo's sidebar row from its current state.
    fn update_selected_summary(&mut self) {
        let Some(r) = self.repo() else { return };
        let info = r.current_branch_info();
        let s = RepoSummary {
            branch: r.current_branch().map(String::from).or_else(|| r.head.as_ref().and_then(|h| h.oid()).map(|o| o[..7.min(o.len())].to_string())),
            ahead: info.map(|b| b.ahead).unwrap_or(r.status.branch.ahead),
            behind: info.map(|b| b.behind).unwrap_or(r.status.branch.behind),
            changed_files: r.status.files.len() as u32,
            conflicted: r.status.has_conflicts(),
            updated_at: now(),
        };
        let id = r.id;
        self.set_summary(id, s);
    }

    fn set_summary(&mut self, id: RepoId, s: RepoSummary) {
        let changed = self.state.repo_entry(id).map(|e| {
            let mut a = e.summary.clone();
            let mut b = s.clone();
            a.updated_at = 0;
            b.updated_at = 0;
            a != b
        });
        if changed != Some(true) {
            return;
        }
        let mut v = (*self.state.repos).clone();
        if let Some(e) = v.iter_mut().find(|x| x.record.id == id) {
            e.summary = s.clone();
        }
        self.state.repos = Arc::new(v);
        // Synchronous, so writes land in order (R-100).
        if let Err(err) = self.store.save_summary(id, &s) {
            tracing::warn!(error = %err, "couldn't save the repo summary");
        }
    }

    pub(crate) fn refresh_summary_of(&mut self, id: RepoId) {
        let Some(path) = self.state.repo_entry(id).map(|e| e.record.path.clone()) else { return };
        let runner = self.runner.clone();
        self.spawn(async move { summary_for(&runner, &path).await }, move |e, s| {
            e.summary_refreshed.insert(id, Instant::now());
            match s {
                Some(s) => e.set_summary(id, s),
                None => set_missing(e, id, true),
            }
        });
    }

    /// Other repos' summaries, one at a time, at most every 5 min each (§5.6).
    pub fn refresh_other_summaries(&mut self) {
        let due: Vec<(RepoId, PathBuf)> = self
            .state
            .repos
            .iter()
            .filter(|r| Some(r.record.id) != self.state.selected)
            .filter(|r| self.summary_refreshed.get(&r.record.id).map(|t| t.elapsed() > Duration::from_secs(300)).unwrap_or(true))
            .map(|r| (r.record.id, r.record.path.clone()))
            .collect();
        if due.is_empty() {
            return;
        }
        for (id, _) in &due {
            self.summary_refreshed.insert(*id, Instant::now());
        }
        let runner = self.runner.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            for (id, path) in due {
                let s = summary_for(&runner, &path).await;
                let msg = Msg::Apply(Box::new(move |e: &mut Engine| match s {
                    Some(s) => {
                        set_missing(e, id, false);
                        e.set_summary(id, s)
                    }
                    None => set_missing(e, id, true),
                }));
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
    }

    // ----------------------------------------------------------- watching

    pub fn start_watching(&mut self) {
        if !self.state.focused {
            return;
        }
        let Some(r) = self.repo() else {
            self.watcher = None;
            return;
        };
        let conflict_files: Vec<PathBuf> = r.conflicts.as_ref().map(|c| c.files.iter().map(|f| r.paths.workdir.join(&f.path)).collect()).unwrap_or_default();
        let op_active = r.conflicts.is_some();
        let repo_id = r.id;
        let open_gen = self.open_gen;
        let tx = self.tx.clone();
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match crate::watch::RepoWatcher::start(&r.paths, &conflict_files, op_active, move || {
            use std::sync::atomic::Ordering;
            if pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let p = pending.clone();
            let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                p.store(false, Ordering::Release);
                e.scheduled_refresh(repo_id, open_gen);
            })));
        }) {
            Ok(w) => self.watcher = Some(w),
            Err(err) => {
                tracing::warn!(error = %err, "couldn't watch the repository");
                self.watcher = None;
            }
        }
    }

    /// Re-arms the watcher when the set of conflicted files changes, or an
    /// operation started or ended (R-99): `rebase-merge`/`rebase-apply`
    /// created by an external `git rebase -i` are only watched once they
    /// exist.
    fn update_conflict_watch(&mut self) {
        let Some(r) = self.repo() else { return };
        let want: Vec<PathBuf> = r.conflicts.as_ref().map(|c| c.files.iter().map(|f| r.paths.workdir.join(&f.path)).collect()).unwrap_or_default();
        let op_active = r.conflicts.is_some();
        let Some(w) = self.watcher.as_ref() else { return };
        if w.conflict_files != want || w.op_active != op_active {
            self.start_watching();
        }
    }

    // ---------------------------------------------------------- actions

    pub fn init_repo(&mut self, path: PathBuf, readme: bool, gitignore: Option<String>, license: Option<String>, publish: Option<crate::PublishOptions>) {
        if self.is_installing_update() {
            self.toast("An update is being installed; wait for it to finish");
            return;
        }
        self.active_init_repos += 1;
        let runner = self.runner.clone();
        let branch = self.state.settings.git.default_branch.clone();
        let p2 = path.clone();
        self.spawn(
            async move {
                std::fs::create_dir_all(&p2)?;
                if repo::open(&p2).map(|rp| rp.workdir == repo::dunce_canonicalize(&p2)).unwrap_or(false) {
                    return Err(GitError::new(gh_rustop_git::GitErrorKind::InvalidArgument, "This folder is already a Git repository. Add it instead."));
                }
                ops::init(&runner, &p2, &branch).await?;
                let name = p2.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut files = Vec::new();
                let is_absent = |name: &str| matches!(std::fs::symlink_metadata(p2.join(name)), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
                if readme && is_absent("README.md") {
                    std::fs::write(p2.join("README.md"), format!("# {name}\n"))?;
                    files.push("README.md".to_string());
                }
                if let Some(t) = gitignore.as_deref().and_then(crate::templates::gitignore)
                    && is_absent(".gitignore")
                {
                    std::fs::write(p2.join(".gitignore"), t)?;
                    files.push(".gitignore".into());
                }
                if let Some(t) = license.as_deref().and_then(|l| crate::templates::license(l, &chrono::Utc::now().format("%Y").to_string()))
                    && is_absent("LICENSE")
                {
                    std::fs::write(p2.join("LICENSE"), t)?;
                    files.push("LICENSE".into());
                }
                if !files.is_empty() {
                    let paths = repo::open(&p2)?;
                    let req = commit::CommitRequest {
                        files: files.iter().map(|f| commit::FileSelection { path: f.clone(), old_path: None, selection: commit::Selection::All }).collect(),
                        message: "Initial commit".into(),
                        amend: false,
                        co_authors: vec![],
                        expected_symref: None,
                    };
                    commit::create_commit(&runner, &paths, &req).await?;
                }
                Ok(())
            },
            move |e, r: Result<(), GitError>| {
                e.active_init_repos = e.active_init_repos.saturating_sub(1);
                match r {
                    Ok(()) => {
                        e.add_local_repo_then(path, true, move |e, _id| {
                            if let Some(p) = publish {
                                e.publish_repo(p);
                            }
                        });
                    }
                    Err(err) => e.error("Couldn't create the repository", &err),
                }
            },
        );
    }

    pub fn trust_folder(&mut self, path: PathBuf) {
        let runner = self.runner.clone();
        self.spawn(async move { ops::trust_folder(&runner, &path).await }, |e, r| match r {
            Ok(()) => {
                e.state.errors.retain(|x| !matches!(x.fix, Some(ErrorFix::Git(gh_rustop_git::errors::SuggestedFix::TrustFolder, _))));
                if let Some(id) = e.state.selected {
                    e.deselect_repo();
                    e.select_repo(id);
                }
            }
            Err(err) => e.error("Couldn't trust this folder", &err),
        });
    }

    pub fn remove_index_lock(&mut self) {
        let Some(r) = self.repo() else { return };
        let lock = ops::index_lock_path(&r.paths);
        match std::fs::remove_file(&lock) {
            Ok(()) => {
                self.state.errors.retain(|x| !matches!(x.fix, Some(ErrorFix::Git(gh_rustop_git::errors::SuggestedFix::RemoveIndexLock, _))));
                self.toast("Removed index.lock");
                self.refresh_status();
            }
            Err(err) => self.error_text("Couldn't remove index.lock", &err.to_string(), None),
        }
    }

    fn editor_tool(&self) -> Option<launch::Tool> {
        let s = &self.state.settings.integrations;
        if s.editor.as_deref() == Some("custom") {
            return s.editor_command.as_deref().and_then(launch::custom_tool);
        }
        match &s.editor {
            Some(id) => self.state.editors.iter().find(|t| &t.id == id).cloned(),
            None => self.state.editors.first().cloned(),
        }
    }

    pub fn open_in_editor(&mut self, rel: Option<String>) {
        let Some(r) = self.repo() else { return };
        let target = match &rel {
            Some(p) => match url::resolve_inside(&r.paths.workdir, p) {
                Some(t) => t,
                None => return,
            },
            None => r.paths.workdir.clone(),
        };
        match self.editor_tool() {
            Some(tool) => {
                if let Err(e) = launch::open_in_editor(&tool, &target) {
                    self.error_text("Couldn't open the editor", &e.to_string(), None);
                }
            }
            None => self.error_text("No editor found", "Choose an editor in Settings › Integrations.", None),
        }
    }

    pub fn open_in_terminal(&mut self) {
        let Some(r) = self.repo() else { return };
        let dir = r.paths.workdir.clone();
        let s = &self.state.settings.integrations;
        let tool = if s.terminal.as_deref() == Some("custom") {
            s.terminal_command.as_deref().and_then(launch::custom_tool)
        } else {
            match &s.terminal {
                Some(id) => self.state.terminals.iter().find(|t| &t.id == id).cloned(),
                None => self.state.terminals.first().cloned(),
            }
        };
        match tool {
            Some(t) => {
                if let Err(e) = launch::open_terminal(&t, &dir) {
                    self.error_text("Couldn't open the terminal", &e.to_string(), None);
                }
            }
            None => self.error_text("No terminal found", "Choose a terminal in Settings › Integrations.", None),
        }
    }

    pub fn show_in_file_manager(&mut self, rel: Option<String>) {
        let target = match (&rel, self.repo()) {
            // Absolute paths only come from our own data dir (crash reports, backups).
            (Some(p), _) if Path::new(p).is_absolute() && Path::new(p).starts_with(&self.dirs.data) => PathBuf::from(p),
            (Some(p), Some(r)) => match url::resolve_inside(&r.paths.workdir, p) {
                Some(t) => t,
                None => return,
            },
            (None, Some(r)) => r.paths.workdir.clone(),
            _ => return,
        };
        if let Err(e) = launch::show_in_file_manager(&target) {
            self.error_text("Couldn't open the file manager", &e.to_string(), None);
        }
    }

    /// R-119: the folder of the listed repo `id`, not of whichever repo is
    /// selected by the time this runs.
    pub fn show_repo_in_file_manager(&mut self, id: RepoId) {
        let Some(e) = self.state.repo_entry(id) else { return };
        let (path, name) = (e.record.path.clone(), e.record.name.clone());
        if e.missing || !path.is_dir() {
            self.error_text("Couldn't open the file manager", &format!("The folder of \"{name}\" is missing: {}", path.display()), None);
            return;
        }
        if let Err(err) = launch::show_in_file_manager(&path) {
            self.error_text("Couldn't open the file manager", &err.to_string(), None);
        }
    }

    /// The GitHub web URL of the selected repo's origin (or first GitHub remote).
    pub fn github_web_url(&self) -> Option<(String, String)> {
        let r = self.repo()?;
        let mut rs: Vec<&Remote> = r.remotes.iter().collect();
        rs.sort_by_key(|x| if x.name == "origin" { 0 } else { 1 });
        rs.iter().find_map(|x| x.fetch_url.as_deref().and_then(url::owner_repo_of))
    }

    pub fn view_on_github(&mut self) {
        if let Some((o, r)) = self.github_web_url() {
            let mut u = format!("https://github.com/{o}/{r}");
            if let Some(repo) = self.repo() {
                if let Some(h) = &repo.history {
                    if let Some(sel) = h.selected {
                        if self.state.tab == Tab::History {
                            u = format!("{u}/commit/{sel}");
                        }
                    }
                }
            }
            let _ = launch::open_url(&u);
        }
    }

    pub fn load_git_identity(&mut self) {
        let runner = self.runner.clone();
        let wd = self.repo().map(|r| r.paths.workdir.clone());
        let repo_id = self.state.selected;
        self.identity_gen += 1;
        let generation = self.identity_gen;
        self.spawn(
            async move {
                let home = std::env::temp_dir();
                let g = |k: &'static str| {
                    let runner = runner.clone();
                    let home = home.clone();
                    async move { ops::config_get(&runner, &home, Some(ops::ConfigScope::Global), k).await.ok().flatten() }
                };
                let mut id = GitIdentity { global_name: g("user.name").await, global_email: g("user.email").await, ..Default::default() };
                if let Some(wd) = wd {
                    id.repo_name = ops::config_get(&runner, &wd, Some(ops::ConfigScope::Local), "user.name").await.ok().flatten();
                    id.repo_email = ops::config_get(&runner, &wd, Some(ops::ConfigScope::Local), "user.email").await.ok().flatten();
                }
                id
            },
            move |e, id| {
                if e.identity_gen == generation && e.state.selected == repo_id {
                    e.state.identity = Some(id);
                }
            },
        );
    }

    pub fn set_git_identity(&mut self, name: String, email: String, repo: bool) {
        let name = name.trim().to_string();
        let email = email.trim().to_string();
        if name.is_empty() || email.is_empty() || name.contains('\n') || email.contains('\n') {
            self.error_text("Couldn't save your name and email", "Both a name and an email are needed.", None);
            return;
        }
        let done = |e: &mut Engine, repo_id: Option<RepoId>, r: Result<(), GitError>| match r {
            Ok(()) => {
                e.toast("Saved your name and email");
                if repo_id.is_none_or(|id| e.is_current(id)) {
                    e.load_git_identity();
                }
            }
            Err(err) => match repo_id {
                Some(id) => e.repo_error(id, "Couldn't save your name and email", &err),
                None => e.error("Couldn't save your name and email", &err),
            },
        };
        if repo {
            if self.repo().is_none() {
                return;
            }
            self.run_op(
                "Saving identity",
                Default::default(),
                move |ctx| async move {
                    ops::config_set(&ctx.runner, ctx.wd(), ops::ConfigScope::Local, "user.name", &name).await?;
                    ops::config_set(&ctx.runner, ctx.wd(), ops::ConfigScope::Local, "user.email", &email).await
                },
                move |e, repo_id, r| done(e, Some(repo_id), r),
            );
        } else {
            let runner = self.runner.clone();
            let wd = std::env::temp_dir();
            self.enqueue_write(
                QueueKey::GlobalConfig,
                None,
                None,
                async move {
                    ops::config_set(&runner, &wd, ops::ConfigScope::Global, "user.name", &name).await?;
                    ops::config_set(&runner, &wd, ops::ConfigScope::Global, "user.email", &email).await
                },
                move |e, r| done(e, None, r),
            );
        }
    }

    pub fn write_commit_graph(&mut self) {
        self.run_op(
            "Writing commit-graph",
            Default::default(),
            |ctx| async move { ops::write_commit_graph(&ctx.runner, ctx.wd()).await },
            |e, repo_id, r| match r {
                Ok(()) => {
                    e.toast("History will load faster from now on");
                    if e.is_current(repo_id) {
                        e.on_head_changed();
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't write the commit-graph", &err),
            },
        );
    }

    pub fn load_discards(&mut self) {
        let store = self.store.clone();
        self.spawn_blocking(move || store.discards().unwrap_or_default(), |e, d| e.state.recover = Arc::new(d));
    }

    /// Copies backed-up files back into the repo (never over newer edits
    /// without a fresh backup: we back up whatever is there first).
    pub fn restore_discard(&mut self, id: String) {
        let Some(rec) = self.state.recover.iter().find(|d| d.id == id).cloned() else { return };
        let Some(entry) = self.state.repo_entry(rec.repo_id).cloned() else {
            self.error_text("Couldn't restore", "That repository is no longer in the list.", None);
            return;
        };
        let store = self.store.clone();
        let key = self.common_dir_of(rec.repo_id).map(QueueKey::Repo);
        let label = (self.state.selected == Some(rec.repo_id)).then_some("Restoring discarded changes");
        let repo_id = rec.repo_id;
        self.write_blocking(
            key,
            Some(repo_id),
            label,
            move || -> Result<usize, String> {
                let mut n = 0;
                // R-152: both sides are walked without following links, so a
                // folder swapped for a link can't redirect the restore.
                let root = &entry.record.path;
                for f in &rec.files {
                    let unsafe_path = |e: std::io::Error| {
                        if e.kind() == std::io::ErrorKind::InvalidInput {
                            format!("Couldn't safely restore '{f}'. Check its parent folders.")
                        } else {
                            format!("Couldn't restore '{f}': {e}")
                        }
                    };
                    // Whatever is there now is kept next to it first.
                    match url::entry_kind_lexical_inside(root, f).map_err(unsafe_path)? {
                        None => {}
                        Some(url::EntryKind::File | url::EntryKind::Symlink { .. }) => {
                            // Create-new (`O_EXCL`), so a file made under one
                            // of these names meanwhile is never overwritten;
                            // the copy keeps the file's permission bits.
                            let mut suffix = 1;
                            loop {
                                let keep = if suffix == 1 { format!("{f}.before-restore") } else { format!("{f}.before-restore-{suffix}") };
                                match url::copy_entry_lexical_inside_new(root, f, root, &keep) {
                                    Ok(()) => break,
                                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && suffix < 1000 => suffix += 1,
                                    Err(e) => return Err(unsafe_path(e)),
                                }
                            }
                        }
                        Some(_) => return Err(format!("Couldn't restore '{f}': something that isn't a file is in its place. Move it away, then try again.")),
                    }
                    url::copy_entry_lexical_inside(&rec.folder, f, root, f).map_err(|e| {
                        if e.kind() == std::io::ErrorKind::InvalidInput {
                            format!("Couldn't safely read the backup of '{f}', or safely restore it. Check its parent folders.")
                        } else {
                            format!("Couldn't restore '{f}': {e}")
                        }
                    })?;
                    n += 1;
                }
                let _ = store.delete_discard(&rec.id);
                let _ = std::fs::remove_dir_all(&rec.folder);
                Ok(n)
            },
            move |e, r| {
                match r {
                    Ok(n) => e.toast(format!("Restored {n} file(s)")),
                    Err(msg) => e.error_text("Couldn't restore the discarded changes", &msg, None),
                }
                e.load_discards();
                if e.is_current(repo_id) {
                    e.refresh_status();
                }
            },
        );
    }

    pub fn load_backups(&mut self) {
        let Some(r) = self.repo() else { return };
        let id = r.id;
        let store = self.store.clone();
        let runner = self.runner.clone();
        let wd = r.paths.workdir.clone();
        let common_dir = r.paths.common_dir.clone();
        self.backups_gen += 1;
        let generation = self.backups_gen;
        self.spawn_blocking(
            move || {
                let rows = store.backups(id).unwrap_or_default();
                let mut v: Vec<Backup> = rows
                    .into_iter()
                    .filter_map(|(bid, action, refs_json, created)| {
                        Some(Backup { id: bid, action, refs: serde_json::from_str(&refs_json).ok()?, created_at: created })
                    })
                    .collect();
                v.sort_by_key(|d| std::cmp::Reverse(d.created_at));
                // Prune: 30 days or more than 50 per repo (§9.3).
                let prune: HashSet<String> = gh_rustop_git::backup::to_prune(&v, now(), 30 * 86400, 50).into_iter().collect();
                let (pruned, kept): (Vec<Backup>, Vec<Backup>) = v.into_iter().partition(|b| prune.contains(&b.id));
                (kept, pruned)
            },
            move |e, (kept, pruned)| {
                if e.backups_gen != generation {
                    return;
                }
                let Some(r) = e.repo_mut_if(id) else { return };
                r.backups = Arc::new(kept);
                if e.is_current(id) {
                    e.update_undo_moved();
                }
                if pruned.is_empty() {
                    return;
                }
                let store = e.store.clone();
                e.enqueue_write(QueueKey::Repo(common_dir), Some(id), None, async move { prune_backups(&runner, &wd, &store, &pruned).await }, |_, ()| {});
            },
        );
    }
}

/// Deletes pruned backups' refs, then their rows. A row whose refs couldn't
/// be deleted is kept, so the refs aren't orphaned (R-63); the next load
/// retries.
pub(crate) async fn prune_backups(runner: &gh_rustop_git::GitRunner, wd: &Path, store: &gh_rustop_store::Store, pruned: &[Backup]) {
    for b in pruned {
        match gh_rustop_git::backup::delete_refs(runner, wd, b).await {
            Ok(()) => {
                if let Err(err) = store.delete_backup(&b.id) {
                    tracing::warn!(backup = %b.id, error = %err, "couldn't delete a pruned backup's row");
                }
            }
            Err(err) => tracing::warn!(backup = %b.id, error = %err.message, "couldn't delete a pruned backup's refs; keeping it"),
        }
    }
}

fn set_missing(e: &mut Engine, id: RepoId, missing: bool) {
    if e.state.repo_entry(id).map(|r| r.missing) == Some(missing) {
        return;
    }
    let mut v = (*e.state.repos).clone();
    if let Some(x) = v.iter_mut().find(|x| x.record.id == id) {
        x.missing = missing;
    }
    e.state.repos = Arc::new(v);
}

async fn summary_for(runner: &gh_rustop_git::GitRunner, path: &Path) -> Option<RepoSummary> {
    if !path.is_dir() {
        return None;
    }
    let st = gh_rustop_git::status::status(runner, path).await.ok()?;
    Some(RepoSummary {
        branch: st.branch.head.clone().or_else(|| st.branch.oid.as_ref().map(|o| o[..7.min(o.len())].to_string())),
        ahead: st.branch.ahead,
        behind: st.branch.behind,
        changed_files: st.files.len() as u32,
        conflicted: st.has_conflicts(),
        updated_at: now(),
    })
}

async fn name_rev(runner: &gh_rustop_git::GitRunner, wd: &Path, oid: &str) -> Option<String> {
    let out = runner.cmd(wd).args(["name-rev", "--name-only", "--refs=refs/heads/*", "--refs=refs/remotes/*", oid]).run().await.ok()?;
    let s = out.stdout_trimmed();
    if s.is_empty() || s == "undefined" { None } else { Some(s.split('~').next().unwrap_or(&s).to_string()) }
}

/// Finds Git repositories up to 3 levels below `dir` (F1).
fn scan(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if dir.join(".git").exists() {
        out.push(dir.to_path_buf());
        return;
    }
    if depth >= 3 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = e.file_name();
        let n = name.to_string_lossy();
        if n.starts_with('.') || n == "node_modules" || n == "target" {
            continue;
        }
        scan(&e.path(), depth + 1, out);
    }
}

/// A ref name as shown to the user.
/// Crash reports in `dir` not yet marked seen, oldest first (R-114).
fn unseen_crash_reports(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = rd
        .flatten()
        .map(|ent| ent.path())
        .filter(|p| is_crash_report(dir, p) && !p.with_extension("seen").exists())
        .map(|p| (std::fs::metadata(&p).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH), p))
        .collect();
    found.sort();
    found.into_iter().map(|(_, p)| p).collect()
}

/// A `crash-*.txt` file directly in the crash folder (actions carry paths,
/// so nothing else is ever revealed or written next to).
fn is_crash_report(dir: &Path, p: &Path) -> bool {
    p.parent() == Some(dir) && p.extension().is_some_and(|e| e == "txt") && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("crash-"))
}

fn display_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/").or_else(|| name.strip_prefix("refs/remotes/")).or_else(|| name.strip_prefix("refs/tags/")).unwrap_or(name)
}

/// The key a repo folder is marked under while its removal is queued
/// (R-155): canonical when it still exists, as given otherwise.
pub(crate) fn canonical_or_raw(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).map(|c| repo::dunce_canonicalize(&c)).unwrap_or_else(|_| p.to_path_buf())
}

fn still_removing() -> GitError {
    GitError::new(gh_rustop_git::GitErrorKind::InvalidArgument, "This repository is still being removed. Try again in a moment.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gh_rustop_git::backup::BackedUpRef;
    use gh_rustop_store::Store;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn backup(id: &str) -> Backup {
        Backup {
            id: id.into(),
            action: "Test".into(),
            refs: vec![BackedUpRef { name: "refs/heads/main".into(), old: Some("0".repeat(40)), new: None }],
            created_at: 0,
        }
    }

    // R-63: a row whose refs couldn't be deleted stays, so the refs aren't
    // orphaned; refs that are already gone don't block deleting the row.
    // R-114: only unseen `crash-*.txt` reports in the folder are offered.
    #[test]
    fn crash_reports_are_listed_until_seen() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::write(d.join("crash-1.txt"), "a").unwrap();
        std::fs::write(d.join("crash-2.txt"), "b").unwrap();
        std::fs::write(d.join("crash-2.seen"), "").unwrap();
        std::fs::write(d.join("notes.txt"), "c").unwrap();
        assert_eq!(unseen_crash_reports(d), vec![d.join("crash-1.txt")]);
        assert!(!is_crash_report(d, &d.join("sub").join("crash-3.txt")));
        assert!(unseen_crash_reports(&d.join("missing")).is_empty());
    }

    #[tokio::test]
    async fn prune_keeps_row_when_refs_fail() {
        let dir = tempfile::tempdir().unwrap();
        let wd = dir.path().join("repo");
        std::fs::create_dir_all(&wd).unwrap();
        git(&wd, &["init", "-q", "-b", "main"]);
        git(&wd, &["commit", "-q", "--allow-empty", "-m", "x"]);
        let store = Store::open_in_memory().unwrap();
        let id = store.add_repo(&wd, "repo", None, &[]).unwrap();
        let (ok, bad) = (backup("ok"), backup("bad"));
        for b in [&ok, &bad] {
            store.save_backup(id, &b.id, &b.action, &b.refs, 0).unwrap();
        }
        let runner = gh_rustop_git::GitRunner::new("git").with_env("GIT_CONFIG_NOSYSTEM", "1").with_env("GIT_CONFIG_GLOBAL", "/dev/null");
        // `ok`'s refs don't exist: deleting them succeeds and drops the row.
        prune_backups(&runner, &wd, &store, std::slice::from_ref(&ok)).await;
        // `bad` runs where Git can't work: the row must stay.
        prune_backups(&runner, &dir.path().join("missing"), &store, std::slice::from_ref(&bad)).await;
        let left: Vec<String> = store.backups(id).unwrap().into_iter().map(|r| r.0).collect();
        assert_eq!(left, vec!["bad".to_string()]);
    }
}
