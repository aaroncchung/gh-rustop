## Unit D — Controller, concurrency, storage (Gemini 4 Neon)

Reviewed at commit 713dde5 (provider ran `gemini-4-neon-high`). Raw reviewer report,
condensed, not yet verified.

### Findings

#### D-1 · high · high  (generalises B2-4 / B-5 / E1b-3)
- **Where:** crates/state/src/controller.rs:327-336; branches.rs:247-256, :279-282, :347-350; github.rs:534-537; sync.rs:66-74, :181-184, :249-255, :301-304, :344-351; conflicts.rs:123-126; history.rs:538-544; changes.rs:249-253, :390-393, :415-420
- **Defect:** `Engine::run_op` calls `done(e, r)` even after the user switched repos, and the callbacks act on whatever repo is selected: `StashBeforeOperation` → `run_confirmed(then)` (with `confirmed = true`, skipping `require_clean`/`check_pushed`), `checkout_pr` → `switch_to`, force-push prompt/push, `publish_branch` → delayed `CreatePullRequest`; fetch/pull/merge/rebase/rewrite/continue/undo overwrite the wrong repo's `last_fetch`, `fetch_failures`, `message_restore`, `undo`, `compare`.
- **Scenario:** dirty repo A, Rebase onto `main`, confirm "Stash and continue", switch to B during `git stash push` → **B is rebased onto main** with no clean or pushed check.
- **Spec:** §5.3, F4-F7. **Test:** gate A's `stash push`, `SelectRepo(b)`, release; B's HEAD/branch/stashes/undo unchanged.

#### D-2 · high · high
- **Where:** crates/state/src/controller.rs:73-78; crates/store/src/db.rs:70-97
- **Defect:** No SQLite `busy_timeout` (0 ms), and `Controller::start_on` turns any `Store::open` error into `Store::open_in_memory()` silently.
- **Scenario:** transient lock (AV scan, overlapping shutdown), permission error or corrupt DB → app opens with an empty repo list; every repo, backup record, pending sync and draft from the session is lost on exit, with no message.
- **Spec:** §5.5 step 7, §5.8, §9.3.

#### D-3 · high · high
- **Where:** crates/state/src/controller.rs:138-143, :650-669 (direct `state.prompt = …` at controller.rs:518, :532, :542, :582; branches.rs:61; changes.rs:232, :236; github.rs:336, :358, :485; links.rs:97, :239, :253; sync.rs:148, :251)
- **Defect:** Askpass/EditMessage prompts park a helper `Sender` in `pending_helpers` while the helper thread blocks in `recv_timeout(600s)`. Any code that overwrites `state.prompt` directly (not via `dismiss_prompt`) drops the prompt without answering the helper.
- **Scenario:** rebase opens EditMessage; a link or another repo raises a prompt → Git child, helper thread and repo A's write queue hang for 10 minutes.
- **Spec:** §5.3, §8.3.

#### D-4 · high · high  (overlaps X-5)
- **Where:** crates/state/src/repos.rs:299-325, :95, :103-110; crates/store/migrations/0001_initial.sql:76-82
- **Defect:** `remove_repo` runs `move_to_trash` in `spawn_blocking` outside the write queue; `store.remove_repo` cascades `discards` rows but leaves `<data>/discarded/<repo-id>/` on disk, and the 14-day pruner only walks DB rows.
- **Scenario:** remove a repo during a slow commit/rebase → trash races the live Git process. Discarded-file backups of removed repos are orphaned forever.
- **Spec:** §5.3, F1, §9.3.

#### D-5 · high · high
- **Where:** crates/state/src/repos.rs:327-334; controller.rs:517-520, :531-544, :581-584; branches.rs:335-361
- **Defect:** `deselect_repo` doesn't clear repo-scoped prompts (`SwitchWithChanges`, `PullDiverged`, `ForcePush`, `PrBranchName`, `StashBeforeOperation`, `RewritePushed`, `DiscardWithoutBackup`), and they carry no repo id.
- **Scenario:** `DiscardWithoutBackup { paths: ["README.md"] }` on A; select B (click or link); confirm → **B's README.md discarded without backup**.
- **Spec:** §5.3, F2, F4, F5, §9.3.

#### D-6 · high · high
- **Where:** crates/state/src/repos.rs:826-832, :254-258, :341-346; crates/state/src/github.rs:381
- **Defect:** After `InitRepo`, `add_local_repo_then` calls `then` while `state.repo` is still `None` (open is async), so `publish_repo` returns at `let Some(r) = self.repo() else { return }`.
- **Scenario:** create a repo with "Publish to GitHub" → nothing is published, no remote added, no error.
- **Spec:** F1.

#### D-7 · high · high
- **Where:** crates/state/src/controller.rs:301-342
- **Defect:** `run_op` takes `queue.lock().await` inside a freshly spawned task, so FIFO order isn't reserved synchronously (Tokio's LIFO slot / two workers can reorder). A second op overwrites `r.busy`; the first op's completion sets `busy = None` while the second still runs.
- **Scenario:** `StashAll` then `SwitchBranch` back-to-back → switch can run first. Second op runs with no progress indicator and background fetch can overlap it.
- **Spec:** §5.3.

#### D-8 · medium · high
- **Where:** crates/state/src/repos.rs:92-146; links.rs:59-63, :84-104; ui/src/lib.rs:59-62
- **Defect:** On cold launch `Startup` loads repos asynchronously, and `HandleLaunchArgs` runs immediately against an empty `state.repos`.
- **Scenario:** "Open in Desktop" for an already-added repo while the app is closed → Clone dialog (or AddFoundRepo) instead of selecting it.
- **Spec:** §7.1.

#### D-9 · medium · high
- **Where:** crates/state/src/controller.rs:86-89; repos.rs:92-96, :134-145, :150-180, :694-726, :1124-1128
- **Defect:** The runner starts as `GitRunner::new("git")`, ignoring `settings.git.path` and Windows fallback paths; startup selects the repo and refreshes summaries before async `check_git` replaces it, and failed summaries mark repos missing for 5 minutes with no retry.
- **Scenario:** Windows with Git only in `%ProgramFiles%\Git\cmd`, or custom `git.path` with no `git` on PATH → all other repos shown missing; selected repo never loads status.
- **Spec:** §5.4, §5.6, F1.

#### D-10 · medium · high  (part (2) = C2-13)
- **Where:** crates/state/src/repos.rs:367, :383-389; controller.rs:703-708, :745-755; model.rs:239-240
- **Defect:** (1) `select_repo` calls `fetch(false)` and `refresh_pull_requests(false)` before `refresh_refs` fills `rs.remotes`, so both are no-ops. (2) focus-return ignores `fetch_failures`. (3) `last_fetch`/`fetch_failures` live on `RepoState`, reset on every repo switch.
- **Spec:** §5.6.

#### D-11 · medium · high
- **Where:** crates/state/src/repos.rs:327-334, :555-599; controller.rs:101-102; history.rs:195-198, :313-343
- **Defect:** Outdated reads not cancelled or ordered: `refresh_refs` has no abort/generation so a slow older one overwrites newer refs; `search_history` never stores `search_task` and `search_cancel` is never set on deselect/HEAD change; `select_commit_file` doesn't abort older diffs.
- **Scenario:** slow `stash list` from refresh #1 lands after refresh #2 → head reverts to `main`, new branches vanish, history wiped. Removing a repo mid-search leaves the walk running and its memory held.
- **Spec:** §5.3, F1 AC ("Removing a repo frees its state").

#### D-12 · medium · high
- **Where:** crates/state/src/model.rs:225; controller.rs:239-242; changes.rs:180-186
- **Defect:** `RepoState::selection` is a plain `HashMap<String, FileSel>`, deep-cloned by `publish()` (`Arc::new(self.state.clone())`) on every message.
- **Scenario:** 12,000-file repo, "Uncheck all" → every later snapshot clones 12,000 strings.
- **Spec:** §5.1 (large collections `Arc`-shared), F2.

#### D-13 · medium · high
- **Where:** crates/store/src/settings.rs:158-166; crates/state/src/controller.rs:630-641
- **Defect:** `Settings::load` maps every read error (not just NotFound) to defaults with no error, so a non-UTF-8 or unreadable file is silently overwritten on next save. `settings_error` is never cleared after a successful save; automatic saves overwrite a broken hand-edited file without backup.
- **Spec:** §5.8.

#### D-14 · medium · high
- **Where:** crates/state/src/watch.rs:29-31, :56-61; crates/state/src/repos.rs:777-784
- **Defect:** The backup-ref filter matches `"refs/gh-rustop/"` with forward slashes only (never matches on Windows). `rebase-merge`/`rebase-apply` are watched only if present at watcher start and the watcher restarts only when `conflict_files` changes.
- **Scenario:** Windows: creating/pruning backups triggers refreshes. A terminal `git rebase -i` paused at `edit` with no conflicts is never watched.
- **Spec:** §5.6.

#### D-15 · medium · high
- **Where:** crates/state/src/repos.rs:287-296, :675-678; changes.rs:342, :427-436; controller.rs:447-454
- **Defect:** `add_repos_in_folder` calls `refresh_other_summaries()` before the async `reload_repo_list()` lands. `save_draft`, `SaveUiState` and `set_summary` are unserialised `spawn_blocking` writes, so a pending `save_draft` can land after commit clears the draft.
- **Scenario:** "Add all repos in folder" → new sidebar rows stay blank. Type a message and commit at once → the committed message reappears as a draft.
- **Spec:** §5.6, §5.8, F1.

### Test gaps
- No test switches repos while a write op or prompt is in flight.
- No test of FIFO ordering, `busy` across >1 queued op, or linked worktrees sharing a queue.
- No test of focus lifecycle (watcher/tick stop/start), 150 ms batching, or fetch backoff across focus/repo switches.
- No test of locked/corrupt DB, `remove_repo` cleanup, non-UTF-8 settings, or `settings_error` clearing.
- No test of cold-start `Startup` + `HandleLaunchArgs`, `InitRepo` with publish, or `AddReposInFolder` summaries.

### Files reviewed
Full: state/{controller,action,model,repos,watch,lib}.rs, store/{lib,db,guard,settings}.rs, store/migrations/0001_initial.sql, state/tests/controller.rs. Traced: state/{branches,changes,conflicts,github,history,links,sync}.rs, git/{repo,runner,conflict}.rs, platform/{dirs,ipc}.rs, ui/{lib,app_view}.rs, app/main.rs, notify-9.0.0 inotify/windows backends.
