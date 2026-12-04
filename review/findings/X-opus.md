## Unit X — Cross-crate invariants (Claude Opus 5.5)

Reviewed at commit 713dde5. Raw reviewer report, lightly condensed, not yet verified.

### Invariant summary
1. Writes go through the per-repo queue keyed by the common dir — **violated** (X-1, X-3, X-5). The key itself is right (canonicalised common dir; link, dialog and retry actions use `run_op`).
2. Backup before destructive ops — **violated** (X-2, X-4, X-8). Amend, rebase, pull --rebase, reset, revert, reword, squash, reorder, cherry-pick onto a branch, branch delete, stash drop/pop, force push and Undo/Restore all back up first.
3. Git only via `GitRunner` — **violated** (X-6). Bench excluded; launch.rs/scheme.rs spawn non-Git programs only.
4. Untrusted strings checked — **violated** (X-7). Link `branch`/`pr`/`filepath` validated in url.rs; settings/keymap values are the user's own commands by design. Repo config **not fully checked**.
5. UI thread never blocks — **violated, minor** (X-9).
6. Token never leaks — **holds**: reaches Git only over helper IPC; logs and crash reports redacted; banners go through `redact`; `GitHub` has a custom `Debug`; `Action::SignInWithToken` derives `Debug` but is never logged.
7. `state` and below free of the UI toolkit — **holds**.

### Findings

#### X-1 · high · medium  (same defect as B2-2)
- **Where:** crates/state/src/repos.rs:355 (`select_repo` → `commit::cleanup_temp_indexes`); crates/git/src/commit.rs:84-91, :231-235
- **Defect:** Selecting a repo deletes every `gh-rustop-index-*` file (and `<tmp>.lock`, same prefix) in `spawn_blocking`, outside the write queue. A commit still in the queue loses its temp index.
- **Scenario:** Slow pre-commit hook; Commit; switch to B and back to A. After the hook, `git commit` rereads the missing index as empty and writes an empty-tree commit (deleting every file on the branch), updates HEAD, then dies "unable to write new index file". Without a hook, commits fail at random in read-tree/add/apply.
- **Spec:** §5.3, §5.5 step 8. **Test:** hook `sleep 2`; Commit, SelectRepo(other), SelectRepo(this); assert HEAD tree keeps prior files plus the selection.

#### X-2 · high · high  (same defect as E1b-2)
- **Where:** crates/state/src/links.rs:139-142, :166-180 (`checkout_pull_ref`)
- **Defect:** A `pr=N` link with the PR not in the loaded list runs `git fetch <remote> +refs/pull/N/head:refs/heads/pr/N` — forced, no backup ref/record, no existence check (unlike `checkout_pr`, github.rs:483).
- **Scenario:** Open `…/pull/5`, add two local commits on `pr/5`, switch to main, open the link again while signed out or before the PR list loads (`run_followup` waits only for branches and status) → `pr/5` silently reset; no Undo, no backup.
- **Spec:** §9.3, §7.1/§7.2. **Test:** `pr/5` with an extra commit, empty PR list, `OpenLink(".../pull/5")`; assert tip preserved or a backup record exists.

#### X-3 · medium · medium
- **Where:** crates/state/src/repos.rs:729-741 (`refresh_after_write`); crates/state/src/controller.rs:330-343
- **Defect:** `run_op` releases the queue lock when `f` finishes; the `done` callback then `tokio::spawn`s `git update-index -q --refresh` outside the queue. It takes `index.lock` and can overlap the next queued write.
- **Scenario:** Large repo, background fetch finishes and its refresh starts; user commits/discards/switches → "index.lock exists"; the banner's "Remove index.lock" deletes the live process's lock.
- **Spec:** §5.3, §5.4. **Test:** queue Fetch then DiscardFiles with a slow `update-index` wrapper; assert no `IndexLock` error.

#### X-4 · medium · high
- **Where:** crates/state/src/changes.rs:381-397 (`undo_last_commit`); crates/git/src/commit.rs:321-327
- **Defect:** "Undo last commit" runs `reset --soft HEAD~1` (or `update-ref -d HEAD` for a first commit) without `with_backup`, though §9.3 requires backups for resets and for Undo itself.
- **Scenario:** Undo the only commit on a new branch → `refs/heads/<b>` and its reflog are deleted; the commit survives only in HEAD's reflog; nothing in the backups list.
- **Spec:** §9.3. **Test:** commit, `UndoLastCommit`, assert a backup record with `old` = undone commit.

#### X-5 · low · medium
- **Where:** crates/state/src/repos.rs:980-1010 (`set_git_identity` repo scope), :1034-1072 (`restore_discard`), :1093-1097 (backup pruning in `load_backups`); crates/state/src/changes.rs:282-288 (`ignore`)
- **Defect:** These write `.git/config`, working-tree files, backup refs (`update-ref -d`) and `.gitignore` outside the per-repo queue.
- **Scenario:** Saving repo-local identity during `push --set-upstream` → "could not lock config file". Recovering discarded files mid-stash → stash captures only some of them.
- **Spec:** §5.3. **Test:** long queued op, then `SetGitIdentity { repo: true }`; assert it runs after.

#### X-6 · low · high
- **Where:** crates/state/src/sync.rs:126-138; crates/app/src/helpers.rs:86-97
- **Defect:** Git spawned with `std::process::Command` instead of `GitRunner`. In `pull`, `git config --get pull.rebase` runs synchronously on the controller task (blocks a tokio worker and every action), without `GIT_TERMINAL_PROMPT=0`/locale env. The editor helper also runs `git rev-parse`/`git config` directly.
- **Scenario:** Slow network-mounted repo or unreachable `includeIf` → controller frozen for seconds; no snapshots published.
- **Spec:** §5.4, §5.3. **Test:** xtask grep lint for `Command::new` + git outside runner.rs; or `PullWith` with a sleeping Git wrapper while `flush()` must still answer.

#### X-7 · low · medium
- **Where:** crates/state/src/github.rs:476, :497-526, :334-336 (`AddUpstream` from `repository.parent`)
- **Defect:** `headRefName`, `headRepositoryOwner.login`, fork URLs and `parent.clone_url` from the GitHub API reach branch names, refspecs and `git remote add`/`fetch` with only `reject_option_like` — no `check-ref-format`, no §7.2 URL check.
- **Scenario:** API (or a future GHES host) returns `file:///…` or `https://example.com/x.git`, or an empty `headRefName` → remote added and fetched, or refspec `+refs/heads/:refs/remotes/origin/` built, with no warning.
- **Spec:** §9.1, §7.2, §5.4. **Test:** `checkout_pr` with `head_repo_clone_url = https://evil.example/r.git` and `head_ref = a..b`; assert error and no remote added.

#### X-8 · low · medium
- **Where:** crates/state/src/changes.rs:514-530 (`backup_files`); crates/git/src/ops.rs:541-543
- **Defect:** Discard runs `git checkout HEAD -- <paths>` (resets index and worktree) but backs up only regular worktree files; staged-only content and symlinks are lost.
- **Scenario:** File partly staged elsewhere, then discarded → staged version gone; recovery restores only the worktree copy.
- **Spec:** §9.3. **Test:** stage A, write B, discard; assert A is recoverable.

#### X-9 · low · high
- **Where:** crates/ui/src/lib.rs:59 → crates/state/src/controller.rs:73-83; crates/ui/src/app_view.rs:909; crates/ui/src/keymap.rs:151
- **Defect:** `Controller::start` runs on the UI thread (SQLite open + migrations, helper socket bind); `Store::init` bypasses `with()`, so the debug guard never fires. The drop handler calls `is_dir()` on the UI thread per path.
- **Scenario:** Slow migration/disk, or dropping a folder from a dead SMB share → UI blocked for seconds.
- **Spec:** §5.3. **Test:** `assert_not_ui_thread` in `Store::open` under debug; time a drop from an unreachable UNC path.

### Test gaps
- Switching repos during an in-flight commit must not touch its temp index (X-1).
- Reopening a `pr=N` link when `pr/N` exists with local commits (X-2).
- Table test over every history-rewriting action (incl. Undo last commit and link fetches) asserting a backup record exists before refs change.
- Back-to-back queued writes never collide on `index.lock` with the follow-up `update-index --refresh`.
- No lint/test enforcing "Git only via `GitRunner`" or "no blocking on the UI thread" beyond the gix/store guards.

### Files reviewed
Targeted reads guided by grep: state/{controller,links} (full), sync, changes, branches, history, github, conflicts, repos (partial); git/{runner,ops,commit,conflict,repo,guard} (partial); store/{guard,db,settings} (partial); platform/url.rs (partial; ipc/launch/scheme/keychain grep-only); app/{main (full), helpers, crash} (partial; logging grep-only); ui/lib.rs (full), app_view, dialogs (partial; rest grep-only); github/lib.rs (partial).
