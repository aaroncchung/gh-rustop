//! Startup, the repository list, selection and refreshing (F1, §5.6).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gh_rustop_git::conflict::{self, OperationKind};
use gh_rustop_git::errors::GitError;
use gh_rustop_git::refs::{Branch, Head, RefLabels, Remote, Tag};
use gh_rustop_git::status::WorkingStatus;
use gh_rustop_git::{RepoPaths, commit, ops, refs, repo};
use gh_rustop_platform::{launch, url};
use gh_rustop_store::{RepoId, RepoRecord, RepoSummary};

use crate::Action;
use crate::controller::{Engine, Msg, now, other};
use crate::model::*;

impl RepoState {
    pub fn new(id: RepoId, paths: RepoPaths, name: String) -> Self {
        Self {
            id,
            paths,
            name,
            status: Arc::new(WorkingStatus::default()),
            status_loaded: false,
            head: None,
            branches: Arc::new(Vec::new()),
            tags: Arc::new(Vec::new()),
            remotes: Arc::new(Vec::new()),
            stashes: Arc::new(Vec::new()),
            selection: HashMap::new(),
            selected_file: None,
            diff: None,
            history: None,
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
        self.check_git();
        let store = self.store.clone();
        let discarded = self.dirs.discarded();
        self.spawn_blocking(
            move || {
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
                    .map(|r| RepoEntry {
                        missing: !r.path.is_dir(),
                        summary: summaries.get(&r.id).cloned().unwrap_or_default(),
                        record: r,
                    })
                    .collect();
                let editors = launch::detect_editors();
                let terminals = launch::detect_terminals();
                (entries, last, tab, editors, terminals)
            },
            |e, (entries, last, tab, editors, terminals)| {
                // Keep anything added while the list was loading.
                let mut entries = entries;
                for r in e.state.repos.iter() {
                    if !entries.iter().any(|x| x.record.id == r.record.id) {
                        entries.push(r.clone());
                    }
                }
                e.state.repos = Arc::new(entries);
                e.state.editors = Arc::new(editors);
                e.state.terminals = Arc::new(terminals);
                e.state.ready = true;
                if let Some(t) = tab {
                    e.state.tab = t;
                }
                let select = last.filter(|id| e.state.repo_entry(*id).is_some()).or_else(|| e.state.repos.first().map(|r| r.record.id));
                if let (Some(id), None) = (select, e.state.selected) {
                    e.select_repo(id);
                }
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
                let runner = gh_rustop_git::GitRunner::find(configured.as_deref())?;
                let mut r = runner;
                for (k, v) in &env {
                    r = r.with_env(k, v);
                }
                let v = r.version().await.ok();
                Some((r, v))
            },
            |e, found| {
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

    fn check_crash_reports(&mut self) {
        let dir = self.dirs.crashes();
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().map(|e| e == "txt").unwrap_or(false) && !p.with_extension("seen").exists() {
                let t = ent.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                if newest.as_ref().map(|(nt, _)| t > *nt).unwrap_or(true) {
                    newest = Some((t, p));
                }
            }
        }
        if let Some((_, p)) = newest {
            let _ = std::fs::write(p.with_extension("seen"), b"");
            self.notice(
                "gh-rustop closed unexpectedly last time. A crash report was saved; nothing was sent.",
                vec![("Show report".into(), Action::ShowInFileManager(Some(p.to_string_lossy().into_owned())))],
            );
        }
    }

    // ------------------------------------------------------- repo list

    pub fn reload_repo_list(&mut self) {
        let store = self.store.clone();
        let current: HashMap<RepoId, bool> = self.state.repos.iter().map(|r| (r.record.id, r.missing)).collect();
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
            |e, entries| e.state.repos = Arc::new(entries),
        );
    }

    /// Adds a repo (explicit user action only, §9.1) and optionally selects it.
    pub fn add_local_repo(&mut self, path: PathBuf, select: bool) {
        self.add_local_repo_then(path, select, |_, _| {});
    }

    pub fn add_local_repo_then(&mut self, path: PathBuf, select: bool, then: impl FnOnce(&mut Engine, RepoId) + Send + 'static) {
        let store = self.store.clone();
        self.spawn_blocking(
            move || -> Result<RepoRecord, GitError> {
                let paths = repo::discover(&path)?;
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
                Ok(rec) => {
                    let id = rec.id;
                    if !e.state.repos.iter().any(|x| x.record.id == id) {
                        let mut v = (*e.state.repos).clone();
                        v.push(RepoEntry { record: rec, summary: RepoSummary::default(), missing: false });
                        v.sort_by(|a, b| a.record.name.to_lowercase().cmp(&b.record.name.to_lowercase()));
                        e.state.repos = Arc::new(v);
                    }
                    if select {
                        e.select_repo(id);
                    }
                    e.refresh_summary_of(id);
                    then(e, id);
                }
                Err(err) => e.error("Couldn't add this repository", &err),
            },
        );
    }

    /// "Add all repos in folder…": scans up to 3 levels deep (F1).
    pub fn add_repos_in_folder(&mut self, root: PathBuf) {
        let store = self.store.clone();
        self.spawn_blocking(
            move || {
                let mut found = Vec::new();
                scan(&root, 0, &mut found);
                let mut added = 0;
                for p in found {
                    let Ok(paths) = repo::open(&p) else { continue };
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
        if self.state.selected == Some(id) {
            self.deselect_repo();
        }
        let mut v = (*self.state.repos).clone();
        v.retain(|r| r.record.id != id);
        self.state.repos = Arc::new(v);
        let store = self.store.clone();
        self.spawn_blocking(
            move || {
                let _ = store.remove_repo(id);
                if move_to_trash {
                    launch::move_to_trash(&entry.record.path).map_err(|e| e.to_string())
                } else {
                    Ok(())
                }
            },
            |e, r| {
                if let Err(msg) = r {
                    e.error_text("Couldn't move the folder to the Trash", &msg, None);
                }
                let next = e.state.repos.first().map(|r| r.record.id);
                if e.state.selected.is_none() {
                    if let Some(n) = next {
                        e.select_repo(n);
                    }
                }
            },
        );
    }

    fn deselect_repo(&mut self) {
        self.state.repo = None;
        self.state.selected = None;
        self.watcher = None;
        for t in [self.status_task.take(), self.diff_task.take(), self.search_task.take()].into_iter().flatten() {
            t.abort();
        }
    }

    pub fn select_repo(&mut self, id: RepoId) {
        if self.state.selected == Some(id) && self.state.repo.is_some() {
            return;
        }
        let Some(entry) = self.state.repo_entry(id).cloned() else { return };
        self.deselect_repo();
        self.state.selected = Some(id);
        let store = self.store.clone();
        let path = entry.record.path.clone();
        let _ = store.set_ui("selected_repo", &id);
        self.spawn_blocking(
            move || -> Result<(RepoPaths, Option<repo::FormatProblem>), GitError> {
                if !path.is_dir() {
                    return Err(GitError::new(gh_rustop_git::GitErrorKind::NotARepository, format!("{} can't be found. It may have been moved or deleted.", path.display())));
                }
                let paths = repo::open(&path)?;
                commit::cleanup_temp_indexes(&paths.git_dir);
                let _ = store.touch_repo(id);
                let problem = repo::check_format(&paths);
                Ok((paths, problem))
            },
            move |e, r| {
                if e.state.selected != Some(id) {
                    return;
                }
                match r {
                    Ok((paths, problem)) => {
                        set_missing(e, id, false);
                        let mut rs = RepoState::new(id, paths, entry.record.name.clone());
                        rs.is_github = entry.record.remote_keys.iter().any(|k| k.starts_with("github.com/"));
                        rs.format_problem = problem.map(|p| match p {
                            repo::FormatProblem::Reftable => "This repository uses the reftable format, which gh-rustop can't read yet.".to_string(),
                            repo::FormatProblem::UnknownExtension(x) => format!("This repository uses a Git extension gh-rustop doesn't support yet ({x})."),
                        });
                        let read_only = rs.format_problem.is_some();
                        e.state.repo = Some(Box::new(rs));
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
                        let stale = e.state.settings.behaviour.fetch_interval_minutes > 0;
                        if stale {
                            e.fetch(false);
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
            Tab::Changes => {}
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
        if let Some(t) = self.status_task.take() {
            t.abort();
        }
        self.status_task = Some(self.spawn(
            async move {
                let status = gh_rustop_git::status::status(&runner, &paths.workdir).await?;
                let saved: Option<OperationKind> = store.operation(repo_id).ok().flatten();
                let op = conflict::detect_operation(&paths, status.has_conflicts(), saved.as_ref());
                if saved.is_some() && op.is_none() {
                    let _ = store.set_operation::<OperationKind>(repo_id, None);
                }
                let mut scans = Vec::new();
                if op.is_some() {
                    for f in status.files.iter().filter(|f| f.conflict.is_some()) {
                        let res = conflict::scan_conflicted_file(&runner, &paths.workdir, &f.path)
                            .await
                            .unwrap_or(gh_rustop_git::conflict::Resolution::Unresolved);
                        scans.push((f.path.clone(), res, f.conflict.map(|c| c.is_delete_modify()).unwrap_or(false)));
                    }
                }
                let other = match &op {
                    Some(OperationKind::Merge { merge_head }) => name_rev(&runner, &paths.workdir, merge_head).await,
                    Some(OperationKind::Rebase { stopped_at: Some(s), .. }) => {
                        gh_rustop_git::history::commit_info(&paths, s).ok().map(|c| c.summary)
                    }
                    Some(OperationKind::CherryPick { head }) => gh_rustop_git::history::commit_info(&paths, head).ok().map(|c| c.summary),
                    _ => None,
                };
                let head = refs::head(&paths).ok();
                Ok::<_, GitError>((status, op, scans, other, head))
            },
            move |e, r| {
                if !e.is_current(repo_id) {
                    return;
                }
                match r {
                    Ok((status, op, scans, other, head)) => e.apply_status(status, op, scans, other, head),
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

    fn apply_status(
        &mut self,
        status: WorkingStatus,
        op: Option<OperationKind>,
        scans: Vec<(String, gh_rustop_git::conflict::Resolution, bool)>,
        other: Option<String>,
        head: Option<Head>,
    ) {
        let staged_elsewhere = status.has_staged() && op.is_none();
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        let head_changed = head.as_ref().and_then(|h| h.oid()) != r.head.as_ref().and_then(|h| h.oid())
            || head.as_ref().and_then(|h| h.branch()) != r.head.as_ref().and_then(|h| h.branch());
        let branch_changed = head.as_ref().and_then(|h| h.branch()) != r.head.as_ref().and_then(|h| h.branch());
        if head.is_some() {
            r.head = head;
        }
        // Forget selections for files that are gone.
        let present: HashSet<&str> = status.files.iter().map(|f| f.path.as_str()).collect();
        r.selection.retain(|p, _| present.contains(p.as_str()));
        if let Some(sel) = &r.selected_file {
            if !present.contains(sel.as_str()) {
                r.selected_file = None;
                r.diff = None;
            }
        }
        r.status = Arc::new(status);
        r.status_loaded = true;
        // Conflicts.
        r.conflicts = op.map(|op| {
            let prev: HashMap<String, bool> = r
                .conflicts
                .as_ref()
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
                self.notice(
                    "gh-rustop commits what's checked. Changes you staged elsewhere stay staged but aren't included unless they're checked.",
                    vec![],
                );
            }
        }
        // Reload the open diff (selection survives only while unchanged).
        if let Some(p) = selected {
            self.load_diff(p, false);
        }
        if branch_changed {
            self.on_branch_changed();
        }
        if head_changed {
            self.on_head_changed();
        }
        self.update_selected_summary();
        self.update_conflict_watch();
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
        if let Some(r) = self.repo_mut() {
            r.history = None;
        }
        if self.state.tab == Tab::History {
            self.ensure_history();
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
        self.spawn(
            async move {
                let p2 = paths.clone();
                let snap = tokio::task::spawn_blocking(move || -> Result<RefsSnapshot, GitError> {
                    Ok(RefsSnapshot {
                        head: refs::head(&p2).ok(),
                        branches: refs::branches(&p2)?,
                        tags: refs::tags(&p2).unwrap_or_default(),
                        remotes: refs::remotes(&p2).unwrap_or_default(),
                        labels: refs::ref_labels(&p2).unwrap_or_default(),
                    })
                })
                .await
                .map_err(other)??;
                let stashes = ops::stash_list(&runner, &paths.workdir).await.unwrap_or_default();
                Ok::<_, GitError>((snap, stashes))
            },
            move |e, r| {
                if !e.is_current(repo_id) {
                    return;
                }
                match r {
                    Ok((snap, stashes)) => e.apply_refs(snap, stashes),
                    Err(err) => tracing::warn!(error = %err.message, "reading refs failed"),
                }
            },
        );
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
        r.branches = Arc::new(snap.branches);
        r.tags = Arc::new(snap.tags);
        r.remotes = Arc::new(snap.remotes);
        r.stashes = Arc::new(stashes);
        let labels = Arc::new(snap.labels);
        if let Some(h) = r.history.as_mut() {
            h.labels = labels;
        }
        let id = r.id;
        let unpushed_dirty = labels_changed || head_changed;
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
        } else if unpushed_dirty {
            self.refresh_unpushed();
        }
        self.update_selected_summary();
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
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _ = store.save_summary(id, &s);
        });
    }

    fn refresh_summary_of(&mut self, id: RepoId) {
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

    /// After any of our own writes (§5.6).
    pub fn refresh_after_write(&mut self) {
        if let Some(r) = self.repo() {
            let runner = self.runner.clone();
            let wd = r.paths.workdir.clone();
            let tx = self.tx.clone();
            tokio::spawn(async move {
                commit::refresh_index(&runner, &wd).await;
                let _ = tx.send(Msg::Apply(Box::new(|e: &mut Engine| {
                    e.refresh_status();
                    e.refresh_refs();
                })));
            });
        }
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
        let conflict_files: Vec<PathBuf> = r
            .conflicts
            .as_ref()
            .map(|c| c.files.iter().map(|f| r.paths.workdir.join(&f.path)).collect())
            .unwrap_or_default();
        let tx = self.tx.clone();
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        match crate::watch::RepoWatcher::start(&r.paths, &conflict_files, move || {
            use std::sync::atomic::Ordering;
            if pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let p = pending.clone();
            let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                p.store(false, Ordering::Release);
                e.scheduled_refresh();
            })));
        }) {
            Ok(w) => self.watcher = Some(w),
            Err(err) => {
                tracing::warn!(error = %err, "couldn't watch the repository");
                self.watcher = None;
            }
        }
    }

    /// Re-arms the watcher when the set of conflicted files changes.
    fn update_conflict_watch(&mut self) {
        let Some(r) = self.repo() else { return };
        let want: Vec<PathBuf> = r
            .conflicts
            .as_ref()
            .map(|c| c.files.iter().map(|f| r.paths.workdir.join(&f.path)).collect())
            .unwrap_or_default();
        let have = self.watcher.as_ref().map(|w| w.conflict_files.clone());
        if have.is_some() && have.as_ref() != Some(&want) {
            self.start_watching();
        }
    }

    // ---------------------------------------------------------- actions

    pub fn init_repo(&mut self, path: PathBuf, readme: bool, gitignore: Option<String>, license: Option<String>, publish: Option<crate::PublishOptions>) {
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
                if readme && !p2.join("README.md").exists() {
                    std::fs::write(p2.join("README.md"), format!("# {name}\n"))?;
                    files.push("README.md".to_string());
                }
                if let Some(t) = gitignore.as_deref().and_then(crate::templates::gitignore) {
                    std::fs::write(p2.join(".gitignore"), t)?;
                    files.push(".gitignore".into());
                }
                if let Some(t) = license.as_deref().and_then(|l| crate::templates::license(l, &chrono::Utc::now().format("%Y").to_string())) {
                    std::fs::write(p2.join("LICENSE"), t)?;
                    files.push("LICENSE".into());
                }
                if !files.is_empty() {
                    let paths = repo::open(&p2)?;
                    let req = commit::CommitRequest {
                        files: files
                            .iter()
                            .map(|f| commit::FileSelection { path: f.clone(), old_path: None, selection: commit::Selection::All })
                            .collect(),
                        message: "Initial commit".into(),
                        amend: false,
                        co_authors: vec![],
                    };
                    commit::create_commit(&runner, &paths, &req).await?;
                }
                Ok(())
            },
            move |e, r: Result<(), GitError>| match r {
                Ok(()) => {
                    e.add_local_repo_then(path, true, move |e, _id| {
                        if let Some(p) = publish {
                            e.publish_repo(p);
                        }
                    });
                }
                Err(err) => e.error("Couldn't create the repository", &err),
            },
        );
    }

    pub fn trust_folder(&mut self, path: PathBuf) {
        let runner = self.runner.clone();
        self.spawn(async move { ops::trust_folder(&runner, &path).await }, |e, r| match r {
            Ok(()) => {
                e.state.errors.retain(|x| !matches!(x.fix, Some(ErrorFix::Git(gh_rustop_git::errors::SuggestedFix::TrustFolder, _))));
                if let Some(id) = e.state.selected {
                    e.state.repo = None;
                    e.state.selected = None;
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
            |e, id| e.state.identity = Some(id),
        );
    }

    pub fn set_git_identity(&mut self, name: String, email: String, repo: bool) {
        let name = name.trim().to_string();
        let email = email.trim().to_string();
        if name.is_empty() || email.is_empty() || name.contains('\n') || email.contains('\n') {
            self.error_text("Couldn't save your name and email", "Both a name and an email are needed.", None);
            return;
        }
        let runner = self.runner.clone();
        let wd = if repo {
            match self.repo() {
                Some(r) => r.paths.workdir.clone(),
                None => return,
            }
        } else {
            std::env::temp_dir()
        };
        let scope = if repo { ops::ConfigScope::Local } else { ops::ConfigScope::Global };
        self.spawn(
            async move {
                ops::config_set(&runner, &wd, scope, "user.name", &name).await?;
                ops::config_set(&runner, &wd, scope, "user.email", &email).await
            },
            |e, r| match r {
                Ok(()) => {
                    e.toast("Saved your name and email");
                    e.load_git_identity();
                }
                Err(err) => e.error("Couldn't save your name and email", &err),
            },
        );
    }

    pub fn write_commit_graph(&mut self) {
        self.run_op("Writing commit-graph", Default::default(), |ctx| async move { ops::write_commit_graph(&ctx.runner, ctx.wd()).await }, |e, r| match r {
            Ok(()) => {
                e.toast("History will load faster from now on");
                e.on_head_changed();
            }
            Err(err) => e.error("Couldn't write the commit-graph", &err),
        });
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
        self.spawn_blocking(
            move || -> Result<usize, String> {
                let mut n = 0;
                for f in &rec.files {
                    let src = rec.folder.join(f);
                    let Some(dst) = url::resolve_inside(&entry.record.path, f) else { continue };
                    if !src.exists() {
                        continue;
                    }
                    if let Some(p) = dst.parent() {
                        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
                    }
                    if dst.exists() {
                        let keep = dst.with_file_name(format!(
                            "{}.before-restore",
                            dst.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default()
                        ));
                        std::fs::rename(&dst, &keep).map_err(|e| e.to_string())?;
                    }
                    std::fs::copy(&src, &dst).map_err(|e| e.to_string())?;
                    n += 1;
                }
                let _ = store.delete_discard(&rec.id);
                let _ = std::fs::remove_dir_all(&rec.folder);
                Ok(n)
            },
            |e, r| {
                match r {
                    Ok(n) => e.toast(format!("Restored {n} file(s)")),
                    Err(msg) => e.error_text("Couldn't restore the discarded changes", &msg, None),
                }
                e.load_discards();
                e.refresh_status();
            },
        );
    }

    pub fn load_backups(&mut self) {
        let Some(r) = self.repo() else { return };
        let id = r.id;
        let store = self.store.clone();
        let runner = self.runner.clone();
        let wd = r.paths.workdir.clone();
        self.spawn(
            async move {
                let rows = store.backups(id).unwrap_or_default();
                let mut v: Vec<gh_rustop_git::backup::Backup> = rows
                    .into_iter()
                    .filter_map(|(bid, action, refs_json, created)| {
                        Some(gh_rustop_git::backup::Backup { id: bid, action, refs: serde_json::from_str(&refs_json).ok()?, created_at: created })
                    })
                    .collect();
                v.sort_by(|a, b| b.created_at.cmp(&a.created_at));
                // Prune: 30 days or more than 50 per repo (§9.3).
                for pid in gh_rustop_git::backup::to_prune(&v, now(), 30 * 86400, 50) {
                    if let Some(b) = v.iter().find(|b| b.id == pid) {
                        let _ = gh_rustop_git::backup::delete_refs(&runner, &wd, b).await;
                    }
                    let _ = store.delete_backup(&pid);
                }
                v.retain(|b| store.backups(id).map(|rows| rows.iter().any(|r| r.0 == b.id)).unwrap_or(true));
                v
            },
            move |e, v| {
                if let Some(r) = e.repo_mut() {
                    if r.id == id {
                        r.backups = Arc::new(v);
                    }
                }
            },
        );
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
