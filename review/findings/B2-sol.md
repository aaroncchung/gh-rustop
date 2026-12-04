## Unit B′ — Commit flow (GPT-6.2 Sol)

Reviewed at commit 713dde5. Raw reviewer report, lightly condensed, not yet verified.

### Findings

#### B2-1 · critical · high
- **Where:** crates/state/src/changes.rs:243, :520; crates/git/src/ops.rs:548
- **Defect:** The discard backup skips a directory that occupies a tracked file's path. Git checkout can recursively remove that directory when restoring the tracked file.
- **Scenario:** Commit file `f`, replace it with a directory holding untracked `f/notes.txt`, discard only the deletion of `f` with backup on. Git restores `f` and deletes `f/notes.txt`; the backup holds neither.
- **Spec:** F2, §9.3. **Test:** discard in this fixture; assert the untracked bytes survive in the worktree or the backup.

#### B2-2 · high · high
- **Where:** crates/git/src/commit.rs:84, :236; crates/state/src/repos.rs:355
- **Defect:** Opening a repo deletes every temp index with the app's prefix, including one owned by a running commit. Git can reread the missing index after the pre-commit hook and commit an empty tree.
- **Scenario:** Start a commit in A with a paused pre-commit hook; switch to B and back to A; release the hook. The reopen deletes the live index after verification. Reviewer reproduced an empty-tree commit in a Git fixture by removing the index at that point.
- **Spec:** §5.5 steps 4, 6, 8. **Test:** gate a hook, switch away and back, release; assert the tree has the selection and keeps other tracked files.

#### B2-3 · high · high
- **Where:** crates/git/src/commit.rs:310, :325
- **Defect:** Undo treats an unresolvable `HEAD^` as proof HEAD is a root commit. A shallow boundary also hides the parent, so Undo can delete the checked-out branch.
- **Scenario:** `--depth=1` clone of a branch with ≥2 commits; Undo last commit deletes the branch ref and empties the index of the tip's files.
- **Spec:** F6. **Test:** Undo in a depth-one clone must refuse and keep ref and index.

#### B2-4 · high · high
- **Where:** crates/state/src/changes.rs:340, :358; crates/state/src/controller.rs:336
- **Defect:** Commit completion acts on the repo selected when the callback runs: it can wipe another repo's draft and attach the Undo banner and pending index sync to the wrong repo.
- **Scenario:** B has a saved draft; slow commit on A; switch to B during the hook; A finishes → B's draft cleared, and a failed index sync is recorded under B's id.
- **Spec:** F2, §5.5 step 7. **Test:** hold A's hook, select B, release with A's index locked; assert B untouched and the pending sync stored under A.

#### B2-5 · high · high
- **Where:** crates/state/src/changes.rs:350, :381; crates/git/src/commit.rs:309
- **Defect:** The after-commit Undo banner stores a summary but not the commit id; its action resets whatever is at HEAD when clicked.
- **Scenario:** Commit A in the app, commit B from a terminal, click Undo on A's banner → B is removed and B's message restored.
- **Spec:** F2, F6. **Test:** advance the branch externally after the banner shows; assert Undo leaves the new tip.

#### B2-6 · high · high
- **Where:** crates/git/src/commit.rs:238, :323; crates/state/src/changes.rs:369
- **Defect:** The parent-mismatch warning's Undo follows the amended commit's parent, which doesn't identify the commit the amend actually replaced.
- **Scenario:** Amend starting at C; after the HEAD check another tool commits X on C; the app amends X with a tree built from C and warns; the warning's Undo resets to C, dropping X.
- **Spec:** §5.5 step 6, F2. **Test:** gate before `git commit --amend`, create X, release; Undo must return to X.

#### B2-7 · high · high
- **Where:** crates/git/src/commit.rs:267, :280
- **Defect:** Pending-sync Retry validates HEAD and index entries, then runs a separate reset; another Git process can stage in between (TOCTOU).
- **Scenario:** After Retry validates `f`, a terminal stages a different `f`; the reset overwrites it and reports success.
- **Spec:** §5.5 step 7. **Test:** gate the reset after `ls-files`, stage a new blob, release; assert it survives.

#### B2-8 · high · high
- **Where:** crates/state/src/changes.rs:309; crates/git/src/commit.rs:162, :204
- **Defect:** Whole-file selection of a rename/copy authorises any change to the source path; cached verification only compares the path set.
- **Scenario:** `git mv old new`, recreate `old` with new content, check only the rename row → commit adds `new` and *modifies* `old`. With copy detection, checking a copy also stages edits to its unchecked source.
- **Spec:** §5.5 steps 2, 4; F2. **Test:** rename with recreated unchecked source, and copy with modified unchecked source; assert old path removed / source blob kept.

#### B2-9 · high · high
- **Where:** crates/git/src/status.rs:118; crates/git/src/diff.rs:303; crates/git/src/commit.rs:134
- **Defect:** Lossy UTF-8 decoding changes path identity before selection, staging and index sync; an invalid-UTF-8 path aliases one containing a literal U+FFFD.
- **Scenario:** Files `f\xFF` and `f�` both modified share a selection key; selecting the first sends Git the second's name.
- **Spec:** §5.4, §5.5 steps 2, 7. **Test:** byte-exact Unix paths; select the invalid-byte file; assert only its blob changes.

#### B2-10 · high · high
- **Where:** crates/state/src/repos.rs:527; crates/state/src/changes.rs:310; crates/git/src/commit.rs:181
- **Defect:** Refresh reloads only the open diff. A partial selection on another file keeps its stale patch, and verification compares against an expectation built from that same stale patch.
- **Scenario:** Select added line `version=2` in A, open B, change A's line to `version=3`, refresh, commit → `version=2` lands in HEAD though A no longer contains it.
- **Spec:** F2, §5.5 steps 3, 4. **Test:** that sequence; assert the selection resets and the old line is absent.

#### B2-11 · high · high
- **Where:** crates/git/src/commit.rs:125, :248; crates/git/src/status.rs:106
- **Defect:** The path list used for verification and index sync honours `diff.ignoreSubmodules=all`, while status overrides it; a gitlink change is committed but not synced.
- **Scenario:** With that config, commit an updated submodule pointer plus a regular file; the real index keeps the old gitlink, so status shows a staged revert of the submodule.
- **Spec:** §5.5 steps 4, 7. **Test:** compare new tree gitlink with real index entry.

#### B2-12 · medium · high
- **Where:** crates/git/src/diff.rs:380; crates/state/src/changes.rs:135, :174
- **Defect:** Opening a pure rename's diff clears its selection and disables the checkbox: "no text hunks" is treated as "index-only change".
- **Scenario:** `git mv old.txt new.txt`, open its diff → checkbox cleared; committing the rename alone is rejected as empty.
- **Spec:** §5.5, F2. **Test:** open a content-identical rename; assert it stays checkable and commits.

#### B2-13 · medium · high
- **Where:** crates/git/src/patch.rs:54
- **Defect:** Partial rename patches put raw paths in `rename from`/`rename to` headers; a newline in a path breaks the header.
- **Scenario:** Rename `old\nname` → `new\nname` with two edits, select one → `git apply` fails "lacks filename information".
- **Spec:** §5.5 step 3. **Test:** partial commit of such a rename on Unix.

#### B2-14 · medium · high
- **Where:** crates/state/src/repos.rs:381, :413; crates/state/src/changes.rs:449
- **Defect:** Automatic pending-sync retry runs on repo open but not on status refresh (spec: every refresh). An automatic retry that drops a stale record also skips the required notice.
- **Scenario:** Hold `index.lock` through a commit, release it, refresh → staged-revert persists until manual Retry or reopen; a later automatic drop is silent.
- **Spec:** §5.5 step 7. **Test:** real sync failure, then refresh repairs; repeat with intervening staging and assert notice.

#### B2-15 · medium · high
- **Where:** crates/git/src/diff.rs:335, :368
- **Defect:** The diff parser pairs raw records and patch sections by position, but a file→symlink type change has one raw record and two patch sections.
- **Scenario:** Replace a tracked file with a symlink and open its diff → only the deletion shows; in a multi-file diff the second section is attributed to the next file.
- **Spec:** §5.4, F2. **Test:** parse real output for a file→symlink change followed by another modified file.

### Test gaps
- Partial-commit property tests use an in-process patch applier that skips file headers, so Git's handling of rename metadata, path quoting and modes is untested.
- Rename integration test covers whole-file moves only; no edited rename with partial selection, no case-only rename on Windows.
- CRLF fixtures keep `core.autocrlf` off; normalisation during partial commits with it on is untested.
- No commit tests for a linked worktree's index, detached HEAD, or signed commits.

### Files reviewed
crates/git/src/{commit,patch,diff,status}.rs, crates/state/src/changes.rs, crates/git/tests/commit.rs — all reviewed.
