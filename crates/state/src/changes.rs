//! The Changes tab: diffs, picking lines, discarding and committing (F2).

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

use gh_rustop_git::backup::{self, Backup};
use gh_rustop_git::commit::{self, CommitRequest, FileSelection, PendingSync, RetryOutcome, Selection};
use gh_rustop_git::diff::{self, DiffContent, DiffOptions, DiffText, FileDiff, LineKind};
use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::status::{ChangeKind, FileChange};
use gh_rustop_git::{ops, patch};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_store::db::DiscardRecord;

use crate::Action;
use crate::controller::{Engine, OpCtx, now, other};
use crate::model::*;

pub const DISCARD_BACKUP_LIMIT: u64 = 100 * 1024 * 1024;
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg"];

/// A fingerprint of a diff's changed lines that doesn't depend on context
/// size: equal fingerprints mean the file's changes are the same (F2).
pub fn change_fingerprint(text: &DiffText) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (i, l) in text.lines.iter().enumerate() {
        if matches!(l.kind, LineKind::Add | LineKind::Delete) {
            (l.kind as u8, l.old_no, l.new_no, l.no_newline).hash(&mut h);
            text.line_bytes(i).hash(&mut h);
        }
    }
    h.finish()
}

fn line_key(text: &DiffText, i: usize) -> Option<(u8, u32)> {
    let l = text.lines.get(i)?;
    match l.kind {
        LineKind::Add => Some((1, l.new_no?)),
        LineKind::Delete => Some((2, l.old_no?)),
        _ => None,
    }
}

/// Carries a line selection over to a re-loaded diff with the same changes
/// (for example after expanding context).
pub fn remap_selection(old: &DiffText, sel: &[bool], new: &DiffText) -> Vec<bool> {
    let map: HashMap<(u8, u32), bool> = (0..old.lines.len()).filter_map(|i| line_key(old, i).map(|k| (k, sel.get(i).copied().unwrap_or(false)))).collect();
    (0..new.lines.len()).map(|i| line_key(new, i).and_then(|k| map.get(&k).copied()).unwrap_or(false)).collect()
}

/// Creates the backup refs, runs `f`, then records each ref's new value.
/// The backup is saved even if `f` fails part-way (a rebase that stops on
/// conflicts can still be undone).
pub(crate) async fn with_backup<T, F, Fut>(ctx: &OpCtx, action: &str, refnames: Vec<String>, f: F) -> Result<(T, Backup), GitError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, GitError>>,
{
    let mut b = backup::create(&ctx.runner, ctx.wd(), action, &refnames).await?;
    save_backup(ctx, &b);
    let r = f().await;
    backup::record_new(&ctx.runner, ctx.wd(), &mut b).await?;
    save_backup(ctx, &b);
    r.map(|t| (t, b))
}

pub(crate) fn save_backup(ctx: &OpCtx, b: &Backup) {
    let _ = ctx.store.save_backup(ctx.repo_id, &b.id, &b.action, &b.refs, b.created_at);
}

impl Engine {
    pub fn select_file(&mut self, path: Option<String>) {
        let Some(r) = self.repo_mut() else { return };
        r.selected_file = path.clone();
        if path.is_none() {
            r.diff = None;
            if self.state.tab == Tab::Changes {
                self.begin_diff_read();
            }
        }
        if let Some(p) = path {
            self.load_diff(p, false);
        }
    }

    fn diff_opts(&self, force_large: bool) -> DiffOptions {
        let ctx = self.repo().map(|r| r.diff_context).unwrap_or(3);
        DiffOptions { ignore_whitespace: self.state.settings.diffs.hide_whitespace, context: ctx, force_large }
    }

    pub fn begin_diff_read(&mut self) -> u64 {
        self.diff_gen += 1;
        if let Some(task) = self.diff_task.take() {
            task.abort();
        }
        self.diff_gen
    }

    pub fn begin_history_diff_read(&mut self) -> u64 {
        self.history_diff_gen += 1;
        if let Some(task) = self.history_diff_task.take() {
            task.abort();
        }
        self.history_diff_gen
    }

    pub fn load_diff(&mut self, path: String, force_large: bool) {
        let Some(r) = self.repo() else { return };
        let Some(fc) = r.status.files.iter().find(|f| f.path == path).cloned() else { return };
        let head = r.head.as_ref().and_then(|h| h.oid()).map(String::from);
        let wd = r.paths.workdir.clone();
        let repo_id = r.id;
        let runner = self.runner.clone();
        let mut opts = self.diff_opts(force_large);
        let large_lines = self.state.settings.diffs.large_diff_lines as usize;
        if large_lines == 0 {
            opts.force_large = true;
        }
        let generation = self.begin_diff_read();
        self.diff_task = Some(self.spawn(
            async move {
                let untracked = fc.kind == ChangeKind::Untracked;
                let mut d = diff::working_tree_diff(&runner, &wd, head.as_deref(), &fc.path, fc.old_path.as_deref(), untracked, opts).await?;
                if let DiffContent::Text(t) = &d.content {
                    if !opts.force_large && t.lines.len() > large_lines {
                        d.content = DiffContent::TooLarge { bytes: t.buf.len(), lines: t.lines.len() };
                    }
                }
                let images = load_images(&runner, &wd, head.as_deref(), &fc).await;
                Ok::<_, GitError>((fc, d, images))
            },
            move |e, res| {
                if !e.is_current(repo_id) || e.diff_gen != generation {
                    return;
                }
                match res {
                    Ok((fc, d, images)) => e.apply_diff(fc, d, images),
                    Err(err) => tracing::warn!(error = %err.message, "diff failed"),
                }
            },
        ));
    }

    fn apply_diff(&mut self, fc: FileChange, d: FileDiff, images: Option<ImagePair>) {
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        if r.selected_file.as_deref() != Some(fc.path.as_str()) {
            return;
        }
        let fp = d.text().map(|t| change_fingerprint(t)).unwrap_or(0);
        let index_only = fc.kind == ChangeKind::IndexOnly
            || (matches!(d.content, DiffContent::Empty) && !d.mode_changed() && fc.kind != ChangeKind::Untracked && fc.kind != ChangeKind::Added);
        let diff = Arc::new(d);
        // Keep a line selection only while the file's changes are the same.
        if let Some(FileSel::Lines { text, selected, fingerprint, .. }) = r.selection.get(&fc.path).cloned() {
            if fingerprint != fp {
                r.selection.insert(fc.path.clone(), FileSel::All);
            } else if let Some(nt) = diff.text() {
                let remapped = remap_selection(&text, &selected, nt);
                r.selection.insert(fc.path.clone(), FileSel::Lines { diff: diff.clone(), text: nt.clone(), selected: Arc::new(remapped), fingerprint: fp });
            }
        }
        if index_only {
            r.selection.insert(fc.path.clone(), FileSel::None);
        }
        r.diff = Some(LoadedDiff { path: fc.path.clone(), old_path: fc.old_path.clone(), diff, fingerprint: fp, images: images.map(Arc::new), index_only });
    }

    pub fn load_large_diff(&mut self) {
        if let Some(p) = self.repo().and_then(|r| r.selected_file.clone()) {
            self.load_diff(p, true);
        }
    }

    pub fn expand_context(&mut self, lines: u32) {
        if let Some(r) = self.repo_mut() {
            r.diff_context = (r.diff_context + lines).min(10_000);
        }
        self.load_large_diff_or_normal();
    }

    fn load_large_diff_or_normal(&mut self) {
        if let Some(p) = self.repo().and_then(|r| r.selected_file.clone()) {
            self.load_diff(p, false);
        }
    }

    pub fn set_file_checked(&mut self, path: &str, checked: bool) {
        let Some(r) = self.repo_mut() else { return };
        if r.diff.as_ref().map(|d| d.path == path && d.index_only).unwrap_or(false) {
            return;
        }
        r.selection.insert(path.to_string(), if checked { FileSel::All } else { FileSel::None });
    }

    pub fn set_all_checked(&mut self, checked: bool) {
        let Some(r) = self.repo_mut() else { return };
        let paths: Vec<String> = r.status.files.iter().filter(|f| f.conflict.is_none() && f.kind != ChangeKind::IndexOnly).map(|f| f.path.clone()).collect();
        for p in paths {
            r.selection.insert(p, if checked { FileSel::All } else { FileSel::None });
        }
    }

    pub fn set_lines_selected(&mut self, path: &str, lines: &[usize], on: bool) {
        if self.state.settings.diffs.hide_whitespace {
            self.toast("Turn off \"Hide whitespace changes\" to pick lines");
            return;
        }
        let Some(r) = self.repo_mut() else { return };
        let Some(ld) = r.diff.as_ref().filter(|d| d.path == path) else { return };
        let Some(text) = ld.diff.text().cloned() else { return };
        let n = text.lines.len();
        let mut sel: Vec<bool> = match r.selection.get(path) {
            Some(FileSel::None) => vec![false; n],
            Some(FileSel::Lines { selected, .. }) if selected.len() == n => (**selected).clone(),
            _ => (0..n).map(|i| text.is_change(i)).collect(),
        };
        for &i in lines {
            if i < n && text.is_change(i) {
                sel[i] = on;
            }
        }
        let changes: Vec<usize> = (0..n).filter(|i| text.is_change(*i)).collect();
        let all = changes.iter().all(|i| sel[*i]);
        let none = changes.iter().all(|i| !sel[*i]);
        let fs = if all {
            FileSel::All
        } else if none {
            FileSel::None
        } else {
            FileSel::Lines { diff: ld.diff.clone(), text, selected: Arc::new(sel), fingerprint: ld.fingerprint }
        };
        r.selection.insert(path.to_string(), fs);
    }

    // ------------------------------------------------------------ discard

    pub fn discard_files(&mut self, paths: Vec<String>, backup: bool) {
        let Some(r) = self.repo() else { return };
        let files: Vec<FileChange> = r.status.files.iter().filter(|f| paths.contains(&f.path)).cloned().collect();
        if files.is_empty() {
            return;
        }
        let has_head = r.head.as_ref().map(|h| !h.is_unborn()).unwrap_or(false);
        if backup {
            let bytes: u64 = files.iter().map(|f| std::fs::metadata(r.paths.workdir.join(&f.path)).map(|m| m.len()).unwrap_or(0)).sum();
            if bytes > DISCARD_BACKUP_LIMIT {
                self.set_prompt(Prompt::DiscardWithoutBackup { paths, bytes }, Some(r.id));
                return;
            }
        }
        self.clear_prompt_if(|p| matches!(p, Prompt::DiscardWithoutBackup { paths: pending, .. } if *pending == paths));
        let dest = self.dirs.discarded();
        self.run_op(
            "Discarding changes",
            HelperPermissions::default(),
            move |ctx| async move {
                if backup {
                    backup_files(&ctx, &dest, &files.iter().map(|f| f.path.clone()).collect::<Vec<_>>())?;
                }
                ops::discard_files(&ctx.runner, ctx.wd(), &files, has_head).await
            },
            move |e, repo_id, r| match r {
                Ok(()) => {
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        for p in &paths {
                            rs.selection.remove(p);
                        }
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't discard the changes", &err),
            },
        );
    }

    pub fn discard_lines(&mut self, path: String, lines: Vec<usize>) {
        let Some(r) = self.repo() else { return };
        let Some(ld) = r.diff.as_ref().filter(|d| d.path == path).cloned() else { return };
        let Some(text) = ld.diff.text().cloned() else { return };
        let set: HashSet<usize> = lines.into_iter().collect();
        let Some(patch) = patch::build_reverse_patch(&ld.diff, &text, &|i| set.contains(&i)) else { return };
        let dest = self.dirs.discarded();
        self.run_op(
            "Discarding lines",
            HelperPermissions::default(),
            move |ctx| async move {
                backup_files(&ctx, &dest, std::slice::from_ref(&path))?;
                ops::apply_reverse(&ctx.runner, ctx.wd(), patch).await
            },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't discard those lines", &err);
                }
            },
        );
    }

    pub fn ignore(&mut self, pattern: String) {
        self.run_op(
            "Updating .gitignore",
            HelperPermissions::default(),
            move |ctx| async move { ops::append_gitignore(ctx.wd(), &pattern).map_err(other) },
            |e, _, r| {
                if let Err(err) = r {
                    e.error_text("Couldn't update .gitignore", &err.message, None);
                }
            },
        );
    }

    // ------------------------------------------------------------- commit

    pub fn commit(&mut self, summary: String, description: String, amend: bool, co_authors: Vec<(String, String)>) {
        let Some(r) = self.repo() else { return };
        if summary.trim().is_empty() {
            self.error_text("Couldn't commit", "Write a summary first.", None);
            return;
        }
        if r.conflicts.is_some() {
            self.error_text("Couldn't commit", "Resolve the conflicts first.", None);
            return;
        }
        let mut files = Vec::new();
        for f in r.status.files.iter() {
            if f.conflict.is_some() || f.kind == ChangeKind::IndexOnly {
                continue;
            }
            match r.file_sel(&f.path) {
                FileSel::None => {}
                FileSel::All => files.push(FileSelection { path: f.path.clone(), old_path: f.old_path.clone(), selection: Selection::All }),
                FileSel::Lines { diff, text, selected, .. } => files.push(FileSelection {
                    path: f.path.clone(),
                    old_path: f.old_path.clone(),
                    selection: Selection::Lines { diff: (*diff).clone(), text, selected },
                }),
            }
        }
        if files.is_empty() && !amend {
            self.error_text("Couldn't commit", "Check at least one file to commit.", None);
            return;
        }
        let message = if description.trim().is_empty() { summary.trim().to_string() } else { format!("{}\n\n{}", summary.trim(), description.trim_end()) };
        let branch_ref = r.current_branch().map(|b| format!("refs/heads/{b}")).unwrap_or_else(|| "HEAD".into());
        let req = CommitRequest { files, message, amend, co_authors };
        let branch = r.current_branch().unwrap_or("").to_string();
        let summary2 = summary.trim().to_string();
        self.run_op(
            if amend { "Amending" } else { "Committing" },
            HelperPermissions { askpass: true, ..Default::default() },
            move |ctx| async move {
                if amend {
                    let ((out, _), b) =
                        with_backup(&ctx, "Amend", vec![branch_ref], || async { commit::create_commit(&ctx.runner, &ctx.paths, &req).await.map(|o| (o, ())) })
                            .await?;
                    Ok((out, Some(b)))
                } else {
                    Ok((commit::create_commit(&ctx.runner, &ctx.paths, &req).await?, None))
                }
            },
            move |e, repo_id, r| match r {
                Ok((out, backup)) => {
                    let _ = e.store.save_draft(repo_id, &branch, &gh_rustop_store::Draft::default());
                    let nonce = e.id();
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        for p in &out.committed_paths {
                            rs.selection.remove(p);
                        }
                        rs.draft = (String::new(), String::new());
                        rs.message_restore = Some((String::new(), String::new(), nonce));
                        rs.undo = Some(match &backup {
                            Some(b) => UndoBanner::Rewrite { backup_id: b.id.clone(), label: "Amended the last commit".into() },
                            None => UndoBanner::Commit { summary: summary2.clone() },
                        });
                    }
                    if backup.is_some() && e.is_current(repo_id) {
                        e.load_backups();
                    }
                    if let Some((pending, err)) = out.pending_sync {
                        let _ = e.store.set_pending_sync(repo_id, Some(&pending));
                        if e.is_current(repo_id) {
                            let eid = e.id();
                            e.state.errors.push(ErrorBanner {
                                id: eid,
                                title: "The commit was made, but the staging area couldn't be updated".into(),
                                message: gh_rustop_platform::redact::redact(&err.message),
                                git_output: err.git_output().map(|s| gh_rustop_platform::redact::redact(&s)),
                                fix: Some(ErrorFix::RetrySync),
                            });
                        }
                    }
                    if e.is_current(repo_id) && matches!(out.warning, Some(commit::CommitWarning::ParentMismatch { .. })) {
                        e.notice(
                            "Another tool made a commit while gh-rustop was committing. Your commit may undo its changes.",
                            vec![("Undo commit".into(), Action::UndoLastCommit)],
                        );
                    }
                }
                Err(err) => e.repo_error(repo_id, if amend { "Couldn't amend the commit" } else { "Couldn't commit" }, &err),
            },
        );
    }

    pub fn undo_last_commit(&mut self) {
        self.run_op(
            "Undoing last commit",
            HelperPermissions::default(),
            |ctx| async move { commit::undo_last_commit(&ctx.runner, &ctx.paths).await },
            |e, repo_id, r| match r {
                Ok(out) => {
                    let (s, d) = gh_rustop_git::history::split_message(&out.message);
                    let nonce = e.id();
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        rs.undo = None;
                        rs.message_restore = Some((s, d, nonce));
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't undo the commit", &err),
            },
        );
    }

    /// Undo (or Restore, which proceeds even when refs moved) a backup (§9.3).
    pub fn undo_backup(&mut self, id: String, restore: bool) {
        let Some(r) = self.repo() else { return };
        let Some(b) = r.backups.iter().find(|b| b.id == id).cloned() else {
            self.error_text("Couldn't undo", "That backup no longer exists.", None);
            return;
        };
        let current = r.current_branch().map(|c| format!("refs/heads/{c}"));
        let dirty = r.status.is_dirty();
        self.run_op(
            if restore { "Restoring backup" } else { "Undoing" },
            HelperPermissions::default(),
            move |ctx| async move { undo_backup_op(&ctx, &b, current.as_deref(), restore, dirty).await },
            move |e, repo_id, r| match r {
                Ok(msg) => {
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        rs.undo = None;
                    }
                    e.toast(msg);
                    if e.is_current(repo_id) {
                        e.load_backups();
                        e.on_head_changed();
                    }
                }
                Err(err) => e.repo_error(repo_id, if restore { "Couldn't restore the backup" } else { "Couldn't undo" }, &err),
            },
        );
    }

    pub fn save_draft(&mut self, summary: String, description: String) {
        let Some(r) = self.repo_mut() else { return };
        r.draft = (summary.clone(), description.clone());
        let id = r.id;
        let branch = r.current_branch().unwrap_or("").to_string();
        // Synchronous, so a later clear (after a commit) can't be overtaken (R-100).
        if let Err(err) = self.store.save_draft(id, &branch, &gh_rustop_store::Draft { summary, description }) {
            tracing::warn!(error = %err, "couldn't save the draft");
        }
    }

    pub fn retry_pending_sync(&mut self, user: bool) {
        let Some(r) = self.repo() else { return };
        let id = r.id;
        let Some(pending) = self.store.pending_sync::<PendingSync>(id).ok().flatten() else {
            return;
        };
        self.run_op(
            "Updating the staging area",
            HelperPermissions::default(),
            move |ctx| async move { commit::retry_pending_sync(&ctx.runner, ctx.wd(), &pending).await },
            move |e, repo_id, r| match r {
                Ok(outcome) => {
                    let _ = e.store.set_pending_sync::<PendingSync>(repo_id, None);
                    if e.is_current(repo_id) {
                        e.state.errors.retain(|x| x.fix != Some(ErrorFix::RetrySync));
                    }
                    if outcome == RetryOutcome::Dropped && user {
                        e.toast("The staging area changed since, so it was left as it is");
                    }
                }
                Err(err) => {
                    if user {
                        e.repo_error(repo_id, "Couldn't update the staging area", &err)
                    }
                }
            },
        );
    }

    pub fn stash_all(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(branch) = r.current_branch().map(String::from) else {
            self.error_text("Couldn't stash", "Stashing needs a branch to be checked out.", None);
            return;
        };
        self.run_op(
            "Stashing changes",
            HelperPermissions::default(),
            move |ctx| async move { ops::stash_push(&ctx.runner, ctx.wd(), &ops::stash_marker(&branch)).await },
            |e, repo_id, r| match r {
                Ok(Some(_)) => e.toast("Changes stashed"),
                Ok(None) => e.toast("Nothing to stash"),
                Err(err) => e.repo_error(repo_id, "Couldn't stash the changes", &err),
            },
        );
    }

    pub fn restore_branch_stash(&mut self) {
        if let Some(s) = self.repo().and_then(|r| r.branch_stash().cloned()) {
            self.stash_apply(s.oid, true);
        }
    }

    pub fn discard_branch_stash(&mut self) {
        if let Some(s) = self.repo().and_then(|r| r.branch_stash().cloned()) {
            self.stash_drop(s.oid);
        }
    }

    pub fn load_co_authors(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(head) = r.head.as_ref().and_then(|h| h.oid()).and_then(|o| gh_rustop_git::ObjectId::from_hex(o.as_bytes()).ok()) else { return };
        let paths = r.paths.clone();
        let id = r.id;
        self.co_authors_gen += 1;
        let generation = self.co_authors_gen;
        self.spawn_blocking(
            move || gh_rustop_git::history::recent_authors(&paths, head, 2000).unwrap_or_default(),
            move |e, v| {
                if e.co_authors_gen != generation {
                    return;
                }
                if let Some(r) = e.repo_mut_if(id) {
                    r.co_author_candidates = Arc::new(v);
                }
            },
        );
    }
}

/// Copies files to `<data>/discarded/<repo-id>/<id>/` and records them (§9.3).
fn backup_files(ctx: &OpCtx, root: &Path, files: &[String]) -> Result<(), GitError> {
    let id = backup::new_backup_id(chrono::Utc::now());
    let folder = root.join(ctx.repo_id.to_string()).join(&id);
    let mut saved = Vec::new();
    for f in files {
        let src = ctx.wd().join(f);
        let Ok(meta) = std::fs::symlink_metadata(&src) else { continue };
        if !meta.is_file() {
            continue;
        }
        let dst = folder.join(f);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::copy(&src, &dst)?;
        saved.push(f.clone());
    }
    if !saved.is_empty() {
        ctx.store.save_discard(&DiscardRecord { id, repo_id: ctx.repo_id, folder, files: saved, created_at: now() }).map_err(other)?;
    }
    Ok(())
}

async fn undo_backup_op(ctx: &OpCtx, b: &Backup, current: Option<&str>, restore: bool, dirty: bool) -> Result<String, GitError> {
    // Dropped stashes: put each one back with `git stash store` (§9.3).
    if !b.refs.is_empty() && b.refs.iter().all(|r| r.name == "refs/stash") {
        let listed = ops::stash_list(&ctx.runner, ctx.wd()).await?;
        for r in &b.refs {
            if let Some(old) = &r.old {
                if !listed.iter().any(|s| &s.oid == old) {
                    let msg = ctx.runner.cmd(ctx.wd()).args(["log", "-1", "--format=%s", old]).run().await.map(|o| o.stdout_trimmed()).unwrap_or_default();
                    ops::stash_store(&ctx.runner, ctx.wd(), old, &msg).await?;
                }
            }
        }
        let _ = backup::delete_refs(&ctx.runner, ctx.wd(), b).await;
        let _ = ctx.store.delete_backup(&b.id);
        return Ok("Restored the stash".into());
    }
    let moved = backup::moved_ref(&ctx.runner, ctx.wd(), b).await?;
    if let Some(m) = &moved {
        if !restore {
            return Err(GitError::new(
                GitErrorKind::InvalidArgument,
                format!("{} has changed since, so this can't be undone. You can still restore it from the backups list.", short_ref(m)),
            ));
        }
    }
    // Force-push backups: Restore creates a local branch at the old commit.
    if b.refs.iter().all(|r| r.name.starts_with("refs/remotes/")) {
        let r = &b.refs[0];
        let Some(old) = &r.old else { return Err(GitError::other("Nothing to restore.")) };
        let base = r.name.rsplit('/').next().unwrap_or("restored");
        let name = format!("{base}-before-force-push-{}", &b.id[..15.min(b.id.len())]);
        ops::create_branch(&ctx.runner, ctx.wd(), &name, Some(old), false).await?;
        return Ok(format!("Created branch {name} at the old commit"));
    }
    let names: Vec<String> = b.refs.iter().map(|r| r.name.clone()).collect();
    let action = b.action.clone();
    let label = format!("Undo {}", b.action.to_lowercase());
    let refs = b.refs.clone();
    with_backup(ctx, &label, names, || async {
        let mut others = Vec::new();
        for r in &refs {
            let is_current = Some(r.name.as_str()) == current || r.name == "HEAD";
            if r.name == "refs/stash" {
                if let Some(old) = &r.old {
                    if r.new.as_deref() != Some(old) {
                        ops::stash_store(&ctx.runner, ctx.wd(), old, "Restored by gh-rustop").await?;
                    }
                }
                continue;
            }
            if is_current {
                let Some(old) = &r.old else { continue };
                match action.as_str() {
                    "Amend" => {
                        let new = r.new.clone().unwrap_or_default();
                        let out = ctx.runner.cmd(ctx.wd()).args(["diff", "--name-only", "-z", "--no-renames", old, &new]).run().await?;
                        let paths: Vec<String> =
                            out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
                        ops::reset(&ctx.runner, ctx.wd(), ops::ResetMode::Soft, old).await?;
                        commit::sync_index(&ctx.runner, ctx.wd(), &paths).await?;
                    }
                    "Reset to here" => ops::reset(&ctx.runner, ctx.wd(), ops::ResetMode::Mixed, old).await?,
                    _ => {
                        let _ = dirty; // --keep refuses rather than overwrite uncommitted changes.
                        ops::reset(&ctx.runner, ctx.wd(), ops::ResetMode::Keep, old).await?
                    }
                }
            } else {
                others.push(ops::RefUpdate { name: r.name.clone(), new: r.old.clone(), old: if restore { None } else { r.new.clone() } });
            }
        }
        if !others.is_empty() {
            if restore {
                // Restore proceeds even if refs moved (a new backup was made).
                for u in &mut others {
                    u.old = None;
                }
                let mut cmd = String::new();
                for u in &others {
                    match &u.new {
                        Some(n) => cmd.push_str(&format!("update {} {}\n", u.name, n)),
                        None => cmd.push_str(&format!("delete {}\n", u.name)),
                    }
                }
                ctx.runner.cmd(ctx.wd()).args(["update-ref", "--stdin"]).stdin(cmd.into_bytes()).run().await?;
            } else {
                ops::update_refs(&ctx.runner, ctx.wd(), &others).await?;
            }
        }
        Ok(())
    })
    .await?;
    Ok(if restore { format!("Restored the backup from {}", b.action.to_lowercase()) } else { format!("Undid {}", b.action.to_lowercase()) })
}

fn short_ref(r: &str) -> &str {
    r.strip_prefix("refs/heads/").or_else(|| r.strip_prefix("refs/remotes/")).unwrap_or(r)
}

async fn load_images(runner: &gh_rustop_git::GitRunner, wd: &Path, head: Option<&str>, fc: &FileChange) -> Option<ImagePair> {
    let ext = Path::new(&fc.path).extension()?.to_string_lossy().to_lowercase();
    if !IMAGE_EXTS.contains(&ext.as_str()) {
        return None;
    }
    const MAX: u64 = 20 * 1024 * 1024;
    let after = if fc.kind == ChangeKind::Deleted {
        None
    } else {
        let p = wd.join(&fc.path);
        match std::fs::metadata(&p) {
            Ok(m) if m.len() <= MAX => std::fs::read(&p).ok(),
            _ => None,
        }
    };
    let before = match (head, fc.kind) {
        (Some(h), k) if k != ChangeKind::Added && k != ChangeKind::Untracked => {
            let old = fc.old_path.as_deref().unwrap_or(&fc.path);
            runner.cmd(wd).arg("cat-file").arg("blob").arg(format!("{h}:{old}")).run().await.ok().map(|o| o.stdout).filter(|b| b.len() as u64 <= MAX)
        }
        _ => None,
    };
    Some(ImagePair { before, after, ext })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_survives_context_change() {
        let small = diff::parse_hunks(b"@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n@@ -10,3 +10,3 @@\n x\n-y\n+Y\n z\n");
        let big = diff::parse_hunks(b"@@ -1,12 +1,12 @@\n a\n-b\n+B\n c\n d\n e\n f\n g\n h\n i\n x\n-y\n+Y\n z\n");
        assert_eq!(change_fingerprint(&small), change_fingerprint(&big));
        // Select only the second hunk's lines.
        let sel: Vec<bool> = (0..small.lines.len())
            .map(|i| small.is_change(i) && small.lines[i].old_no.unwrap_or(0) >= 10 || small.lines[i].new_no.unwrap_or(0) >= 10 && small.is_change(i))
            .collect();
        let re = remap_selection(&small, &sel, &big);
        let picked: Vec<String> = (0..big.lines.len()).filter(|i| re[*i]).map(|i| big.line_str(i).into_owned()).collect();
        assert_eq!(picked, vec!["y", "Y"]);
    }
}
