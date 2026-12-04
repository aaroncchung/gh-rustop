## Unit E1′ — Untrusted input: links, IPC, launching (GPT-6.2 Sol)

Reviewed at commit 713dde5. Raw reviewer report, not yet verified.

### Findings

#### E1b-1 · critical · confidence: high
- **Where:** crates/platform/src/launch.rs:407
- **Defect:** The Windows Recycle Bin action interpolates the repository path into PowerShell source. It escapes ASCII apostrophes, but PowerShell also treats typographic apostrophes (’ ‘ ‚ ‛) as string delimiters.
- **Failure scenario:** Confirm recycling a repository folder named `Editor’s notes`. The apostrophe terminates the path literal, so the command fails to parse. A crafted folder name can change the PowerShell statements executed under the user's account.
- **Spec:** F1, §9.1.
- **Test that would prove it:** Pass a temporary folder with a typographic apostrophe to a stub recycler and assert that the exact path arrives as a single data argument.

#### E1b-2 · high · confidence: high
- **Where:** crates/state/src/links.rs:164
- **Defect:** The PR-link fallback force-fetches into `refs/heads/pr/<n>` before checking whether that local branch contains independent work. The branch is overwritten before checkout can prompt.
- **Failure scenario:** While signed out and on `main`, open a PR link for a listed repository whose local `pr/42` contains an unpublished commit. The fetch replaces the branch tip with the remote PR head.
- **Spec:** §7.1, F7.
- **Test that would prove it:** Local fixture remote with a PR ref and a divergent local `pr/42`; run the fallback and assert the local tip is preserved unless the user resolves the collision.

#### E1b-3 · high · confidence: high
- **Where:** crates/state/src/links.rs:176, crates/state/src/links.rs:193, crates/state/src/controller.rs:327
- **Defect:** The fetch runs in the link's repository, but its completion calls `switch_to` against whichever repository is selected at that point.
- **Failure scenario:** Open a link to an unfetched branch in repo A, then select repo B while A's fetch runs. If B already has the corresponding remote-tracking ref, the completion creates and checks out a branch in B.
- **Spec:** §7.1.
- **Test that would prove it:** Delay A's fetch, select B, release the fetch; assert B's refs and checkout are untouched.

#### E1b-4 · high · confidence: high
- **Where:** crates/state/src/links.rs:134, crates/state/src/github.rs:415
- **Defect:** The link handler uses cached PRs by number without checking which GitHub repository supplied the list. The PR tab prefers `upstream`, while the link may match `origin` or another remote.
- **Failure scenario:** Fork at `origin`, parent at `upstream`, both with PR #12. With the upstream PR list loaded, a link to the fork's PR #12 checks out the parent's PR.
- **Spec:** §7.1, F7.
- **Test that would prove it:** Seed two remotes with distinct PR #12 heads, load the upstream list, open the origin link; assert only the origin PR head is used.

#### E1b-5 · high · confidence: high
- **Where:** crates/platform/src/dirs.rs:65, crates/platform/src/ipc.rs:85
- **Defect:** The Unix runtime-directory overrides accept any existing directory, including a symlink or a directory writable by another account. Socket mode 0600 protects the socket inode, but pathname replacement is controlled by the containing directory.
- **Failure scenario:** A portable setup points `GH_RUSTOP_RUNTIME_DIR` at a shared writable directory. Another account can replace the socket pathname there, and later launches can be misdirected while the real primary still holds its lock.
- **Spec:** §7.4.
- **Test that would prove it:** Point the override at a shared writable directory and at a symlink to it; assert startup rejects both before creating or connecting to an endpoint.

#### E1b-6 · medium · confidence: high
- **Where:** crates/platform/src/ipc.rs:113
- **Defect:** Windows derives the single-instance pipe name from `USERNAME` instead of the account SID. Distinct accounts with the same username get the same endpoint.
- **Failure scenario:** A local account and a domain account both named `alice` on one machine; the second collides with the first account's pipe and cannot reliably start its own instance.
- **Spec:** §7.4.
- **Test that would prove it:** Two Windows accounts with the same username and distinct SIDs; assert each can start and forward to its own primary.

#### E1b-7 · medium · confidence: high
- **Where:** crates/platform/src/ipc.rs:127, crates/platform/src/ipc.rs:155
- **Defect:** The Windows forwarding deadline stops applying once a client connects. The client waits indefinitely for the ACK, and the primary serves one blocking read at a time.
- **Failure scenario:** A primary pauses after creating its pipe; a second launch connects and waits forever for the ACK. A connected client that stops sending also blocks the primary from serving later launches.
- **Spec:** §7.4.
- **Test that would prove it:** Test peer that pauses after connecting; assert the wait is bounded and a later valid launch is forwarded.

#### E1b-8 · medium · confidence: high
- **Where:** crates/platform/src/url.rs:207, crates/state/src/links.rs:150
- **Defect:** When canonicalization fails, `resolve_inside` falls back to a lexical prefix check, skipping symlink resolution for existing parent components when the final file is missing.
- **Failure scenario:** A listed repo contains a symlink to a sibling directory. A link naming a missing file below that symlink passes validation, and the editor receives a path through which saving would create a file outside the repo.
- **Spec:** §7.2.
- **Test that would prove it:** Repo fixture plus a separate temp dir; request a missing file beneath a symlink to it and assert the editor launcher is never called.

#### E1b-9 · medium · confidence: high
- **Where:** crates/state/src/links.rs:137, crates/state/src/branches.rs:53
- **Defect:** A link processes `filepath` immediately after starting a checkout or showing a dirty-worktree prompt, using the original worktree and status.
- **Failure scenario:** Open a branch-and-file link while `main` has uncommitted changes. The editor opens `main`'s copy while the checkout confirmation is still pending, even if the user then cancels.
- **Spec:** §7.1.
- **Test that would prove it:** Two branches with different contents at one path and a recording editor stub; assert confirming opens the target branch's copy after checkout and cancelling launches nothing.

#### E1b-10 · medium · confidence: high
- **Where:** crates/platform/src/scheme.rs:176, crates/platform/src/scheme.rs:207, crates/state/src/links.rs:209
- **Defect:** Windows checks only the per-user registry key when deciding whether the scheme is free, and treats any command containing the substring `gh-rustop` as its own when unregistering.
- **Failure scenario:** A machine-wide handler is silently shadowed by the new per-user entry. A per-user handler whose directory happens to contain `gh-rustop` can be deleted when the toggle is turned off.
- **Spec:** §7.3.
- **Test that would prove it:** Registry fixtures for a machine-wide handler and an unrelated per-user exe in a `gh-rustop` directory; assert the first requires consent and the second survives unregistering.

#### E1b-11 · medium · confidence: high
- **Where:** crates/app/src/main.rs:88, crates/platform/src/ipc.rs:113
- **Defect:** The app discards the forwarded Wayland activation token before it reaches the UI. The Windows forwarder also omits the foreground-permission handoff (`AllowSetForegroundWindow`) to the primary.
- **Failure scenario:** On GNOME Wayland, click an Open in Desktop link while the app is behind the browser. The primary selects the repo but stays in the background.
- **Spec:** §7.4.
- **Test that would prove it:** Activate a background instance from a foreground browser on Wayland and Windows; assert the window raises and the repo is selected.

#### E1b-12 · medium · confidence: high
- **Where:** crates/platform/src/scheme.rs:79
- **Defect:** The `.desktop` generator quotes the executable path without escaping literal `%` as `%%` or applying both required layers of backslash escaping.
- **Failure scenario:** Register a dev build from a directory containing a literal `%u`; the exe token contains an unintended field code, so Open in Desktop can't reliably launch it.
- **Spec:** §7.3.
- **Test that would prove it:** Generate a handler for a stub exe under a path containing `%` and `\`; launch via GIO and assert exe and URL round-trip exactly.

#### E1b-13 · medium · confidence: high
- **Where:** crates/app/src/main.rs:38
- **Defect:** Startup collects arguments with `std::env::args()`, which panics on non-UTF-8 arguments on Unix, before local-path validation.
- **Failure scenario:** `gh-rustop open <repo path with a non-UTF-8 byte>` panics instead of opening the repo or reporting a path error.
- **Spec:** §7.1, §7.2.
- **Test that would prove it:** On Unix, invoke the binary with an `OsString` path containing a non-UTF-8 byte; assert it opens or forwards the exact path.

#### E1b-14 · low · confidence: high
- **Where:** crates/platform/src/launch.rs:270
- **Defect:** On Windows, Show in File Manager passes only the parent directory to Explorer, so the file is never selected.
- **Failure scenario:** Show in File Manager on `notes, draft.txt` opens the folder without selecting the file.
- **Spec:** F8.
- **Test that would prove it:** Invoke the file action for a fixture with a comma in its name; assert Explorer selects that item.

### Test gaps
- End-to-end on-disk match flow: cancelling leaves the repo list untouched; confirming adds the repo and keeps the link follow-up.
- Simultaneous first launches on Ubuntu with `XDG_RUNTIME_DIR` unset and no fallback directory yet.
- Oversized and truncated IPC frames, followed by a valid forwarded launch, to verify recovery.
- Disabling scheme handling leaves CLI `open` usable and shows the disabled notice for a scheme launch.

### Files reviewed
crates/platform/src/{url,scheme,ipc,launch,dirs}.rs, crates/state/src/links.rs, crates/app/src/main.rs — all reviewed.
