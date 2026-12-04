## Unit C2 — Branches, sync, conflicts (GPT-6.2 Sol)

Reviewed at commit 713dde5. Raw reviewer report, condensed, not yet verified except where noted.

### Findings

#### C2-1 · critical · high
- **Where:** crates/state/src/conflicts.rs:147; crates/platform/src/url.rs:209
- **Defect:** Stash Abort canonicalises restored paths before unlinking, so for a restored symlink whose target is inside the repo it deletes the *target* and leaves the link.
- **Scenario:** `-u` stash contains an untracked symlink to an ignored local notes file; restore, conflict, Abort → notes file deleted, dangling link left.
- **Spec:** F5. **Test:** Unix; assert notes file intact, link gone, stash kept.

#### C2-2 · critical · high
- **Where:** crates/state/src/branches.rs:297; crates/state/src/conflicts.rs:143
- **Defect:** Stash Abort treats every path in the stash's untracked (third) parent as restored, but Git refuses to overwrite an existing untracked file while still applying tracked changes.
- **Scenario:** stash untracked `local.env` + edit to `a.txt`; later a new local `local.env` exists; restore conflicts on `a.txt`; Abort → the app deletes the user's new `local.env`.
- **Spec:** F5.

#### C2-3 · critical · high
- **Where:** crates/state/src/branches.rs:99; crates/git/src/ops.rs:372
- **Defect:** Failed branch-switch rollback applies the temporary stash without `--index` and drops it without a backup, losing the staged version.
- **Scenario:** stage version 1 of `a.txt`, write version 2, "Leave" while switching to a branch checked out in another worktree → checkout fails; rollback restores v2, resets the index to HEAD and drops the stash holding v1.
- **Spec:** F4, §9.3. **Test:** `git show :a.txt` and worktree bytes unchanged after the failed switch.

#### C2-4 · critical · high
- **Where:** crates/state/src/branches.rs:289; crates/state/src/history.rs:397; crates/git/src/conflict.rs:254
- **Defect:** The clean-tree check ignores `IndexOnly` entries, so a stash restore can start with staged-only content that Abort's `git reset --merge` then wipes.
- **Scenario:** staged new file with its worktree copy removed (`AD`); restore a stash that conflicts elsewhere; Abort → the only copy (in the index) is gone.
- **Spec:** F5.

#### C2-5 · high · high
- **Where:** crates/state/src/sync.rs:233, :259
- **Defect:** Force-push confirmation keeps only the upstream OID and commit list; on confirm it takes the source branch from the current selection.
- **Scenario:** `feature-a` and `feature-b` track the same remote branch; confirm dialog opened on `a`, external switch to `b`, refresh, confirm → `b` is force-pushed (lease still matches).
- **Spec:** F4.

#### C2-6 · high · high  (same family as X-2 / §9.3 force-push backup)
- **Where:** crates/state/src/branches.rs:195; crates/git/src/ops.rs:94
- **Defect:** "Also delete it on the remote" backs up only the local branch, not the remote-tracking ref that the push-delete removes.
- **Scenario:** local `feature`=A, `origin/feature`=B (ahead) → after delete, B unreachable from any backup.
- **Spec:** F4, §9.3.

#### C2-7 · high · high
- **Where:** crates/git/src/conflict.rs:129; crates/state/src/conflicts.rs:75
- **Defect:** Marker scanning only recognises `=======`/`>>>>>>>` after a `<<<<<<<`; deleting just the opening line makes a still-conflicted file "resolved".
- **Scenario:** remove only `<<<<<<< HEAD` → Continue enabled; both versions and delimiters committed.
- **Spec:** F5.

#### C2-8 · high · high
- **Where:** crates/git/src/conflict.rs:171; crates/state/src/repos.rs:435
- **Defect:** The conflict scanner follows symlinks and judges the link by its target's contents.
- **Scenario:** both sides retarget a symlink to plain-text files → scanner sees no markers, Continue silently stages "ours".
- **Spec:** F5.

#### C2-9 · high · high — **CONFIRMED**
- **Where:** crates/state/src/sync.rs:134-142; crates/git/src/ops.rs:251
- **Defect:** Diverged Pull treats only the literal `false` from `git config --get pull.rebase` as merge; `no`, `off`, `0`, `False` all select rebase.
- **Scenario:** `pull.rebase=no`, diverged branch → app rebases (rewrites local commits) where Git would merge.
- **Spec:** F4, §5.4. **Check:** confirmed at sync.rs:141-142 (`Some("false") => Merge`, `Some(_) => Rebase`). Fix: `git config --type=bool-or-str`, or normalise booleans. Same code is X-6 (spawned outside `GitRunner`).

#### C2-10 · medium · high
- **Where:** crates/state/src/conflicts.rs:94; crates/git/src/conflict.rs:214
- **Defect:** Stash Continue re-runs `git add` on every stash path before resetting; an already-staged deletion has nothing to match.
- **Scenario:** stash modifies `a.txt` and deletes `b.txt`; pop conflicts on `a.txt`; after resolving, Continue fails "pathspec did not match" on `b.txt`.
- **Spec:** F5.

#### C2-11 · medium · high
- **Where:** crates/git/src/ops.rs:417; crates/ui/src/history.rs:121
- **Defect:** Merge preview accepts exit 1 but decides "clean" from the conflicted-file list only; Git can exit 1 with an empty list (directory-rename split).
- **Spec:** §5.4, F4.

#### C2-12 · medium · high
- **Where:** crates/state/src/branches.rs:184; crates/ui/src/dialogs.rs:839
- **Defect:** Branch delete always uses `-D` after one confirmation; the unmerged-work warning never appears.
- **Spec:** F4.

#### C2-13 · medium · high
- **Where:** crates/state/src/sync.rs:65; crates/state/src/controller.rs:697, :741
- **Defect:** Focus-return fetch uses a fixed 10-minute age check and ignores the exponential backoff.
- **Spec:** §5.6.

#### C2-14 · medium · high
- **Where:** crates/state/src/branches.rs:231; crates/git/src/conflict.rs:96
- **Defect:** The squash-merge operation record is saved before Git runs and left on error; detection treats it as active.
- **Scenario:** squash-merge unrelated histories → Git refuses; app shows a squash conflict banner and blocks switching, even after restart.
- **Spec:** F5.

#### C2-15 · medium · high  (overlaps F-9)
- **Where:** crates/state/src/branches.rs:321; crates/state/src/conflicts.rs:104; crates/ui/src/dialogs.rs:1204
- **Defect:** Drop stash and Continue-after-conflicted-pop remove the stash with no confirmation (a backup is made).
- **Spec:** F4, F5.

### Test gaps
- Force-push lease rejected after a background fetch, then a rebuilt confirmation.
- Pull/publish with different local and upstream names, incl. a same-named tag.
- Conflict recovery after restart (squash Continue, stash Continue after the stash list changed).
- Skip through a multi-commit cherry-pick; side labels correct during rebase.
- Fetch progress and background fetch timing across focus changes and repo switches.

### Files reviewed
crates/git/src/{ops,conflict}.rs, crates/state/src/{branches,sync,conflicts}.rs, crates/git/tests/ops.rs — all reviewed.
