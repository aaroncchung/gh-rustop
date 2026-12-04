# Phase 3 — verified findings

Verifier: Claude Opus 5.5 (high). Code at 713dde5 (unchanged on this branch). 167 raw findings
from `findings/*.md` merged into **141 unique issues**. Every critical and high issue was
checked against the code; Git behaviour was settled in `mktemp -d` scratch repos where it
mattered. Medium/low issues are deduplicated only (`unverified`) unless noted.

## Summary

| Severity | CONFIRMED | PLAUSIBLE | unverified | Total |
|---|---|---|---|---|
| critical | 5 | 2 | – | 7 |
| high | 40 | 7 | – | 47 |
| medium | 6 | 1 | 68 | 75 |
| low | – | – | 9 | 9 |
| REFUTED | | | | 3 (all raised as high) |
| **total** | **51** | **10** | **77** | **141** |

Severity changes from the raw reports: C2-4 and C1-1 critical → high (rare trigger / no
object loss); A-3, A-4, E1-6, G-2, G-3 high → medium; B2-9/B-13 merged at medium.

Failing tests: see "Tests added" below. Each is `#[ignore = "review R-<n>: …"]`; run with
`cargo test -p <crate> … -- --ignored`.

### Top 10 confirmed issues
1. **R-1** Undo last commit on a detached root commit deletes `.git/HEAD`; the repo stops opening.
2. **R-8** Selecting a repo deletes a running commit's temp index; Git then commits an empty tree (every file deleted on the branch).
3. **R-2** Discarding a deleted file whose path is now a directory silently deletes the untracked files in it; nothing is backed up.
4. **R-5** A failed "Leave changes" branch switch restores the stash without `--index` and drops it: staged content is lost.
5. **R-3** Aborting a conflicted stash restore deletes the *target* of a restored symlink (and leaves the link).
6. **R-4** Aborting a conflicted stash restore deletes the user's own untracked file that the stash failed to restore.
7. **R-9** Operation completions act on whichever repo is selected when they finish (drafts, Undo banner, pending sync, `run_confirmed` rebase, `switch_to`).
8. **R-10** Undo last commit in a shallow clone treats the boundary as a root commit and deletes the branch ref.
9. **R-16** Repo-scoped prompts survive a repo switch; confirming "discard without backup" discards the same paths in the other repo.
10. **R-17** A `remote:` line can make the app offer "Trust this folder" for `*`, which runs `git config --global --add safe.directory *`.

### Tests added
12 tests, all `#[ignore]`d, all fail on the current code as expected (the normal suites stay
green: git 32+16+11, platform 16, state 5+13). The two timing-based controller tests (R-8,
R-9) failed the same way in 3 out of 3 runs.

| Test | R-id | Location | Failure observed |
|---|---|---|---|
| `undo_detached_root_commit_keeps_head` | R-1 | crates/git/tests/commit.rs | ".git/HEAD was deleted" |
| `discard_of_file_replaced_by_directory_keeps_untracked_contents` | R-2 | crates/state/tests/controller.rs | "f/notes.txt is gone and no backup holds it" |
| `stash_abort_keeps_symlink_target` | R-3 | crates/state/tests/controller.rs | `notes.txt` read back empty (deleted) |
| `failed_switch_rollback_keeps_staged_content` | R-5 | crates/state/tests/controller.rs | `:a.txt` is HEAD's content, not "staged version" |
| `reselecting_repo_during_commit_keeps_temp_index` | R-8 | crates/state/tests/controller.rs | HEAD tree is empty (`ls-tree` → "") |
| `commit_completion_does_not_touch_other_repo` | R-9 | crates/state/tests/controller.rs | B shows `Undo { summary: "In A" }` |
| `undo_in_shallow_clone_keeps_branch` | R-10 | crates/git/tests/commit.rs | `refs/heads/main` deleted (None) |
| `rename_selection_does_not_commit_recreated_old_path` | R-11 | crates/git/tests/commit.rs | HEAD contains unselected `old.txt` |
| `discard_prompt_does_not_follow_repo_switch` | R-16 | crates/state/tests/controller.rs | B's `notes.txt` reset to "B committed" |
| `dubious_ownership_ignores_remote_lines` | R-17 | crates/git/src/errors.rs (unit) | `DubiousOwnership Some("*")` |
| `resolve_inside_rejects_missing_file_under_symlink` | R-18 | crates/platform/src/url.rs (unit, unix) | resolved to `<tmp>/link/new.desktop` |
| `redacts_userinfo_with_quote` | R-19 | crates/platform/src/redact.rs (unit) | `https://u:pa'ss@host…` unchanged |

Run: `cargo test -p gh-rustop-git --test commit -- --ignored`,
`cargo test -p gh-rustop-state --test controller -- --ignored`,
`cargo test -p gh-rustop-git --lib -- --ignored`, `cargo test -p gh-rustop-platform --lib -- --ignored`.

---

## Critical

### R-1 · critical · CONFIRMED · Undo on a detached root commit deletes `.git/HEAD`
- Sources: B-1
- Where: crates/git/src/commit.rs:321-327
- Defect / failure scenario: `undo_last_commit` runs `git update-ref -d HEAD` whenever `HEAD^` doesn't resolve, without checking that HEAD is symbolic. On a detached HEAD that deletes the `HEAD` file itself; the following `git rm --cached` fails and every later Git call says "not a git repository" until HEAD is recreated by hand.
- Evidence: scratch repo: `checkout --detach` on the root commit, `update-ref -d HEAD` exits 0, `.git/HEAD` is gone, `git status` → "not a git repository". Test `undo_detached_root_commit_keeps_head` (crates/git/tests/commit.rs).
- Fix direction: refuse Undo (or use `reset --soft` semantics) unless HEAD is a symbolic ref to an unborn-able branch.

### R-2 · critical · CONFIRMED · Discard deletes untracked files in a directory that replaced a tracked file
- Sources: B2-1
- Where: crates/state/src/changes.rs:514-523; crates/git/src/ops.rs:541-543
- Defect / failure scenario: tracked file `f` is replaced by a directory holding untracked `f/notes.txt`; discarding the deletion of `f` runs `git checkout HEAD -- f`, which removes the directory and its untracked contents. `backup_files` skips `f` because it isn't a regular file, so nothing is recoverable.
- Evidence: scratch repo: `git checkout -q HEAD -- f` exits 0 and `f/notes.txt` is gone. Test `discard_of_file_replaced_by_directory_keeps_untracked_contents` (crates/state/tests/controller.rs).
- Fix direction: refuse or back up recursively when the worktree path is a directory (or a symlink), before checking out.

### R-3 · critical · CONFIRMED · Stash Abort deletes a restored symlink's target
- Sources: C2-1
- Where: crates/state/src/conflicts.rs:143-149; crates/platform/src/url.rs:209-223
- Defect / failure scenario: Abort removes each restored untracked path via `resolve_inside`, which canonicalises (follows symlinks). For a restored untracked symlink pointing at an ignored file inside the repo, the ignored file is deleted and the dangling link stays.
- Evidence: traced `abort_operation` → `resolve_inside` → `std::fs::canonicalize` → `remove_file(target)`. Test `stash_abort_keeps_symlink_target` (crates/state/tests/controller.rs).
- Fix direction: join the path lexically and `symlink_metadata`-check it; remove the link itself, never a canonicalised target.

### R-4 · critical · CONFIRMED · Stash Abort deletes an untracked file the stash never restored
- Sources: C2-2
- Where: crates/state/src/branches.rs:295-300; crates/state/src/conflicts.rs:143-149
- Defect / failure scenario: Abort assumes every path in the stash's untracked parent was restored. Git refuses to overwrite an existing untracked file ("already exists, no checkout") but still applies the tracked part and conflicts. If the user's own copy of that file exists (e.g. now ignored, so the clean check passed), Abort deletes it.
- Evidence: scratch repo: stash with untracked `local.env` + edit; later commit `.gitignore` with `local.env` and create a new one; `stash apply` → conflict on `a.txt`, "could not restore untracked files", `local.env` still the user's. The app's Abort then unlinks it.
- Fix direction: record which untracked paths actually appeared (absent before, present after) and only remove those.

### R-5 · critical · CONFIRMED · Failed branch switch with "Leave changes" loses staged content
- Sources: C2-3
- Where: crates/state/src/branches.rs:84-110; crates/git/src/ops.rs:356-370
- Defect / failure scenario: the rollback after a failed checkout runs `git stash apply <oid>` without `--index`, then drops the stash with no backup. A file staged as v1 with v2 in the worktree comes back as v2 with nothing staged; v1 only survives as a dangling blob.
- Evidence: traced the rollback path; checkout can fail e.g. when the target branch is checked out in another worktree. Test `failed_switch_rollback_keeps_staged_content` (crates/state/tests/controller.rs).
- Fix direction: `stash apply --index`, and keep the stash (or back it up) unless the restore is verified.

### R-6 · critical · PLAUSIBLE · PowerShell injection via typographic quotes in Recycle Bin path
- Sources: E1-1, E1b-1
- Where: crates/platform/src/launch.rs:407-419
- Defect / failure scenario: Windows "Remove repo → Recycle Bin" builds a `-Command` script with the path in single quotes, escaping only U+0027. PowerShell also ends single-quoted strings at U+2018/2019/201A/201B, so a folder named `x’;<code>;’` runs code; a name like `Editor’s notes` just fails.
- Evidence: code matches the claim; Windows-only, not exercised here.
- Fix direction: pass the path out of band (env var or argument with `-File`), or call `IFileOperation`/`SHFileOperationW` directly.

### R-7 · critical · PLAUSIBLE · Windows instance/helper pipes: default DACL, spoofable name, no timeouts
- Sources: E1-2, E1b-6, E1b-7, G-9
- Where: crates/platform/src/ipc.rs:113-138, :155-165, :295-316; crates/bench/src/measure.rs:98
- Defect / failure scenario: pipes use the default DACL, the instance pipe name comes from `USERNAME` (not the SID), and neither side has read timeouts. Another local user can pre-create the pipe and receive the victim's argv/cwd, or idle on it and block the single-threaded `serve` and the forwarder forever. Same-name accounts collide, and the bench's temp profile forwards fixture paths into a running app.
- Evidence: code matches; Windows-only, not exercised.
- Fix direction: SID-based name, explicit DACL for the current SID, `FILE_FLAG_FIRST_PIPE_INSTANCE`, verify the server's owner, bounded reads.

## High

### R-8 · high · CONFIRMED · Selecting a repo deletes an in-flight commit's temp index → empty-tree commit
- Sources: X-1, B2-2
- Where: crates/state/src/repos.rs:355; crates/git/src/commit.rs:84-91, :151, :232-236
- Defect / failure scenario: `select_repo` runs `cleanup_temp_indexes` outside the write queue. Switching away and back while a commit's pre-commit hook runs deletes its `gh-rustop-index-*`; Git re-reads the missing index after the hook and commits an empty tree (every file deleted), exit 0. Without a hook, read-tree/add/apply fail at random.
- Evidence: scratch repo: hook `rm -f "$GIT_INDEX_FILE"` → `git commit` succeeds with "2 files changed, 2 deletions". Test `reselecting_repo_during_commit_keeps_temp_index` (crates/state/tests/controller.rs).
- Fix direction: only clean temp indexes inside the repo's write queue (or only at startup), and never ones younger than the current process.

### R-9 · high · CONFIRMED · Operation completions act on whichever repo is selected
- Sources: B-5, B2-4, D-1, E1b-3
- Where: crates/state/src/controller.rs:327-336; changes.rs:340-375; branches.rs:347-350; links.rs:176-193; sync.rs, github.rs, conflicts.rs, history.rs callbacks
- Defect / failure scenario: `run_op` always calls `done(e, r)`, and callbacks use `e.repo()`/`e.repo_mut()`. Commit in A then switching to B clears B's draft and selection, shows A's Undo banner on B (clicking it undoes B's commit) and stores A's pending sync under B. "Stash and continue" in A completes with `run_confirmed(then)` on B (e.g. rebases B with no clean/pushed check); link fetches call `switch_to` in B.
- Evidence: traced `run_op` → `done` with no repo-id check; commit callback at changes.rs:341-353. Test `commit_completion_does_not_touch_other_repo` (crates/state/tests/controller.rs).
- Fix direction: pass the op's repo id to `done` and make callbacks no-ops (or store-only) when it isn't current.

### R-10 · high · CONFIRMED · Undo last commit in a shallow clone deletes the branch
- Sources: B2-3
- Where: crates/git/src/commit.rs:310, :321-334
- Defect / failure scenario: an unresolvable `HEAD^` is taken to mean "root commit". At a shallow boundary the parent is just missing, so Undo runs `update-ref -d HEAD` (deleting the checked-out branch) and `rm --cached` of every file in the tip.
- Evidence: scratch `--depth=1` clone: `rev-parse --verify -q HEAD^` exits 1. Test `undo_in_shallow_clone_keeps_branch` (crates/git/tests/commit.rs).
- Fix direction: decide "root" from the commit's parent list (`rev-list --parents`) / `.git/shallow`, and refuse at a shallow boundary.

### R-11 · high · CONFIRMED · Whole-file selection of a rename/copy commits unselected changes to the source path
- Sources: B-4, B2-8
- Where: crates/state/src/changes.rs:309; crates/git/src/commit.rs:161-173, :204-210
- Defect / failure scenario: `old_path` goes into `git add --all` and `expected_paths`, so the step-4 check accepts anything at the old path. After `git mv old new` and recreating `old` (untracked, e.g. secrets), checking only `new` commits `old` too; with copy detection, checking a copy stages edits to its unchecked source.
- Evidence: traced; the selection built by `commit()` carries `f.old_path` for renames and copies. Test `rename_selection_does_not_commit_recreated_old_path` (crates/git/tests/commit.rs).
- Fix direction: for renames stage only the deletion of the old path (`git rm --cached`), never `add` it; for copies don't include the source at all.

### R-12 · high · CONFIRMED · Stale line selection on a non-open file is committed
- Sources: B-2, B2-10
- Where: crates/state/src/repos.rs:527-530; crates/state/src/changes.rs:138-146, :310-313; crates/git/src/commit.rs:181-197
- Defect / failure scenario: refresh only re-fingerprints the open diff. A partial selection on another file keeps its old diff snapshot; the patch applies to HEAD and verification compares against the same snapshot, so a line that no longer exists (e.g. `2_buggy` after the file became `2_fixed`) is committed.
- Evidence: traced `apply_status` → `load_diff(selected)` only; `commit()` uses `FileSel::Lines { diff, .. }` as stored.
- Fix direction: on refresh, reset `Lines` selections to `All` for any file whose status entry changed, or re-verify against the current worktree diff at commit time.

### R-13 · high · CONFIRMED · PR link force-fetches over local `pr/N` with no backup
- Sources: X-2, E1b-2, E1-9 (second half)
- Where: crates/state/src/links.rs:137-142, :166-180
- Defect / failure scenario: when the PR isn't in the loaded list (signed out, list not loaded yet), the link runs `git fetch <remote> +refs/pull/N/head:refs/heads/pr/N`: forced, no backup, no check for local commits. Unpushed work on `pr/N` is silently reset.
- Evidence: refspec at links.rs:175; no `with_backup` on this path (contrast `checkout_pr`).
- Fix direction: fetch into a remote-tracking/temporary ref, then fast-forward or ask; back up the old tip.

### R-14 · high · CONFIRMED · Stash restore over an index-only file, then Abort, wipes its only copy
- Sources: C2-4 (was critical)
- Where: crates/state/src/history.rs:397-404; crates/git/src/conflict.rs:254
- Defect / failure scenario: the clean check ignores `IndexOnly` (status `AD`: staged new file, worktree copy deleted). A conflicting stash restore proceeds, and Abort's `git reset --merge` drops that index entry — the blob is only dangling afterwards.
- Evidence: scratch repo: `AD staged.txt`, `stash apply` conflicts on another file, `reset --merge` → `ls-files -s` no longer lists `staged.txt`.
- Fix direction: treat any index≠HEAD entry as dirty for stash restore, or snapshot the index before applying.

### R-15 · high · CONFIRMED · Undo/Restore moves a branch checked out in a linked worktree
- Sources: C1-1 (was critical)
- Where: crates/state/src/changes.rs:407, :577-624
- Defect / failure scenario: only the cached current branch of this worktree is reset; every other ref goes through `update-ref --stdin`, which doesn't care that `feature` is checked out in worktree `wt`. Restoring rewinds `feature` under `wt`, whose index/worktree then show the reverse diff as changes. `current` is also read from cached state before the queue (stale after an external checkout).
- Evidence: traced; no worktree check before `update-ref`. The stale-`current` half is timing-dependent.
- Fix direction: list worktrees (`git worktree list --porcelain`) and refuse/redirect refs checked out elsewhere; read HEAD inside the op.

### R-16 · high · CONFIRMED · Repo-scoped prompts survive a repo switch and apply to the new repo
- Sources: D-5
- Where: crates/state/src/repos.rs:327-334; crates/state/src/branches.rs:335-361; changes.rs:232
- Defect / failure scenario: `deselect_repo` doesn't clear `state.prompt`, and prompts like `DiscardWithoutBackup { paths }`, `SwitchWithChanges`, `ForcePush`, `StashBeforeOperation` carry no repo id. Raise "discard without backup" for `notes.txt` in A, switch to B, confirm → B's `notes.txt` is discarded with no backup.
- Evidence: traced `confirm_prompt` → `discard_files(paths, false)` on `self.repo()`. Test `discard_prompt_does_not_follow_repo_switch` (crates/state/tests/controller.rs).
- Fix direction: tag prompts with the repo id and clear them on `deselect_repo`.

### R-17 · high · CONFIRMED · `remote:` output can trigger "Trust this folder" for `*`
- Sources: A-1
- Where: crates/git/src/errors.rs:155-158; crates/git/src/ops.rs:632-635; crates/ui/src/app_view.rs:688
- Defect / failure scenario: `classify` matches "detected dubious ownership in repository at '" anywhere in stderr, including server-sent `remote:` lines, and takes the quoted text as the path. A malicious remote can make the error banner offer "Trust this folder" for `*`; clicking it runs `git config --global --add safe.directory *`, disabling the check for every repo. The banner doesn't show the path.
- Evidence: traced classify → `ErrorFix::Git(TrustFolder, Some(p))` → `ops::trust_folder`. Test `dubious_ownership_ignores_remote_lines` (crates/git/src/errors.rs).
- Fix direction: only match a local `fatal:` line, reject `*`/non-absolute paths, and show the exact path in the confirmation.

### R-18 · high · CONFIRMED · `resolve_inside` lets a missing file under a symlinked directory escape the repo
- Sources: E1-3, E1b-8
- Where: crates/platform/src/url.rs:207-223; crates/state/src/links.rs:150-161
- Defect / failure scenario: when `canonicalize` fails (leaf missing, or dangling symlink) the function falls back to a lexical check of the joined path. A tracked symlink `link -> ~/.config/autostart` plus a link `?filepath=link/new.desktop` passes, and the editor is opened on a path outside the repo.
- Evidence: traced; the fallback never canonicalises the deepest existing ancestor. Test `resolve_inside_rejects_missing_file_under_symlink` (crates/platform/src/url.rs).
- Fix direction: canonicalise the longest existing prefix and re-check containment; reject dangling symlinks.

### R-19 · high · CONFIRMED · Redaction misses credentials containing `'` or `"`
- Sources: E2-1 (confirmed by orchestrator)
- Where: crates/platform/src/redact.rs:43-60; crates/app/src/logging.rs:94; crates/git/src/runner.rs:312
- Defect / failure scenario: `redact_userinfo` ends the authority at `'`/`"`, which are legal in user-info, so `https://u:pa'ss@host` keeps the password in debug logs, diagnostics and crash-report log tails.
- Evidence: re-read redact.rs:43-60. Test `redacts_userinfo_with_quote` (crates/platform/src/redact.rs).
- Fix direction: end the authority only at `/`, `?`, `#` or whitespace, and redact everything before the last `@`.

### R-20 · high · CONFIRMED · `GitRunner::run` hangs while a grandchild holds the output pipes
- Sources: A-2
- Where: crates/git/src/runner.rs:302-308
- Defect / failure scenario: `run` reads stdout to EOF before `wait()` and awaits the stderr task to EOF with no deadline after the child exits. A hook that backgrounds a process, an SSH `ControlPersist` master or a credential daemon that inherits the pipes keeps `run` (and the repo's write queue) blocked until that process exits.
- Evidence: traced; EOF only arrives when every holder closes the pipe. Not given a test (would need a slow, timing-bounded test).
- Fix direction: `wait()` concurrently and stop reading a short grace period after exit; put Git in its own process group / Job Object.

### R-21 · high · CONFIRMED · Empty-diff files misclassified as "index only" and made uncommittable
- Sources: B-3, B2-12
- Where: crates/state/src/changes.rs:135-149, :172-178; crates/git/src/diff.rs:142-144
- Defect / failure scenario: any non-untracked, non-added file with no hunks and no mode change is marked `index_only` when its diff opens: selection cleared, checkbox disabled. Hits pure renames, pure copies, deleting a 0-byte tracked file (`new_mode == 0` so `mode_changed()` is false) and whitespace-only edits with "Hide whitespace" on.
- Evidence: traced `apply_diff` condition and `mode_changed`.
- Fix direction: use only `fc.kind == IndexOnly` (status already knows), not "diff is empty".

### R-22 · high · CONFIRMED · Type change (file → symlink) shifts every later file's patch
- Sources: B-6, B2-15
- Where: crates/git/src/diff.rs:335-344; crates/git/src/patch.rs:65-67
- Defect / failure scenario: raw entries and `diff --git` sections are paired by index, but a type change has one raw entry and two sections (delete + add). In a multi-file diff the next file shows the symlink's section and the last file loses its patch; for a single file the target side is dropped.
- Evidence: scratch repo `--patch-with-raw`: `T f`, `M g`, then three sections (f delete, f add, g).
- Fix direction: pair sections to raw entries by path (and merge the two sections of a `T` entry).

### R-23 · high · CONFIRMED · Undo banner undoes whatever is at HEAD, not the commit it was shown for
- Sources: B2-5
- Where: crates/state/src/changes.rs:350-353, :381-398; crates/git/src/commit.rs:307-338
- Defect / failure scenario: `UndoBanner::Commit` stores only the summary; the action is `UndoLastCommit`, which soft-resets current HEAD. Commit A in the app, commit B in a terminal, click Undo on A's banner → B is undone and B's message put in the box.
- Evidence: traced.
- Fix direction: store the commit id in the banner and refuse if HEAD isn't it.

### R-24 · high · CONFIRMED · `diff.ignoreSubmodules=all` hides committed gitlinks from the index sync
- Sources: B2-11
- Where: crates/git/src/commit.rs:124-135, :248-250
- Defect / failure scenario: `changed_paths` uses `git diff --name-only`, which honours `diff.ignoreSubmodules`, while status overrides it. A committed submodule bump isn't in `committed`, so the real index keeps the old gitlink and status shows a staged revert of the submodule.
- Evidence: scratch repo: `git -c diff.ignoreSubmodules=all diff --name-only HEAD~1 HEAD` prints nothing for the bumped submodule.
- Fix direction: pass `--ignore-submodules=none` to these diffs.

### R-25 · high · CONFIRMED · Squash/reword message lost when the rebase stops on a conflict
- Sources: C1-3
- Where: crates/git/src/rebase.rs:147-192; crates/git/src/conflict.rs:220-222
- Defect / failure scenario: on conflict `run_plan` leaks the prepared folder but never persists its path; `continue_operation` runs `rebase --continue` without `GH_RUSTOP_EDITOR_MESSAGES`, so the helper falls back to Git's template and the user's message (e.g. `#123 combined`) is gone. `cleanup_prepared` has no callers, so `gh-rustop-rebase-*` folders pile up.
- Evidence: grep: `MESSAGES_ENV` only set in `run_plan`; `cleanup_prepared` unused.
- Fix direction: store the messages dir in the operation record and pass it on continue; call `cleanup_prepared` after the rebase ends.

### R-26 · high · CONFIRMED · Backup records `new = old` when the op stops on a conflict
- Sources: C1-4
- Where: crates/state/src/changes.rs:56-67; crates/git/src/backup.rs:81-98
- Defect / failure scenario: `with_backup` records each ref's new value as soon as `f()` returns, also when a rebase paused before moving the branch. After Continue the record is never updated: no Undo is offered, and Undo from the list fails "has changed since". Failed ops leave useless `old == new` backups that count toward the cap.
- Evidence: traced.
- Fix direction: record `new` when the operation actually finishes (after continue), and drop no-op backups.

### R-27 · high · CONFIRMED · Restoring an Amend backup leaves later commits' paths staged
- Sources: C1-5
- Where: crates/state/src/changes.rs:589-597
- Defect / failure scenario: Restore does `reset --soft <old>` and unstages only `git diff old new`. If HEAD has moved past `new` (commit C3 after the amend), C3's paths stay staged. If `new` is `None`, `git diff <old> ""` fails.
- Evidence: traced.
- Fix direction: unstage `git diff <old> HEAD` (computed before the reset) and handle a missing `new`.

### R-28 · high · CONFIRMED · Deleting an annotated tag backs up the commit, not the tag object
- Sources: C1-6
- Where: crates/git/src/backup.rs:45-47; crates/state/src/history.rs:383
- Defect / failure scenario: `current()` resolves `<ref>^{}`, peeling tags. Restore after DeleteTag recreates a lightweight tag; the tag object (message, tagger, signature) is unreferenced and lost at the next gc.
- Evidence: traced; the peel is in `current()` used by `create`.
- Fix direction: back up `rev-parse <ref>` (unpeeled) and compare unpeeled values in `moved_ref`.

### R-29 · high · CONFIRMED · History search clones the whole result list per batch
- Sources: C1-8
- Where: crates/state/src/history.rs:199-207
- Defect / failure scenario: each 500-commit batch clones the accumulated `Vec` on the controller task — quadratic in matches (a common query on 1.3 M commits copies tens of GB). Batches are matched by query text only, so `foo` → `fo` → `foo` appends stale batches from the first search (duplicates).
- Evidence: traced.
- Fix direction: `Arc::make_mut` or a chunked list, and a search generation id.

### R-30 · high · CONFIRMED · Force-push confirmation pushes whatever branch is current at confirm time
- Sources: C2-5
- Where: crates/state/src/sync.rs:233-259
- Defect / failure scenario: the prompt keeps only the expected upstream OID; `force_push` reads the current branch on confirm. If HEAD switched (externally) to another branch tracking the same remote branch, the lease still matches and that branch is force-pushed.
- Evidence: traced; narrow trigger.
- Fix direction: store the local branch name in the prompt and refuse if it changed.

### R-31 · high · CONFIRMED · "Also delete on the remote" doesn't back up the remote branch
- Sources: C2-6
- Where: crates/state/src/branches.rs:193-205
- Defect / failure scenario: only `refs/heads/<b>` is backed up; `push --delete` also removes `refs/remotes/origin/<b>`. If the remote branch was ahead, its commits are unreachable from any backup.
- Evidence: traced.
- Fix direction: include the remote-tracking ref in the backup.

### R-32 · high · CONFIRMED · Conflict scan treats a file with only `=======`/`>>>>>>>` as resolved
- Sources: C2-7
- Where: crates/git/src/conflict.rs:129-151
- Defect / failure scenario: mid/close markers count only after an opening marker; deleting just `<<<<<<< HEAD` makes the file "resolved", and Continue commits both versions plus delimiters.
- Evidence: traced `has_conflict_markers`.
- Fix direction: any marker line of the right size at line start means unresolved.

### R-33 · high · CONFIRMED · Conflict scan follows symlinks
- Sources: C2-8
- Where: crates/git/src/conflict.rs:171-175
- Defect / failure scenario: `std::fs::read(wd.join(path))` reads a conflicted symlink's target; both sides retargeting to plain-text files show as resolved and Continue stages "ours".
- Evidence: traced.
- Fix direction: `symlink_metadata` first; treat symlinks as NeedsSide.

### R-34 · high · CONFIRMED · `pull.rebase=no/off/0` selects rebase
- Sources: C2-9 (confirmed by orchestrator); related X-6
- Where: crates/state/src/sync.rs:126-142
- Defect / failure scenario: only the literal `false` maps to merge; Git's other false spellings rewrite local commits by rebasing. The value is read with a synchronous `std::process::Command` on the controller task.
- Evidence: re-read sync.rs:141-142.
- Fix direction: `git config --type=bool-or-str` through `GitRunner`, async.

### R-35 · high · CONFIRMED · Database open failure silently falls back to in-memory
- Sources: D-2
- Where: crates/state/src/controller.rs:73-78; crates/store/src/db.rs:69-97
- Defect / failure scenario: no `busy_timeout`; any `Store::open` error (transient lock, permissions, corruption) becomes an in-memory DB with no message. The app shows no repos and loses everything recorded during the session (backups, pending syncs, drafts).
- Evidence: `.or_else(|_| Store::open_in_memory())` at controller.rs:78; no busy pragma in db.rs.
- Fix direction: set a busy timeout, retry, and show an error instead of silently switching.

### R-36 · high · CONFIRMED · Overwriting a pending helper prompt hangs Git for 10 minutes
- Sources: D-3
- Where: crates/state/src/controller.rs:138-143, :650-669 and every direct `state.prompt = …`
- Defect / failure scenario: Askpass/EditMessage park a reply sender in `pending_helpers`. Code that sets `state.prompt` directly (links, other prompts) drops the prompt without answering; the helper thread waits `recv_timeout(600 s)` and the repo's queue is blocked.
- Evidence: traced; only `answer_helper` removes entries.
- Fix direction: route all prompt changes through one function that cancels a pending helper prompt (or queue prompts).

### R-37 · high · CONFIRMED · Removing a repo races its queue and orphans discard backups
- Sources: D-4
- Where: crates/state/src/repos.rs:299-325
- Defect / failure scenario: `move_to_trash` runs in `spawn_blocking` outside the write queue, so it can trash the folder under a running commit/rebase. `discarded/<repo-id>/` stays on disk forever because pruning walks only DB rows, which the remove cascades away.
- Evidence: traced.
- Fix direction: run removal through the queue; delete the discard folder with the repo.

### R-38 · high · CONFIRMED · "Create repository" with "Publish to GitHub" never publishes
- Sources: D-6
- Where: crates/state/src/repos.rs:826-832, :254-258; crates/state/src/github.rs:381-386
- Defect / failure scenario: `add_local_repo_then` calls `then` right after `select_repo`, which has just set `state.repo = None` (open is async), so `publish_repo` returns at `let Some(r) = self.repo() else { return }` with no error.
- Evidence: traced.
- Fix direction: run `then` after the repo is opened (callback from `select_repo` completion).

### R-39 · high · CONFIRMED · PR links use the loaded PR list without checking which repo it belongs to
- Sources: E1b-4
- Where: crates/state/src/links.rs:137-139; crates/state/src/github.rs:415-424
- Defect / failure scenario: the link matches the remote but checks `r.prs.list` by number only; the list comes from `upstream` if present. A link to fork PR #12 checks out the parent's PR #12.
- Evidence: traced.
- Fix direction: keep the PR list's owner/repo and require it to equal the link's.

### R-40 · high · CONFIRMED · Device Flow isn't cancelled by PAT sign-in or sign-out
- Sources: E2-2
- Where: crates/state/src/github.rs:75-90, :214-236
- Defect / failure scenario: only `start_device_flow` cancels the previous task. Completing a stale Device Flow after signing in with a PAT (or signing out) replaces the account and stores its token.
- Evidence: grep: `cancel_device_flow` called only from `start_device_flow` and the explicit action.
- Fix direction: cancel in `sign_in_with_token` and `sign_out`.

### R-41 · high · CONFIRMED · Branch header matches PRs by head branch name only
- Sources: E2-3
- Where: crates/state/src/model.rs:270-274; crates/state/src/github.rs:541
- Defect / failure scenario: the first PR whose `head_ref` equals the upstream branch name wins, ignoring head repo, and can win before the explicit `pr/<n>` match. Two forks' `fix` branches → wrong checks shown and re-run targets the other PR.
- Evidence: traced.
- Fix direction: match on head repo + branch; prefer `pr/<n>`.

### R-42 · high · CONFIRMED · Any `upstream` remote is treated as the fork parent
- Sources: E2-4
- Where: crates/state/src/github.rs:415-424, :473
- Defect / failure scenario: a non-fork project with `upstream` pointing at an unrelated repo shows that repo's PRs and checks out its branches. The F7 per-repo base override isn't implemented.
- Evidence: traced `pr_base`.
- Fix direction: verify `parent` via the API, add the override.

### R-43 · high · CONFIRMED · Enter confirms a hidden local modal instead of the visible prompt
- Sources: F-1
- Where: crates/ui/src/dialogs.rs:351-360, :621-624
- Defect / failure scenario: rendering gives controller prompts priority; `modal_confirm` gives the local modal priority. With "Discard changes" open and a prompt arriving on top, Enter on the visible prompt sends `DiscardFiles`.
- Evidence: traced both functions.
- Fix direction: dispatch Enter to whatever is rendered.

### R-44 · high · CONFIRMED · Discard Lines applies saved indices to whatever diff is current
- Sources: F-2
- Where: crates/ui/src/dialogs.rs:169-180, :508; crates/state/src/changes.rs:260-266
- Defect / failure scenario: the dialog stores line indices; after an external edit and auto-refresh, confirm discards whatever lines now sit at those indices.
- Evidence: traced; no fingerprint check in `discard_lines`.
- Fix direction: carry the diff fingerprint and refuse on mismatch.

### R-45 · high · CONFIRMED · Split-view drag selects a unified-index range
- Sources: F-3
- Where: crates/ui/src/diff.rs:456-528
- Defect / failure scenario: `finish_drag` selects `min..=max` of unified indices; in split view rows interleave deletions/additions differently, so lines not visually in the drag are toggled.
- Evidence: traced.
- Fix direction: map split rows to the set of unified indices they show.

### R-46 · high · CONFIRMED · A drag released outside the diff applies to the next file
- Sources: F-4
- Where: crates/ui/src/diff.rs:376-380, :517-524
- Defect / failure scenario: mouse-up is only handled over the diff; the drag state has no file identity, so the next mouse-up in any diff applies the old range to the new file.
- Evidence: traced.
- Fix direction: `on_mouse_up_out`/window-level release, and store the path with the drag.

### R-47 · high · CONFIRMED · "Start from the default branch" checkbox has no effect
- Sources: F-5 (confirmed by orchestrator)
- Where: crates/ui/src/dialogs.rs:420-426, :812-829
- Defect / failure scenario: every entry point opens New Branch with `from_current: true`, so `from_current || !flag` is always true.
- Evidence: re-read.
- Fix direction: open with `from_current: false` where the checkbox is shown.

### R-48 · high · PLAUSIBLE · ParentMismatch "Undo commit" drops the other tool's commit
- Sources: B2-6
- Where: crates/git/src/commit.rs:225-245; crates/state/src/changes.rs:369-373
- Defect / failure scenario: if another tool commits X between the HEAD check and `git commit --amend`, the app amends X with a tree built from C and warns; the warning's Undo resets to X's parent, losing X.
- Evidence: code matches; needs a race of a few ms.
- Fix direction: Undo to the recorded pre-commit tip, not `HEAD~1`.

### R-49 · high · PLAUSIBLE · Pending-sync retry TOCTOU
- Sources: B2-7
- Where: crates/git/src/commit.rs:280-291
- Defect / failure scenario: retry validates `ls-files -s` and then runs a separate `reset`; staging by another process in between is overwritten.
- Evidence: code matches; timing-dependent.
- Fix direction: hold `index.lock` across check and update (e.g. `update-index --index-info` with expected values).

### R-50 · high · PLAUSIBLE · Write queue isn't FIFO; `busy` is cleared while another op runs
- Sources: D-7
- Where: crates/state/src/controller.rs:301-342
- Defect / failure scenario: the queue lock is taken inside a freshly spawned task, so two back-to-back ops can start in either order on the 2-worker runtime. The second op overwrites `busy`; the first's completion sets `busy = None` while the second still runs (that part is certain).
- Evidence: code matches; ordering depends on scheduler timing.
- Fix direction: enqueue synchronously (per-repo mpsc worker) and count in-flight ops.

### R-51 · high · PLAUSIBLE · Windows Terminal splits the repo path at `;`
- Sources: E1-4
- Where: crates/platform/src/launch.rs:112-114, :263-268
- Defect / failure scenario: `wt.exe -d <path>` treats `;` as a subcommand separator; a repo at `C:\repos\a;new-tab …` runs extra `wt` subcommands.
- Evidence: Windows-only.
- Fix direction: `-d .` with `current_dir`, or escape `;` as `\;`.

### R-52 · high · PLAUSIBLE · `.git.` / `.git ` and `.git.git` bypass link path checks on Windows
- Sources: E1-5
- Where: crates/platform/src/url.rs:139-160, :183-205
- Defect / failure scenario: Win32 strips trailing dots/spaces, so `?filepath=.git./config` opens `.git\config`; `…/o/.git.git` pre-fills a clone destination named `.git`.
- Evidence: Windows-only normalisation.
- Fix direction: reject components that equal `.git` after trimming dots/spaces, case-insensitively; reject repo name `.git`.

### R-53 · high · PLAUSIBLE · URL-scheme ownership detection is unreliable
- Sources: E1-7, E1b-10
- Where: crates/platform/src/scheme.rs:25-41, :176-215; crates/state/src/links.rs:209-215
- Defect / failure scenario: Windows reads only HKCU and decides "ours" by substring `gh-rustop` (shadowing HKLM handlers, deleting another app's handler on unregister); Linux treats an `xdg-mime` failure as "Nobody" and registers.
- Evidence: Windows registry and xdg-mime failure not exercised.
- Fix direction: query HKCR effective handler, compare the exact command; treat query failure as unknown.

### R-54 · high · PLAUSIBLE · Unix runtime dir accepted without owner/permission checks
- Sources: E1-8, E1b-5
- Where: crates/platform/src/dirs.rs:64-86; crates/platform/src/ipc.rs:85-95, :275-276
- Defect / failure scenario: `XDG_RUNTIME_DIR`/`GH_RUSTOP_RUNTIME_DIR` only need `is_dir()`; a shared dir lets another user squat the socket/lock or race the bind→chmod window. The `/tmp` fallback's `exists()`→`create()` fails with `AlreadyExists` on simultaneous first launches.
- Evidence: code matches; depends on environment/timing.
- Fix direction: apply the owner + 0700 check to every candidate; tolerate `AlreadyExists`; bind with a 0177 umask.

## Medium

### R-55 · medium · CONFIRMED · Cancelling a Git op leaves children and the stderr reader running
- Sources: A-3 (was high)
- Where: crates/git/src/runner.rs:241, :272-301
- Defect / failure scenario: `kill_on_drop` kills only `git`; helpers (`git-remote-https`, ssh, filters) keep running and the detached stderr task keeps calling the cancelled op's progress callback.
- Evidence: traced; no process group / Job Object; JoinHandles dropped without `abort()`.
- Fix direction: process group / Job Object, abort the reader tasks.

### R-56 · medium · CONFIRMED · Editor helper ignores `core.commentChar=auto`
- Sources: A-4 (was high)
- Where: crates/app/src/helpers.rs:107-109, :122
- Defect / failure scenario: `auto` falls back to `#`, so with auto the user's `#123` lines are stripped and Git's `;` comment lines are kept (and committed under `commit.cleanup=whitespace`). A `commentString=auto` also hides a configured `commentChar`.
- Evidence: traced; only on the fallback path (no prepared message).
- Fix direction: detect the char Git chose from the template, or pass `-c core.commentChar=#` when running Git.

### R-57 · medium · CONFIRMED · Lossy UTF-8 path decoding
- Sources: B2-9, B-13
- Where: crates/git/src/status.rs:118; crates/git/src/diff.rs:303; crates/git/src/commit.rs:134
- Defect / failure scenario: non-UTF-8 names become U+FFFD and then name a different (or no) file when passed back to Git.
- Evidence: `from_utf8_lossy` at each site.
- Fix direction: keep paths as bytes / `OsString` end to end.

### R-58 · medium · CONFIRMED · `.desktop` Exec quoting misses `%` and the second escaping layer
- Sources: E1-6, E1b-12 (was high)
- Where: crates/platform/src/scheme.rs:79-100
- Defect / failure scenario: a `%` in the exe path becomes a field code; backslashes get one escaping layer instead of two; newlines aren't rejected.
- Evidence: re-read `desktop_exec_quote`.
- Fix direction: escape `%`→`%%`, apply string-value escaping on top, reject control chars.

### R-59 · medium · CONFIRMED · CI actions referenced by mutable tags
- Sources: G-2 (was high)
- Where: .github/workflows/ci.yml:32-178
- Defect / failure scenario: release jobs run `dtolnay/rust-toolchain@stable`, `Swatinem/rust-cache@v2`, etc.; a moved tag changes what builds releases.
- Evidence: grep of `uses:`.
- Fix direction: pin full commit SHAs.

### R-60 · medium · CONFIRMED · Undo last commit makes no backup
- Sources: X-4
- Where: crates/state/src/changes.rs:381-397; crates/git/src/commit.rs:321-327
- Defect / failure scenario: no `with_backup`; undoing the only commit on a branch deletes the branch ref and its reflog.
- Evidence: traced.
- Fix direction: wrap in `with_backup`.

### R-61 · medium · PLAUSIBLE · CI token scope not restricted
- Sources: G-3 (was high)
- Where: .github/workflows/ci.yml (no `permissions:`; checkout persists credentials)
- Defect / failure scenario: with read/write repo defaults, build scripts in a same-repo PR can reuse the checkout token.
- Evidence: depends on repository settings.
- Fix direction: `permissions: contents: read`, `persist-credentials: false`.

### R-62 · medium · unverified · Post-op `update-index --refresh` runs outside the queue
- Sources: X-3
- Where: crates/state/src/repos.rs:729-741; controller.rs:330-343
- Defect / failure scenario: the refresh takes `index.lock` while the next queued write starts → spurious "index.lock exists".
- Evidence: not verified.
- Fix direction: run the refresh inside the op.

### R-63 · medium · unverified · Several writes bypass the per-repo queue
- Sources: X-5, C1-12
- Where: repos.rs:980-1010, :1034-1072, :1076-1101; changes.rs:282-288; backup.rs:101-108
- Defect / failure scenario: repo-scope identity, restore-discard, `.gitignore` edits and backup pruning run outside the queue; pruning also deletes the DB row when `delete_refs` fails, orphaning refs.
- Evidence: not verified.
- Fix direction: route through `run_op`; keep the row on failure.

### R-64 · medium · unverified · GitHub API strings reach refs/remotes unchecked
- Sources: X-7
- Where: crates/state/src/github.rs:334-336, :476, :497-526
- Defect / failure scenario: `headRefName`, fork URLs, `parent.clone_url` used with only `reject_option_like`.
- Evidence: not verified.
- Fix direction: `check-ref-format` and the §7.2 URL check.

### R-65 · medium · unverified · Discard backup skips staged-only content and symlinks
- Sources: X-8
- Where: crates/state/src/changes.rs:514-530
- Defect / failure scenario: `checkout HEAD --` resets index and worktree, but only regular worktree files are copied.
- Evidence: not verified (see R-2 for the directory case).
- Fix direction: back up index blobs and links too.

### R-66 · medium · unverified · Pending-sync retry only on repo open; automatic drop is silent
- Sources: B-7, B2-14
- Where: crates/state/src/changes.rs:438-463; repos.rs:381
- Defect / failure scenario: spec says every refresh; automatic Dropped/Err shows nothing.
- Evidence: not verified.
- Fix direction: retry on refresh; always notify on drop.

### R-67 · medium · unverified · `ls_files_stage` argv overflow; error swallowed
- Sources: B-8
- Where: crates/git/src/commit.rs:253, :271-277
- Defect / failure scenario: thousands of paths on Windows exceed 32 K; `unwrap_or_default` saves empty entries.
- Evidence: not verified.
- Fix direction: `--stdin`/pathspec file; propagate errors.

### R-68 · medium · unverified · Rename headers in partial patches aren't quoted
- Sources: B-9, B2-13
- Where: crates/git/src/patch.rs:54-56
- Defect / failure scenario: special characters in rename paths break `git apply`.
- Evidence: not verified.
- Fix direction: quote `rename from/to` like the other headers.

### R-69 · medium · unverified · `head_exists` derived from X; `git rm --cached` rows not reconciled
- Sources: B-10
- Where: crates/git/src/status.rs:154-167
- Defect / failure scenario: duplicate rows after `rm --cached`; discard deletes the file; intent-to-add shows as Modified.
- Evidence: not verified.
- Fix direction: use `m_head` to decide.

### R-70 · medium · unverified · Unstaged submodule diff hides the new SHA
- Sources: B-11
- Where: crates/git/src/diff.rs:369-373
- Defect / failure scenario: raw `new_oid` is zeros for worktree submodules.
- Evidence: not verified.
- Fix direction: parse `+Subproject commit`.

### R-71 · medium · unverified · Discard Lines ignores hide-whitespace; reverse patch on deleted file
- Sources: B-12
- Where: crates/state/src/changes.rs:260-280; patch.rs:48-73
- Defect / failure scenario: reverse patch built from `-w` diff; deleted-file header wrong.
- Evidence: not verified.
- Fix direction: same guard as `set_lines_selected`; fix header.

### R-72 · medium · unverified · Windows UNC/long paths break the sequence-editor path
- Sources: A-5
- Where: crates/git/src/repo.rs:69-85; runner.rs:332-337
- Defect / failure scenario: `\\?\` + slash conversion → `//?/UNC/...`.
- Evidence: not verified.
- Fix direction: strip verbatim prefix safely.

### R-73 · medium · unverified · `check_format` misparses `[extensions]`
- Sources: A-6
- Where: crates/git/src/repo.rs:96-116
- Defect / failure scenario: valueless key ends parsing; quotes/comments not handled; `relativeWorktrees` refused.
- Evidence: not verified.
- Fix direction: use gix config parser.

### R-74 · medium · unverified · Dubious-ownership path truncated at `'`
- Sources: A-7
- Where: crates/git/src/errors.rs:155-158
- Defect / failure scenario: `O'Brien` paths trust the wrong folder.
- Evidence: not verified (same code as R-17).
- Fix direction: take up to the last `'` on the line.

### R-75 · medium · unverified · Any `.lock` error classified as index.lock
- Sources: A-8
- Where: crates/git/src/errors.rs:171
- Defect / failure scenario: ref locks offer "Remove index.lock".
- Evidence: not verified.
- Fix direction: match `index.lock` only.

### R-76 · medium · unverified · Tag push rejection classified as non-fast-forward
- Sources: A-9
- Where: crates/git/src/errors.rs:169
- Evidence: not verified.
- Defect / failure scenario: "tag already exists" → told to pull.
- Fix direction: match the specific reasons.

### R-77 · medium · unverified · Progress parser accepts non-progress lines
- Sources: A-10
- Where: crates/git/src/progress.rs:67-100
- Defect / failure scenario: URLs with `%` overwrite the progress label.
- Evidence: not verified.
- Fix direction: require a parsed percentage.

### R-78 · medium · unverified · Editor helper empties non-UTF-8 messages
- Sources: A-11
- Where: crates/app/src/helpers.rs:112
- Defect / failure scenario: `read_to_string(..).unwrap_or_default()`.
- Evidence: not verified.
- Fix direction: read bytes, decode lossily.

### R-79 · medium · unverified · `find_git` PATH handling
- Sources: A-12
- Where: crates/git/src/runner.rs:348-359, :381-399
- Defect / failure scenario: Windows skips process PATH; OEM codepage decoded as UTF-8; Unix ignores exec bit.
- Evidence: not verified.
- Fix direction: search both PATHs; check exec bit.

### R-80 · medium · unverified · Spawn errors all become GitNotFound; read errors ignored
- Sources: A-13
- Where: crates/git/src/runner.rs:270, :289, :303-310
- Evidence: not verified.
- Defect / failure scenario: missing cwd → "Git couldn't be found"; signals → exit -1.
- Fix direction: map io error kinds; report signals.

### R-81 · medium · unverified · Helper dispatch misfires with inherited marker; `env::args` panics
- Sources: A-14, E1b-13
- Where: crates/app/src/helpers.rs:16-45; crates/app/src/main.rs:38-40
- Defect / failure scenario: `gh-rustop --version` from a hook opens an askpass dialog; non-UTF-8 args panic.
- Evidence: not verified.
- Fix direction: explicit helper subcommands; `args_os`.

### R-82 · medium · unverified · "Stash and continue" skips the pushed-commit warning
- Sources: C1-9
- Where: crates/state/src/history.rs:461-520
- Evidence: not verified (consistent with `run_confirmed` in branches.rs:361).
- Defect / failure scenario: one `confirmed` flag gates both checks.
- Fix direction: separate flags.

### R-83 · medium · unverified · Reset doesn't warn about pushed commits
- Sources: C1-10
- Where: crates/state/src/history.rs:446-459
- Defect / failure scenario: no `check_pushed`.
- Evidence: not verified.
- Fix direction: add the check.

### R-84 · medium · unverified · `oldest_of` walks all history
- Sources: C1-11
- Where: crates/state/src/history.rs:605-623
- Defect / failure scenario: unbounded `rev-list` buffered.
- Evidence: not verified.
- Fix direction: stream and stop early.

### R-85 · medium · unverified · Compare preview reopens or runs in the wrong repo
- Sources: C1-13
- Where: crates/state/src/history.rs:555-601
- Evidence: not verified.
- Defect / failure scenario: `preview_merge` outside the still-open check; `get_or_insert_with`.
- Fix direction: check repo and open state.

### R-86 · medium · unverified · History `known`/`done` can regress
- Sources: C1-14
- Where: crates/state/src/history.rs:125-135
- Evidence: not verified.
- Defect / failure scenario: out-of-order completions overwrite.
- Fix direction: `max`.

### R-87 · medium · unverified · Undo banner not disabled when the ref moved
- Sources: C1-15
- Where: crates/state/src/history.rs:538-545; ui/app_view.rs:660-671
- Evidence: not verified.
- Defect / failure scenario: only checked on click.
- Fix direction: track moved state.

### R-88 · medium · unverified · Stash Continue fails on staged deletions
- Sources: C2-10
- Where: crates/state/src/conflicts.rs:94; conflict.rs:214
- Evidence: not verified.
- Defect / failure scenario: `git add` of a deleted path errors.
- Fix direction: `add --all --ignore-missing` or filter.

### R-89 · medium · unverified · Merge preview "clean" on exit 1 with empty list
- Sources: C2-11
- Where: crates/git/src/ops.rs:417
- Evidence: not verified.
- Defect / failure scenario: directory-rename conflicts show as clean.
- Fix direction: exit code decides.

### R-90 · medium · unverified · Branch delete always `-D`
- Sources: C2-12
- Where: crates/state/src/branches.rs:184
- Evidence: confirmed in passing (`delete_branch(..., true)` at branches.rs:186) but not otherwise checked against the spec.
- Defect / failure scenario: no unmerged-work warning.
- Fix direction: try `-d`, prompt on failure.

### R-91 · medium · unverified · Squash-merge record left after Git refuses
- Sources: C2-14
- Where: crates/state/src/branches.rs:231
- Evidence: seen in passing (`set_operation` before `merge`), not exercised.
- Defect / failure scenario: phantom conflict banner blocks switching.
- Fix direction: clear on error.

### R-92 · medium · unverified · Dropping a stash has no confirmation
- Sources: C2-15, F-9
- Where: crates/state/src/branches.rs:321; ui/changes.rs:261; ui/dialogs.rs:1204-1209
- Evidence: not verified.
- Defect / failure scenario: one click drops (backup exists).
- Fix direction: confirm.

### R-93 · medium · unverified · Cold-start links run before the repo list loads
- Sources: D-8
- Where: crates/state/src/repos.rs:92-146; links.rs:59-104
- Evidence: not verified.
- Defect / failure scenario: known repo opens the Clone dialog.
- Fix direction: defer launch args until startup finishes.

### R-94 · medium · unverified · Runner ignores `git.path` until `check_git`
- Sources: D-9
- Where: crates/state/src/controller.rs:86-89; repos.rs:134-180
- Evidence: `GitRunner::new("git")` seen at controller.rs:86.
- Defect / failure scenario: repos marked missing for 5 minutes.
- Fix direction: resolve Git before startup work.

### R-95 · medium · unverified · Fetch scheduling: no-op on select, backoff ignored, state reset on switch
- Sources: D-10, C2-13
- Where: crates/state/src/repos.rs:367-389; controller.rs:697-755; sync.rs:65
- Evidence: not verified.
- Defect / failure scenario: see sources.
- Fix direction: keep fetch state per repo id; fetch after refs load.

### R-96 · medium · unverified · Outdated reads not cancelled or ordered
- Sources: D-11
- Where: crates/state/src/repos.rs:555-599; history.rs:195-198
- Evidence: `search_task` never assigned (seen in passing).
- Defect / failure scenario: older ref refresh overwrites newer; search keeps running after removal.
- Fix direction: generations + abort handles.

### R-97 · medium · unverified · Selection map deep-cloned on every publish
- Sources: D-12
- Where: crates/state/src/model.rs:225; controller.rs:239-242
- Evidence: not verified.
- Defect / failure scenario: 12 k-file repos clone 12 k strings per message.
- Fix direction: `Arc` the map.

### R-98 · medium · unverified · Settings read errors become defaults and get overwritten
- Sources: D-13
- Where: crates/store/src/settings.rs:158-166
- Evidence: not verified.
- Defect / failure scenario: unreadable settings silently replaced.
- Fix direction: only NotFound → defaults; back up before overwrite.

### R-99 · medium · unverified · Watcher filters use `/`; rebase dirs not watched later
- Sources: D-14
- Where: crates/state/src/watch.rs:29-61
- Evidence: not verified.
- Defect / failure scenario: Windows refresh loops; external `rebase -i` unseen.
- Fix direction: component-based matching; restart on op change.

### R-100 · medium · unverified · Unserialised store writes; summaries before reload
- Sources: D-15
- Where: crates/state/src/repos.rs:287-296; changes.rs:427-436
- Evidence: not verified.
- Defect / failure scenario: committed message reappears as draft.
- Fix direction: serialise writes per repo.

### R-101 · medium · unverified · Owner/repo from remotes not validated; `open_url` only checks prefix
- Sources: E1-10
- Where: crates/platform/src/url.rs:265-342; launch.rs:324-336
- Evidence: not verified.
- Defect / failure scenario: path/query injection into API URLs.
- Fix direction: `valid_name_component`; parse URL.

### R-102 · medium · unverified · Helper server: thread per connection, 16 MiB pre-allocation
- Sources: E1-11
- Where: crates/platform/src/ipc.rs:22-32, :279-314
- Evidence: not verified.
- Defect / failure scenario: local DoS.
- Fix direction: bounded pool, read timeouts, stream reads.

### R-103 · medium · unverified · Activation token dropped; no AllowSetForegroundWindow
- Sources: E1-12, E1b-11
- Where: crates/app/src/main.rs:88-94
- Evidence: not verified.
- Defect / failure scenario: window not raised.
- Fix direction: pass token to UI.

### R-104 · medium · unverified · Windows release build prints nothing to a console
- Sources: E1-13
- Where: crates/app/src/main.rs:10, :47-77
- Evidence: not verified.
- Defect / failure scenario: `--help` silent.
- Fix direction: `AttachConsole`.

### R-105 · medium · unverified · Link `filepath` opens before the checkout finishes
- Sources: E1b-9, E1-9 (first half)
- Where: crates/state/src/links.rs:137-161
- Evidence: traced in passing (follow-up runs synchronously after starting the op).
- Defect / failure scenario: editor opens the old branch's copy; cancel still opens.
- Fix direction: chain filepath after the switch completes.

### R-106 · medium · unverified · Redirects not checked against host allowlist
- Sources: E2-5
- Where: crates/github/src/lib.rs:203, :262
- Evidence: not verified.
- Defect / failure scenario: 307 replays the device-code POST off-host.
- Fix direction: custom redirect policy.

### R-107 · medium · unverified · `Retry-After` / rate-limit reset ignored
- Sources: E2-6
- Where: crates/github/src/lib.rs:350, :449
- Evidence: not verified.
- Defect / failure scenario: immediate retries.
- Fix direction: honour reset time.

### R-108 · medium · unverified · Check re-run bookkeeping mismatched
- Sources: E2-7
- Where: crates/state/src/github.rs:551-565
- Evidence: not verified.
- Defect / failure scenario: refusals keyed by suite id, looked up by PR.
- Fix direction: consistent keys; accurate toast.

### R-109 · medium · unverified · Keychain I/O on the controller task
- Sources: E2-8
- Where: crates/state/src/github.rs:93
- Evidence: `keychain::save_token` called directly in `finish_sign_in` (seen).
- Defect / failure scenario: locked keyring freezes the controller.
- Fix direction: `spawn_blocking`.

### R-110 · medium · unverified · Memory-only sign-in leaves the old account pointer
- Sources: E2-9
- Where: crates/state/src/github.rs:93-104
- Evidence: seen in passing.
- Defect / failure scenario: restart restores the previous account.
- Fix direction: clear the pointer.

### R-111 · medium · unverified · PAT dialog closes before validation
- Sources: E2-10
- Where: crates/ui/src/dialogs.rs:493-514
- Evidence: not verified.
- Defect / failure scenario: errors invisible.
- Fix direction: keep dialog open until result.

### R-112 · medium · unverified · Pagination caps (PRs, clone list, 100 checks)
- Sources: E2-11
- Where: crates/github/src/lib.rs:186, :289, :346
- Evidence: not verified.
- Defect / failure scenario: failing check beyond 100 hidden.
- Fix direction: paginate checks.

### R-113 · medium · unverified · GraphQL partial errors dropped
- Sources: E2-12
- Where: crates/github/src/lib.rs:350, :497
- Evidence: not verified.
- Defect / failure scenario: failing status replaced by empty.
- Fix direction: surface `errors`.

### R-114 · medium · unverified · Crash reports never surfaced
- Sources: E2-13
- Where: crates/app/src/crash.rs:9; main.rs:81
- Evidence: not verified.
- Defect / failure scenario: spec §10 flow missing.
- Fix direction: prompt on next start.

### R-115 · medium · unverified · Image previews decode full size
- Sources: F-6
- Where: crates/ui/src/diff.rs:301-313
- Evidence: not verified.
- Defect / failure scenario: ~200 MB for 5000² PNGs.
- Fix direction: downscale before handing to gpui.

### R-116 · medium · unverified · Row render takes the author mutex held by page builds
- Sources: F-7
- Where: crates/ui/src/history.rs:52; git/history.rs:169-176
- Evidence: `self.authors.lock()` held across the page loop (seen).
- Defect / failure scenario: scroll stalls.
- Fix direction: lock per row or snapshot.

### R-117 · medium · unverified · Split layout and word diff recomputed on the UI thread
- Sources: F-8
- Where: crates/ui/src/diff.rs:41, :337, :424
- Evidence: not verified.
- Defect / failure scenario: large diffs stutter.
- Fix direction: cache per diff.

### R-118 · medium · unverified · End key never walks the full history
- Sources: F-10
- Where: crates/ui/src/app_view.rs:399; ui/history.rs:73
- Evidence: confirmed in passing: nothing sends `WalkAllHistory` (see R-140).
- Defect / failure scenario: End stops at loaded rows.
- Fix direction: dispatch `WalkAllHistory` (after fixing R-140's latent blocking).

### R-119 · medium · unverified · Sidebar "Show in File Manager" races repo selection
- Sources: F-11
- Where: crates/ui/src/sidebar.rs:144
- Evidence: not verified.
- Defect / failure scenario: no target.
- Fix direction: pass the path explicitly.

### R-120 · medium · unverified · Settings identity fields blank on reopen
- Sources: F-12
- Where: crates/ui/src/dialogs.rs:75, :130
- Evidence: not verified.
- Defect / failure scenario: see source.
- Fix direction: refill on open.

### R-121 · medium · unverified · Invalid keymap override removes the default binding
- Sources: F-13
- Where: crates/ui/src/keymap.rs:149
- Evidence: not verified.
- Defect / failure scenario: shortcut lost.
- Fix direction: validate before dropping defaults.

### R-122 · medium · unverified · Syntax cache keyed to the wrong diff
- Sources: F-14
- Where: crates/ui/src/app_view.rs:260; syntax.rs:61
- Evidence: not verified.
- Defect / failure scenario: Changes diff loses colours.
- Fix direction: two-entry cache.

### R-123 · medium · unverified · No keyboard path to select lines
- Sources: F-15
- Where: crates/ui/src/keymap.rs:69
- Evidence: not verified.
- Defect / failure scenario: spec F2/F10 gap.
- Fix direction: add line cursor bindings.

### R-124 · medium · unverified · No Windows installer
- Sources: G-4
- Where: .github/workflows/ci.yml:134
- Evidence: not verified.
- Defect / failure scenario: §11.1 missing.
- Fix direction: build an installer.

### R-125 · medium · unverified · `.deb` not attached to releases
- Sources: G-5
- Where: .github/workflows/ci.yml:126-142
- Evidence: not verified.
- Defect / failure scenario: §11.2 missing.
- Fix direction: upload to the release.

### R-126 · medium · unverified · Bench regression gate doesn't exist
- Sources: G-6
- Where: .github/workflows/ci.yml:153; bench/main.rs:167-196
- Evidence: not verified.
- Defect / failure scenario: always exits 0.
- Fix direction: baseline compare.

### R-127 · medium · unverified · No Windows `.pdb`
- Sources: G-7
- Where: Cargo.toml:59
- Evidence: not verified.
- Defect / failure scenario: §11.4.
- Fix direction: `debug = "line-tables-only"` + split debuginfo.

### R-128 · medium · unverified · Windows bench lacks memory metrics; no busy workload
- Sources: G-8
- Where: crates/bench/src/measure.rs:178
- Evidence: not verified.
- Defect / failure scenario: P3/P4 unmeasured.
- Fix direction: add counters.

### R-129 · medium · unverified · `xtask bench` ignores `CARGO_TARGET_DIR`
- Sources: G-10
- Where: xtask/src/main.rs:24; bench/main.rs:136
- Evidence: not verified.
- Defect / failure scenario: stale binary benchmarked.
- Fix direction: use cargo metadata's target dir.

## Low

### R-130 · low · unverified · Git spawned outside `GitRunner`
- Sources: X-6 (the `pull.rebase` half is R-34)
- Where: crates/state/src/sync.rs:126-138; crates/app/src/helpers.rs:86-97
- Defect / failure scenario: synchronous on the controller; no Git env.
- Evidence: seen while verifying R-34.
- Fix direction: use `GitRunner`.

### R-131 · low · unverified · UI-thread blocking at start and on drop
- Sources: X-9
- Where: crates/ui/src/lib.rs:59; controller.rs:73-83; app_view.rs:909
- Evidence: not verified.
- Defect / failure scenario: slow disk freezes UI.
- Fix direction: open the store off-thread.

### R-132 · low · unverified · Editor/askpass env inherited when helper fails to start
- Sources: A-15
- Where: crates/git/src/runner.rs:222-228
- Evidence: seen.
- Defect / failure scenario: `vi` hangs a rebase.
- Fix direction: set `GIT_EDITOR=false` etc. without a helper.

### R-133 · low · unverified · Empty/relative XDG/GH_RUSTOP_HOME accepted
- Sources: E1-14
- Where: crates/platform/src/dirs.rs:17-21; scheme.rs:65-72
- Evidence: seen in scheme.rs.
- Defect / failure scenario: files written to cwd.
- Fix direction: ignore empty/relative.

### R-134 · low · unverified · Show in File Manager doesn't select the file on Windows
- Sources: E1b-14
- Where: crates/platform/src/launch.rs:270
- Evidence: not verified.
- Defect / failure scenario: folder opened only.
- Fix direction: `SHOpenFolderAndSelectItems`.

### R-135 · low · unverified · Device Flow expiry measured late
- Sources: E2-14
- Where: crates/state/src/github.rs:147-154
- Evidence: seen.
- Defect / failure scenario: poll after expiry.
- Fix direction: deadline from code receipt.

### R-136 · low · unverified · Oversized log event written whole after rotation
- Sources: E2-15
- Where: crates/app/src/logging.rs:45
- Evidence: not verified.
- Defect / failure scenario: limit exceeded.
- Fix direction: truncate.

### R-137 · low · unverified · Vendored xattr uses `ENODATA` everywhere
- Sources: G-11
- Where: vendor/xattr/src/sys/mod.rs:12, :37
- Evidence: not verified.
- Defect / failure scenario: macOS/BSD only.
- Fix direction: cfg per platform.

### R-138 · low · unverified · Bench results file overwritten same day
- Sources: G-12
- Where: crates/bench/src/main.rs:183
- Evidence: not verified.
- Defect / failure scenario: quick run overwrites full run.
- Fix direction: include time/mode.

## Refuted

| R-id | Sources | Raised as | Why refuted |
|---|---|---|---|
| R-139 | C1-2 | high | `plans::squash` would drop commits if `target ∈ sources`, but the only caller (ui/history.rs:287-292) pops `target` off a de-duplicated `multi` list (`toggle_commit_multi` never pushes twice) and `oldest_of` guarantees every commit is in range. Unreachable; hardening only. |
| R-140 | C1-7 | high | `walk_all` would block page/search requests behind `Ensure(usize::MAX)`, but nothing sends `Action::WalkAllHistory` (grep: only the controller's match arm). Latent: becomes real once F-10/R-118 is fixed. |
| R-141 | G-1 | high | Refuted by the orchestrator: `cargo clippy -p gh-rustop-bench --all-targets -- -D warnings` passes; the lint only fires under `-W clippy::pedantic`. |
