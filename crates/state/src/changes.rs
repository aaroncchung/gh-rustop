//! The Changes tab: diffs, picking lines, discarding and committing (F2).

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gh_rustop_git::backup::{self, Backup};
use gh_rustop_git::commit::{self, CommitRequest, FileSelection, PendingSync, RetryOutcome, Selection};
use gh_rustop_git::conflict::{self, OperationKind};
use gh_rustop_git::diff::{self, DiffContent, DiffOptions, DiffText, FileDiff, LineKind, RawStatus};
use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::status::{ChangeKind, FileChange};
use gh_rustop_git::{ops, patch};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_platform::url;
use gh_rustop_store::db::DiscardRecord;

use crate::Action;
use crate::controller::{Engine, OpCtx, now, other};
use crate::model::*;

pub const DISCARD_BACKUP_LIMIT: u64 = 100 * 1024 * 1024;
/// A pending index sync is retried at most this often on refreshes (R-66),
/// so a lock that never goes away doesn't make every refresh retry it.
const PENDING_SYNC_RETRY_SECS: i64 = 5;
const PENDING_SYNC_RETRY_KEY: &str = "pending_sync_last_retry";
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

const PENDING_BACKUP_KEY: &str = "pending_backup_id";
const REBASE_MESSAGES_KEY: &str = "rebase_messages_dir";

/// The backup of an operation that paused on conflicts, and which kind of
/// operation it was (see [`op_kind_tag`]); its `new` values are recorded
/// only when that same operation finishes (R-26, M6). `fingerprint` is
/// [`conflict::operation_fingerprint`] of the paused operation, so a later
/// operation of the same kind never completes it (R-153). Rows saved before
/// it existed have none and are treated as stale.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingBackup {
    pub id: String,
    pub op_kind: String,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// The prepared-messages folder of a gh-rustop rebase plan, kept while the
/// rebase is paused so Continue/Skip can still supply messages (R-25). It
/// only ever belongs to the rebase whose fingerprint it records (R-153);
/// the fingerprint is filled in once the rebase pauses.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingRebaseMessages {
    pub dir: PathBuf,
    #[serde(default)]
    pub fingerprint: Option<String>,
}

/// A stable name for an operation's kind, for matching a pending backup to
/// the operation that finishes.
pub(crate) fn op_kind_tag(op: &OperationKind) -> &'static str {
    match op {
        OperationKind::Merge { .. } => "merge",
        OperationKind::SquashMerge => "squash-merge",
        OperationKind::Rebase { .. } => "rebase",
        OperationKind::CherryPick { .. } => "cherry-pick",
        OperationKind::Revert { .. } => "revert",
        OperationKind::StashApply { .. } => "stash-apply",
        OperationKind::Unknown => "unknown",
    }
}

pub(crate) fn pending_backup(store: &gh_rustop_store::Store, repo_id: i64) -> Option<PendingBackup> {
    store.answer(repo_id, PENDING_BACKUP_KEY).ok().flatten().and_then(|s| serde_json::from_str(&s).ok())
}

pub(crate) fn set_pending_backup(store: &gh_rustop_store::Store, repo_id: i64, p: Option<&PendingBackup>) {
    let s = p.and_then(|p| serde_json::to_string(p).ok());
    let _ = store.set_answer(repo_id, PENDING_BACKUP_KEY, s.as_deref());
}

pub(crate) fn rebase_messages(store: &gh_rustop_store::Store, repo_id: i64) -> Option<PendingRebaseMessages> {
    store.answer(repo_id, REBASE_MESSAGES_KEY).ok().flatten().and_then(|s| serde_json::from_str::<PendingRebaseMessages>(&s).ok())
}

#[cfg(test)]
pub(crate) fn rebase_messages_dir(store: &gh_rustop_store::Store, repo_id: i64) -> Option<PathBuf> {
    rebase_messages(store, repo_id).map(|p| p.dir)
}

pub(crate) fn set_rebase_messages(store: &gh_rustop_store::Store, repo_id: i64, m: Option<&PendingRebaseMessages>) {
    let s = m.and_then(|m| serde_json::to_string(m).ok());
    let _ = store.set_answer(repo_id, REBASE_MESSAGES_KEY, s.as_deref());
}

/// Records a prepared-messages folder before its rebase starts (no
/// fingerprint yet), or forgets it.
pub(crate) fn set_rebase_messages_dir(store: &gh_rustop_store::Store, repo_id: i64, dir: Option<&Path>) {
    set_rebase_messages(store, repo_id, dir.map(|d| PendingRebaseMessages { dir: d.to_path_buf(), fingerprint: None }).as_ref());
}

/// Removes the recorded prepared-messages folder (only ever one inside the
/// Git dir), the prepared plan folder holding it, and the record. Unlike
/// [`gh_rustop_git::rebase::cleanup_prepared`] this also works while some
/// other rebase is in progress.
pub(crate) fn drop_rebase_messages(ctx: &OpCtx) {
    if let Some(m) = rebase_messages(&ctx.store, ctx.repo_id) {
        if m.dir.starts_with(&ctx.paths.git_dir) {
            let plan_dir = m.dir.ancestors().find(|d| {
                d.parent() == Some(ctx.paths.git_dir.as_path()) && d.file_name().is_some_and(|n| n.to_string_lossy().starts_with("gh-rustop-rebase-"))
            });
            let _ = std::fs::remove_dir_all(plan_dir.unwrap_or(&m.dir));
        }
    }
    let _ = ctx.store.set_answer(ctx.repo_id, REBASE_MESSAGES_KEY, None);
}

/// Whether the paused-operation metadata recorded for `repo_id` belongs to
/// some other operation than `live`, the one in progress now (R-153): a
/// different kind, a different instance (fingerprint), or a record without
/// a fingerprint. Reads the database and a few small files.
pub(crate) fn pending_is_stale(store: &gh_rustop_store::Store, paths: &gh_rustop_git::RepoPaths, repo_id: i64, live: &OperationKind) -> bool {
    let raw_backup = store.answer(repo_id, PENDING_BACKUP_KEY).ok().flatten();
    let raw_messages = store.answer(repo_id, REBASE_MESSAGES_KEY).ok().flatten();
    if raw_backup.is_none() && raw_messages.is_none() {
        return false;
    }
    let fp = conflict::operation_fingerprint(paths, live);
    let matches = |recorded: &Option<String>| fp.is_some() && *recorded == fp;
    let backup_stale = raw_backup.is_some_and(|s| match serde_json::from_str::<PendingBackup>(&s) {
        Ok(p) => p.op_kind != op_kind_tag(live) || !matches(&p.fingerprint),
        Err(_) => true,
    });
    let messages_stale = raw_messages.is_some_and(|s| match serde_json::from_str::<PendingRebaseMessages>(&s) {
        Ok(m) => !matches!(live, OperationKind::Rebase { .. }) || !matches(&m.fingerprint),
        Err(_) => true,
    });
    backup_stale || messages_stale
}

/// Whether there's pending paused-operation metadata to reconcile.
pub(crate) fn has_pending_metadata(store: &gh_rustop_store::Store, repo_id: i64) -> bool {
    store.answer(repo_id, PENDING_BACKUP_KEY).ok().flatten().is_some() || store.answer(repo_id, REBASE_MESSAGES_KEY).ok().flatten().is_some()
}

/// Metadata of a paused operation is recorded, but that operation isn't
/// the one in progress any more: it was finished or aborted outside
/// gh-rustop (e.g. `git rebase --continue` in a terminal), and maybe
/// another one started since (R-153).
///
/// - Nothing in progress: completes the pending backup (or drops it when
///   nothing changed) and removes prepared rebase messages, so they can't
///   be mistaken for a later, unrelated operation's (R-25/R-26).
/// - Another operation in progress: forgets the stale records right away.
///   The stale backup keeps only its `old` values (recording `new` now
///   would describe the other operation), so it can still be restored.
/// - The recorded operation itself is still paused: nothing to do.
pub(crate) async fn reconcile_pending(ctx: &OpCtx) {
    let saved: Option<OperationKind> = ctx.store.operation(ctx.repo_id).ok().flatten();
    if let Some(live) = gh_rustop_git::conflict::detect_operation(&ctx.paths, false, saved.as_ref()) {
        if !pending_is_stale(&ctx.store, &ctx.paths, ctx.repo_id, &live) {
            return;
        }
        let fp = conflict::operation_fingerprint(&ctx.paths, &live);
        let messages_match =
            matches!(live, OperationKind::Rebase { .. }) && rebase_messages(&ctx.store, ctx.repo_id).is_some_and(|m| fp.is_some() && m.fingerprint == fp);
        if !messages_match {
            drop_rebase_messages(ctx);
        }
        let backup_matches = pending_backup(&ctx.store, ctx.repo_id).is_some_and(|p| p.op_kind == op_kind_tag(&live) && fp.is_some() && p.fingerprint == fp);
        if !backup_matches {
            let _ = ctx.store.set_answer(ctx.repo_id, PENDING_BACKUP_KEY, None);
        }
        return;
    }
    gh_rustop_git::rebase::cleanup_prepared(&ctx.paths.git_dir);
    drop_rebase_messages(ctx);
    let Some(pending) = pending_backup(&ctx.store, ctx.repo_id) else {
        let _ = ctx.store.set_answer(ctx.repo_id, PENDING_BACKUP_KEY, None);
        return;
    };
    set_pending_backup(&ctx.store, ctx.repo_id, None);
    let Some(mut b) = load_backup(ctx, &pending.id) else { return };
    if backup::record_new(&ctx.runner, ctx.wd(), &mut b).await.is_ok() {
        if backup::is_noop(&b) {
            drop_backup(ctx, &b).await;
        } else {
            save_backup(ctx, &b);
        }
    }
}

pub(crate) fn load_backup(ctx: &OpCtx, id: &str) -> Option<Backup> {
    ctx.store
        .backups(ctx.repo_id)
        .ok()?
        .into_iter()
        .find(|(bid, ..)| bid == id)
        .and_then(|(id, action, refs_json, created_at)| Some(Backup { id, action, refs: serde_json::from_str(&refs_json).ok()?, created_at }))
}

/// Removes a backup's refs and its row.
pub(crate) async fn drop_backup(ctx: &OpCtx, b: &Backup) {
    let _ = backup::delete_refs(&ctx.runner, ctx.wd(), b).await;
    let _ = ctx.store.delete_backup(&b.id);
}

fn operation_in_progress(ctx: &OpCtx) -> bool {
    gh_rustop_git::conflict::detect_operation(&ctx.paths, false, None).is_some()
}

/// Creates the backup refs, runs `f`, then records each ref's new value.
///
/// - Success: the backup is complete, or dropped (None) when no ref
///   changed, e.g. a rebase that was already up to date (R-26).
/// - `f` paused on conflicts: the backup stays (its `new` is filled in when
///   Continue/Skip finishes the same kind of operation) and is remembered
///   as pending (R-26).
/// - Any other failure: if no ref changed, the backup is dropped so failed
///   operations don't fill the backups list (R-26).
pub(crate) async fn with_backup<T, F, Fut>(ctx: &OpCtx, action: &str, refnames: Vec<String>, f: F) -> Result<(T, Option<Backup>), GitError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, GitError>>,
{
    let was_paused = operation_in_progress(ctx);
    let mut b = backup::create(&ctx.runner, ctx.wd(), action, &refnames).await?;
    save_backup(ctx, &b);
    match f().await {
        Ok(t) => {
            backup::record_new(&ctx.runner, ctx.wd(), &mut b).await?;
            if !was_paused && !operation_in_progress(ctx) {
                // Nothing is paused, so any remembered pending backup is stale.
                set_pending_backup(&ctx.store, ctx.repo_id, None);
            }
            if backup::is_noop(&b) {
                drop_backup(ctx, &b).await;
                return Ok((t, None));
            }
            save_backup(ctx, &b);
            Ok((t, Some(b)))
        }
        Err(e) => {
            let paused = !was_paused && (e.kind == GitErrorKind::MergeConflict || operation_in_progress(ctx));
            if paused {
                let saved: Option<OperationKind> = ctx.store.operation(ctx.repo_id).ok().flatten();
                let op = gh_rustop_git::conflict::detect_operation(&ctx.paths, true, saved.as_ref());
                let kind = op.as_ref().map(op_kind_tag).unwrap_or("unknown");
                let fingerprint = op.as_ref().and_then(|op| mark_paused_operation(ctx, op));
                set_pending_backup(&ctx.store, ctx.repo_id, Some(&PendingBackup { id: b.id.clone(), op_kind: kind.to_string(), fingerprint }));
                return Err(e);
            }
            if backup::record_new(&ctx.runner, ctx.wd(), &mut b).await.is_ok() {
                if backup::is_noop(&b) {
                    drop_backup(ctx, &b).await;
                } else {
                    save_backup(ctx, &b);
                }
            }
            Err(e)
        }
    }
}

/// An app-started operation just paused on conflicts: identifies it
/// (R-153). A rebase is first marked with a fresh token, so even the same
/// rebase aborted and restarted elsewhere gets a different fingerprint, and
/// the prepared messages recorded for it are tied to that fingerprint.
fn mark_paused_operation(ctx: &OpCtx, op: &OperationKind) -> Option<String> {
    if matches!(op, OperationKind::Rebase { .. }) {
        if let Err(err) = conflict::write_rebase_token(&ctx.paths, &conflict::new_operation_token()) {
            tracing::warn!(error = %err, "couldn't mark the paused rebase");
        }
    }
    let fp = conflict::operation_fingerprint(&ctx.paths, op);
    if matches!(op, OperationKind::Rebase { .. }) {
        if let Some(mut m) = rebase_messages(&ctx.store, ctx.repo_id) {
            m.fingerprint = fp.clone();
            set_rebase_messages(&ctx.store, ctx.repo_id, Some(&m));
        }
    }
    fp
}

/// After Continue/Skip/Abort of `finished`: if nothing is in progress any
/// more, removes the prepared rebase messages of a rebase (R-25) and
/// completes the pending backup, but only when it belongs to that very
/// operation: the same kind (a stale rebase backup is never finalized by,
/// say, a stash apply; R-26, M6) and the same instance, `live_fp` being
/// [`conflict::operation_fingerprint`] read before Git continued (R-153).
/// A pending backup of the same kind but another instance is stale: it's
/// forgotten, keeping only its `old` values. Returns the completed backup
/// when the operation finished (not aborted) and changed something, for
/// the Undo banner.
pub(crate) async fn finish_paused_operation(ctx: &OpCtx, finished: &OperationKind, aborted: bool, live_fp: Option<&str>) -> Option<Backup> {
    if operation_in_progress(ctx) {
        return None;
    }
    if matches!(finished, OperationKind::Rebase { .. }) {
        gh_rustop_git::rebase::cleanup_prepared(&ctx.paths.git_dir);
        drop_rebase_messages(ctx);
    }
    let pending = pending_backup(&ctx.store, ctx.repo_id)?;
    if pending.op_kind != op_kind_tag(finished) {
        return None;
    }
    set_pending_backup(&ctx.store, ctx.repo_id, None);
    if live_fp.is_none() || pending.fingerprint.as_deref() != live_fp {
        tracing::info!("a paused operation's backup belongs to an earlier operation; left as it was");
        return None;
    }
    let mut b = load_backup(ctx, &pending.id)?;
    backup::record_new(&ctx.runner, ctx.wd(), &mut b).await.ok()?;
    if backup::is_noop(&b) {
        drop_backup(ctx, &b).await;
        return None;
    }
    save_backup(ctx, &b);
    (!aborted).then_some(b)
}

/// The Undo banner text for a finished operation's backup.
pub(crate) fn rewrite_label(action: &str) -> String {
    match action {
        "Reword" => "Edited the commit message".into(),
        "Squash" => "Squashed the commits".into(),
        "Reorder" => "Moved the commit".into(),
        "Rebase" => "Rebased the branch".into(),
        "Revert" => "Reverted the commit".into(),
        "Cherry-pick" => "Cherry-picked the commits".into(),
        other => format!("Finished: {}", other.to_lowercase()),
    }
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
                // R-21: a staged edit whose worktree went back to HEAD has no
                // worktree diff at all (no raw entry, so no modes). Without
                // -w that's conclusive; with -w a whitespace-only edit looks
                // the same, so ask Git without -w.
                let index_only = fc.kind == ChangeKind::IndexOnly
                    || (fc.staged
                        && matches!(fc.kind, ChangeKind::Modified | ChangeKind::TypeChanged)
                        && matches!(d.content, DiffContent::Empty)
                        && d.old_mode == 0
                        && d.new_mode == 0
                        && match head.as_deref() {
                            Some(h) if opts.ignore_whitespace => diff::worktree_matches_head(&runner, &wd, h, &fc.path).await?,
                            Some(_) => true,
                            None => false,
                        });
                let images = load_images(&runner, &wd, head.as_deref(), &fc).await;
                Ok::<_, GitError>((fc, d, images, index_only, opts.ignore_whitespace))
            },
            move |e, res| {
                if !e.is_current(repo_id) || e.diff_gen != generation {
                    return;
                }
                match res {
                    Ok((fc, d, images, index_only, ignore_whitespace)) => e.apply_diff(fc, d, images, index_only, ignore_whitespace),
                    Err(err) => tracing::warn!(error = %err.message, "diff failed"),
                }
            },
        ));
    }

    fn apply_diff(&mut self, fc: FileChange, d: FileDiff, images: Option<ImagePair>, index_only: bool, ignore_whitespace: bool) {
        let Some(r) = self.state.repo.as_deref_mut() else { return };
        if r.selected_file.as_deref() != Some(fc.path.as_str()) {
            return;
        }
        let fp = d.text().map(|t| change_fingerprint(t)).unwrap_or(0);
        // R-21: index-only per status, or a staged edit whose worktree is
        // back to HEAD (see load_diff). Any other empty diff isn't: a pure
        // rename, a deleted empty file, or a whitespace-only edit with
        // hidden whitespace is still committed as a whole.
        let shown = r.diff.take().filter(|l| l.path == fc.path);
        let diff = match &shown {
            Some(l) if *l.diff == d => l.diff.clone(),
            _ => Arc::new(d),
        };
        let images = images.map(|new| match shown.and_then(|l| l.images) {
            Some(old) if *old == new => old,
            _ => Arc::new(new),
        });
        // Keep a line selection only while the file's changes are the same.
        if let Some(FileSel::Lines { text, selected, fingerprint, .. }) = r.selection.get(&fc.path).cloned() {
            if fingerprint != fp {
                Arc::make_mut(&mut r.selection).insert(fc.path.clone(), FileSel::All);
            } else if let Some(nt) = diff.text() {
                let remapped = remap_selection(&text, &selected, nt);
                Arc::make_mut(&mut r.selection)
                    .insert(fc.path.clone(), FileSel::Lines { diff: diff.clone(), text: nt.clone(), selected: Arc::new(remapped), fingerprint: fp });
            }
        }
        if index_only {
            Arc::make_mut(&mut r.selection).insert(fc.path.clone(), FileSel::None);
        }
        r.diff = Some(LoadedDiff { path: fc.path.clone(), old_path: fc.old_path.clone(), diff, fingerprint: fp, images, index_only, ignore_whitespace });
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
        Arc::make_mut(&mut r.selection).insert(path.to_string(), if checked { FileSel::All } else { FileSel::None });
    }

    pub fn set_all_checked(&mut self, checked: bool) {
        let Some(r) = self.repo_mut() else { return };
        let open_index_only = r.diff.as_ref().filter(|d| d.index_only).map(|d| d.path.clone());
        let paths: Vec<String> = r
            .status
            .files
            .iter()
            .filter(|f| f.conflict.is_none() && f.kind != ChangeKind::IndexOnly && open_index_only.as_deref() != Some(f.path.as_str()))
            .map(|f| f.path.clone())
            .collect();
        for p in paths {
            Arc::make_mut(&mut r.selection).insert(p, if checked { FileSel::All } else { FileSel::None });
        }
    }

    pub fn set_lines_selected(&mut self, path: &str, lines: &[usize], on: bool, fingerprint: u64) {
        if self.state.settings.diffs.hide_whitespace {
            self.toast("Turn off \"Hide whitespace changes\" to pick lines");
            return;
        }
        if self.repo().and_then(|r| r.diff.as_ref()).is_some_and(|d| d.path == path && d.diff.status == RawStatus::TypeChanged) {
            self.toast("This file changed between a file and a link, so it can only be committed as a whole");
            return;
        }
        let Some(r) = self.repo_mut() else { return };
        // R-71: the loaded diff may still be the -w one while it reloads.
        let Some(ld) = r.diff.as_ref().filter(|d| d.path == path && !d.ignore_whitespace) else { return };
        let Some(text) = ld.diff.text().cloned() else { return };
        // R-123: indices belong to the diff on screen; drop if a refresh
        // already replaced it so we never toggle the wrong lines.
        if diff_lines_fingerprint(&text) != fingerprint {
            return;
        }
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
        Arc::make_mut(&mut r.selection).insert(path.to_string(), fs);
    }

    // ------------------------------------------------------------ discard

    pub fn discard_files(&mut self, paths: Vec<String>, backup: bool) {
        let Some(r) = self.repo() else { return };
        let files: Vec<FileChange> = r.status.files.iter().filter(|f| paths.contains(&f.path)).cloned().collect();
        if files.is_empty() {
            return;
        }
        let has_head = r.head.as_ref().map(|h| !h.is_unborn()).unwrap_or(false);
        let worktree_paths = discard_worktree_backup_paths(&files);
        if backup {
            let bytes: u64 = worktree_paths.iter().map(|p| std::fs::symlink_metadata(r.paths.workdir.join(p)).map(|m| m.len()).unwrap_or(0)).sum();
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
                    ops::check_discard_files(ctx.wd(), &files, has_head)?;
                    // Discarding a rename also resets its old path in the index,
                    // so a staged edit there is backed up (skipped if not indexed).
                    let renamed_from = files.iter().filter(|f| f.kind == ChangeKind::Renamed).filter_map(|f| f.old_path.clone());
                    let index_paths: Vec<_> =
                        files.iter().filter(|f| f.staged && f.kind != ChangeKind::Untracked).map(|f| f.path.clone()).chain(renamed_from).collect();
                    backup_files(&ctx, &dest, &worktree_paths, &index_paths).await?;
                }
                ops::discard_files(&ctx.runner, ctx.wd(), &files, has_head).await
            },
            move |e, repo_id, r| match r {
                Ok(()) => {
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        for p in &paths {
                            Arc::make_mut(&mut rs.selection).remove(p);
                        }
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't discard the changes", &err),
            },
        );
    }

    pub fn discard_lines(&mut self, path: String, lines: Vec<usize>, fingerprint: u64) {
        // R-71: a diff with hidden whitespace isn't the working tree's real
        // diff, so a patch built from it may not apply or may undo the wrong
        // bytes. Same rule as picking lines.
        if self.state.settings.diffs.hide_whitespace {
            self.toast("Turn off \"Hide whitespace changes\" to discard lines");
            return;
        }
        let Some(r) = self.repo() else { return };
        // R-71: the loaded diff may still be the -w one while it reloads.
        let Some(ld) = r.diff.as_ref().filter(|d| d.path == path && !d.ignore_whitespace).cloned() else { return };
        if ld.diff.status == RawStatus::TypeChanged {
            self.toast("This file changed between a file and a link, so it can only be discarded as a whole");
            return;
        }
        let Some(text) = ld.diff.text().cloned() else { return };
        // R-44: the indices were picked from the diff on screen when the
        // user asked; a refresh since (an external edit) may have put other
        // lines at those indices.
        if diff_lines_fingerprint(&text) != fingerprint {
            self.toast("The file changed since those lines were picked, so nothing was discarded. Check the lines and try again.");
            return;
        }
        let head = r.head.as_ref().and_then(|h| h.oid()).map(String::from);
        let set: HashSet<usize> = lines.into_iter().collect();
        let Some(patch) = patch::build_reverse_patch(&ld.diff, &text, &|i| set.contains(&i)) else { return };
        let dest = self.dirs.discarded();
        self.run_op(
            "Discarding lines",
            HelperPermissions::default(),
            move |ctx| async move {
                // R-44: HEAD or the file may have changed after the diff was
                // read (e.g. an external commit or queued commit ahead of this
                // write); verify live HEAD and re-diff against it so we never
                // reverse lines that are now committed.
                let live_head = commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?;
                if live_head != head
                    || !commit::diff_still_current(&ctx.runner, ctx.wd(), live_head.as_deref(), &path, ld.old_path.as_deref(), &ld.diff, &text).await?
                {
                    return Err(GitError::new(
                        GitErrorKind::SelectionMismatch,
                        format!("'{path}' changed after its lines were picked, so nothing was discarded. Check the lines and try again."),
                    ));
                }
                backup_files(&ctx, &dest, std::slice::from_ref(&path), &[]).await?;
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
            // R-11: only a rename carries its old path; a copy's source is
            // its own row.
            match r.file_sel(&f.path) {
                FileSel::None => {}
                FileSel::All => files.push(FileSelection::for_change(f, Selection::All)),
                FileSel::Lines { diff, text, selected, .. } => {
                    files.push(FileSelection::for_change(f, Selection::Lines { diff: (*diff).clone(), text, selected }))
                }
            }
        }
        if files.is_empty() && !amend {
            self.error_text("Couldn't commit", "Check at least one file to commit.", None);
            return;
        }
        let message = if description.trim().is_empty() { summary.trim().to_string() } else { format!("{}\n\n{}", summary.trim(), description.trim_end()) };
        // R-160: what the user saw when amending. The queued job checks the
        // live HEAD against it and backs up the ref it actually amends.
        let expected_symref = r.current_branch().map(|b| format!("refs/heads/{b}"));
        let expected_oid = r.head.as_ref().and_then(|h| h.oid()).map(String::from);
        // R-160: an amend also re-checks the branch right before `git commit`.
        let req = CommitRequest { files, message, amend, co_authors, expected_symref: amend.then(|| expected_symref.clone()) };
        let branch = r.current_branch().unwrap_or("").to_string();
        let summary2 = summary.trim().to_string();
        self.run_op(
            if amend { "Amending" } else { "Committing" },
            HelperPermissions { askpass: true, ..Default::default() },
            move |ctx| async move {
                if !amend {
                    return Ok((commit::create_commit(&ctx.runner, &ctx.paths, &req).await?, None));
                }
                let live_symref = commit::head_symref(&ctx.runner, ctx.wd()).await?;
                let live_head = commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?;
                // A commit queued just before (or made by another tool) may have
                // moved the branch forward; the commit the user saw must still be
                // in its history. A switch, reset or rewrite is refused.
                let head_ok = match (&expected_oid, &live_head) {
                    (None, _) => true,
                    (Some(want), Some(live)) if want == live => true,
                    (Some(want), Some(live)) => {
                        ctx.runner.cmd(ctx.wd()).args(["merge-base", "--is-ancestor", want, live]).ok_codes(&[0, 1, 128]).run().await?.exit_code == 0
                    }
                    (Some(_), None) => false,
                };
                if live_symref != expected_symref || !head_ok {
                    return Err(GitError::new(
                        GitErrorKind::HeadMoved,
                        "The branch changed before the amend could start, so nothing was amended. Check the history and try again.",
                    ));
                }
                // The exact ref being amended, read live.
                let branch_ref = live_symref.unwrap_or_else(|| "HEAD".into());
                let ((out, _), mut b) =
                    with_backup(&ctx, "Amend", vec![branch_ref.clone()], || async { commit::create_commit(&ctx.runner, &ctx.paths, &req).await.map(|o| (o, ())) })
                        .await?;
                // R-160: a hook switched to another branch at the same commit
                // during `git commit --amend`, so the amend rewrote that ref,
                // not the one backed up (whose backup was dropped as
                // unchanged). Back up the ref actually rewritten.
                let amended_ref = out.head_ref.clone().unwrap_or_else(|| "HEAD".into());
                if amended_ref != branch_ref {
                    let replaced = match &out.warning {
                        Some(commit::CommitWarning::ParentMismatch { replaced: Some(x), .. }) => Some(x.clone()),
                        _ => out.old_head.clone(),
                    };
                    let nb = backup::create_with_values(
                        &ctx.runner,
                        ctx.wd(),
                        "Amend",
                        vec![backup::BackedUpRef { name: amended_ref.clone(), old: replaced, new: Some(out.new_head.clone()) }],
                    )
                    .await?;
                    save_backup(&ctx, &nb);
                    b = Some(nb);
                }
                // R-161: a post-commit hook (or another tool) moved the branch
                // past the amend. The backup's `new` must be the amend itself,
                // so Undo sees the ref moved and refuses instead of dropping
                // that later commit too.
                if out.head_moved_after_commit.is_some() {
                    if let Some(b) = b.as_mut() {
                        for r in b.refs.iter_mut().filter(|r| r.name == amended_ref) {
                            r.new = Some(out.new_head.clone());
                        }
                        save_backup(&ctx, b);
                    }
                }
                // R-48: another tool committed mid-amend, so the amend replaced
                // its commit rather than the one backed up. Undo must restore
                // the commit that was actually replaced, or not be offered.
                let backup = match &out.warning {
                    Some(commit::CommitWarning::ParentMismatch { replaced: Some(x), .. }) => {
                        let pre_op_old = b.as_ref().and_then(|b| b.refs.first()).and_then(|r| r.old.as_deref());
                        if pre_op_old == Some(x.as_str()) {
                            b
                        } else {
                            let nb = backup::create_with_values(
                                &ctx.runner,
                                ctx.wd(),
                                "Amend",
                                vec![backup::BackedUpRef { name: amended_ref, old: Some(x.clone()), new: Some(out.new_head.clone()) }],
                            )
                            .await?;
                            save_backup(&ctx, &nb);
                            Some(nb)
                        }
                    }
                    Some(commit::CommitWarning::ParentMismatch { replaced: None, .. }) => None,
                    None => b,
                };
                Ok((out, backup))
            },
            move |e, repo_id, r| match r {
                Ok((out, backup)) => {
                    let _ = e.store.save_draft(repo_id, &branch, &gh_rustop_store::Draft::default());
                    let nonce = e.id();
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        for p in &out.committed_paths {
                            Arc::make_mut(&mut rs.selection).remove(p);
                        }
                        rs.draft = (String::new(), String::new());
                        rs.message_restore = Some((String::new(), String::new(), nonce));
                        // R-161: `new_head` is the commit gh-rustop made, even when a
                        // post-commit hook moved HEAD past it; Undo is then
                        // shown as unavailable rather than aimed at the later commit.
                        let moved = out.head_moved_after_commit.is_some();
                        rs.undo = match (&backup, amend) {
                            (Some(b), _) => Some(UndoBanner::Rewrite {
                                backup_id: b.id.clone(),
                                label: "Amended the last commit".into(),
                                moved_ref: moved.then(|| out.head_ref.as_deref().map(short_ref).unwrap_or("HEAD").to_string()),
                            }),
                            // An amend whose replaced commit is unknown: no Undo (R-48).
                            (None, true) => None,
                            (None, false) => Some(UndoBanner::Commit { summary: summary2.clone(), oid: out.new_head.clone(), branch: out.head_ref.clone(), moved }),
                        };
                    }
                    if amend && e.is_current(repo_id) {
                        e.load_backups();
                    }
                    if let Some((pending, err)) = out.pending_sync {
                        let _ = e.store.set_pending_sync(repo_id, Some(&pending));
                        if e.is_current(repo_id) {
                            let eid = e.id();
                            e.push_error(ErrorBanner {
                                id: eid,
                                title: "The commit was made, but the staging area couldn't be updated".into(),
                                message: gh_rustop_platform::redact::redact(&err.message),
                                git_output: err.git_output().map(|s| gh_rustop_platform::redact::redact(&s)),
                                fix: Some(ErrorFix::RetrySync),
                            });
                        }
                    }
                    if e.is_current(repo_id) && matches!(out.warning, Some(commit::CommitWarning::ParentMismatch { .. })) {
                        if !amend {
                            e.notice(
                                "Another tool made a commit while gh-rustop was committing. Your commit may undo its changes.",
                                vec![("Undo commit".into(), Action::UndoLastCommit { expected: out.new_head.clone(), branch: out.head_ref.clone() })],
                            );
                        } else if let Some(b) = &backup {
                            e.notice(
                                "Another tool made a commit while gh-rustop was amending, and the amend replaced it. Undo brings that commit back.",
                                vec![("Undo amend".into(), Action::UndoRewrite(b.id.clone()))],
                            );
                        } else {
                            e.notice(
                                "Another tool made a commit while gh-rustop was amending, and the amend may have replaced it. Check the history before continuing.",
                                vec![],
                            );
                        }
                    }
                }
                Err(err) => e.repo_error(repo_id, if amend { "Couldn't amend the commit" } else { "Couldn't commit" }, &err),
            },
        );
    }

    pub fn undo_last_commit(&mut self, expected: String, branch: Option<String>) {
        self.run_op(
            "Undoing last commit",
            HelperPermissions::default(),
            move |ctx| async move {
                let plan = commit::plan_undo(&ctx.runner, &ctx.paths, &expected, branch.as_deref()).await?;
                // R-60: back up the branch so a first-commit undo (which deletes
                // the ref) can be restored.
                let refname = plan.head_ref.clone().unwrap_or_else(|| "HEAD".into());
                let (out, _) = with_backup(&ctx, "Undo commit", vec![refname], || commit::apply_undo(&ctx.runner, &ctx.paths, &plan)).await?;
                Ok(out)
            },
            |e, repo_id, r| match r {
                Ok(out) => {
                    let (s, d) = gh_rustop_git::history::split_message(&out.message);
                    let nonce = e.id();
                    if let Some(rs) = e.repo_mut_if(repo_id) {
                        rs.undo = None;
                        rs.message_restore = Some((s, d, nonce));
                    }
                    if e.is_current(repo_id) {
                        e.load_backups();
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
        let dirty = r.status.is_dirty();
        self.run_op(
            if restore { "Restoring backup" } else { "Undoing" },
            HelperPermissions::default(),
            move |ctx| async move { undo_backup_op(&ctx, &b, restore, dirty).await },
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

    pub fn save_draft(&mut self, summary: String, description: String, branch: String) {
        let Some(r) = self.repo_mut() else { return };
        if r.current_branch().unwrap_or("") != branch {
            tracing::info!("dropped a draft save for a branch that is no longer checked out");
            return;
        }
        r.draft = (summary.clone(), description.clone());
        let id = r.id;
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
        if !user {
            let _ = self.store.set_answer(id, PENDING_SYNC_RETRY_KEY, Some(&now().to_string()));
        }
        self.run_op(
            "Updating the staging area",
            HelperPermissions::default(),
            {
                let pending = pending.clone();
                move |ctx| async move { commit::retry_pending_sync(&ctx.runner, &ctx.paths, &pending).await }
            },
            move |e, repo_id, r| match r {
                Ok(outcome) => {
                    // R-66: a newer commit's pending sync (and its Retry
                    // banner) recorded meanwhile isn't this one's to clear.
                    if clear_pending_sync_if_same(&e.store, repo_id, &pending) {
                        let _ = e.store.set_answer(repo_id, PENDING_SYNC_RETRY_KEY, None);
                        if e.is_current(repo_id) {
                            e.state.errors.retain(|x| x.fix != Some(ErrorFix::RetrySync));
                        }
                    }
                    // R-66: never drop it silently, retried automatically or not.
                    if outcome == RetryOutcome::Dropped {
                        e.notice(
                            "The staging area wasn't updated after an earlier commit, because it or the branch changed since. It was left as it is; check what's staged before your next commit in another tool.",
                            vec![],
                        );
                    }
                }
                Err(err) => {
                    if user {
                        e.repo_error(repo_id, "Couldn't update the staging area", &err)
                    } else if e.is_current(repo_id) && !e.state.errors.iter().any(|x| x.fix == Some(ErrorFix::RetrySync)) {
                        // R-66: an automatic retry that fails (e.g. after a
                        // restart) shows the same error with Retry, once.
                        let eid = e.id();
                        e.push_error(ErrorBanner {
                            id: eid,
                            title: "A commit was made, but the staging area couldn't be updated".into(),
                            message: gh_rustop_platform::redact::redact(&err.message),
                            git_output: err.git_output().map(|s| gh_rustop_platform::redact::redact(&s)),
                            fix: Some(ErrorFix::RetrySync),
                        });
                    }
                }
            },
        );
    }

    /// Retries a pending index sync after a refresh (§5.5 "retries on every
    /// refresh", R-66), at most every [`PENDING_SYNC_RETRY_SECS`] and never
    /// while a write is queued (the retry's own refresh would loop).
    pub(crate) fn retry_pending_sync_on_refresh(&mut self, repo_id: gh_rustop_store::RepoId) {
        if self.store.pending_sync::<PendingSync>(repo_id).ok().flatten().is_none() {
            return;
        }
        let last: i64 = self.store.answer(repo_id, PENDING_SYNC_RETRY_KEY).ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(0);
        if (now() - last).abs() < PENDING_SYNC_RETRY_SECS {
            return;
        }
        let Some(ctx) = self.op_ctx().filter(|c| c.repo_id == repo_id) else { return };
        if self.has_queued_write(&crate::controller::QueueKey::Repo(ctx.paths.common_dir.clone())) {
            return;
        }
        self.retry_pending_sync(false);
    }

    /// R-12: a line selection on a file whose diff isn't being reloaded was
    /// picked from an older version of it. After a refresh, re-reads those
    /// files' diffs and puts any whose changes differ back to "all lines"
    /// (F2), as for the open file. The commit re-checks too.
    pub(crate) fn revalidate_line_selections(&mut self) {
        let reloads_open = self.state.tab == Tab::Changes;
        let Some(r) = self.repo() else { return };
        let open = if reloads_open { r.selected_file.clone() } else { None };
        let checks: Vec<(FileChange, u64, Arc<Vec<bool>>)> = r
            .status
            .files
            .iter()
            .filter(|f| open.as_deref() != Some(f.path.as_str()))
            .filter_map(|f| match r.selection.get(&f.path) {
                Some(FileSel::Lines { fingerprint, selected, .. }) => Some((f.clone(), *fingerprint, selected.clone())),
                _ => None,
            })
            .collect();
        if checks.is_empty() {
            return;
        }
        let head = r.head.as_ref().and_then(|h| h.oid()).map(String::from);
        let wd = r.paths.workdir.clone();
        let repo_id = r.id;
        let runner = self.runner.clone();
        let generation = self.status_gen;
        let expected_head = head.clone();
        self.spawn(
            async move {
                // Lines are only picked without hidden whitespace (and the
                // fingerprint doesn't depend on the context size).
                let opts = DiffOptions { ignore_whitespace: false, context: 3, force_large: true };
                let mut stale = Vec::new();
                for (fc, fp, selected) in checks {
                    let untracked = fc.kind == ChangeKind::Untracked;
                    let d = diff::working_tree_diff(&runner, &wd, head.as_deref(), &fc.path, fc.old_path.as_deref(), untracked, opts).await;
                    let same = d.ok().and_then(|d| d.text().map(|t| change_fingerprint(t))) == Some(fp);
                    if !same {
                        stale.push((fc.path, selected));
                    }
                }
                stale
            },
            move |e, stale| {
                // A later refresh revalidates again; this result may predate
                // edits it would wrongly judge (R-12).
                if e.status_gen != generation {
                    return;
                }
                let Some(r) = e.repo_mut_if(repo_id) else { return };
                if r.head.as_ref().and_then(|h| h.oid()) != expected_head.as_deref() {
                    return;
                }
                reset_stale_line_selections(Arc::make_mut(&mut r.selection), stale);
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

/// Copies discarded worktree and index contents to the backup folder (§9.3).
/// Clears the stored pending sync if it's still `retried` (R-66). Returns
/// whether it was cleared.
fn clear_pending_sync_if_same(store: &gh_rustop_store::Store, repo_id: gh_rustop_store::RepoId, retried: &PendingSync) -> bool {
    if store.pending_sync::<PendingSync>(repo_id).ok().flatten().as_ref() != Some(retried) {
        return false;
    }
    store.set_pending_sync::<PendingSync>(repo_id, None).is_ok()
}

/// R-12: puts line selections found stale back to all lines, but only the
/// exact selection that was checked: lines picked again meanwhile (even the
/// same ones, after a transient edit) are kept.
fn reset_stale_line_selections(selection: &mut HashMap<String, FileSel>, stale: Vec<(String, Arc<Vec<bool>>)>) {
    for (path, checked) in stale {
        if matches!(selection.get(&path), Some(FileSel::Lines { selected, .. }) if Arc::ptr_eq(selected, &checked)) {
            selection.insert(path, FileSel::All);
        }
    }
}

/// Working-tree paths that `ops::discard_files` will delete or overwrite:
/// every discarded file plus `old_path` of a rename (which `git checkout HEAD`
/// restores over any recreated file at the old name).
fn discard_worktree_backup_paths(files: &[FileChange]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        if seen.insert(f.path.as_str()) {
            out.push(f.path.clone());
        }
        if f.kind == ChangeKind::Renamed
            && let Some(old) = &f.old_path
            && seen.insert(old.as_str())
        {
            out.push(old.clone());
        }
    }
    out
}

pub(crate) async fn backup_files(ctx: &OpCtx, root: &Path, files: &[String], index_paths: &[String]) -> Result<(), GitError> {
    let repo_folder = root.join(ctx.repo_id.to_string());
    let id = backup::new_backup_id(chrono::Utc::now());
    let folder = repo_folder.join(&id);
    std::fs::create_dir_all(&repo_folder)?;
    std::fs::create_dir(&folder)?;
    let result = async {
        let saved = save_discard_files(ctx, &folder, files, index_paths).await?;
        if !saved.is_empty() {
            ctx.store.save_discard(&DiscardRecord { id, repo_id: ctx.repo_id, folder: folder.clone(), files: saved, created_at: now() }).map_err(other)?;
            return Ok(true);
        }
        Ok(false)
    }
    .await;
    if !matches!(result, Ok(true)) {
        let _ = std::fs::remove_dir_all(&folder);
    }
    result.map(|_| ())
}

async fn save_discard_files(ctx: &OpCtx, folder: &Path, files: &[String], index_paths: &[String]) -> Result<Vec<String>, GitError> {
    let mut saved = Vec::new();
    let mut worktree_copies = HashMap::new();
    // R-152: every step walks the path without following links, on both
    // sides, so a parent folder swapped for a link can't redirect the copy.
    let unsafe_path = |f: &str| GitError::new(GitErrorKind::InvalidArgument, format!("Couldn't safely back up '{f}'. Check its parent folders."));
    for f in files {
        if url::validate_local_relpath(f).is_none() {
            return Err(unsafe_path(f));
        }
        let is_link = match url::entry_kind_lexical_inside(ctx.wd(), f) {
            Ok(Some(url::EntryKind::File)) => false,
            Ok(Some(url::EntryKind::Symlink { .. })) => true,
            Ok(Some(_) | None) => continue,
            // A parent that's a file or link: nothing is at this path inside
            // the worktree. That parent either blocks the discard (checked
            // before) or is discarded itself and backed up as its own entry.
            Err(err) if err.kind() == ErrorKind::InvalidInput => continue,
            Err(err) => return Err(err.into()),
        };
        url::copy_entry_lexical_inside(ctx.wd(), f, folder, f).map_err(|err| match err.kind() {
            ErrorKind::InvalidInput => unsafe_path(f),
            _ => GitError::from(err),
        })?;
        worktree_copies.insert(f.as_str(), is_link);
        saved.push(f.clone());
    }
    if index_paths.is_empty() {
        return Ok(saved);
    }

    // ls-files does not accept stdin pathspecs. Filter its NUL-delimited
    // output to match the selected paths exactly.
    let selected: HashSet<&str> = index_paths.iter().map(String::as_str).collect();
    let index = ctx.runner.cmd(ctx.wd()).args(["ls-files", "-s", "-z"]).run().await?;
    for entry in index.stdout.split(|b| *b == 0) {
        let Ok(entry) = std::str::from_utf8(entry) else { continue };
        let Some((header, path)) = entry.split_once('\t') else { continue };
        if !selected.contains(path) {
            continue;
        }
        let mut fields = header.split_ascii_whitespace();
        let (Some(mode), Some(oid), Some("0")) = (fields.next(), fields.next(), fields.next()) else { continue };
        if mode == "160000" {
            continue; // A gitlink stores a commit, so it has no file blob.
        }
        let blob = ctx.runner.cmd(ctx.wd()).args(["cat-file", "blob", oid]).run().await?.stdout;
        let name = match worktree_copies.get(path) {
            None => path.to_string(),
            Some(false) if read_lexical_inside(folder, path)? == blob => continue,
            Some(_) => format!("{path}.staged"),
        };
        saved.push(write_discard_blob(folder, &name, &blob)?);
    }
    Ok(saved)
}

/// Reads a file inside `root` without following links (R-152).
fn read_lexical_inside(root: &Path, rel: &str) -> Result<Vec<u8>, GitError> {
    let mut buf = Vec::new();
    url::open_file_lexical_inside(root, rel)?.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Writes a staged blob into the backup folder under `name`, or the first
/// free `name.<n>` (a worktree file or link may already have the .staged
/// suffix). The folder is gh-rustop's own; the write still never follows a
/// link (R-152).
fn write_discard_blob(folder: &Path, name: &str, blob: &[u8]) -> Result<String, GitError> {
    let mut candidate = name.to_string();
    let mut suffix = 1;
    loop {
        match url::entry_kind_lexical_inside(folder, &candidate) {
            Ok(None) => {
                url::write_file_lexical_inside(folder, &candidate, blob, false)
                    .map_err(|err| GitError::other(format!("Couldn't safely back up '{name}': {err}")))?;
                return Ok(candidate);
            }
            Ok(Some(_)) => {
                candidate = format!("{name}.{suffix}");
                suffix += 1;
            }
            Err(err) => return Err(GitError::other(format!("Couldn't safely back up '{name}': {err}"))),
        }
    }
}

async fn undo_backup_op(ctx: &OpCtx, b: &Backup, restore: bool, dirty: bool) -> Result<String, GitError> {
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
        let why = if b.action == "Delete branch" { "restored" } else { "before-force-push" };
        let name = format!("{base}-{why}-{}", &b.id[..15.min(b.id.len())]);
        ops::create_branch(&ctx.runner, ctx.wd(), &name, Some(old), false).await?;
        return Ok(format!("Created branch {name} at the old commit"));
    }
    // The live branch, read inside the queued op: a cached value could be
    // stale and make a checked-out branch move without its index/tree.
    let current = commit::head_symref(&ctx.runner, ctx.wd()).await?;
    let current = current.as_deref();
    // R-60: a backup of a detached HEAD must never move the branch HEAD is
    // on now.
    if let Some(branch) = current {
        if b.refs.iter().any(|r| r.name == "HEAD") {
            return Err(GitError::new(
                GitErrorKind::InvalidArgument,
                format!(
                    "This backup is of a detached HEAD, but HEAD is now on {}. Check out a commit (detached HEAD) first, then try again.",
                    short_ref(branch)
                ),
            ));
        }
    }
    // R-15: never move a branch another worktree has checked out; its index
    // and files would silently stop matching.
    let here = std::fs::canonicalize(ctx.wd()).unwrap_or_else(|_| ctx.wd().to_path_buf());
    for (wt, branch) in ops::worktree_branches(&ctx.runner, ctx.wd()).await? {
        if std::fs::canonicalize(&wt).unwrap_or_else(|_| wt.clone()) == here {
            continue;
        }
        if b.refs.iter().any(|r| r.name == branch) {
            return Err(GitError::new(
                GitErrorKind::InvalidArgument,
                format!("{} is checked out in another worktree ({}). Switch that worktree to another branch first.", short_ref(&branch), wt.display()),
            ));
        }
    }
    // R-146: these restores re-sync index entries, which would clear the
    // conflict stages of an operation in progress.
    if matches!(b.action.as_str(), "Amend" | "Undo commit") {
        let unmerged = !ctx.runner.cmd(ctx.wd()).args(["ls-files", "-u", "-z"]).run().await?.stdout.is_empty();
        if conflict::detect_operation(&ctx.paths, unmerged, None).is_some() {
            return Err(GitError::new(GitErrorKind::InvalidArgument, "Finish or abort the operation in progress before restoring this backup."));
        }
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
                    // A3: undoing a first commit left the branch unborn, and
                    // `reset --keep` can't run without a HEAD. Recreate the
                    // ref (only if it's still absent), then match the index
                    // for the restored commit's paths only, so unrelated
                    // staged files stay staged. R-146: a path staged since
                    // (in the index, unlike after the undo) keeps that
                    // staged content too.
                    "Undo commit" if commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?.is_none() => {
                        let out = ctx.runner.cmd(ctx.wd()).args(["ls-tree", "-r", "-z", "--name-only", "--full-tree", old]).run().await?;
                        let paths: Vec<String> =
                            out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
                        // R-144: all or nothing. A held index lock fails
                        // before the ref moves; a failed sync moves it back.
                        ensure_index_unlocked(ctx)?;
                        ctx.runner.cmd(ctx.wd()).args(["update-ref", "-m", "gh-rustop: restore commit", &r.name, old, ""]).run().await?;
                        if let Err(e) = commit::sync_index_matching(&ctx.runner, ctx.wd(), None, Some("HEAD"), &paths).await {
                            let back = ctx.runner.cmd(ctx.wd()).args(["update-ref", "-m", "gh-rustop: restore failed", "-d", &r.name, old]).run().await;
                            return Err(rolled_back(e, back, &r.name, None));
                        }
                    }
                    // The undone changes are still in the working tree, so
                    // `reset --keep` would refuse; move the ref back and
                    // re-sync just those paths, as for Amend.
                    // R-27: diff against the live HEAD, not the recorded
                    // `new`, so paths from commits made since are re-synced
                    // too (and a missing `new` can't break it).
                    // R-146: only paths whose index entry still matches that
                    // HEAD are re-synced; content staged independently (in
                    // neither commit nor the working tree) stays staged.
                    "Amend" | "Undo commit" => {
                        let live_head = commit::rev_parse_opt(&ctx.runner, ctx.wd(), "HEAD").await?;
                        let Some(live) = live_head.as_deref() else {
                            return Err(GitError::new(GitErrorKind::HeadMoved, "HEAD has no commit any more, so this backup can't be restored here."));
                        };
                        let out = ctx
                            .runner
                            .cmd(ctx.wd())
                            .args(["diff", "--name-only", "-z", "--no-renames", "--ignore-submodules=none", old, live, "--"])
                            .run()
                            .await?;
                        let paths: Vec<String> =
                            out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
                        ensure_index_unlocked(ctx)?;
                        ops::reset(&ctx.runner, ctx.wd(), ops::ResetMode::Soft, old).await?;
                        if let Err(e) = commit::sync_index_matching(&ctx.runner, ctx.wd(), live_head.as_deref(), Some("HEAD"), &paths).await {
                            let mut cmd = ctx.runner.cmd(ctx.wd()).args(["update-ref", "-m", "gh-rustop: restore failed"]);
                            if r.name == "HEAD" {
                                cmd = cmd.arg("--no-deref");
                            }
                            let back = cmd.arg(&r.name).arg(live).arg(old).run().await;
                            return Err(rolled_back(e, back, &r.name, Some(live)));
                        }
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

/// Fails while another process holds the index lock, before a restore moves
/// anything (R-144).
fn ensure_index_unlocked(ctx: &OpCtx) -> Result<(), GitError> {
    if ctx.paths.git_dir.join("index.lock").exists() {
        return Err(GitError::new(GitErrorKind::IndexLocked, gh_rustop_git::errors::friendly_message(GitErrorKind::IndexLocked)));
    }
    Ok(())
}

/// The error of an index sync that failed after a restore moved `refname`,
/// saying so if moving it back (compare-and-swap) failed too.
fn rolled_back(e: GitError, back: Result<gh_rustop_git::runner::GitOutput, GitError>, refname: &str, was: Option<&str>) -> GitError {
    match back {
        Ok(_) => e,
        Err(re) => {
            tracing::warn!(error = %re.message, "couldn't move the ref back after a failed restore");
            let was = match was {
                Some(w) => format!("its previous commit is {w}"),
                None => "it didn't exist before".to_string(),
            };
            GitError::new(e.kind, format!("{} {} was moved but couldn't be put back; {was}.", e.message, short_ref(refname)))
        }
    }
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

    #[test]
    fn stale_revalidation_keeps_lines_picked_again() {
        // R-12: a late "stale" result for an older selection mustn't reset
        // lines picked again since, even the very same lines.
        let text = Arc::new(diff::parse_hunks(b"@@ -1,2 +1,2 @@\n-a\n+A\n-b\n+B\n"));
        let fd = Arc::new(FileDiff {
            old_path: "f".into(),
            new_path: "f".into(),
            status: RawStatus::Modified,
            old_mode: 0o100644,
            new_mode: 0o100644,
            content: DiffContent::Text(text.clone()),
        });
        let fp = change_fingerprint(&text);
        let lines = |sel: &Arc<Vec<bool>>| FileSel::Lines { diff: fd.clone(), text: text.clone(), selected: sel.clone(), fingerprint: fp };
        let checked = Arc::new(vec![false, true, true, false, false]);
        let picked_again = Arc::new((*checked).clone());
        let mut selection: HashMap<String, FileSel> = HashMap::new();
        selection.insert("f".into(), lines(&picked_again));
        selection.insert("g".into(), lines(&checked));
        reset_stale_line_selections(&mut selection, vec![("f".into(), checked.clone()), ("g".into(), checked.clone())]);
        assert!(matches!(selection.get("f"), Some(FileSel::Lines { selected, .. }) if Arc::ptr_eq(selected, &picked_again)));
        assert!(matches!(selection.get("g"), Some(FileSel::All)));
        // Unchecked meanwhile: left alone.
        selection.insert("f".into(), FileSel::None);
        reset_stale_line_selections(&mut selection, vec![("f".into(), picked_again)]);
        assert!(matches!(selection.get("f"), Some(FileSel::None)));
    }

    #[test]
    fn retried_pending_sync_only_clears_itself() {
        // R-66: a stale retry mustn't wipe a newer commit's pending sync.
        let store = gh_rustop_store::Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let repo_id = store.add_repo(dir.path(), "repo", None, &[]).unwrap();
        let older = PendingSync { paths: vec!["a".into()], new_head: "1".repeat(40), index_entries: None };
        let newer = PendingSync { paths: vec!["b".into()], new_head: "2".repeat(40), index_entries: None };
        store.set_pending_sync(repo_id, Some(&newer)).unwrap();
        assert!(!clear_pending_sync_if_same(&store, repo_id, &older));
        assert_eq!(store.pending_sync::<PendingSync>(repo_id).unwrap(), Some(newer.clone()));
        assert!(clear_pending_sync_if_same(&store, repo_id, &newer));
        assert_eq!(store.pending_sync::<PendingSync>(repo_id).unwrap(), None);
        assert!(!clear_pending_sync_if_same(&store, repo_id, &newer));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn test_ctx(wd: &Path) -> OpCtx {
        git(wd, &["init", "-q", "-b", "main"]);
        std::fs::write(wd.join("a.txt"), "a\n").unwrap();
        git(wd, &["add", "-A"]);
        git(wd, &["commit", "-q", "-m", "first"]);
        let store = Arc::new(gh_rustop_store::Store::open_in_memory().unwrap());
        let repo_id = store.add_repo(wd, "repo", None, &[]).unwrap();
        let runner = gh_rustop_git::GitRunner::new("git")
            .with_env("GIT_CONFIG_NOSYSTEM", "1")
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_AUTHOR_NAME", "T")
            .with_env("GIT_AUTHOR_EMAIL", "t@example.com")
            .with_env("GIT_COMMITTER_NAME", "T")
            .with_env("GIT_COMMITTER_EMAIL", "t@example.com");
        let paths = gh_rustop_git::repo::open(wd).unwrap();
        OpCtx { runner, paths, store, repo_id, exe: PathBuf::from("gh-rustop") }
    }

    fn rebase_op() -> OperationKind {
        OperationKind::Rebase { step: None, total: None, onto: None, head_name: None, stopped_at: None }
    }

    // M6 / R-26: finishing one kind of operation never finalizes another
    // kind's pending backup, nor removes a rebase's prepared messages.
    #[tokio::test]
    async fn pending_backup_only_finalized_by_its_own_operation() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let b = backup::create(&ctx.runner, ctx.wd(), "Rebase", &["refs/heads/main".to_string()]).await.unwrap();
        save_backup(&ctx, &b);
        set_pending_backup(&ctx.store, ctx.repo_id, Some(&PendingBackup { id: b.id.clone(), op_kind: "rebase".into(), fingerprint: Some("fp-1".into()) }));
        let msgs = ctx.paths.git_dir.join("gh-rustop-rebase-test");
        std::fs::create_dir_all(&msgs).unwrap();
        set_rebase_messages_dir(&ctx.store, ctx.repo_id, Some(&msgs));
        std::fs::write(tmp.path().join("a.txt"), "b\n").unwrap();
        git(tmp.path(), &["commit", "-q", "-am", "second"]);

        let stash = OperationKind::StashApply { stash_oid: "0".repeat(40), pop: false };
        assert!(finish_paused_operation(&ctx, &stash, false, Some("fp-1")).await.is_none());
        assert_eq!(pending_backup(&ctx.store, ctx.repo_id).map(|p| p.id), Some(b.id.clone()), "a stash apply must not take the rebase's backup");
        assert_eq!(load_backup(&ctx, &b.id).unwrap().refs[0].new, None);
        assert_eq!(rebase_messages_dir(&ctx.store, ctx.repo_id).as_deref(), Some(msgs.as_path()));
        assert!(msgs.is_dir());
        assert!(finish_paused_operation(&ctx, &OperationKind::SquashMerge, false, Some("fp-1")).await.is_none());
        assert!(pending_backup(&ctx.store, ctx.repo_id).is_some());

        let done = finish_paused_operation(&ctx, &rebase_op(), false, Some("fp-1")).await.expect("the rebase's backup is completed");
        assert_eq!(done.id, b.id);
        assert_eq!(done.refs[0].new.as_deref(), Some(git(tmp.path(), &["rev-parse", "HEAD"]).as_str()));
        assert!(pending_backup(&ctx.store, ctx.repo_id).is_none());
        assert!(rebase_messages_dir(&ctx.store, ctx.repo_id).is_none());
        assert!(!msgs.exists());
    }

    // R-25/R-26: an operation finished outside gh-rustop leaves metadata that
    // reconciliation clears (dropping a do-nothing backup).
    #[tokio::test]
    async fn reconcile_clears_externally_finished_operation() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let b = backup::create(&ctx.runner, ctx.wd(), "Cherry-pick", &["refs/heads/main".to_string()]).await.unwrap();
        save_backup(&ctx, &b);
        set_pending_backup(&ctx.store, ctx.repo_id, Some(&PendingBackup { id: b.id.clone(), op_kind: "cherry-pick".into(), fingerprint: None }));
        let msgs = ctx.paths.git_dir.join("gh-rustop-rebase-stale");
        std::fs::create_dir_all(&msgs).unwrap();
        set_rebase_messages_dir(&ctx.store, ctx.repo_id, Some(&msgs));
        assert!(has_pending_metadata(&ctx.store, ctx.repo_id));
        reconcile_pending(&ctx).await;
        assert!(!has_pending_metadata(&ctx.store, ctx.repo_id));
        assert!(load_backup(&ctx, &b.id).is_none(), "the aborted operation's no-op backup is dropped");
        assert!(!msgs.exists());
        assert_eq!(git(tmp.path(), &["for-each-ref", backup::BACKUP_PREFIX]), "");
        // Legacy (pre-JSON) values are cleared too.
        ctx.store.set_answer(ctx.repo_id, PENDING_BACKUP_KEY, Some("20260101T000000Z-abcd")).unwrap();
        assert!(has_pending_metadata(&ctx.store, ctx.repo_id));
        reconcile_pending(&ctx).await;
        assert!(!has_pending_metadata(&ctx.store, ctx.repo_id));
    }

    // R-153: a pending backup of the same kind but another instance (a rebase
    // aborted outside gh-rustop, then another one started) is never completed
    // with the later rebase's result; it's forgotten, keeping its old values.
    #[tokio::test]
    async fn pending_backup_of_another_instance_is_not_finalized() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let b = backup::create(&ctx.runner, ctx.wd(), "Rebase", &["refs/heads/main".to_string()]).await.unwrap();
        save_backup(&ctx, &b);
        set_pending_backup(&ctx.store, ctx.repo_id, Some(&PendingBackup { id: b.id.clone(), op_kind: "rebase".into(), fingerprint: Some("first".into()) }));
        std::fs::write(tmp.path().join("a.txt"), "b\n").unwrap();
        git(tmp.path(), &["commit", "-q", "-am", "second"]);
        assert!(finish_paused_operation(&ctx, &rebase_op(), false, Some("second")).await.is_none());
        assert!(pending_backup(&ctx.store, ctx.repo_id).is_none(), "the stale record is forgotten");
        let kept = load_backup(&ctx, &b.id).expect("the stale backup stays restorable");
        assert_eq!(kept.refs[0].new, None, "the later rebase's result is never recorded on it");
        // Legacy rows without a fingerprint never match either.
        set_pending_backup(&ctx.store, ctx.repo_id, Some(&PendingBackup { id: b.id.clone(), op_kind: "rebase".into(), fingerprint: None }));
        assert!(finish_paused_operation(&ctx, &rebase_op(), false, Some("second")).await.is_none());
        assert_eq!(load_backup(&ctx, &b.id).unwrap().refs[0].new, None);
    }

    // R-153: old database rows (no fingerprint field) still parse.
    #[test]
    fn pending_records_without_fingerprint_parse() {
        let p: PendingBackup = serde_json::from_str(r#"{"id":"x","op_kind":"rebase"}"#).unwrap();
        assert_eq!(p.fingerprint, None);
        let m: PendingRebaseMessages = serde_json::from_str(r#"{"dir":"/tmp/x"}"#).unwrap();
        assert_eq!(m.fingerprint, None);
    }

    // R-26: an operation that changed nothing leaves no backup and no Undo.
    #[tokio::test]
    async fn successful_noop_drops_its_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(tmp.path());
        let ((), b) = with_backup(&ctx, "Rebase", vec!["refs/heads/main".into()], || async { Ok(()) }).await.unwrap();
        assert!(b.is_none());
        assert!(ctx.store.backups(ctx.repo_id).unwrap().is_empty());
        assert_eq!(git(tmp.path(), &["for-each-ref", backup::BACKUP_PREFIX]), "");
    }
}
