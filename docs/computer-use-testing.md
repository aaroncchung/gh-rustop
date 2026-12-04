# Computer-Use Agent Guide: Bug Testing & Performance Evals

Instructions for AI agents using GUI computer use (screen capture, mouse, keyboard, and shell access) to test `gh-rustop` for bugs or run performance evaluations on Ubuntu (Wayland/X11) and Windows 11.

For full product requirements and performance targets, see [SPEC.md](../SPEC.md), [bench/README.md](../bench/README.md), and [docs/release-checklist.md](release-checklist.md).

---

## 1. Safety & Isolation Rules (Always Follow First)

1. **Never test against real user repositories or the `gh-rustop` repo itself.** Always use freshly created temporary repos or copies of the generated fixtures in `bench/fixtures/repos/`.
2. **Always isolate app state** with environment variables:
   - `GH_RUSTOP_HOME=<tempdir>` — puts `config/` (`settings.toml`, `keymap.toml`), `data/` (`gh-rustop.db`, `logs/`, `crashes/`, `discarded/`), and `cache/` (`avatars/`) under one disposable folder.
   - `GH_RUSTOP_NO_OS_INTEGRATION=1` — disables `x-github-client://` URL-scheme registration, system keychain reads/writes, and GitHub release update checks. Only omit this when explicitly testing OS integration.
   - **Linux:** set `GH_RUSTOP_RUNTIME_DIR=/tmp/ghr-rt-XXXX` (`chmod 700`, short path — Unix sockets have a ~100-byte limit). This isolates the single-instance lock and socket (`gh-rustop.lock`, `gh-rustop.sock`) from any user session **without** overriding `XDG_RUNTIME_DIR` (so `WAYLAND_DISPLAY` keeps working).
   - **Windows:** the single-instance named pipe is `gh-rustop-<USERNAME>` and is not overridable by env var. Before starting a test or eval, confirm no other `gh-rustop.exe` process is running.
3. **Never touch GitHub.com unless explicitly asked.** Test fetch, pull, push, branch publish, diverged pulls, and force-push-with-lease against a local bare remote (`git init --bare /tmp/.../remote.git`).
4. **Do not pollute tracked benchmark files.** During exploratory evals, pass `--dir <tempdir>` to `gh-rustop-bench` so you do not overwrite `bench/results/` or `bench/README.md` unless the task explicitly asks to record a new baseline.

---

## 2. Building, Fixtures & Launching

### 2.1 Choose the Right Build

| Purpose | Command | Binary |
|---|---|---|
| Functional bug testing (fast compile, debug assertions enabled) | `cargo build -p gh-rustop` | `target/debug/gh-rustop` |
| Performance evals & ready-signal timing (**required** for all perf work) | `cargo build --release -p gh-rustop --features bench` | `target/release/gh-rustop` |

> Never report performance numbers from a debug build. Release builds use fat LTO (`lto = "fat"`, `codegen-units = 1`, `panic = "abort"`), so build once and reuse the binary.

### 2.2 Generate & Clone Disposable Test Fixtures

```sh
cargo xtask fixtures
```

This generates three synthetic repos under `bench/fixtures/repos/`:
- `small` — ~500 commits across 60 files, plus `diff5k.rs` (2,500 lines modified → 5,000-line working-tree diff).
- `dirty` — 12,000 tracked files (10,000 modified) + 2,000 untracked files.
- `conflict` — an active merge leaving 200 conflicted files under `c/file0.txt`..`c/file199.txt`.

Before running mutating bug tests, copy any fixture into a scratch directory so `bench/fixtures/repos/` stays pristine:

```sh
SCRATCH=$(mktemp -d /tmp/ghr-test-XXXXXX)
cp -a bench/fixtures/repos/small "$SCRATCH/small"
```

### 2.3 Launch Commands

**Linux (bug testing with verbose logs):**
```sh
export GH_RUSTOP_HOME="$SCRATCH/home"
export GH_RUSTOP_RUNTIME_DIR=$(mktemp -d /tmp/ghr-rt-XXXXXX)
chmod 700 "$GH_RUSTOP_RUNTIME_DIR"
export GH_RUSTOP_NO_OS_INTEGRATION=1
export GH_RUSTOP_LOG=debug
export GH_RUSTOP_LOG_STDERR=1

./target/debug/gh-rustop open "$SCRATCH/small" >"$SCRATCH/stdout.log" 2>"$SCRATCH/stderr.log" &
APP_PID=$!
```

**Windows (PowerShell, bug testing):**
```powershell
$Scratch = Join-Path $env:TEMP ("ghr-test-" + [guid]::NewGuid().ToString("N").Substring(0,8))
New-Item -ItemType Directory -Force -Path $Scratch | Out-Null
$env:GH_RUSTOP_HOME = Join-Path $Scratch "home"
$env:GH_RUSTOP_NO_OS_INTEGRATION = "1"
$env:GH_RUSTOP_LOG = "debug"
$env:GH_RUSTOP_LOG_STDERR = "1"

$proc = Start-Process -FilePath ".\target\debug\gh-rustop.exe" `
  -ArgumentList @("open", "$Scratch\small") `
  -RedirectStandardOutput "$Scratch\stdout.log" `
  -RedirectStandardError "$Scratch\stderr.log" `
  -PassThru
```

**For performance evals:** unset `GH_RUSTOP_LOG` and `GH_RUSTOP_LOG_STDERR` (verbose debug logging skews timings and memory) and launch `target/release/gh-rustop` built with `--features bench`. When the first repo view with status data paints, it prints `GH_RUSTOP_READY <ms>` to stdout.

### 2.4 Opening Additional Repos Without Native Folder Pickers

Native folder pickers (XDG portal on Ubuntu, Win32 dialog on Windows) are fragile under computer use. To add or switch to another repo deterministically while `gh-rustop` is already running, invoke the CLI with the same `GH_RUSTOP_RUNTIME_DIR` (Linux) — it forwards over single-instance IPC and brings the window to the front:

```sh
./target/debug/gh-rustop open "$SCRATCH/other-repo"
```

Only click **"Add local repository…"** (`Ctrl+O`) when explicitly testing the folder-picker dialog itself.

### 2.5 Teardown & Cleanup

Always clean up at the end of a run (and after any crash/timeout) so stray processes, sockets, or gigabyte fixture copies don't pollute later runs:
1. Confirm the `gh-rustop` window is focused before pressing `Ctrl+Q` (never send `Ctrl+Q` blindly or you may quit another desktop app).
2. Wait 2 s, then verify `$APP_PID` and any child `git` processes exited; terminate stragglers (`kill` / `Stop-Process`).
3. Remove temporary `$SCRATCH` and `$GH_RUSTOP_RUNTIME_DIR` folders.

---

## 3. Driving `gh-rustop` Effectively with Computer Use

### 3.1 Toolkit, Readiness & Vision Quirks (gpui)

- **No accessibility tree:** `gh-rustop` is built with `gpui` + `gpui-component` and intentionally does not expose AT-SPI / UI Automation accessibility trees (SPEC §15). **Always rely on screenshots, keyboard navigation, CLI forwarding, logs, and Git ground-truth checks** rather than accessibility element queries.
- **Window geometry & focus:** launches centered at `1200×780` (minimum `720×480`), `app_id = "gh-rustop"`, client-side custom title bar (`TitleBar`) on Wayland and Windows. Title updates to `<repo-name> — gh-rustop`. On Wayland (GNOME), programmatic activation without a valid `XDG_ACTIVATION_TOKEN` may show a *"Window is ready"* notification instead of raising focus — click the `gh-rustop` window before sending keystrokes.
- **Wait for readiness before asserting:** avoid false bug reports from racing background `git status` or history page loads. Wait for `GH_RUSTOP_READY` (bench builds) or verify the expected `<repo-name> — gh-rustop` title and cleared busy spinner before taking assertions or clicking action buttons.
- **Verify state after every action:** take a screenshot after modals, tabs, or destructive actions, and cross-check repository state on disk with `git` commands (`git status --porcelain=v2`, `git log -n 5`, `git show --stat`, `git stash list`, `git for-each-ref`).

### 3.2 Prefer Keyboard Shortcuts & Command Palette Over Pixel Clicking

Every shortcut below comes from `crates/ui/src/keymap.rs` and works across window sizes and DPI scales. Pay attention to **focus context**:

| Context | Shortcut | Action |
|---|---|---|
| Global (`GhRustop`) | `Ctrl+Shift+P` | Command Palette (fuzzy-search any currently available command) |
| Global (`GhRustop`) | `Ctrl+1` / `Ctrl+2` / `Ctrl+3` | Switch to **Changes** / **History** / **Pull requests** tab |
| Global (`GhRustop`) | `Ctrl+T` | Switch repository modal |
| Global (`GhRustop`) | `Ctrl+B` | Branch picker modal |
| Global (`GhRustop`) | `Ctrl+Shift+N` | New branch modal |
| Global (`GhRustop`) | `Ctrl+P` / `Ctrl+Shift+L` / `Ctrl+Shift+F` | Push / Pull / Fetch |
| Global (`GhRustop`) | `Ctrl+Shift+S` | Stash all changes (`-u`) |
| Global (`GhRustop`) | `Ctrl+Shift+D` | Toggle Unified / Split diff layout |
| Global (`GhRustop`) | `Ctrl+Shift+B` | Toggle repository sidebar |
| Global (`GhRustop`) | `Ctrl+Shift+O` | Open from URL modal |
| Global (`GhRustop`) | `Ctrl+O` / `Ctrl+Shift+C` / `Ctrl+N` | Add local repo / Clone / New repo |
| Global (`GhRustop`) | `Ctrl+,` | Settings modal |
| Global (`GhRustop`) | `Ctrl+Shift+A` / `` Ctrl+` `` / `Ctrl+Shift+E` | Open in editor / terminal / file manager |
| Global (`GhRustop`) | `Ctrl+Q` | Quit |
| List (`GhList`) | `Up` / `Down` / `Home` / `End` | Navigate Changes file list or History commit list |
| List (`GhList`) | `Space` | Toggle file checkbox (Changes) or multi-select commit (History) |
| List (`GhList`) | `Ctrl+Z` | Undo last commit (when undo banner is active) |
| Commit box (`CommitBox`) | `Ctrl+Enter` | Commit (or Amend when **Amend** is ticked) |
| Modal (`GhModal`) | `Up` / `Down` / `Enter` / `Escape` | Navigate list modal, confirm, or close modal/prompt |

**Focus tips:**
- If `Up`/`Down`/`Space` don't move the selection, click inside the file list or commit list first to focus `GhList`.
- Use `Ctrl+Shift+P` to reach modal flows without hunting for toolbar icons: e.g., type `Merge into`, `Squash and merge`, `Rebase current`, `Compare to`, `Stashes`, `Backups`, `Recover discarded`, `Rename branch`, `Delete branch`, `Write commit-graph`, or `Remove repository`.

### 3.3 Pointer-Only Interactions

These require mouse actions on the screenshot:
- **Diff line/hunk picking (Changes tab):**
  - Click a changed line's **gutter** (left margin of the diff) to toggle that line.
  - **Mouse-down and drag** vertically along the gutter to toggle a contiguous range of changed lines.
  - Click a **hunk header** (`@@ ... @@`) to toggle the whole hunk.
  - Note: line picking is disabled whenever **"Hide whitespace"** is toggled on.
- **Context menus (right-click):**
  - *File row (Changes tab):* Discard changes…, Discard all changes…, Discard selected lines…, Ignore file, Ignore all `.ext` files, Copy path, Open in editor, Show in file manager; plus for conflicted files: `Use <ours>`, `Use <theirs>`, Keep file / Delete file (delete-modify), Open in merge tool, Mark as resolved / unresolved.
  - *Commit row (History tab):* Create branch from this commit…, Create tag…, Check out this commit, Cherry-pick onto…, Revert this commit, Reset to this commit…, Edit message…, Move up (later), Move down (earlier), Copy SHA, View on GitHub; plus when ≥ 2 commits are multi-selected (`Ctrl+Click` or `Space`): Squash N commits…, Cherry-pick N commits onto….
- **Pane resizing:** drag the vertical divider between the file/commit list and the diff/detail pane (`h_resizable`), or between commit files and commit diff (`v_resizable`).

### 3.4 Checking Logs & Crash Reports

After every test scenario (and immediately if the window disappears or freezes):
1. Check `$GH_RUSTOP_HOME/data/crashes/` — **any `crash-*.txt` file is an automatic P0 bug.**
2. Inspect `$GH_RUSTOP_HOME/data/logs/gh-rustop.log` for `ERROR` or unexpected `WARN` lines, panics, or failed Git invocations.
3. Verify secret redaction if tokens/credentials were exercised (no raw `ghp_`, `gho_`, `github_pat_`, or bearer strings in logs).

---

## 4. Mode A: Bug Testing Playbook

Run tests against **disposable temp repos**. After every mutating UI action, verify both the **visual UI** (screenshot) and the **on-disk Git ground truth** (shell).

### Suite 1 — Startup, Repository Management, Single-Instance & Links (F1)
1. **Empty state:** launch with a fresh `GH_RUSTOP_HOME` and no args. Verify the "Let's get started" screen renders with working buttons (`Add local repository…`, `Clone repository…`, `New repository…`).
2. **Create new repository offline (`Ctrl+N`):** create a repo with README, a `.gitignore` template, and a license template. Verify `git log` / files on disk match the selected templates without network access.
3. **Add repos & drag-and-drop:** test `gh-rustop open <repo-a>` and `gh-rustop open <repo-b>` (verify single-instance IPC forwarding: only one process stays alive, second command exits fast, existing window activates and switches). Also test Command Palette → **Add all repositories in a folder…** (3-level scan) and dragging a repo folder onto the window.
4. **Clone from local bare URL (`Ctrl+Shift+C`):** clone a local bare repo path/`file://` URL, verify progress updates, destination validation, and that `Escape` does not dismiss the dialog while cloning is running.
5. **Missing repo & removal:** delete/rename a tracked scratch repo folder on disk while `gh-rustop` is closed or open → verify the red `missing` badge in the sidebar, graceful behavior when clicked, and **Remove repository from list…** (test list-only removal; optionally test "Move to Trash/Recycle Bin" on a disposable repo).
6. **Link confirmation safety:** press `Ctrl+Shift+O` (Open from URL) and enter an `x-github-client://openRepo/https://github.com/octocat/Hello-World` URL for a repo not added locally. Verify it prompts before cloning and never clones automatically.
7. **Corrupt settings, missing Git, unsupported repo formats & stale lock recovery:**
   - Write invalid TOML (`not = [valid`) to `$GH_RUSTOP_HOME/config/settings.toml` and restart → verify warning banner (`settings.toml couldn't be read, so defaults are used`) and usable defaults.
   - Set `[git] path = "/nonexistent/git"` in `settings.toml` → verify the red `"Git wasn't found"` banner with **Check again** button appears and recovers after fixing the path.
   - Create `.git/index.lock` in a scratch repo and try committing → verify the error banner offers a **Remove index.lock** fix button that recovers cleanly.
   - Open a bare repository (`git init --bare`) → verify a clear non-crashing banner/error (`format_problem`) rather than a crash or infinite spinner.
   - Drop a dummy `crash-20260101T000000Z.txt` in `$GH_RUSTOP_HOME/data/crashes/` and start the app → verify the next-start crash-report notice (`Show report`) works without network calls.
8. **Restart persistence & rapid repo-switch concurrency:**
   - Add two repos, write a commit draft, and quit (`Ctrl+Q`) → relaunch with the same `GH_RUSTOP_HOME` and verify repo list, last-selected repo, settings, and drafts persist cleanly.
   - Rapidly switch between `dirty` (slow status) and `small` several times in a row — verify stale status/diff results from `dirty` never overwrite `small`'s view and busy buttons do not stay permanently disabled.

### Suite 2 — Changes, Partial Commits & Diff Viewer (F2)
Set up a disposable repo containing: (a) a multi-hunk text file with ≥ 20 modified lines, (b) an untracked file, (c) a deleted file, (d) a binary file, (e) a file with mode change (`chmod +x`), (f) a file with CRLF endings, (g) a file with no trailing newline, (h) a staged rename (`git mv`), (i) an index-only staged change (edit → `git add` → revert working tree copy so working tree matches `HEAD`), (j) a modified symlink, (k) a modified submodule (if practical), (l) an image file (transparent PNG + JPEG/SVG), and (m) files with special names (spaces, `[brackets]`, Unicode) plus lines containing tabs and multibyte UTF-8/emoji.

1. **Tri-state checkboxes & file kinds:** toggle individual files, click the header select-all checkbox, verify partial (`–`), checked (`✓`), and empty states. Verify renamed files show `old → new` (`R`), index-only files show `S` without a checkbox and display `"This file differs only in the index…"`, symlinks show target text, and submodules show `"Submodule commit changed: <old> → <new>"`.
2. **Partial line & hunk commit:**
   - Select the multi-hunk file, toggle a subset of lines via gutter click/drag and a hunk via hunk header click.
   - Verify the file checkbox switches to partial (`–`).
   - Focus the commit Summary box, type a message, press `Ctrl+Enter`.
   - **Ground truth:** run `git show HEAD` and `git diff` — verify *only* the selected lines were committed, the unselected lines remain in the working tree, and `git diff --cached` is empty.
   - Repeat with CRLF and no-trailing-newline files.
3. **Co-authors, Amend & Undo banner:**
   - Click **Co-authors…**, filter and add a contributor, commit, and verify `Co-authored-by:` trailer in `git log -1` and that co-authors clear afterward.
   - Check the **Amend** box (verify summary/description pre-fill if empty), modify message or include another file, commit.
   - Click **Undo** on the post-commit banner. Verify HEAD returns to the pre-amend commit (`git rev-parse HEAD`), amended changes return unstaged, and nothing is lost.
4. **Undo first (unborn) commit:** in a fresh `git init` repo with 1 commit, click **Undo** (or `Ctrl+Z` in `GhList`). Verify the branch returns cleanly to unborn state with files back in Changes and message restored in the commit box.
5. **Discard, Recover & Ignore:**
   - Right-click a modified file → **Discard changes…** → confirm. Verify `git status` shows the file reverted. Open `Ctrl+Shift+P` → **Recover discarded changes…** and verify the backup exists under `$GH_RUSTOP_HOME/data/discarded/` and can be recovered. Repeat with **Discard selected lines…** on a partial selection.
   - Test discarding >100 MB of untracked/modified data to verify the **"discard without backup"** safety prompt appears before deleting.
   - Right-click an untracked file → **Ignore file** and **Ignore all `.ext` files** → verify `.gitignore` is created/appended cleanly (preserving trailing newline) and the file disappears from Changes.
6. **Diff controls & special diffs:**
   - Press `Ctrl+Shift+D` (and click **Split** / **Unified**) — check line alignment, scrolling, and long-line handling.
   - Click **Hide whitespace** — confirm whitespace-only edits disappear and gutter line-picking disables.
   - Click **More context** — confirm surrounding context expands.
   - Open an 8,001–19,000-line diff (plain text, syntax off) and a >20,000-line changed file (large-diff guard: `This diff is large…` + **Load diff** button).
   - Click binary, mode-only, and image files — verify `"Binary file not shown."`, `"File mode changed from 100644 to 100755."`, and Before/After image previews with dimensions/size.
7. **Draft persistence & long messages:** type a >72-char summary + multi-line description (testing auto-grow) on `main`, wait >600 ms (500 ms debounce), switch to another branch, verify the commit box clears, switch back to `main`, verify the draft returns.
8. **External edits & watcher hygiene:** with `gh-rustop` focused, modify files and run `git commit` / `git checkout` in a terminal. Verify `RepoWatcher` refreshes the UI promptly (~150–300 ms) without entering a refresh loop during rapid writes or `.git/index.lock` churn. Also test inside a **linked Git worktree** (`git worktree add`).
9. **Failing pre-commit hook:** install a `.git/hooks/pre-commit` that prints a message to stderr and exits `1`. Attempt to commit. Verify an error banner appears with expandable Git output showing the hook's message, and **ground truth:** `git diff --cached` is still empty.

### Suite 3 — History & History Editing (F3, F6)
1. **Virtualised list & search:** open `small` (or `large`), switch to **History** (`Ctrl+2`), scroll rapidly up/down, type into `Search by message, author or SHA` (test message substring, author name, and 7-char SHA prefix). Verify results stream in without freezing input, and clearing the search restores the full list.
2. **Compare view:** click **Compare…** in History, pick another branch, verify ahead/behind counts and clean/conflict merge preview text.
3. **History rewrites & Undo (on a repo with ≥ 4 linear non-merge commits on `main`):**
   - **Edit message (Reword):** right-click a non-HEAD commit → **Edit message…** → include a line starting with `#123 note` in the body → confirm. Verify `git log` preserved the `#123 note` line verbatim and did not strip it as a comment.
   - **Reorder:** right-click commit → **Move up (later)** / **Move down (earlier)**. Verify new commit order in `git log`.
   - **Squash:** `Ctrl+Click` (or `Space` on) two adjacent commits → right-click → **Squash 2 commits…** → edit combined message → confirm.
   - **Cherry-pick onto branch:** single and multi-select commits → right-click → **Cherry-pick onto…** → pick target branch (also test with uncommitted changes present so the switch/stash prompt triggers).
   - **Undo & Backup refs:** after each rewrite, verify `git for-each-ref refs/gh-rustop/backup/` created a backup ref, and click **Undo** on the banner (or open `Ctrl+Shift+P` → **Backups…**) to confirm exact restoration of `HEAD`.
   - **`rebase.updateRefs` & merge-range safety:** create a second branch pointing to an ancestor commit, set `git config rebase.updateRefs true`, reword HEAD, and verify the other branch ref did **not** move. Also verify rewriting across a merge commit is safely rejected/disabled rather than flattening the merge.
   - **Already-pushed rewrite warning:** push commits to the local bare remote, then rewrite one — verify the warning that a force push will be needed appears before rewriting.
4. **Tags, Commit-Graph, Reset, Revert & Detached HEAD:**
   - Right-click commit → **Create tag…** → verify tag pill appears on the commit row and in `git tag`; verify deleting a tag works cleanly.
   - Run Command Palette → **Write commit-graph (faster history)** → verify `.git/objects/info/commit-graph` is created and history browsing still works cleanly.
   - Right-click commit → **Revert this commit** → verify new revert commit.
   - Right-click commit → **Reset to this commit…** → confirm → verify mixed reset (commits' changes appear unstaged in Changes).
   - Right-click commit → **Check out this commit** → verify detached HEAD warning banner with **Create branch** button.

### Suite 4 — Branches, Stashes & Local-Remote Sync (F4)
Create a local bare remote (`git init --bare "$SCRATCH/origin.git"`) and point a working repo's `origin` at it.

1. **Branch lifecycle:** `Ctrl+Shift+N` create branch `feat-a`; `Ctrl+B` fuzzy-search and switch; Command Palette → **Rename branch…**; Command Palette → **Delete branch…** (test unmerged branch double confirmation and backup ref creation).
2. **Switch with uncommitted changes:** modify a file on `main`, switch to `feat-a` via `Ctrl+B`:
   - Test **"Leave my changes"** → verify `git stash list` contains `!!gh-rustop<main>` and `feat-a` working tree is clean. Switch back to `main` → verify the **"Stashed changes"** bar appears with **Restore** and **Discard**, and clicking **Restore** brings the edits back cleanly.
   - Test **"Bring my changes"** → verify edits travel to the target branch.
3. **Stash all, Stashes modal & Desktop interop:** create both modified and untracked files, press `Ctrl+Shift+S` (Stash all). Verify working tree and untracked files are clean (`git status`), open `Ctrl+Shift+P` → **Stashes…**, inspect diff, test Apply / Pop / Drop. Also create a CLI stash with message `!!GitHub_Desktop<main>` and verify `gh-rustop` recognizes it in the **"Stashed changes"** Restore/Discard bar on `main`.
4. **Sync against local bare remote:**
   - On a new branch with no upstream, click **Publish branch** in the title bar → verify upstream tracking set and remote branch pushed.
   - Make a commit → verify title bar updates to `Push ↑1` → click **Push** (`Ctrl+P`).
   - From a second clone of `origin.git`, push a commit; click **Fetch** (`Ctrl+Shift+F`) → verify `Pull ↓1` → click **Pull** (`Ctrl+Shift+L`).
   - Create a diverged branch (one local commit + one remote commit) → click **Pull** → verify the Merge vs Rebase prompt appears.
   - Amend a pushed commit → verify Force Push offers confirmation listing the upstream commit(s) that will be overwritten (`--force-with-lease`).

### Suite 5 — Conflicts & Recovery (F5)
1. **200-file stress test:** open a disposable copy of `bench/fixtures/repos/conflict`.
   - Verify the conflict banner shows `200 file(s) with conflicts` and **Continue** is disabled (hover to confirm tooltip lists unresolved paths).
   - Scroll the 200 conflicted files smoothly; test right-click **`Use <current>`** / **`Use <other>`** on several files and verify status changes from `conflict` to `resolved`.
   - Click **Abort** → confirm → verify `git status` is completely clean and `HEAD` matches pre-merge.
2. **Rebase side labels & external resolution:**
   - Script a rebase conflict between branch `feature` and `main`.
   - Verify right-click labels show meaningful branch/commit names (not raw `ours`/`theirs`) and selecting each side writes the exact expected content.
   - Edit one conflicted file externally to remove conflict markers (without `git add`), refocus the window, and verify `gh-rustop` automatically detects it as `resolved`.
   - Test **Mark as resolved** manually on a file containing literal `<<<<<<<` text.
   - Once all resolved, click **Continue** and verify the rebase finishes cleanly (including the in-app commit-message editor if prompted).
3. **Abort exact-recovery, Restart persistence & Helper cancel safety:**
   - Test **Abort** on each of: Merge, Squash merge, Rebase, Cherry-pick, and a conflicted `-u` stash pop (containing an untracked file). After each Abort, verify `HEAD`, refs, working tree, untracked files, and `git stash list` match the exact pre-operation state.
   - Start a conflicted **squash merge** or **stash pop** (neither leaves a Git state file like `MERGE_HEAD`), quit (`Ctrl+Q`), and restart with the same `GH_RUSTOP_HOME` — verify `gh-rustop` restores the conflict banner from SQLite (`gh-rustop.db`) and **Abort** still cleans up properly.
   - When the in-app **Edit message** helper prompt opens during rebase/cherry-pick `--continue` (or an **Askpass** prompt opens), test cancelling (`Escape` / Cancel) and confirm the background `git` process exits promptly instead of hanging forever.

### Suite 6 — Settings, Pull Requests Tab, Integrations & Keyboard (F7–F10)
1. **Settings (`Ctrl+,`):** visit all 7 sections (`Accounts`, `Git`, `Integrations`, `Appearance`, `Behaviour`, `Diffs`, `Advanced`). Verify changing `tab_width`, `hide_whitespace`, `theme`, and `density` persists across a restart.
2. **Pull requests tab (`Ctrl+3`):**
   - On a local-only repo, verify `"This repository isn't on GitHub."`.
   - On a repo whose `origin` points at `https://github.com/octocat/Hello-World` while signed out, verify `"Sign in to see pull requests."` and the **Sign in…** button opens the Sign-In modal.
   - If signed in against a designated test repo, verify PR rows (draft, review decision, check badge), Checks modal, and PR checkout.
3. **Keyboard & `keymap.toml` customization:** navigate tabs, lists, modals, and Command Palette purely by keyboard; verify focus ring is always visible. Uncomment and change one binding in `$GH_RUSTOP_HOME/config/keymap.toml`, restart, verify the override works, and verify a malformed binding logs a warning without crashing.
4. **Text input & IME:** type accented characters, emoji, and (where IBus/IME is available) CJK composition in the commit Summary, Description, History search, and Command Palette filter.
5. **Integrations & Diagnostics:** test **Copy path**, **Show in file manager**, custom editor/terminal command (including filenames with spaces, `&`, `%`, `^` on Windows), and **Copy diagnostics** in Settings › Advanced (confirm no secrets leak).

### Suite 7 — Visual Artifacts, Layout & Stutter Inspection (User-Perceived Polish)
Users notice visual glitches and micro-stutters even when Git operations succeed. Actively inspect screenshots and animations for these specific failure modes in `gh-rustop`:

1. **Stale scroll position across files/tabs:**
   - Scroll deep down in a large diff (e.g. line 2,000 of `diff5k.rs`), then click a 5-line file or switch to History (`Ctrl+2`) and select a small commit diff. `diff_scroll` is shared — check that the new diff does **not** stay scrolled past its end showing a blank pane.
   - Repeat with `changes_scroll` and `history_scroll` when switching repos or clearing History search.
2. **Split diff alignment, horizontal scrolling & background fill:**
   - Open a file with both short and very long lines (>200 chars, plus tabs) in Unified and Split modes (`Ctrl+Shift+D`).
   - In **Unified** mode: scroll horizontally — verify add/delete line background colors extend across the full scrolled width (not cut off at the initial viewport edge) and line numbers/gutter behave cleanly.
   - In **Split** mode: check whether context lines and changed lines align vertically (watch for gutter-width mismatch between left/right context vs changed rows), whether long lines clip cleanly at the center divider without bleeding into the opposite column, and whether `⏎̸ no newline at end` indicators appear as expected.
3. **Syntax highlighting & word-diff glitches:**
   - **Theme-switch staleness:** open a syntax-highlighted Rust/JS diff in **Light** mode, switch Settings › Appearance to **Dark** (and back) while keeping the diff open — verify syntax token colors re-render for the new theme instead of staying stuck in low-contrast Light colors on a Dark background.
   - **Tab-switch cache thrash / flicker:** open a highlighted file in Changes, switch to History and view a different highlighted commit diff, then switch back to Changes (`Ctrl+1`) — check for missing syntax colors or visible flicker (`SyntaxCache` holds a single active key).
   - **Tabs & multibyte UTF-8 offset drift:** inspect word-level highlights and syntax colors on lines containing `\t` + emoji/CJK/accented text — check for misaligned highlight rectangles or garbled characters.
   - **Hover repaint stutter:** move the mouse cursor rapidly across lines in `diff5k.rs` (5,000 modified lines) and watch for sluggishness (`word_diff` runs during row painting).
4. **Sidebar & commit-file list clipping / scaling:**
   - **Selected sidebar row clipping:** select a repo with a long name, long branch name, and active badges (`●N`, `↓N`, `↑N`, `!`). Selected rows render name + branch inside a fixed 28 px height — inspect closely for clipped descenders, overlapping text, or badges pushed off-edge.
   - **Non-virtualised list freezes:** both `sidebar-list` and History's `commit-files` list render all rows eagerly (not `uniform_list`). Check for visible hitches when opening a commit that touched 1,000+ files (e.g. the initial commit of `dirty` with 12,000 files) or a sidebar with 200 repos.
5. **Pointer & drag edge cases:**
   - **Stuck gutter drag:** press and drag on the diff gutter, move the pointer **outside** the diff pane (into the file list or outside the window), release the mouse button, and return — verify the gutter does not stay stuck in drag-preview mode.
   - **Accidental double-click open:** click quickly through adjacent files in Changes; verify rapid navigation doesn't unintentionally open files in the external editor.
   - **Context menu & tooltip edge clipping:** right-click the bottom-most file/commit row and near the right edge of the window; confirm popup menus stay fully visible inside the window bounds and tooltips dismiss cleanly when moving away.
6. **Window chrome, resizing, DPI & compositor artifacts:**
   - **Custom `TitleBar` crowding & window controls:** shrink to minimum size (`720×480`) with a long repo name, long branch name, PR badge, and active busy spinner — check for overlapping buttons or unreachable title-bar drag area. Verify drag-to-move, double-click maximize/restore, and edge/corner resizing.
   - **Pane splitter & live window resize:** drag `h_resizable` / `v_resizable` dividers and resize the window continuously — look for layout jitter, black flicker, clipped commit box, or frozen repaint frames.
   - **Fractional scaling & mixed DPI (125 %, 150 %, 200 %):** inspect for blurry glyphs, missing/doubled 1 px borders, or misaligned checkboxes/gutters.
   - **Compositor artifacts (Wayland / X11 / lavapipe / Windows RDP):** watch for startup black flash, ghosted frames after closing modals/context menus, or corrupted shadows.
7. **Image diffs, spinners & stacked banners:**
   - View a transparent PNG diff on **both** Light and Dark themes (check visibility of dark/light strokes against the background), plus an oversized (>2000 px) image scaling cleanly inside the 480 px box without sluggish scrolling.
   - During a slow fetch/clone, verify the delayed busy spinner + progress text does not cause title-bar controls to jump horizontally.
   - Stack multiple banners (e.g., detached HEAD + conflict/undo + error with Git output) and verify they don't hide the commit box or overlap bottom-right toasts.

### Suite 8 — Bug Report Format
For every bug found, record:
- **Title & Severity** (`P0` crash/data loss, `P1` broken core workflow, `P2` UI/UX or visual defect, `P3` minor polish)
- **Environment:** OS, display server (Wayland/X11/Windows), scaling factor, GPU/driver, `git --version`, commit SHA (`git rev-parse --short HEAD`), build mode (`debug`/`release`)
- **Reproduction Steps:** exact commands, shortcuts, and clicks from a clean `GH_RUSTOP_HOME`
- **Expected vs Actual**
- **Evidence:** screenshot path(s) (or short screen recording for stutters/flicker), relevant lines from `$GH_RUSTOP_HOME/data/logs/gh-rustop.log`, crash file if present, and `git status`/`git log` output showing repo state

---

## 5. Mode B: Performance Evaluation Playbook

### 5.1 Pre-Eval Discipline
- **Release build only:** `cargo build --release -p gh-rustop --features bench`.
- **Disable verbose logging:** unset `GH_RUSTOP_LOG` and `GH_RUSTOP_LOG_STDERR`.
- **Minimize background noise:** close heavy browsers/compilers/video players during measurements.
- **Warm up once before timed interactive evals:** the very first launch after a driver/binary change can include Vulkan shader compilation or font-atlas warmup; discard warmup runs unless explicitly measuring cold start (`P1`).
- **Compare against baseline:** diff results against the latest matching OS file in `bench/results/<date>-<os>.json` and flag regressions (>10–20 % worse in memory or latency).
- **Record hardware metadata:** CPU model, RAM, GPU + driver (e.g. Mesa/Vulkan/DX11), OS + compositor (Wayland/X11/Windows build), `git --version`, and `git rev-parse --short HEAD`.

### 5.2 Performance Targets Matrix (SPEC §3.1)

| ID | Metric | Target | Measurement Method |
|---|---|---|---|
| **P1** | Cold start to interactive repo view with data | ≤ 600 ms | `cargo xtask bench` (first run on fresh profile; true cold start requires reboot or dropped OS caches) |
| **P2** | Warm start | ≤ 250 ms | `cargo xtask bench` (median of subsequent runs via `GH_RUSTOP_READY`) |
| **P3** | Idle memory (1 repo, Changes tab, visible, 60 s idle) | ≤ 90 MB process tree | `cargo xtask bench` (Linux PSS); external PS script on Windows |
| **P4** | Busy session peak memory & 30 s recovery | ≤ 160 MB peak; back to ≤ P3 + 20 MB in 30 s | **Computer-use eval** (§5.4) |
| **P5** | Memory & startup vs GitHub Desktop (`shiftkey/desktop` on Ubuntu) | ≤ 30 % of Desktop memory; faster startup | **Computer-use eval** (§5.4) |
| **P6** | Switching repos (header + saved summary shown) | ≤ 100 ms | **Computer-use eval** (§5.4) |
| **P7** | Status refresh on focus regain (medium repo, clean) | ≤ 150 ms | `cargo xtask bench` (git layer) + **computer-use** focus-regain check |
| **P8** | First page of history (`large` repo, ~1.3 M commits) | ≤ 150 ms | `cargo xtask bench` |
| **P9** | Scrolling history (`large`) or diff / `dirty` (12k files) | ≤ 16.6 ms/frame (60 Hz, no dropped frames) | **Computer-use eval** (§5.4) |
| **P10** | Opening ≤ 5,000-line diff (`small/diff5k.rs`) | ≤ 60 ms plain text; ≤ 250 ms syntax colours | `cargo xtask bench` (plain text) + **computer-use** visual check (syntax) |
| **P11** | Typing latency in commit message box | ≤ 16 ms keypress → glyph | **Computer-use eval** (§5.4) |
| **P12** | CPU when idle or unfocused | ~0 % | **Computer-use / OS sampling** (§5.4) |
| **P13** | Installer / release package size (excl. Git) | ≤ 35 MB | Build artifact check (§5.4) |

### 5.3 Step 1: Run the Automated Benchmark Suite

**Quick run (synthetic fixtures only, 3 runs, 10 s idle):**
```sh
cargo xtask bench --quick
```

**Full run (includes real `medium` = `rust-lang/cargo` and `large` = `torvalds/linux`, 5 runs, 60 s idle):**
```sh
cargo xtask bench \
  --repo medium=/path/to/cargo \
  --repo large=/path/to/linux
```

**Exploratory run without modifying `bench/results/` or `bench/README.md`:**
```sh
EVAL_DIR=$(mktemp -d /tmp/ghr-bench-XXXXXX)
mkdir -p "$EVAL_DIR/fixtures"
ln -s "$(pwd)/bench/fixtures/repos" "$EVAL_DIR/fixtures/repos"
cargo build --release -p gh-rustop --features bench
cargo run --release -p gh-rustop-bench -- run \
  --app target/release/gh-rustop \
  --dir "$EVAL_DIR" \
  --quick
```

**Automated-suite caveats to note in your report:**
- `P1.first_start_ms` measures the first launch on a fresh profile with warm OS page cache unless caches were dropped or the machine rebooted.
- On **Windows**, `crates/bench` currently skips `P3` memory sampling (`tree_memory_kb` returns `None`). Always measure Windows process-tree Private Working Set + Commit Size manually using the script in §5.4.
- `gh-rustop-bench` opens and kills the real GUI window several times — do not move focus or interact with the desktop while it runs.

### 5.4 Step 2: Run Computer-Use Interactive Evals (Unautomated Targets)

Launch the release binary (`target/release/gh-rustop`, built with `--features bench`) with an isolated `GH_RUSTOP_HOME`, `GH_RUSTOP_NO_OS_INTEGRATION=1`, and (on Linux) `GH_RUSTOP_RUNTIME_DIR`.

#### Memory Sampling Helpers (Whole Process Tree)

**Linux (PSS + RSS in MB for PID and all descendants):**
```sh
sample_mem_linux() {
  local root=$1
  python3 - "$root" <<'PY'
import os, sys
root = int(sys.argv[1])
stack, seen, pss, rss = [root], set(), 0, 0
while stack:
    pid = stack.pop()
    if pid in seen: continue
    seen.add(pid)
    try:
        with open(f"/proc/{pid}/smaps_rollup") as f:
            for line in f:
                if line.startswith("Pss:"): pss += int(line.split()[1])
                elif line.startswith("Rss:"): rss += int(line.split()[1])
    except OSError:
        continue
    try:
        for tid in os.listdir(f"/proc/{pid}/task"):
            with open(f"/proc/{pid}/task/{tid}/children") as f:
                stack.extend(int(x) for x in f.read().split())
    except OSError:
        pass
print(f"pids={len(seen)} pss_mb={pss/1024:.1f} rss_mb={rss/1024:.1f}")
PY
}
```

**Windows (PowerShell — Private Working Set & Commit Size in MB across process tree):**
```powershell
function Sample-MemWindows([int]$RootPid) {
  $all = Get-CimInstance Win32_Process
  $byParent = $all | Group-Object ParentProcessId -AsHashTable
  $pids = [System.Collections.Generic.HashSet[int]]::new()
  $q = [System.Collections.Generic.Queue[int]]::new()
  $q.Enqueue($RootPid)
  while ($q.Count -gt 0) {
    $p = $q.Dequeue()
    if ($pids.Add($p) -and $byParent[$p]) {
      foreach ($c in $byParent[$p]) { $q.Enqueue([int]$c.ProcessId) }
    }
  }
  $privWs = 0; $commit = 0
  foreach ($p in $pids) {
    $proc = Get-Process -Id $p -ErrorAction SilentlyContinue
    if ($proc) { $commit += $proc.PrivateMemorySize64 }
    $ctr = (Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$p" -ErrorAction SilentlyContinue)
    if ($ctr) { $privWs += [int64]$ctr.WorkingSetPrivate }
  }
  "{0} pids: private_ws_mb={1:N1} commit_mb={2:N1}" -f $pids.Count, ($privWs/1MB), ($commit/1MB)
}
```

#### Eval 1 — P3 & P4 (Idle Memory, Busy Session Peak & 30 s Recovery)
1. Launch `gh-rustop open <medium-or-small>` on the Changes tab with the window visible.
2. Do not touch the window for **60 s**; sample memory → record as **P3** (target ≤ 90 MB).
3. Prepare a 20,000-line working-tree diff in a scratch repo (e.g., modify a 10,000-line file so unified diff is ~20,000 lines).
4. Execute the **SPEC §3.2 busy-session script**:
   - Open **3 repos** via `gh-rustop open <repo>` (e.g., `small`, `medium` or `dirty`, and `large` — or 3 fixture repos if `large` is unavailable; note which repos were used).
   - Select the largest repo, press `Ctrl+2` (History), and scroll deep into history (target ~commit 50,000 on `large`, or to the end on `small` by dragging the scrollbar / pressing `PageDown` repeatedly).
   - Switch to the repo with the **20,000-line diff**, press `Ctrl+1` (Changes), select that file, and click **Load diff** if guarded. Scroll through the diff.
   - Switch tabs **20 times** (`Ctrl+1` → `Ctrl+2` → `Ctrl+3` cycles).
5. Sample memory immediately → record as **P4 peak** (target ≤ 160 MB).
6. Close the heavy diff (switch back to the first small/clean repo on Changes tab) and wait **30 s** idle.
7. Sample memory → record as **P4 recovery** (target ≤ `P3 + 20 MB`).
8. **Leak & repo-removal check (SPEC F1 AC):** repeat 20 cycles of switching between `small` and `dirty` (opening a diff each time) and confirm memory plateaus rather than growing monotonically; then remove `dirty` from the repo list and verify memory drops back near P3.

#### Eval 2 — P6 & P7 (Interactive Repo Switch & Focus-Regain Refresh)
1. **P6 (Repo switching ≤ 100 ms):** with 3 repos loaded in the sidebar (already visited once so their saved summary is in SQLite), record a 60 fps screen capture (or measure frame delta between click/Enter on `Ctrl+T` and the new repo header appearing) across 5 switches. Report median ms.
2. **P7 (Focus-regain status refresh ≤ 150 ms):** open a clean `medium` repo (or `small`/`dirty`), switch focus to another window, touch a file externally (`echo x >> README.md`), then refocus `gh-rustop`. Measure time from window focus to the modified file appearing in the Changes list (cross-check against `GH_RUSTOP_LOG=debug` timestamps in a separate diagnostic run if needed).

#### Eval 3 — P9, P10 (Syntax), P11 & Interactive Stutter Hotspots
1. **P9 (60 Hz scrolling ≤ 16.6 ms/frame):**
   - Test three core views: (a) `dirty` Changes list (12,000 files), (b) `large` (or `small`) History list, and (c) `small/diff5k.rs` in **both** Unified and Split modes.
   - Scroll continuously for 5 seconds via mouse wheel / `PageDown` / scrollbar drag, and also sweep the mouse cursor across changed lines in `diff5k.rs` (catches hover-triggered `word_diff` repaint stutters).
   - Measure frame pacing where supported:
     - **Linux (Vulkan/Mesa):** launch with `VK_LAYER_MESA_overlay=1 VK_LAYER_MESA_OVERLAY_CONFIG=fps,frame_timing,output_file="$SCRATCH/frame_times.csv"` and compute p50/p95/p99 frame time (ms) and % frames > 16.6 ms.
     - **Windows:** capture with `PresentMon` targeting `gh-rustop.exe`, or inspect a 60 fps screen recording for duplicate/dropped frames.
   - Also check screenshots mid-scroll for stuck `"Loading…"` rows, blank gaps, or visual tearing.
2. **P10 (Syntax colours ≤ 250 ms):** open `small`, select `diff5k.rs` (5,000-line Rust diff). Visually verify plain text renders immediately and syntax highlighting finishes within ~250 ms without stalling scroll or input.
3. **P11 (Typing latency ≤ 16 ms):** open `dirty` (worst-case 12,000 files loaded), click the Commit Summary box, and type a 60-character string rapidly, then type 3 lines into Description. Verify zero dropped characters, immediate glyph response, and no hitch when the 500 ms draft-save timer fires.
4. **Non-virtualised UI & interaction stutter hotspots (user-perceived jank):**
   - **200-repo sidebar (SPEC F1 AC):** add 200 small scratch repos to one isolated profile, verify the sidebar renders in a single frame (≤ 16.6 ms) and typing in `Filter repositories` does not stutter.
   - **Massive commit detail (`commit-files`):** in `dirty`, switch to History (`Ctrl+2`) and click the initial commit (12,000 added files) — record the time to interactive and any main-thread freeze.
   - **Live resize & splitter drag:** drag the Changes/Diff splitter (`h_resizable`) and resize the window continuously for 3 seconds — flag any frame drops > 33 ms or rubber-banding.
   - **Image diff scrolling:** open a repo with modified high-resolution PNG/JPEG images and scroll/hover the diff pane — flag stutter from repeated image decoding on repaint.

#### Eval 4 — P12 (Idle & Unfocused CPU ~0 %)
Measure total process CPU time over a **30 s** window while **focused idle** (Changes tab) and again over **30 s** while **unfocused/minimized**:

**Linux:**
```sh
T1=$(awk '{print $14+$15}' "/proc/$APP_PID/stat")
sleep 30
T2=$(awk '{print $14+$15}' "/proc/$APP_PID/stat")
CLK=$(getconf CLK_TCK)
python3 -c "print(f'cpu_pct={($T2-$T1)/$CLK/30*100:.2f}%')"
```

**Windows (PowerShell):**
```powershell
$t1 = (Get-Process -Id $proc.Id).CPU
Start-Sleep -Seconds 30
$t2 = (Get-Process -Id $proc.Id).CPU
"cpu_pct={0:N2}%" -f (($t2 - $t1) / 30 * 100)
```

Flag any reading consistently above **0.5 %** CPU when idle or unfocused (indicates a busy render loop, spin wait, or runaway watcher).

#### Eval 5 — P5 (Comparison vs GitHub Desktop, When Installed) & P13 (Size)
- **P5:** if GitHub Desktop (Windows) or `shiftkey/desktop` (Ubuntu) is installed, run the exact same P3 idle and P4 busy workloads on both apps, summing **all** Electron helper/renderer/GPU processes for Desktop, and record the percentage (`gh_rustop_mb / desktop_mb * 100`, target ≤ 30 %). For startup comparison, record both apps at 60 fps from launch trigger to first populated repo frame (median of 5 runs). Record the Desktop version.
- **P13 (≤ 35 MB):** check the stripped release binary and package sizes:
  - Linux: `ls -lh target/release/gh-rustop` and (if `cargo-deb` is installed) `cargo deb -p gh-rustop && ls -lh target/debian/*.deb`.
  - Windows: check `target\release\gh-rustop.exe` and installer output size.

### 5.5 Performance Eval Report Format

Always report results in a structured summary:

```markdown
## Performance Eval Summary
- **Date:** YYYY-MM-DD
- **Commit:** <git rev-parse --short HEAD>
- **Machine:** <OS + compositor>, <CPU>, <RAM>, <GPU + driver>, <git --version>
- **Repos used:** small, dirty, conflict[, medium=<sha>, large=<tag>]

| Target | Metric | Result | Budget | Status | Notes |
|---|---|---:|---:|---|---|
| P1 | First start | … ms | ≤ 600 ms | PASS/FAIL | warm cache / cold boot |
| P2 | Warm start (median) | … ms | ≤ 250 ms | PASS/FAIL | |
| P3 | Idle memory (60 s) | … MB | ≤ 90 MB | PASS/FAIL | PSS / Private WS |
| P4 | Busy peak / 30 s recovery | … / … MB | ≤ 160 / ≤ P3+20 | PASS/FAIL | |
| P5 | vs GitHub Desktop | … % | ≤ 30 % | PASS/FAIL/SKIP | Desktop vX.Y.Z |
| P6 | Repo switch | … ms | ≤ 100 ms | PASS/FAIL | |
| P7 | Status refresh (medium) | … ms | ≤ 150 ms | PASS/FAIL | |
| P8 | History first page (large) | … ms | ≤ 150 ms | PASS/FAIL | |
| P9 | Scroll frame time (p95/p99) | … ms | ≤ 16.6 ms | PASS/FAIL | |
| P10 | 5k diff plain / syntax | … / … ms | ≤ 60 / ≤ 250 ms | PASS/FAIL | |
| P11 | Commit box typing | … ms | ≤ 16 ms | PASS/FAIL | |
| P12 | Idle / unfocused CPU | … / … % | ~0 % | PASS/FAIL | |
| P13 | Package / binary size | … MB | ≤ 35 MB | PASS/FAIL | |

### Findings & Anomalies
- List any regressions, frame hitches, memory leaks, log errors, or missing fixtures.
```
