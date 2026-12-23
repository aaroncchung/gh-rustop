//! The History tab: paged walk, search, commit detail, compare and history
//! editing (F3, F6).

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gh_rustop_git::backup::Backup;
use gh_rustop_git::diff::{self, DiffOptions};
use gh_rustop_git::errors::{GitError, GitErrorKind};
use gh_rustop_git::history::{self, HistoryWalk};
use gh_rustop_git::rebase::{self, plans};
use gh_rustop_git::{GitOutput, ObjectId, ops};
use gh_rustop_platform::ipc::HelperPermissions;
use gh_rustop_store::RepoId;

use crate::Action;
use crate::changes::{set_rebase_messages_dir, with_backup};
use crate::controller::{Engine, Msg, OpCtx, other};
use crate::model::*;

fn oid(s: &str) -> Option<ObjectId> {
    ObjectId::from_hex(s.as_bytes()).ok()
}

/// The commits from HEAD down to `oldest` (newest first), checking that
/// none is a merge commit (F6), and `oldest`'s parent (None for a root).
pub(crate) async fn rewrite_range(ctx: &OpCtx, oldest: &str) -> Result<(Vec<String>, Option<String>), GitError> {
    let parent = gh_rustop_git::commit::rev_parse_opt(&ctx.runner, ctx.wd(), &format!("{oldest}^")).await?;
    let mut cmd = ctx.runner.cmd(ctx.wd()).args(["rev-list", "--parents", "--first-parent", "HEAD"]);
    if let Some(p) = &parent {
        cmd = cmd.arg("--not").arg(p);
    }
    let out = cmd.run().await?;
    let mut commits = Vec::new();
    for line in out.stdout_str().lines() {
        let mut parts = line.split(' ');
        let c = parts.next().unwrap_or_default().to_string();
        if parts.count() > 1 {
            return Err(GitError::new(
                GitErrorKind::InvalidArgument,
                "This can't be done because there's a merge commit between this commit and the latest one.",
            ));
        }
        let done = c == oldest;
        commits.push(c);
        if done {
            break;
        }
    }
    if commits.last().map(String::as_str) != Some(oldest) {
        return Err(GitError::new(GitErrorKind::InvalidArgument, "That commit isn't on the current branch."));
    }
    Ok((commits, parent))
}

impl Engine {
    pub fn ensure_history(&mut self) {
        let Some(r) = self.repo() else { return };
        if r.history.is_some() || r.format_problem.is_some() {
            return;
        }
        let Some(head) = r.head.as_ref().and_then(|h| h.oid()).and_then(oid) else { return };
        let paths = r.paths.clone();
        let id = r.id;
        let labels = Arc::new(gh_rustop_git::refs::RefLabels::default());
        let generation = self.id();
        match HistoryWalk::start(&paths, vec![head]) {
            Ok(walk) => {
                if let Some(r) = self.repo_mut() {
                    r.history = Some(HistoryState {
                        walk,
                        generation,
                        pages: PageCache::default(),
                        loading: HashSet::new(),
                        known: 0,
                        done: false,
                        walking_all: false,
                        labels,
                        unpushed: Arc::default(),
                        unpublished: Arc::default(),
                        search: None,
                        selected: None,
                        detail: None,
                        multi: Vec::new(),
                    });
                }
                self.load_history_page(0);
                self.refresh_unpushed();
                let p2 = paths.clone();
                self.spawn_blocking(
                    move || gh_rustop_git::refs::ref_labels(&p2).unwrap_or_default(),
                    move |e, l| {
                        if let Some(h) = e.history_mut(id, generation) {
                            h.labels = Arc::new(l);
                        }
                    },
                );
            }
            Err(err) => self.error("Couldn't read the history", &err),
        }
    }

    fn history_gen(&self) -> Option<(i64, u64, Arc<HistoryWalk>)> {
        let r = self.repo()?;
        let h = r.history.as_ref()?;
        Some((r.id, h.generation, h.walk.clone()))
    }

    fn history_mut(&mut self, id: i64, generation: u64) -> Option<&mut HistoryState> {
        self.repo_mut_if(id)?.history.as_mut().filter(|h| h.generation == generation)
    }

    pub fn load_history_page(&mut self, k: usize) {
        let Some((id, generation, walk)) = self.history_gen() else {
            self.ensure_history();
            return;
        };
        {
            let h = self.history_mut(id, generation).unwrap();
            if h.pages.pages.contains_key(&k) {
                h.pages.touch(k);
                return;
            }
            if !h.loading.insert(k) {
                return;
            }
        }
        self.spawn_blocking(
            move || {
                let p = walk.page(k);
                (p, walk.known(), walk.is_done(), walk.error())
            },
            move |e, (page, known, done, err)| {
                let Some(h) = e.history_mut(id, generation) else { return };
                h.loading.remove(&k);
                h.known = h.known.max(known);
                h.done |= done;
                match page {
                    Ok(p) => h.pages.insert(Arc::new(p)),
                    Err(err) => tracing::warn!(error = %err.message, "history page failed"),
                }
                if let Some(msg) = err {
                    tracing::warn!(error = %msg, "history walk ended with an error");
                }
            },
        );
    }

    /// Walks the whole history (the `End` key, R-118). The walk runs in
    /// chunks, so page and search requests aren't stuck behind it, and stops
    /// when HEAD or the repo changes (R-140).
    pub fn walk_all_history(&mut self) {
        let Some((id, generation, walk)) = self.history_gen() else { return };
        {
            let Some(h) = self.history_mut(id, generation) else { return };
            if h.done || h.walking_all {
                return;
            }
            h.walking_all = true;
        }
        if let Some(c) = self.walk_all_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.walk_all_cancel = Some(cancel.clone());
        let tx = self.tx.clone();
        // Report progress while walking.
        let w2 = walk.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let (f2, c2) = (finished.clone(), cancel.clone());
        tokio::spawn(async move {
            while !f2.load(Ordering::Relaxed) && !c2.load(Ordering::Relaxed) {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let known = w2.known();
                if tx
                    .send(Msg::Apply(Box::new(move |e: &mut Engine| {
                        if let Some(h) = e.history_mut(id, generation) {
                            h.known = h.known.max(known);
                        }
                    })))
                    .is_err()
                {
                    break;
                }
            }
        });
        self.spawn_blocking(
            move || {
                walk.walk_all(&cancel);
                finished.store(true, Ordering::Relaxed);
                (walk.known(), walk.is_done())
            },
            move |e, (known, done)| {
                if let Some(h) = e.history_mut(id, generation) {
                    h.known = h.known.max(known);
                    h.done |= done;
                    h.walking_all = false;
                }
            },
        );
    }

    /// Stops everything running for the current history walk: the search
    /// and a full walk (HEAD or the repo changed).
    pub fn cancel_history_background(&mut self) {
        self.cancel_history_search();
        if let Some(c) = self.walk_all_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
    }

    pub fn cancel_history_search(&mut self) {
        self.search_gen += 1;
        if let Some(c) = self.search_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(task) = self.search_task.take() {
            task.abort();
        }
    }

    pub fn search_history(&mut self, query: String) {
        self.cancel_history_search();
        let search_gen = self.search_gen;
        let Some((id, generation, walk)) = self.history_gen() else { return };
        let q = query.trim().to_string();
        if q.is_empty() {
            if let Some(h) = self.history_mut(id, generation) {
                h.search = None;
            }
            return;
        }
        if let Some(h) = self.history_mut(id, generation) {
            h.search = Some(SearchState { query: q.clone(), results: SearchResults::default(), done: false });
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        let tx = self.tx.clone();
        self.search_task = Some(self.spawn_blocking(
            move || {
                let _ = walk.search(&q, &cancel, |batch| {
                    let _ = tx.send(Msg::Apply(Box::new(move |e: &mut Engine| {
                        // R-29: a batch from an earlier search (even one for
                        // the same text) is dropped, and appending never
                        // copies the matches found so far.
                        if e.search_gen == search_gen {
                            if let Some(s) = e.history_mut(id, generation).and_then(|h| h.search.as_mut()) {
                                s.results.extend(batch);
                            }
                        }
                    })));
                });
                (cancel.load(Ordering::Relaxed), walk.known())
            },
            move |e, (cancelled, known)| {
                if e.search_gen != search_gen {
                    return;
                }
                if let Some(h) = e.history_mut(id, generation) {
                    h.known = h.known.max(known);
                    if let Some(s) = h.search.as_mut() {
                        s.done = !cancelled;
                    }
                }
            },
        ));
    }

    pub fn refresh_unpushed(&mut self) {
        let Some(r) = self.repo() else { return };
        let Some(head) = r.head.as_ref().and_then(|h| h.oid()).and_then(oid) else { return };
        let upstream =
            r.current_branch_info().and_then(|b| b.upstream.as_ref()).and_then(|u| r.branches.iter().find(|x| &x.full_name == u)).and_then(|b| oid(&b.oid));
        let has_upstream = upstream.is_some();
        let remote = match upstream {
            Some(up) => vec![up],
            None => r.branches.iter().filter(|b| b.is_remote).filter_map(|b| oid(&b.oid)).collect(),
        };
        let Some((id, generation, _)) = self.history_gen() else { return };
        let paths = r.paths.clone();
        self.spawn_blocking(
            move || history::unpushed(&paths, head, remote).unwrap_or_default(),
            move |e, set| {
                if let Some(h) = e.history_mut(id, generation) {
                    let (unpushed, unpublished) = if has_upstream { (set, HashSet::new()) } else { (HashSet::new(), set) };
                    h.unpushed = Arc::new(unpushed);
                    h.unpublished = Arc::new(unpublished);
                }
            },
        );
    }

    pub fn read_file_history(&mut self, query: Option<gh_rustop_git::file_history::FileQuery>) {
        if let Some(task) = self.file_read_task.take() {
            task.abort();
        }
        let generation = self.id();
        let Some(repo) = self.repo_mut() else { return };
        repo.file_read = None;
        let Some(query) = query else { return };
        let (id, wd) = (repo.id, repo.paths.workdir.clone());
        repo.file_read = Some(FileRead { generation, query: query.clone(), result: None });
        let runner = self.runner.clone();
        self.file_read_task = Some(self.spawn(async move { query.read(&runner, &wd).await }, move |e, result| {
            let Some(read) = e.repo_mut_if(id).and_then(|r| r.file_read.as_mut()).filter(|r| r.generation == generation) else { return };
            read.result = Some(result.map(Arc::new).map_err(|err| gh_rustop_platform::redact::redact(&err.message)));
        }));
    }

    pub fn select_commit(&mut self, c: Option<ObjectId>) {
        self.select_commit_at(c, None);
    }

    pub fn select_commit_at(&mut self, c: Option<ObjectId>, path: Option<String>) {
        let Some((id, generation, _)) = self.history_gen() else { return };
        let Some(h) = self.history_mut(id, generation) else { return };
        h.selected = c;
        h.multi.clear();
        h.detail = None;
        if let Some(task) = self.signature_task.take() {
            task.abort();
        }
        let diff_gen = self.begin_history_diff_read();
        let Some(c) = c else { return };
        let Some(r) = self.repo() else { return };
        let paths = r.paths.clone();
        let runner = self.runner.clone();
        self.history_diff_task = Some(self.spawn(
            async move {
                let p2 = paths.clone();
                let info = tokio::task::spawn_blocking(move || history::commit_info(&p2, &c.to_string())).await.map_err(other)??;
                let files = diff::commit_files(&runner, &paths.workdir, &info.id, info.parents.first().map(String::as_str)).await?;
                Ok::<_, GitError>((info, files))
            },
            move |e, r| {
                if e.history_diff_gen != diff_gen {
                    return;
                }
                let Some(h) = e.history_mut(id, generation) else { return };
                if h.selected != Some(c) {
                    return;
                }
                match r {
                    Ok((info, files)) => {
                        let first = match path {
                            Some(path) => files.iter().position(|f| f.new_path == path).or_else(|| files.iter().position(|f| f.old_path == path)),
                            None => (!files.is_empty()).then_some(0),
                        };
                        let signed = info.signed;
                        h.detail = Some(CommitDetail { info, files: Arc::new(files), selected_file: None, diff: None, signature: None });
                        if let Some(i) = first {
                            e.select_commit_file(i);
                        }
                        if signed {
                            e.check_signature(c);
                        }
                    }
                    Err(err) => e.error("Couldn't load the commit", &err),
                }
            },
        ));
    }

    /// Has Git verify the selected commit's signature. Waits a moment first:
    /// it starts GPG or SSH, which moving through the list shouldn't.
    fn check_signature(&mut self, c: ObjectId) {
        let Some((id, generation, _)) = self.history_gen() else { return };
        let Some(r) = self.repo() else { return };
        let wd = r.paths.workdir.clone();
        let runner = self.runner.clone();
        self.signature_task = Some(self.spawn(
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                history::check_signature(&runner, &wd, &c.to_string()).await
            },
            move |e, r| {
                let Some(h) = e.history_mut(id, generation).filter(|h| h.selected == Some(c)) else { return };
                match r {
                    Ok(s) => {
                        if let Some(d) = h.detail.as_mut() {
                            d.signature = Some(s);
                        }
                    }
                    Err(err) => tracing::warn!(error = %err.message, "signature check failed"),
                }
            },
        ));
    }

    pub fn toggle_commit_multi(&mut self, c: ObjectId) {
        let Some((id, generation, _)) = self.history_gen() else { return };
        let Some(h) = self.history_mut(id, generation) else { return };
        if h.multi.is_empty() {
            if let Some(s) = h.selected {
                h.multi.push(s);
            }
        }
        if let Some(pos) = h.multi.iter().position(|x| *x == c) {
            h.multi.remove(pos);
        } else {
            h.multi.push(c);
        }
    }

    pub fn select_commit_file(&mut self, i: usize) {
        let Some((id, generation, _)) = self.history_gen() else { return };
        let Some(r) = self.repo() else { return };
        let wd = r.paths.workdir.clone();
        let Some(h) = self.history_mut(id, generation) else { return };
        let Some(d) = h.detail.as_mut() else { return };
        let Some(entry) = d.files.get(i).cloned() else { return };
        d.selected_file = Some(i);
        d.diff = None;
        let commit_oid = d.info.id.clone();
        let commit = commit_oid.clone();
        let parent = d.info.parents.first().cloned();
        let runner = self.runner.clone();
        let diffs = self.state.settings.diffs.clone();
        let diff_gen = self.begin_history_diff_read();
        self.history_diff_task =
            Some(self.spawn(async move { read_file_diff(&runner, &wd, &commit, parent.as_deref(), &entry, &diffs).await }, move |e, r| {
                if e.history_diff_gen != diff_gen {
                    return;
                }
                let Some(d) = e.history_mut(id, generation).and_then(|h| h.detail.as_mut()) else { return };
                if d.selected_file != Some(i) || d.info.id != commit_oid {
                    return;
                }
                match r {
                    Ok(diff) => d.diff = Some(diff),
                    Err(err) => tracing::warn!(error = %err.message, "commit diff failed"),
                }
            }));
    }

    // --------------------------------------------------------- commit actions

    pub fn create_branch_from(&mut self, name: String, start: String, checkout: bool) {
        if !ops::branch_name_ok(&name) {
            self.error_text("Couldn't create the branch", &format!("\"{name}\" isn't a valid branch name."), None);
            return;
        }
        self.run_op(
            "Creating branch",
            HelperPermissions::default(),
            move |ctx| async move { ops::create_branch(&ctx.runner, ctx.wd(), &name, Some(&start), checkout).await },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't create the branch", &err)
                }
            },
        );
    }

    pub fn create_tag(&mut self, name: String, target: String) {
        self.run_op(
            "Creating tag",
            HelperPermissions::default(),
            move |ctx| async move { ops::create_tag(&ctx.runner, ctx.wd(), &name, &target, None).await },
            |e, repo_id, r| {
                if let Err(err) = r {
                    e.repo_error(repo_id, "Couldn't create the tag", &err)
                }
            },
        );
    }

    pub fn delete_tag(&mut self, name: String) {
        self.run_op(
            "Deleting tag",
            HelperPermissions::default(),
            move |ctx| async move {
                with_backup(&ctx, "Delete tag", vec![format!("refs/tags/{name}")], || ops::delete_tag(&ctx.runner, ctx.wd(), &name)).await.map(|_| ())
            },
            |e, repo_id, r| match r {
                Ok(()) => {
                    if e.is_current(repo_id) {
                        e.load_backups();
                    }
                }
                Err(err) => e.repo_error(repo_id, "Couldn't delete the tag", &err),
            },
        );
    }

    fn current_branch_ref(&self) -> Option<String> {
        self.repo()?.current_branch().map(|b| format!("refs/heads/{b}"))
    }

    /// F5: operations start only on a clean tree; otherwise offer to stash.
    pub fn require_clean(&mut self, label: &str, then: Action) -> bool {
        let Some(r) = self.repo() else { return true };
        if r.has_local_edits() {
            let pushed_confirmed = self.pushed_confirmed;
            self.set_prompt(Prompt::StashBeforeOperation { label: label.to_string(), then: Box::new(then), pushed_confirmed }, Some(r.id));
            return false;
        }
        true
    }

    /// F6: warn before rewriting commits that are already on the upstream.
    /// Separate from the clean-tree check, so confirming "Stash and
    /// continue" doesn't skip it (R-82).
    fn check_pushed(&mut self, oldest: &str, then: Action) -> bool {
        let Some(o) = oid(oldest) else { return true };
        self.warn_if_pushed(then, move |paths, up| history::on_upstream(paths, o, up))
    }

    /// R-83: resetting drops the commits after `target`; warn when any of
    /// them is already on the upstream.
    fn check_reset_pushed(&mut self, target: &str, then: Action) -> bool {
        let Some(t) = oid(target) else { return true };
        self.warn_if_pushed(then, move |paths, up| history::reset_drops_upstream_commits(paths, t, up))
    }

    /// Shows [`Prompt::RewritePushed`] (and returns false) when `pushed`
    /// says the operation would rewrite commits already on the upstream,
    /// unless the user confirmed that or turned the warning off.
    fn warn_if_pushed(&mut self, then: Action, pushed: impl FnOnce(&gh_rustop_git::RepoPaths, &str) -> Result<bool, GitError>) -> bool {
        if self.pushed_confirmed {
            return true;
        }
        let Some(r) = self.repo() else { return false };
        if self.store.answer(r.id, "rewrite_pushed").ok().flatten().as_deref() == Some("dont_warn") {
            return true;
        }
        let Some(up) = r.current_branch_info().and_then(|b| b.upstream.clone()) else { return true };
        let repo_id = r.id;
        let branch = r.current_branch().map(String::from);
        if pushed(&r.paths, &up).unwrap_or(false) {
            self.set_prompt(Prompt::RewritePushed { then: Box::new(then), branch }, Some(repo_id));
            return false;
        }
        true
    }

    pub fn revert_commit(&mut self, c: String) {
        if !self.confirmed && !self.require_clean("Revert", Action::RevertCommit(c.clone())) {
            return;
        }
        let Some(branch) = self.current_branch_ref() else { return };
        self.run_op(
            "Reverting",
            HelperPermissions { editor: true, ..Default::default() },
            move |ctx| async move { with_backup(&ctx, "Revert", vec![branch], || ops::revert(&ctx.runner, ctx.wd(), &c)).await },
            |e, repo_id, r| e.after_rewrite(repo_id, r, "Reverted the commit", "Couldn't revert the commit"),
        );
    }

    pub fn reset_to_commit(&mut self, c: String) {
        if !self.check_reset_pushed(&c, Action::ResetToCommit(c.clone())) {
            return;
        }
        let Some(branch) = self.current_branch_ref() else { return };
        let expected_symref = branch.clone();
        self.run_op(
            "Resetting",
            HelperPermissions::default(),
            move |ctx| async move {
                // R-83: a branch switch queued ahead of this must not get
                // the reset meant for the branch it was asked on.
                let live = gh_rustop_git::refs::head(&ctx.paths)?.branch().map(|b| format!("refs/heads/{b}"));
                if live.as_deref() != Some(expected_symref.as_str()) {
                    return Err(GitError::new(
                        GitErrorKind::HeadMoved,
                        format!("{} is no longer checked out, so it wasn't reset.", expected_symref.trim_start_matches("refs/heads/")),
                    ));
                }
                with_backup(&ctx, "Reset to here", vec![branch], || async {
                    ops::reset(&ctx.runner, ctx.wd(), ops::ResetMode::Mixed, &c).await.map(|_| gh_rustop_git::GitOutput::default())
                })
                .await
            },
            |e, repo_id, r| e.after_rewrite(repo_id, r, "Reset the branch", "Couldn't reset"),
        );
    }

    pub fn reword(&mut self, c: String, message: String) {
        let then = Action::RewordCommit { oid: c.clone(), message: message.clone() };
        // The pushed warning first: "Stash and continue" must be the last
        // question, since its stash runs as the first step of this op (R-82).
        if !self.check_pushed(&c, then.clone()) || (!self.confirmed && !self.require_clean("Edit message", then)) {
            return;
        }
        let Some(branch) = self.current_branch_ref() else { return };
        self.run_op(
            "Editing message",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                let (commits, base) = rewrite_range(&ctx, &c).await?;
                let plan = plans::reword(base, &commits, &c, &message);
                run_rewrite_plan(&ctx, "Reword", branch, &plan).await
            },
            |e, repo_id, r| e.after_rewrite(repo_id, r, "Edited the commit message", "Couldn't edit the message"),
        );
    }

    pub fn squash(&mut self, target: String, sources: Vec<String>, message: String) {
        let then = Action::SquashCommits { target: target.clone(), sources: sources.clone(), message: message.clone() };
        // Any pushed commit among them means a force push later. Asked
        // before "Stash and continue" (R-82).
        for c in std::iter::once(&target).chain(sources.iter()) {
            if !self.check_pushed(c, then.clone()) {
                return;
            }
        }
        if !self.confirmed && !self.require_clean("Squash", then.clone()) {
            return;
        }
        let Some(branch) = self.current_branch_ref() else { return };
        self.run_op(
            "Squashing",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                // The range must reach the oldest of the commits involved.
                let all: Vec<String> = std::iter::once(target.clone()).chain(sources.iter().cloned()).collect();
                let oldest = oldest_of(&ctx, &all).await?;
                let (commits, base) = rewrite_range(&ctx, &oldest).await?;
                let plan = plans::squash(base, &commits, &target, &sources, &message);
                run_rewrite_plan(&ctx, "Squash", branch, &plan).await
            },
            |e, repo_id, r| e.after_rewrite(repo_id, r, "Squashed the commits", "Couldn't squash"),
        );
    }

    pub fn move_commit(&mut self, c: String, to: String) {
        if c == to {
            return;
        }
        let then = Action::MoveCommit { oid: c.clone(), to: to.clone() };
        // Pushed warnings before "Stash and continue" (R-82).
        if !self.check_pushed(&c, then.clone()) || !self.check_pushed(&to, then.clone()) {
            return;
        }
        if !self.confirmed && !self.require_clean("Reorder", then) {
            return;
        }
        let Some(branch) = self.current_branch_ref() else { return };
        self.run_op(
            "Reordering",
            HelperPermissions { editor: true, askpass: true, ..Default::default() },
            move |ctx| async move {
                let oldest = oldest_of(&ctx, &[c.clone(), to.clone()]).await?;
                let (commits, base) = rewrite_range(&ctx, &oldest).await?;
                let oldest_first: Vec<&String> = commits.iter().rev().collect();
                let idx = oldest_first.iter().position(|x| **x == to).unwrap_or(0);
                let plan = plans::reorder(base, &commits, &c, idx);
                run_rewrite_plan(&ctx, "Reorder", branch, &plan).await
            },
            |e, repo_id, r| e.after_rewrite(repo_id, r, "Moved the commit", "Couldn't move the commit"),
        );
    }

    /// Shared result handling for operations that rewrite the branch:
    /// conflicts lead into F5; success offers Undo.
    /// After a backed-up rewrite: offer Undo, unless nothing changed (an
    /// already up-to-date rebase leaves no backup, R-26).
    pub fn after_rewrite(
        &mut self,
        repo_id: RepoId,
        r: Result<(gh_rustop_git::GitOutput, Option<gh_rustop_git::backup::Backup>), GitError>,
        ok: &str,
        fail: &str,
    ) {
        if self.is_current(repo_id) {
            self.load_backups();
        }
        match r {
            Ok((_, Some(b))) => {
                if let Some(rs) = self.repo_mut_if(repo_id) {
                    rs.undo = Some(UndoBanner::Rewrite { backup_id: b.id, label: ok.to_string(), moved_ref: None });
                }
            }
            Ok((_, None)) => {
                if self.is_current(repo_id) {
                    self.toast("Nothing changed");
                }
            }
            Err(err) if err.kind == GitErrorKind::MergeConflict || err.kind == GitErrorKind::RebaseInProgress => {
                if self.is_current(repo_id) {
                    self.toast("There are conflicts to resolve");
                }
            }
            Err(err) => self.repo_error(repo_id, fail, &err),
        }
    }

    // --------------------------------------------------------------- compare

    pub fn compare(&mut self, branch: Option<String>) {
        self.compare_kind(branch, None);
    }

    /// [`Self::compare`], with `is_remote` (when known) picking between a
    /// local and a remote-tracking branch of the same name (R-162).
    pub(crate) fn compare_kind(&mut self, branch: Option<String>, is_remote: Option<bool>) {
        self.compare_gen += 1;
        let compare_gen = self.compare_gen;
        let Some(r) = self.repo_mut() else { return };
        let Some(branch) = branch else {
            r.compare = None;
            return;
        };
        let Some(head_oid) = r.head.as_ref().and_then(|h| h.oid()).map(String::from) else { return };
        let Some(head) = oid(&head_oid) else { return };
        let Some(other_b) = r.branches.iter().find(|b| b.name == branch && is_remote.is_none_or(|x| b.is_remote == x)).cloned() else {
            r.compare = None;
            return;
        };
        let Some(other_id) = oid(&other_b.oid) else { return };
        // R-162: the counts and the merge preview are both for this pair.
        r.compare =
            Some(CompareState { branch: branch.clone(), other_is_remote: other_b.is_remote, head_oid, other_oid: other_b.oid.clone(), ..Default::default() });
        let paths = r.paths.clone();
        let id = r.id;
        self.spawn_blocking(
            move || {
                let ahead = history::commits_between(&paths, other_id, head, 1000).unwrap_or_default();
                let behind = history::commits_between(&paths, head, other_id, 1000).unwrap_or_default();
                (ahead, behind)
            },
            move |e, (ahead, behind)| {
                if e.is_current(id) && e.compare_gen == compare_gen {
                    if let Some(c) = e.repo_mut_if(id).and_then(|r| r.compare.as_mut()).filter(|c| c.branch == branch) {
                        c.ahead = Arc::new(ahead);
                        c.behind = Arc::new(behind);
                        e.preview_merge(branch, compare_gen);
                    }
                }
            },
        );
    }

    /// The merge preview for the comparison open on `branch`, for the exact
    /// commits its ahead/behind counts were computed for (R-162).
    pub fn preview_merge(&mut self, branch: String, compare_gen: u64) {
        let Some(r) = self.repo() else { return };
        let Some(c) = r.compare.as_ref().filter(|c| c.branch == branch) else { return };
        let (head_oid, other_oid) = (c.head_oid.clone(), c.other_oid.clone());
        let runner = self.runner.clone();
        let wd = r.paths.workdir.clone();
        let id = r.id;
        self.spawn(async move { ops::merge_preview_commits(&runner, &wd, &head_oid, &other_oid).await }, move |e, res| {
            if e.compare_gen != compare_gen {
                return;
            }
            let Some(c) = e.repo_mut_if(id).and_then(|r| r.compare.as_mut()).filter(|c| c.branch == branch) else { return };
            match res {
                Ok(p) => c.preview = Some(p),
                Err(err) => tracing::warn!(error = %err.message, "merge preview failed"),
            }
        });
    }
}

/// Runs a rebase plan under a backup. The prepared messages folder is
/// recorded first so Continue/Skip after a conflict can still supply the
/// reword/squash messages; it is removed as soon as no rebase is paused
/// (R-25).
async fn run_rewrite_plan(ctx: &OpCtx, action: &str, branch: String, plan: &rebase::RebasePlan) -> Result<(GitOutput, Option<Backup>), GitError> {
    rebase::cleanup_prepared(&ctx.paths.git_dir);
    let prepared = rebase::prepare_plan(&ctx.paths, plan)?;
    set_rebase_messages_dir(&ctx.store, ctx.repo_id, Some(&prepared.messages_dir));
    let r = with_backup(ctx, action, vec![branch], || rebase::run_prepared(&ctx.runner, &ctx.paths, &ctx.exe, &prepared)).await;
    if !ctx.paths.git_dir.join("rebase-merge").is_dir() {
        rebase::cleanup_prepared(&ctx.paths.git_dir);
        set_rebase_messages_dir(&ctx.store, ctx.repo_id, None);
    }
    r
}

/// The oldest (furthest from HEAD) of `oids` on HEAD's first-parent chain.
/// Streams the chain and stops once all are found, instead of buffering a
/// `rev-list` of the whole history (R-84).
async fn oldest_of(ctx: &OpCtx, oids: &[String]) -> Result<String, GitError> {
    let not_on_branch = || GitError::new(GitErrorKind::InvalidArgument, "Those commits aren't all on the current branch.");
    let targets: Vec<ObjectId> = oids.iter().map(|s| oid(s)).collect::<Option<_>>().ok_or_else(not_on_branch)?;
    let paths = ctx.paths.clone();
    let found = tokio::task::spawn_blocking(move || -> Result<Option<ObjectId>, GitError> {
        let head = paths.open_gix()?.head_id().map_err(other)?.detach();
        history::oldest_on_first_parent(&paths, head, &targets, usize::MAX)
    })
    .await
    .map_err(other)??;
    found.map(|o| o.to_string()).ok_or_else(not_on_branch)
}

/// One file's diff in a commit (or a stash), read-only.
pub(crate) async fn read_file_diff(
    runner: &gh_rustop_git::GitRunner,
    wd: &std::path::Path,
    commit: &str,
    parent: Option<&str>,
    entry: &diff::RawEntry,
    settings: &gh_rustop_store::settings::DiffSettings,
) -> Result<LoadedDiff, GitError> {
    let large = settings.large_diff_lines as usize;
    let opts = DiffOptions { ignore_whitespace: settings.hide_whitespace, context: 3, force_large: large == 0 };
    let old_path = (entry.old_path != entry.new_path).then(|| entry.old_path.clone());
    let mut fd = diff::commit_file_diff(runner, wd, commit, parent, &entry.new_path, old_path.as_deref(), opts).await?;
    if let diff::DiffContent::Text(t) = &fd.content {
        if !opts.force_large && t.lines.len() > large {
            fd.content = diff::DiffContent::TooLarge { bytes: t.buf.len(), lines: t.lines.len() };
        }
    }
    Ok(LoadedDiff {
        path: entry.new_path.clone(),
        old_path,
        diff: Arc::new(fd),
        fingerprint: 0,
        images: None,
        index_only: false,
        ignore_whitespace: opts.ignore_whitespace,
    })
}
