# Code review findings

Full-codebase bug review of gh-rustop, December 2026, at commit `713dde5`.
This page is the summary. The detailed write-up for every issue (where it is, the
failure scenario, the evidence and a fix direction) is in
[`review/FINDINGS.md`](review/FINDINGS.md). The raw reviewer reports are in
[`review/findings/`](review/findings/).

## Results

167 raw findings from 12 reviewers merged into **141 distinct issues**. Every critical and
high issue was checked against the code; medium and low issues were only deduplicated.

| Severity | Confirmed | Plausible | Not checked | Total |
|---|---|---|---|---|
| Critical | 5 | 2 | – | 7 |
| High | 40 | 7 | – | 47 |
| Medium | 6 | 1 | 68 | 75 |
| Low | – | – | 9 | 9 |
| **Total** | **51** | **10** | **77** | **141** (+ 3 refuted) |

- **Confirmed:** the code path was traced and the failure follows. 12 of these also
  have a test that fails on the current code.
- **Plausible:** the code matches the claim, but the trigger is Windows-only or a race
  that couldn't be run here.
- **Refuted (3):** G-1 (CI clippy passes), and C1-2 and C1-7, which nothing in the app
  can trigger today. C1-7 becomes real once End in History walks the whole history (F-10).

## Critical

| # | Issue | Test |
|---|---|---|
| R-1 | Undo last commit on a detached first commit deletes `.git/HEAD`; the repo stops opening. | ✓ |
| R-2 | Discarding a deleted file whose path is now a folder deletes the untracked files inside it, with no backup. | ✓ |
| R-3 | Aborting a conflicted stash restore deletes the file a restored symlink points to. | ✓ |
| R-4 | Aborting a conflicted stash restore deletes an untracked file the stash never restored. | – |
| R-5 | A failed "Leave changes" branch switch loses staged content and drops the stash that held it. | ✓ |
| R-6 | Windows: a curly apostrophe in a repo path breaks out of the Recycle Bin PowerShell command. *(plausible)* | – |
| R-7 | Windows: the instance and helper pipes use the default DACL, a username-based name and no read timeouts. *(plausible)* | – |

## High, by area

**Commit flow**
- R-8 Switching repos during a commit deletes its temporary index, and Git commits an empty tree (every file deleted). ✓ test
- R-11 Checking a rename also commits unselected changes at the old path. ✓ test
- R-12 A line selection on a file that isn't open goes stale and commits lines no longer in the file.
- R-21 Pure renames, deleted empty files and whitespace-only edits are treated as "index only" and can't be committed.
- R-22 A file replaced by a symlink shifts every later file's patch in the diff.
- R-23 The Undo banner undoes whatever is at HEAD, not the commit it was shown for.
- R-24 With `diff.ignoreSubmodules=all`, committed submodule pointers aren't synced to the index.

**Working on the wrong repo** (async completions and prompts ignore which repo they belong to)
- R-9 Operation completions act on the selected repo. "Stash and continue" can rebase the wrong repo. ✓ test
- R-16 Prompts survive a repo switch; "discard without backup" discards the same paths in the other repo. ✓ test
- R-36 Replacing a pending askpass/editor prompt leaves Git hung for 10 minutes.
- R-37 Removing a repo races its write queue and orphans discard backups.
- R-38 "Create repository" with "Publish to GitHub" never publishes.

**History, Undo and backups**
- R-10 Undo in a shallow clone deletes the branch. ✓ test
- R-15 Undo/Restore can move a branch checked out in another worktree.
- R-25 The squash/reword message is lost when the rebase stops on a conflict.
- R-26 A rewrite that stops on a conflict records a backup that can't be undone after Continue.
- R-27 Restoring an Amend backup leaves later commits' paths staged.
- R-28 Restoring a deleted annotated tag brings it back as a lightweight tag.
- R-29 History search copies its whole result list for every batch (quadratic on large repos).

**Branches, sync and conflicts**
- R-14 A stash restore over an index-only file, then Abort, wipes its only copy.
- R-30 Force-push confirmation pushes whichever branch is current when you click confirm.
- R-31 "Also delete on the remote" doesn't back up the remote branch.
- R-32 A file with only `=======` / `>>>>>>>` left is treated as resolved.
- R-33 The conflict scan follows symlinks and judges them by their target.
- R-34 `pull.rebase=no`, `off` or `0` selects rebase instead of merge.

**Storage**
- R-35 If the database can't be opened, the app silently uses an empty in-memory one and loses the session.

**Security and links**
- R-13 A PR link force-fetches over a local `pr/N` branch with no backup.
- R-17 A `remote:` line from a server can make the app offer to trust `*` (`safe.directory *`). ✓ test
- R-18 A link to a missing file under a symlinked folder escapes the repo. ✓ test
- R-19 Credentials containing `'` or `"` aren't redacted in logs. ✓ test
- R-20 Running Git hangs forever if a grandchild (SSH master, background hook) keeps the output pipes open.
- R-39 PR links use the loaded PR list without checking which repo it came from.

**GitHub**
- R-40 Token sign-in and sign-out don't cancel a pending browser sign-in, which can switch accounts later.
- R-41 The branch header matches PRs by branch name only (wrong checks, wrong re-run).
- R-42 Any remote named `upstream` is treated as the fork parent.

**UI**
- R-43 Enter confirms a hidden dialog (e.g. Discard) instead of the visible prompt.
- R-44 Discard Lines applies saved line positions to whatever diff is current.
- R-45 Split-view drag selects lines you never touched.
- R-46 A drag released outside the diff applies to the next file.
- R-47 The "Start from the default branch" checkbox in New Branch does nothing.

**Plausible (Windows or timing; not reproduced here)**
- R-48 The parent-mismatch "Undo commit" drops the other tool's commit.
- R-49 The pending index-sync retry can overwrite staging done in between.
- R-50 The write queue isn't strictly FIFO, and the busy indicator clears early.
- R-51 Windows Terminal splits a repo path at `;`.
- R-52 `.git.` / `.git ` link paths and `.git.git` repo names get past the checks on Windows.
- R-53 URL-scheme ownership detection is unreliable (HKLM ignored, substring match).
- R-54 The Unix runtime directory is accepted without owner/permission checks.

## Recurring causes

Several issues share a root cause, so one fix covers many:

1. **Callbacks and prompts don't carry a repo id** (R-9, R-16, R-36, R-38, R-39, D-1).
   Capture the repo id when an operation starts and drop the result if it no longer matches.
2. **Writes outside the per-repo queue** (R-8, R-37, X-3, X-5). Temp-index cleanup,
   `update-index --refresh`, repo removal and backup pruning should all go through it.
3. **Missing backups before destructive steps** (R-5, R-13, R-31, X-4). §9.3 asks for one
   before every ref change, including Undo itself.
4. **Path handling** (R-3, R-18, B2-9). Symlinks are followed where the link itself is
   meant, and non-UTF-8 names are decoded lossily.

## Suggested fix order

1. Data loss and repo corruption: R-1, R-8, R-2, R-5, R-3, R-4, R-14, R-10.
2. The wrong-repo family: R-9, R-16 (one fix pattern).
3. Security: R-17, R-19, R-18, R-13, then the Windows items R-6 and R-7.
4. The remaining high issues, then the 68 unchecked medium issues by area.

When a bug is fixed, its test turns green. Remove the test's `#[ignore]` line so it stays in
the suite as a regression test.

## Failing tests

12 tests prove the worst confirmed bugs. Each is marked
`#[ignore = "review R-<n>: …"]`, so the normal suite stays green. Run them with:

```sh
cargo test --no-fail-fast --workspace --exclude gh-rustop --exclude gh-rustop-ui -- --ignored
```

| Test | Issue | File |
|---|---|---|
| `undo_detached_root_commit_keeps_head` | R-1 | crates/git/tests/commit.rs |
| `undo_in_shallow_clone_keeps_branch` | R-10 | crates/git/tests/commit.rs |
| `rename_selection_does_not_commit_recreated_old_path` | R-11 | crates/git/tests/commit.rs |
| `discard_of_file_replaced_by_directory_keeps_untracked_contents` | R-2 | crates/state/tests/controller.rs |
| `stash_abort_keeps_symlink_target` | R-3 | crates/state/tests/controller.rs |
| `failed_switch_rollback_keeps_staged_content` | R-5 | crates/state/tests/controller.rs |
| `reselecting_repo_during_commit_keeps_temp_index` | R-8 | crates/state/tests/controller.rs |
| `commit_completion_does_not_touch_other_repo` | R-9 | crates/state/tests/controller.rs |
| `discard_prompt_does_not_follow_repo_switch` | R-16 | crates/state/tests/controller.rs |
| `dubious_ownership_ignores_remote_lines` | R-17 | crates/git/src/errors.rs |
| `resolve_inside_rejects_missing_file_under_symlink` | R-18 | crates/platform/src/url.rs |
| `redacts_userinfo_with_quote` | R-19 | crates/platform/src/redact.rs |

All 12 fail on the current code, and the rest of the suite passes (Ubuntu, Git 2.53).

## How the review was done

- **Automated checks** ([`review/phase0/`](review/phase0/)): crate layering holds, 100
  of 100 non-UI tests pass, and about 800 pedantic clippy warnings, all style-only.
  The app and UI test binaries couldn't link locally (`libxcb1-dev` missing). Dependency
  audits (`cargo-audit`, `cargo-deny`) weren't run.
- **Reviewers:** the code was split into units by risk ([`review/briefs/`](review/briefs/)).
  - Gemini 4 Neon: commit flow, links/IPC, running Git, history rewrites, controller.
  - GPT-6.2 Sol: second opinions on the commit flow and links/IPC, plus branches/sync,
    GitHub/auth, UI and CI.
  - Claude Opus 5.5: cross-crate invariants.
- **Verification:** Claude Opus 5.5 merged the duplicates, checked each critical and high
  issue against the code (with Git experiments in scratch repos), and wrote the failing
  tests.
- Findings reported independently by two models were among the most reliable. Sol's
  reports were the noisiest, as expected.
