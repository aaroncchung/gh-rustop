## Unit B — Commit flow (Gemini 4 Neon)

Reviewed at commit 713dde5 (provider ran `gemini-4-neon-high`). Raw reviewer report,
condensed, not yet verified. Overlap with Sol's B′ and Opus's X noted per finding.

### Findings

#### B-1 · critical · high  (new)
- **Where:** crates/git/src/commit.rs:321-334
- **Defect:** Undoing a root commit runs `git update-ref -d HEAD` without checking that HEAD is symbolic. On a detached root commit Git deletes `.git/HEAD` itself.
- **Scenario:** `git checkout --detach <root>`, Undo last commit → `.git/HEAD` deleted; the following `git rm --cached` fails "not a git repository"; repo unusable until HEAD is recreated by hand.
- **Spec:** §12, F6. **Test:** single-commit repo, detach, `undo_last_commit`; assert refusal or `.git/HEAD` intact and `git status` works.

#### B-2 · high · high  (= B2-10)
- **Where:** crates/state/src/changes.rs:138-146, :302-316; crates/state/src/repos.rs:484-492, :527-530
- **Defect:** Line selections cache a diff snapshot; `apply_status` only re-fingerprints the open file, so a partial selection on another file survives edits and is committed from the stale diff (step 4 verifies against the same stale diff).
- **Scenario:** a.txt `2`→`2_buggy`, pick that line, open b.txt, edit a.txt to `2_fixed`, refresh, commit → `2_buggy` is committed though it no longer exists.
- **Spec:** F2 ("if the file changes, selection goes back to all lines"), §5.5.

#### B-3 · high · high  (⊃ B2-12)
- **Where:** crates/state/src/changes.rs:135-149, :172-178; crates/git/src/diff.rs:142-144
- **Defect:** `apply_diff` marks any non-untracked, non-added file with an empty diff and no mode change as `index_only`, clearing and disabling it.
- **Scenario:** misclassified: (1) pure rename, (2) pure copy, (3) deleting a 0-byte tracked file (`.gitkeep`, `__init__.py`: `new_mode == 0` so `mode_changed()` is false), (4) whitespace-only edit with "Hide whitespace changes" on. Each shows "Nothing to commit: only differs in the staging area".
- **Spec:** §5.5, F2. **Test:** run those four through `apply_diff`; assert `index_only == false`.

#### B-4 · high · high  (= B2-8)
- **Where:** crates/state/src/changes.rs:309; crates/git/src/commit.rs:161-173
- **Defect:** `old_path` is set for both renames and copies and passed to `git add --all` and `expected_paths`, bypassing step 4's extra-path check.
- **Scenario:** (1) with copy detection, checking only `copy.txt` also commits unchecked edits to `orig.txt`; (2) `git mv old new`, new untracked `old.txt` ("secret"), check only `new.txt` → untracked `old.txt` committed.
- **Spec:** §5.5 steps 2, 4. **Test:** scenario (2); assert `old.txt` absent from HEAD.

#### B-5 · high · high  (= B2-4)
- **Where:** crates/state/src/changes.rs:340-375 (same pattern at :248-254, :387-394, :414-420)
- **Defect:** Completion callbacks use `e.repo()`/`e.repo_mut()` (whatever is selected) instead of the repo id captured at start.
- **Scenario:** commit in A, switch to B → B's draft cleared, A's paths removed from B's selection, Undo banner on B (clicking undoes B's commit), A's `PendingSync` saved under B.
- **Spec:** §5.5 step 7, F2.

#### B-6 · high · high  (= B2-15, more detail)
- **Where:** crates/git/src/diff.rs:335-366; crates/git/src/patch.rs:65-67
- **Defect:** Raw entries and `diff --git` sections paired by index; a type change (file→symlink) has one raw entry and two sections.
- **Scenario:** multi-file `tree_diff`: the symlink's second section is assigned to the next file and the last file's patch is dropped. Single file: target section dropped; a partial commit emits `old mode 100644/new mode 120000` and `git apply --cached` rejects it.
- **Spec:** §5.4, F2.

#### B-7 · medium · high  (= B2-14, more detail)
- **Where:** crates/state/src/changes.rs:438-463; crates/state/src/repos.rs:381, :413-539
- **Defect:** `retry_pending_sync(false)` runs only in `select_repo`, never on refresh. With `user == false`, both `Dropped` and `Err` are silent (no notice, no Retry banner).
- **Spec:** §5.5 step 7.

#### B-8 · medium · high  (new)
- **Where:** crates/git/src/commit.rs:253, :271-277
- **Defect:** `ls_files_stage` passes all committed paths as argv (no `--pathspec-from-file`), and `create_commit` swallows its error with `unwrap_or_default()`, persisting empty `index_entries`.
- **Scenario:** Windows, commit 2,000 files while `index.lock` blocks the sync → spawn fails (32 K limit), `""` saved; every later retry fails or falsely drops the pending sync.
- **Spec:** §5.4 (32 K limit), §5.5 step 7. **Test:** 2,000 long paths through `ls_files_stage` and `retry_pending_sync`.

#### B-9 · medium · high  (≈ B2-13)
- **Where:** crates/git/src/patch.rs:54-56
- **Defect:** `diff --git`/`---`/`+++` are quoted with `quote_patch_path`, but `rename from`/`rename to` are emitted raw.
- **Scenario:** rename `old"name.txt` → `new"name.txt` (or `\`, tab, newline), partial commit → `git apply` "inconsistent old filename".
- **Spec:** §5.5 step 3.

#### B-10 · medium · high  (new)
- **Where:** crates/git/src/status.rs:154-167; crates/state/src/changes.rs:92, :224
- **Defect:** `head_exists` derived from `x != b'A'` instead of `m_head.is_some()`; `git rm --cached` entries (`1 D.` plus `? path`) aren't reconciled.
- **Scenario:** (1) after external `git rm --cached a.txt`, two rows for `a.txt`; Discard collects both → `git checkout HEAD -- a.txt` then `remove_file("a.txt")` deletes the tracked file from disk. (2) `git add -N intent.txt` → classified `Modified` not `Added`; Discard fails on `git checkout HEAD`.
- **Spec:** §5.4, F2. **Test:** both scenarios.

#### B-11 · medium · high  (new)
- **Where:** crates/git/src/diff.rs:369-373
- **Defect:** Submodule diffs take old/new from `--raw` OIDs, but for an unstaged submodule update the raw `new_oid` is `0000000`; the real OID is only in `+Subproject commit <oid>`.
- **Scenario:** advance a submodule without staging → diff shows it as deleted, new SHA hidden.
- **Spec:** §5.4.

#### B-12 · medium · high  (new)
- **Where:** crates/state/src/changes.rs:260-280; crates/git/src/patch.rs:48-73
- **Defect:** `discard_lines` lacks the `hide_whitespace` guard that `set_lines_selected` has, so it builds a reverse patch from an `--ignore-all-space` diff. `patch::header(fd, false)` always emits `--- a/<new>`/`+++ b/<new>`, so reverse patches on a deleted file fail.
- **Scenario:** discard lines with hide-whitespace on → apply fails or changes whitespace; discard some lines of a deleted file → "No such file or directory".
- **Spec:** F2.

#### B-13 · low · high  (= B2-9, rated lower)
- **Where:** crates/git/src/status.rs:118; crates/git/src/diff.rs:303; crates/git/src/commit.rs:134
- **Defect:** `-z` parsers use `from_utf8_lossy`; non-UTF-8 names become U+FFFD and no longer match on disk.
- **Spec:** §5.4.

### Test gaps
- Patch-builder proptest generates one full-context hunk and applies in memory, not with real `git apply --cached` / `-R`; no integration tests for multi-hunk, partial renames with special paths, mode-only, symlinks, type changes.
- No tests for step 4 `SelectionMismatch`, step 5 `HeadMoved`, step 6 `ParentMismatch` (normal/amend), detached-HEAD commit/undo, amending a root commit.
- `crates/git/tests/commit.rs` never sets `core.autocrlf`, never commits the `star*.txt` it creates, never tests `?` or `:` (§12).
- No end-to-end `PendingSync`: real step-7 `index.lock` failure, persistence, retry on refresh/restart, Amend undo.
- `changes.rs` has one unit test; nothing for `apply_diff`, `commit()`, repo switch during commit, `discard_*`, `retry_pending_sync`.

### Files reviewed
crates/git/src/{commit,patch,diff,status}.rs, crates/state/src/changes.rs, crates/git/tests/commit.rs — all reviewed.
