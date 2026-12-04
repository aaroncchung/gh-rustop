## Unit C1 — History rewrites and Undo (Gemini 4 Neon)

Reviewed at commit 713dde5 (provider ran `gemini-4-neon-high`). Raw reviewer report,
condensed, not yet verified.

### Findings

#### C1-1 · critical · high
- **Where:** crates/state/src/changes.rs:407, :578, :604-625; crates/git/src/ops.rs:161-174
- **Defect:** `undo_backup_op` only compares refs against the *current* worktree's cached branch; every other ref goes to `git update-ref --stdin`, which ignores linked worktrees. `current` is read from cached `RepoState` before entering the queue, not from HEAD inside the op.
- **Scenario:** (1) `feature` checked out in linked worktree `wt`; restore a backup containing `refs/heads/feature` from the main worktree → ref rewound under `wt`, whose index/worktree no longer match HEAD. (2) Another tool runs `git checkout feature`; user clicks Undo on a `main` rewrite before refresh → `git reset --keep <main-old>` resets `feature`.
- **Spec:** §9.3. **Test:** linked worktree on `feature`, restore → must refuse; switch HEAD externally before Undo → new branch untouched.

#### C1-2 · high · high
- **Where:** crates/git/src/rebase.rs:162, :229-249
- **Defect:** `plans::squash` skips steps in `sources` before checking `s.oid == target`; if `target ∈ sources` (or target absent), neither is emitted, and `run_plan` sets `rebase.missingCommitsCheck=ignore`, so Git silently drops them.
- **Scenario:** `squash(Some(c1), &[c4,c3,c2], c2, &[c2,c3], "combined")` → todo is `pick c4` only; c2 and c3 vanish, exit 0.
- **Spec:** F6. **Test:** target in sources / target absent → preserve all or reject.

#### C1-3 · high · high
- **Where:** crates/git/src/rebase.rs:147-192; crates/git/src/conflict.rs:220-222
- **Defect:** On a conflict `run_plan` `mem::forget`s `prepared` to keep `messages_dir`, but never persists that random path, and `continue_operation` runs `git rebase --continue` without `GH_RUSTOP_EDITOR_MESSAGES`. `cleanup_prepared` is never called anywhere.
- **Scenario:** Squash with message `"#123 combined"` conflicts; resolve; Continue → user's message lost (Git's raw template used); `<git_dir>/gh-rustop-rebase-*` left forever.
- **Spec:** F6 (conflicts go into F5; `#123` line kept), §8.3. **Test:** that flow; assert message and no leftover dir.

#### C1-4 · high · high
- **Where:** crates/state/src/changes.rs:56-67; crates/git/src/backup.rs:81-98 (via state/history.rs:441, :473, :500, :530)
- **Defect:** `with_backup` records the backup's `new` OID as soon as `f()` returns, even when the op paused on a conflict before moving the ref. After Continue, `new` is never updated and no Undo is offered; failed ops leave useless `old == new` backups that count toward the 50 cap.
- **Scenario:** conflicting squash on `main` (tip A) → backup `old=A,new=A`; Continue moves main to B → no banner; Undo fails "main has changed since".
- **Spec:** §9.3 ("once the operation finishes, its new OID"), F6. **Test:** conflict, Continue, assert backup `new` = final tip and Undo restores A.

#### C1-5 · high · high
- **Where:** crates/state/src/changes.rs:589-597
- **Defect:** Restoring an Amend backup unstages only `git diff <old> <new>` paths after `reset --soft <old>`. If HEAD has moved past `new`, later commits' paths stay staged. If `new` is `None` (crash between save and record), `""` is passed to `git diff` → "unknown revision".
- **Scenario:** amend C1→C2 (a.txt), commit C3 (b.txt), Restore the Amend backup → b.txt silently left staged.
- **Spec:** §9.3, §5.5. **Test:** that flow; `git diff --cached --name-only` must be empty.

#### C1-6 · high · high
- **Where:** crates/git/src/backup.rs:45-47, :56, :83, :92 (via state/history.rs:383)
- **Defect:** `backup::current` resolves `<ref>^{}`, peeling annotated tags to the commit. Deleting an annotated tag backs up the commit, so Restore makes a lightweight tag and the tag object (message, tagger, signature) is lost; `moved_ref` can't see annotated→lightweight swaps.
- **Scenario:** `git tag -a v1.0`, DeleteTag, Restore → `git cat-file -t refs/tags/v1.0` is `commit`.
- **Spec:** §9.3. **Test:** that flow; assert original tag object OID restored.

#### C1-7 · high · high
- **Where:** crates/git/src/history.rs:146-155, :199-201, :246-251, :282-313
- **Defect:** `walk_all()` sends `Ensure(usize::MAX)` to the single walker thread, which loops `while have < n` without checking cancellation or newer requests. Page/search requests beyond `known()` block until the full walk ends; dropping `HistoryWalk` can't stop the thread.
- **Scenario:** press End on 1.3 M commits, then search or scroll to an unloaded page → blocks until the whole walk completes; switching branch leaves the thread burning CPU and growing `ids`.
- **Spec:** §5.7, F3 AC ("search never blocks input"). **Test:** `walk_all` then `page(2)` returns promptly; drop stops the thread.

#### C1-8 · high · high
- **Where:** crates/state/src/history.rs:179-222
- **Defect:** `search_history` clones the whole accumulated results `Vec` on the controller for every 500-commit batch (O(N²)). Batches are matched by `s.query == qq` with no search nonce.
- **Scenario:** (1) search `"a"` on 1.3 M commits → ~2,600 clones of a growing vector (~27 GB copied total), controller stalls, P4 blown. (2) `foo` → `fo` → `foo` → stale batches from the first `foo` append duplicates and can set `done` early.
- **Spec:** §5.7 (P4), F3. **Test:** that query sequence; no duplicate hits.

#### C1-9 · medium · high
- **Where:** crates/state/src/history.rs:461-465, :480-490, :510-520; crates/state/src/branches.rs:338-352, :375-379
- **Defect:** `reword`/`squash`/`move_commit` gate both `require_clean` and `check_pushed` on one `confirmed` flag; confirming "Stash and continue" sets it, so the pushed-commit warning is skipped.
- **Scenario:** dirty tree + pushed commit, Reword, confirm stash → rewrite runs without `RewritePushed` prompt.
- **Spec:** F6.

#### C1-10 · medium · high
- **Where:** crates/state/src/history.rs:446-459
- **Defect:** `reset_to_commit` never checks whether dropped commits are on the upstream.
- **Scenario:** pushed `main`, reset to `HEAD~2` → no force-push warning.
- **Spec:** F6.

#### C1-11 · medium · high
- **Where:** crates/state/src/history.rs:605-623 (from :497, :525)
- **Defect:** `oldest_of` runs unbounded `git rev-list --first-parent HEAD` and buffers all output before scanning.
- **Scenario:** move/squash `HEAD~1` on 1.3 M commits → ~106 MB transient, waits for the full walk.
- **Spec:** §5.7 (P4). **Test:** visit O(1) commits for HEAD/HEAD~1.

#### C1-12 · medium · high  (overlaps X-5)
- **Where:** crates/state/src/repos.rs:1076-1101; crates/git/src/backup.rs:101-108
- **Defect:** Backup pruning runs `delete_refs` outside the write queue, ignores its error, then deletes the DB row anyway.
- **Scenario:** prune during a concurrent ref write holding `packed-refs.lock` → DB row gone, backup ref orphaned forever.
- **Spec:** §5.3, §9.3.

#### C1-13 · medium · high
- **Where:** crates/state/src/history.rs:555-601
- **Defect:** In `compare`, `preview_merge(branch)` is called outside the repo-id/still-open check and uses `get_or_insert_with`.
- **Scenario:** open Compare on `feature`, close it or switch repo → panel reopens, or `merge-tree` runs in repo B with A's branch name.
- **Spec:** F3.

#### C1-14 · medium · high
- **Where:** crates/state/src/history.rs:125-135, :156-160
- **Defect:** `load_history_page` overwrites `h.known`/`h.done` with a snapshot instead of `max` (as `search_history` does), so out-of-order completions regress them.
- **Scenario:** page 0 and walk-all in flight; walk-all finishes (1200, done), then page 0 lands (500, false) → list truncated.
- **Spec:** §5.7.

#### C1-15 · medium · high
- **Where:** crates/state/src/history.rs:538-545; crates/git/src/backup.rs:90-98; crates/state/src/changes.rs:553-561; crates/state/src/model.rs:157-162; crates/ui/src/app_view.rs:660-671
- **Defect:** `moved_ref` is checked only on click; `UndoBanner::Rewrite` has no moved-ref state, so Undo stays enabled with no tooltip after the ref moves.
- **Spec:** §9.3 ("Undo is disabled and its tooltip says which ref changed").

### Test gaps
- Undo/Restore covered only for Reword and UndoLastCommit; none for Amend, Reset, cherry-pick onto a branch, branch delete, annotated/lightweight tag delete, stash drop, force-push restore, Undo-of-Undo.
- No linked-worktree Undo/Restore test.
- Conflicted interactive rebase only tested with abort, never `--continue`.
- History tests use 1,200 commits (3 pages); never exceed the 8-page LRU to test eviction/rebuild; never test topo vs commit-date selection.
- No tests for rejecting rewrites over a merge, or `RewritePushed` (incl. after auto-stash).

### Files reviewed
Full: crates/git/src/{backup,rebase,refs,history}.rs, crates/state/src/history.rs. Traced only: state/{changes,branches,sync,conflicts,repos,controller,model}.rs, git/{ops,commit,conflict,repo,runner}.rs, app/helpers.rs, ui/{app_view,dialogs,history}.rs.
