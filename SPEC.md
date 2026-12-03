# gh-rustop — a native Rust Git client

**Status:** Draft v0.2 · **Date:** 2026-12-03 · **Team:** one developer · **Primary platform:** Ubuntu

> The app must not be called "GitHub Desktop" or use GitHub's logos. GitHub Desktop is MIT-licensed: you may read and port its logic, but keep its copyright notice in `THIRD_PARTY_LICENSES` for anything you port.

---

## 1. Summary

gh-rustop rewrites the GitHub Desktop workflow as a native Rust app with a GPU-drawn UI. It doesn't use Electron, a webview or JavaScript. It runs on **Windows 11** and **Ubuntu**. It keeps GitHub Desktop's simple model: you pick changes with checkboxes, there's no visible staging area, and branches and history are edited by drag and drop. It also still handles GitHub.com's **"Open with GitHub Desktop"** links.

The project succeeds or fails on its numbers. v1 must open faster and use far less memory than GitHub Desktop on the same machine, measured as described in §3.

**Ubuntu comes first.** It is the development platform and the first reference machine, and when the two OSes pull in different directions, the choice that works best on Ubuntu wins. Windows 11 is still fully supported: every feature and test must pass on both.

## 2. Goals and non-goals

### 2.1 Goals (v1)

1. **Performance:** meet every target in §3.
2. **Workflow parity** with GitHub Desktop for:
   - the core loop (clone, changes, commit, push/pull/fetch, branches, history)
   - pull requests and CI checks
   - conflicts, rebase, cherry-pick and stash
   - history editing (amend, undo, reorder, squash, reword, reset)
3. **"Open in Desktop" links** (`x-github-client://`) work from GitHub.com in Edge, Chrome and Firefox on both OSes.
4. **Safety:** no operation may silently lose work. Destructive operations make a backup first (§9.3).
5. **Size:** small enough for one person to build and maintain. Use proven crates and avoid custom infrastructure.

### 2.2 Non-goals (v1)

| Out of scope | Notes |
|---|---|
| macOS, Windows 10, other Linux distros | Other distros will probably work but aren't tested |
| GitHub Enterprise Server, more than one account | The account model leaves room for these (§8) |
| Git LFS UI | LFS files still work correctly if `git-lfs` is installed, because gh-rustop runs the real `git` |
| Submodule UI | Changed submodules show as one entry with "Open submodule" |
| Built-in three-way merge editor | v1 offers ours/theirs plus "open in editor", like Desktop |
| Issue/@mention autocomplete in commit messages | Post-v1 |
| Screen-reader support | Not planned. Full keyboard navigation is still required (F10) |
| Translations | English only, but all strings live in one module |
| Automatic self-update | v1 only tells you a new version exists (§11.3) |
| Telemetry | None at all |
| Importing GitHub Desktop's repo list | Desktop stores it in IndexedDB. Use "Add all repos in folder…" instead |
| Flatpak or Snap | Their sandboxes make it hard to run `git`, editors and terminals |

## 3. Performance targets

These targets are the reason for the project. Every milestone from M2 on must meet them before moving on.

### 3.1 Targets

Measured on the reference machines (§3.3) using the "medium" benchmark repo unless a row says otherwise.

| # | Metric | Target |
|---|---|---|
| P1 | Cold start to an interactive repo view with data (first run after reboot) | ≤ 600 ms |
| P2 | Warm start | ≤ 250 ms |
| P3 | Idle memory: one repo open, Changes tab, window visible, 60 s after start | ≤ 90 MB total for the app's process tree |
| P4 | Memory after a "busy session" script (§3.2) | ≤ 160 MB, and back to ≤ P3 + 20 MB within 30 s of closing the diff |
| P5 | Memory compared with GitHub Desktop doing the same thing | ≤ 30 % of Desktop's total (all Electron processes) |
| P6 | Switching repos, with cached state shown | ≤ 100 ms; status refresh then finishes in the background |
| P7 | Status refresh when the window regains focus (medium repo, clean tree) | ≤ 150 ms from focus to the UI updated |
| P8 | First page of history (large repo, about 1.3 M commits) | ≤ 150 ms |
| P9 | Scrolling history or a diff | No dropped frames at 60 Hz (each frame ≤ 16.6 ms) on the reference machines |
| P10 | Opening a diff of ≤ 5,000 lines | ≤ 60 ms plain text; syntax colours ≤ 250 ms (they appear progressively) |
| P11 | Typing in the commit message box | ≤ 16 ms from keypress to the character on screen |
| P12 | CPU when idle or unfocused | about 0 %: no polling timers apart from the background fetch schedule |
| P13 | Installer size (not counting Git) | ≤ 35 MB |

### 3.2 How to measure

A `bench` crate (`cargo xtask bench`) drives all measurements so the numbers can be repeated.

- **Ready signal.** Built with `--features bench`, gh-rustop logs `GH_RUSTOP_READY <ms-since-process-start>` when it first draws a repo view that has data in it.
  - GitHub Desktop has no such signal. Time it from a 60 fps screen recording: from the launch click to the first frame where the repo view is filled in. Take the median of 5 runs.
- **Memory is counted across the whole process tree,** including child processes such as `git` that are alive when the sample is taken.
  - **Windows:** sum of *Private Working Set* for every process in the tree (via `NtQuerySystemInformation` or PDH). Also report *Commit size*.
  - **Ubuntu:** sum of **PSS** from `/proc/<pid>/smaps_rollup` across the tree. Also report RSS.
  - GPU-driver memory that is charged to the process is included. Don't hide it.
- **Busy-session script** (P4), automated through a debug IPC command:
  1. Open 3 repos.
  2. Scroll the large repo's history to commit 50,000.
  3. Open a 20,000-line diff.
  4. Switch tabs 20 times.
- **Desktop baseline:** measured in M0 on both reference machines.
  - Windows: the current official GitHub Desktop release.
  - Ubuntu: the community Linux fork (`shiftkey/desktop`), because GitHub doesn't ship Desktop for Linux. Record its version in the results.
- Results are written to `bench/results/<date>-<os>.json` and the `bench/README.md` table is regenerated from them.

### 3.3 Benchmark repos and machines

| Name | Repo | Why |
|---|---|---|
| small | a ~500-commit app repo | Everyday use |
| medium | `rust-lang/cargo` (pinned commit) | Mid-size history and file count |
| large | `torvalds/linux` (pinned tag) | About 1.3 M commits and 80 k files |
| dirty | synthetic: medium repo plus 10,000 modified and 2,000 untracked files | Status and changes-list stress test |
| conflict | synthetic: scripted merge that leaves 200 conflicted files | Conflict UI stress test |

Generator scripts go in `bench/fixtures/`. Reference machines:

1. **Ubuntu 24.04 (primary):** 4-core CPU, 16 GB RAM, integrated Intel or AMD GPU on Mesa, GNOME on Wayland.
2. **Windows 11:** a laptop of the same class.

Record the exact specs in `bench/README.md`. Development happens on machine 1. Machine 2 is checked at the end of each milestone, and more often if CI shows Windows-only failures.

## 4. Platforms and requirements

| | Windows 11 | Ubuntu |
|---|---|---|
| Versions | 23H2 and later, x64. arm64 is post-v1 | 24.04 LTS and 26.04 LTS, x86_64 |
| Display server | — | Wayland (GNOME default) and X11 |
| GPU path | DirectX 11 (provided by the UI toolkit) | Vulkan; in VMs or without a GPU, the Mesa `lavapipe` software renderer |
| Git | Git for Windows ≥ 2.43, found automatically or configured (§5.4) | System `git` ≥ 2.43, a `.deb` dependency (24.04 ships 2.43) |
| Secret storage | Windows Credential Manager | Secret Service over D-Bus (GNOME Keyring or KWallet) |
| Scaling | Per-monitor DPI, mixed DPI across monitors | Fractional scaling on Wayland |
| Theme | Follows the system light/dark setting | Follows `org.freedesktop.appearance color-scheme` |

**Ubuntu specifics:**

- **Window decorations.** GNOME on Wayland doesn't draw title bars for apps, so gh-rustop draws its own (gpui-component's `TitleBar`): window buttons, drag to move, double-click to maximise, resize edges and a right-click window menu. On X11 the system title bar is used.
- **File and folder pickers** use the XDG desktop portal (`ashpd`), so they're the native GNOME dialogs. Portal "Open URI" and "Open directory" also handle the file manager and links.
- **Text input:** IBus input methods (CJK, emoji picker) must work in every text field, on Wayland (`text-input-v3`) and on X11 (XIM).
- **Snap browsers.** Firefox and Chromium are snaps on Ubuntu. They pass custom URL schemes to the desktop through the portal, which then launches gh-rustop's `.desktop` handler. This path must be tested (§7.4).
- **GPU drivers.** Ubuntu desktop installs Mesa's Vulkan drivers by default. The supported matrix is Intel and AMD on Mesa, NVIDIA on the proprietary driver (Wayland and X11), and VMs using `lavapipe`.

**Why Git 2.43 or later:** gh-rustop relies on `merge-tree --write-tree` (to preview merges), `rebase --update-refs`, and `status --porcelain=v2` being stable. At startup it checks `git --version` and shows a blocking setup screen if Git is missing or too old.

## 5. Architecture

### 5.1 Overview

```
┌────────────────────────────── gh-rustop (single binary) ───────────────────────────────┐
│  app            startup · single instance · URL dispatch · CLI subcommands             │
│   │                                                                                    │
│  ui  (gpui + gpui-component)   views, components, keymap, theme                        │
│   │   only reads state snapshots, only sends Actions                                   │
│  state          AppState, RepoState, Actions → reducers, operation queue per repo      │
│   │                                                                                    │
│  ├── git        read path: gix (in-process)   write path: git CLI (child process)      │
│  ├── github     REST client (reqwest + rustls), device-flow OAuth, PR/check models     │
│  ├── store      SQLite (rusqlite, bundled): repo list, caches, drafts, settings mirror │
│  └── platform   URL scheme, keychain, IPC, editors/terminals, file manager, paths      │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

Cargo workspace layout: `crates/{app,ui,state,git,github,store,platform,bench}` plus `xtask/`.

Hard rule: `state` and everything below it must not depend on the UI toolkit. That keeps the app logic testable without a window (§12) and makes it cheap to switch toolkits if the M0 spike fails.

### 5.2 UI toolkit

**Decision: `gpui` with `gpui-component`.**

- `gpui` is the GPU UI framework behind the Zed editor. It is built for text-heavy screens like diffs, long lists and code views, which are exactly what a Git client shows. It runs on Linux (Vulkan, Wayland and X11) and Windows (DirectX 11).
- **Why it's the best fit for Ubuntu:**
  - Zed has a large Linux user base, so gpui's Linux support gets real-world use: native Wayland and X11, fractional scaling, IBus input methods, client-side decorations for GNOME, and both clipboards (primary selection and normal).
  - It draws text and long scrolling lists quickly on Mesa drivers.
  - The usual argument against gpui is weak screen-reader support. Screen readers are out of scope here, so that cost doesn't apply.
- `gpui-component` adds virtualised lists and tables, text inputs, tree views, popovers, a title bar and a tree-sitter code view. Check its current feature set in M0.
- **Pin versions** (exact crates.io version or git revision). gpui is pre-1.0, so upgrade on purpose, once per milestone.
- **Fallback, only if M0 finds a blocker:** `iced` (the toolkit behind System76's COSMIC desktop). Its advantage is a software renderer for machines without working Vulkan. The cost is building the virtualised lists and diff view by hand.

**The M0 spike checks gpui only**, on the Ubuntu GPU matrix (§4) first and then on Windows. It builds the two hardest screens:

- A virtualised history list scrolling over 1.3 M commits.
- A 20,000-line diff with syntax colours and line selection.

gpui passes if those screens meet P3, P9 and P10 on the reference machines and start correctly on every machine in the matrix.

### 5.3 Threading and concurrency

- **UI thread:** only builds views and handles input. It never does file I/O, runs processes or makes network calls. Debug builds panic if a blocking call happens on the UI thread (a guard in `git` and `store`).
- **Background executor:** use the toolkit's (gpui has one) for CPU work: parsing, syntax highlighting, diff layout.
- **I/O:** child processes and HTTP run on a small `tokio` runtime with 2 worker threads. Results come back to the UI as messages.
- **Operation queue per repo:**
  - Commands that change the repo (commit, checkout, rebase and so on) run **one at a time** per repo.
  - Read commands (status, log, diff) run in parallel and can be **cancelled when outdated**: a newer status refresh cancels the old one, and selecting a different file cancels the pending diff.
- **Feedback:** any operation over 300 ms shows a progress indicator and, where Git provides it, a percentage (fetch, push, clone, rebase "3 of 12").

### 5.4 Git backend

**Hybrid approach:** fast reads happen in-process, and anything that changes the repo or uses the network runs the real `git`. That keeps hooks, credential helpers, LFS filters, `fsmonitor`, `includeIf`, signing and every other config option working exactly as they do for the user.

| Area | Backend | Notes |
|---|---|---|
| Refs, branches, tags, HEAD, upstream, ahead/behind | `gix` | Cached and rebuilt when `.git` changes (§5.6) |
| Walking history (pages), commit metadata, search by message/author/SHA | `gix` | Page size 500. Topological order with first-parent off, like Desktop |
| Blob contents (for syntax context and "expand context") | `gix` | |
| Status | `git status --porcelain=v2 -z --branch --untracked-files=all` | Honours fsmonitor and the untracked cache. Run with `GIT_OPTIONAL_LOCKS=0` |
| Diffs | `git diff --no-ext-diff --patch-with-raw -z --no-color HEAD -- <path>` | Untracked files use `--no-index`. Respects `.gitattributes`. Output is streamed and parsed as it arrives |
| Commit, checkout, merge, rebase, cherry-pick, stash, reset, revert, tag | `git` CLI | Commit message is passed on stdin (`-F -`) |
| fetch, pull, push, clone | `git` CLI with `--progress` | Progress is parsed from stderr |
| Merge preview | `git merge-tree --write-tree --name-only --messages HEAD <branch>` | Shows "N conflicted files" before you merge |

**Process rules** (one `GitRunner` type applies all of these):

- **Finding Git:**
  - A path set in Settings wins.
  - **Windows:** otherwise look in `PATH`, then `%ProgramFiles%\Git\cmd\git.exe`.
  - **Ubuntu:** `PATH`.
- **Environment for every call:**
  - `GIT_TERMINAL_PROMPT=0`
  - `LANGUAGE=C`, `LC_MESSAGES=C` (so error messages can be parsed)
  - `GIT_ASKPASS` and `SSH_ASKPASS` set to `gh-rustop askpass` (§8.3), plus `SSH_ASKPASS_REQUIRE=force`
  - `-c core.quotepath=false`
- **Windows:** start processes with `CREATE_NO_WINDOW` so no console flashes up.
- **Arguments:** always put `--` before paths. Any user-supplied value that starts with `-` is rejected or escaped.
- **Results:** every call returns `{exit_code, stdout, stderr, duration}`. Calls slower than 500 ms are logged at `debug`.
- **Errors:** `git/errors.rs` turns known stderr patterns into typed errors with friendly messages and fixes:
  - authentication failed
  - push rejected because it's not a fast-forward
  - dubious ownership (`safe.directory`)
  - `index.lock` exists
  - hook failed
  - no upstream set
  - merge conflict
  - rebase in progress
  - path too long (Windows)
  - LFS missing
  - anything unrecognised falls back to "Git said: …" with the full output shown.

### 5.5 How changes become a commit

As in Desktop, the index (staging area) is an internal detail. The user chooses changes with checkboxes, whole files or individual lines. On commit, gh-rustop:

1. Resets the index for the affected paths to HEAD (`git reset -q HEAD -- <paths>`; on a branch with no commits yet, `git rm --cached -r -q -- <paths>`).
2. Runs `git add -- <fully selected files>`.
3. For partly selected files, builds a patch from the selected lines and applies it with `git apply --cached --unidiff-zero --whitespace=nowarn -`.
4. Runs `git commit -F -`, adding `--amend` or `Co-authored-by:` trailers when needed.

If the user staged things in another tool, gh-rustop warns them once per repo: "gh-rustop ignores the staging area; your staged changes are included based on the checkboxes."

### 5.6 Refreshing and watching for changes

- **What triggers a status refresh:**
  - the window gains focus
  - one of gh-rustop's own operations finishes
  - a change under `.git/` (HEAD, index, refs, `MERGE_HEAD`, `rebase-*`)
- **Watching:** use `notify` on `.git/` **only**. The working tree is never watched recursively, which avoids running out of inotify watches on large repos.
  - Watching runs only while the window is focused.
  - Events are batched over 150 ms.
- **Background fetch:** fetch the selected repo every 30 minutes while focused (configurable, or off), and when focus returns if the last fetch was more than 10 minutes ago. Back off exponentially when a fetch fails.

### 5.7 Memory strategy (needed to hit P3 and P4)

- **History:** keep commits in fixed 500-row pages in an LRU cache of 8 pages per repo.
  - Each row is compact: object ID (20 bytes), interned author index, timestamp, and a summary stored in a shared string arena.
  - Pages are fetched again when scrolled back into view.
- **Diffs:** keep **only the diff that's open.** Store it as one byte buffer plus an index of line offsets, not one `String` per line.
  - Syntax colours are stored as runs, only for lines near the viewport (±2 screens).
  - Closing or switching the diff frees everything.
- **Size limits:**
  - Diffs over 2 MB or 20,000 lines show "Large diff, load anyway?"
  - Binary files show size and type only.
  - Images (png, jpg, gif, webp, bmp) up to 20 MB are decoded **at the displayed size** and shown before/after side by side.
- **Repos that aren't selected:** drop all their state except a ~1 KB summary (name, path, branch, ahead/behind, changed-file count) that is saved for the sidebar.
- **Avatars:** request 64 px images; LRU cap of 300 images or 6 MB; cached on disk.
- **Syntax highlighting:** tree-sitter grammars load the first time each language is used. v1 bundles about 25 common languages (Rust, TS/JS, Python, Go, C/C++, C#, Java, Kotlin, Ruby, PHP, Swift, Shell, PowerShell, HTML, CSS, JSON, YAML, TOML, Markdown, SQL, Dockerfile, Lua, Dart, Zig, XML). Other files show without colours.
- **Fonts:** use one bundled UI font and one bundled monospace font, plus system fallback for missing characters (CJK, emoji).
- **Memory allocator:** M0 compares the system allocator with `mimalloc` on the P3 and P4 measurements. Keep whichever is lower.

### 5.8 Storing data

- **Locations** (from the `directories` crate):
  - Windows: config in `%APPDATA%\gh-rustop`; data, cache and logs in `%LOCALAPPDATA%\gh-rustop`
  - Ubuntu: `~/.config/gh-rustop`, `~/.local/share/gh-rustop`, `~/.cache/gh-rustop`
- `settings.toml`: user settings, readable and hand-editable.
- `gh-rustop.db` (SQLite, WAL mode) holds:
  - the repo list and its groups
  - repo summaries (for instant start, P1 and P6)
  - commit message drafts per repo and branch
  - PR and check caches with timestamps
  - the history-editing backups list (§9.3)
  - Database changes are numbered migrations in `store/migrations/`.
- **Saved UI state:** selected repo, open tab, sidebar and pane sizes, window position and size.

## 6. Features (v1)

Each feature has acceptance criteria (AC). A feature is done when its ACs pass on **both** OSes.

### F1. Repositories

- **Add a local repo:**
  - with a folder picker
  - by dragging a folder onto the window
  - with "Add all repos in folder…", which scans up to 3 levels deep
- **Clone:**
  - from a tab listing your GitHub repos and your organisations' repos (filterable), or from a URL
  - you choose the destination folder
  - cloning a fork offers to add the parent as an `upstream` remote
- **Create a repo:** `git init`, with optional README, `.gitignore` template, licence, and "Publish to GitHub" (public or private, with optional organisation).
- **Sidebar:**
  - repos grouped by owner (GitHub repos) or under "Other"
  - fuzzy filter
  - each row shows the branch, ahead/behind counts and a dot if there are uncommitted changes
- **Repo actions:** remove from list (with an option to also delete from disk, confirmed), "Show in file manager", "Open in editor", "Open in terminal", "View on GitHub".
- **AC:** the sidebar for 200 repos renders in a single frame. Removing a repo frees its state, which can be checked with a debug memory dump.

### F2. Changes and committing

- **Changes list:**
  - a checkbox per file, plus "select all"
  - shows status (added, modified, deleted, renamed, conflicted)
  - virtualised: 12,000 entries scroll at 60 fps (the "dirty" repo)
- **Diff view:**
  - unified or split
  - word-level highlights within changed lines (`imara-diff` on paired lines)
  - "hide whitespace changes"
  - expand context up and down
  - tab width setting
- **Picking lines:**
  - click a line's gutter to toggle it
  - drag to toggle a range
  - click a hunk handle to toggle the whole hunk
  - Selection is remembered per file across refreshes **while the file's content is unchanged**. If the file changes, selection goes back to "all lines".
- **Per-file actions:**
  - discard changes (confirmed, and backed up, §9.3)
  - discard selected lines
  - ignore the file or its extension (appends to `.gitignore`)
  - copy path
  - open in editor
  - show in file manager
- **Commit box:**
  - summary field with a soft limit at 72 characters
  - description field
  - co-author picker (from repo contributors)
  - "Amend last commit" toggle
  - `Ctrl+Enter` to commit
  - drafts saved per branch
- After committing, an "Undo" banner runs `git reset --soft HEAD~1` and puts the message back in the box.
- Warns before committing to a protected branch, using the `protected` flag from the GitHub branches API.
- **AC:**
  - A partial commit creates exactly the selected lines. Tested with CRLF files, files with no final newline, renames, and files with mixed line endings.
  - Commit hooks run, and their output appears when they fail.

### F3. History

- **List:** a virtualised list of commits on the current branch, each row showing avatar, summary, author, relative time, and tags or branches pointing at it.
  - It also shows unpushed commits (↑ marker).
- **Search:** filter by message, author or SHA prefix. Search runs page by page in the background and results stream in.
- **Commit detail:** the list of changed files and their diffs, using the same viewer as F2 but read-only.
- **Compare:** pick any branch to see the commits it is ahead and behind, then "Merge into current" or "Rebase current onto".
- **Commit actions:** copy SHA, copy tag, create branch from commit, create tag, delete tag, check out commit (detached HEAD, with a warning), revert commit, view on GitHub.
- **AC:** P8 and P9 hold on the large repo; search over 1.3 M commits never blocks input.

### F4. Branches, sync and stash

- **Branch picker** (`Ctrl+B`):
  - Recent, Local and Remote sections
  - fuzzy search
  - create, rename, delete (with an option to also delete the remote branch)
- **Switching with uncommitted changes:** choose "Leave my changes on <current>" (automatic stash with marker `!!gh-rustop<branch>`) or "Bring my changes to <new>". gh-rustop also recognises stashes made by GitHub Desktop (`!!GitHub_Desktop<branch>`) so the two apps work together.
- **Sync button:** Fetch, Pull or Push depending on the state, with ahead/behind counts.
  - "Publish branch" sets the upstream.
  - Force push is only offered after a history rewrite. It uses `--force-with-lease=<branch>:<expected-oid>` and asks for confirmation.
- **Diverged branches when pulling:** if `pull.rebase` isn't set, ask "Merge" or "Rebase" and offer to remember the answer for this repo.
- **Merge into current:** shows the result of the merge preview (§5.4) first ("No conflicts" / "N conflicted files"). Options are regular merge or squash merge (`--squash`, then commit).
- **Stash:**
  - a stash list per repo: view the diff, apply, pop, drop
  - "Stash all changes" from the Changes tab
  - untracked files are included (`-u`)
- **AC:** switching branches with changes never loses them, including when the stash conflicts on restore (that leads into F5).

### F5. Conflicts, merge, rebase and cherry-pick

- **Detecting state:** read `MERGE_HEAD`, `rebase-merge/`, `rebase-apply/`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, plus unmerged entries in status. This works whether the operation was started in gh-rustop or outside it.
- **Conflict banner:** shows what is in progress (merge, rebase step k of n, cherry-pick or revert) with **Continue**, **Abort** and, during a rebase, **Skip**.
- **Conflicted files list:** each file offers:
  - "Use mine (ours)"
  - "Use theirs"
  - "Open in editor"
  - "Open in merge tool" (only if `merge.tool` is set)
- A file is marked resolved automatically when it no longer contains conflict markers. gh-rustop scans for them in the background and re-scans when the file changes on disk while the window is focused. Deleted/modified conflicts offer "Keep file" or "Delete file".
- **Continue** is disabled while any conflicts are unresolved. Its tooltip names the files.
- Rebase and cherry-pick open their commit-message editing inside gh-rustop (`GIT_EDITOR=gh-rustop editor`, §8.3), never in a terminal editor.
- **AC:** the "conflict" fixture (200 files) can be resolved and continued. Aborting at any step returns exactly to the state before the operation (test checks HEAD, refs and working tree).

### F6. History editing

All of these work only on commits that aren't merge commits, on the current branch. Each one first creates a backup (§9.3) and offers **Undo** when it finishes.

| Action | How you do it | What runs |
|---|---|---|
| Amend last commit | Toggle in the commit box | `git commit --amend` |
| Undo last commit | Button on the latest commit / after-commit banner | `git reset --soft HEAD~1` and the message goes back into the box |
| Reword | Context menu → "Edit message…" | Rebase plan with `reword` (message supplied via `GIT_EDITOR`) |
| Reorder | Drag a commit to a new position | Rebase plan, reordered |
| Squash | Drag commit A onto commit B, or multi-select → "Squash…" | Rebase plan using `fixup -C`/`squash`; gh-rustop shows a combined message to edit |
| Cherry-pick onto another branch | Drag commit(s) onto a branch in the picker | `git cherry-pick <oids>` on the target branch |
| Reset to here | Context menu | `git reset --soft`/`--mixed` (you choose; `--hard` is never offered) |
| Revert | Context menu | `git revert --no-edit <oid>` |

- **How rebases run:** gh-rustop writes the rebase plan and runs `GIT_SEQUENCE_EDITOR="gh-rustop sequence-editor <plan-file>" git rebase -i --update-refs <base>`. The `sequence-editor` subcommand replaces git's plan with gh-rustop's.
- **Already-pushed commits:** if a rewrite touches commits that are already on the upstream, a warning says a force push will be needed. You can tick "Don't warn for this repo" to skip it.
- **AC:**
  - Every action can be undone with one click while the backup exists.
  - Conflicts during reorder or squash go into the F5 flow.
  - Signed-commit config (`commit.gpgsign`) is respected, because the real git CLI does the commits.

### F7. Pull requests and checks

- **PR list** for the current repo:
  - open PRs, filter by author or text
  - each row shows draft status, review status and an overall CI check summary
  - updated when the tab opens and every 5 min while it's visible; ETag caching
- **Check out a PR:**
  - PRs from the same repo track `origin/<head>`.
  - PRs from a fork add the remote `gh-rustop-fork-<owner>`, fetch it and track it, so a maintainer can push back if the fork allows edits.
  - Unused fork remotes are removed after 30 days.
- **Branch header:** shows the PR number and title, plus CI status from the check runs and commit statuses APIs.
  - A popover lists each check with its result and duration, links to its logs, and has **Re-run failed checks** (`POST /check-suites/{id}/rerequest` where the token has permission; otherwise the button is hidden).
- **Create a PR:**
  - opens `https://github.com/<o>/<r>/compare/<base>...<head>?expand=1` in the browser
  - first publishes the branch if needed
  - shows an in-app summary before handing off ("N commits, M files changed, against <base>")
- **AC:**
  - A PR from a fork checks out correctly and a pull afterwards works.
  - Check status matches GitHub.com within one refresh.
  - API rate limit hits (`403`/`429`) show a non-blocking notice and back off.

### F8. Integrations

- **Editor:** detects VS Code (stable and Insiders), VSCodium, Zed, Sublime Text, JetBrains Toolbox IDEs, Notepad++ (Windows), Kate and gedit (Ubuntu). A custom command with `%PATH%` substitution is also allowed.
- **Terminal:**
  - Windows: Windows Terminal, PowerShell 7, PowerShell, Command Prompt, Git Bash
  - Ubuntu: GNOME Terminal, Ptyxis, Konsole, Alacritty, kitty, WezTerm
  - or a custom command
- **File manager:** Windows uses `explorer /select,`; Ubuntu uses `org.freedesktop.FileManager1.ShowItems` over D-Bus, falling back to `xdg-open` on the parent folder.

### F9. Settings

Settings has these sections:

- **Accounts:** sign in and out, shows the signed-in user.
- **Git:** `user.name` and `user.email` (global, and per repo on the repo's settings page), default branch name for new repos, path to Git.
- **Integrations:** editor, terminal.
- **Appearance:** System, Light or Dark; UI density (comfortable or compact).
- **Behaviour:**
  - fetch interval
  - confirmations (discard, force push, remove repo)
  - the default for "Leave changes" vs "Bring changes" when switching
  - how to pull when branches have diverged
- **Diffs:** unified or split by default, hide whitespace, tab width, large-diff threshold.
- **Advanced:**
  - "Handle 'Open in GitHub Desktop' links" toggle (§7)
  - log level
  - "Copy diagnostics"
  - "Open logs folder"

### F10. Keyboard and other UI basics

- Everything can be done from the keyboard. Focus is always visible. Every list supports arrow keys, Home/End and type-ahead.
- Command palette (`Ctrl+Shift+P`) lists every action that can run right now.
- Default shortcuts are listed in Appendix A and can be changed in `keymap.toml`.

## 7. "Open in GitHub Desktop" links

### 7.1 URLs gh-rustop accepts

Before implementing, check the exact query parameters against Desktop's `app/src/lib/parse-app-url.ts` (MIT) and against real links copied from GitHub.com in M1.

```
x-github-client://openRepo/<https-remote-url>[?branch=<b>][&pr=<n>][&filepath=<p>]
x-github-client://openLocalRepo/<url-encoded-absolute-path>
```

| Action | What gh-rustop does |
|---|---|
| `openRepo`, repo already in the list (matched by normalised remote URL across all remotes) | Bring the window to the front, select the repo, then if a branch is given: check it out (asking about uncommitted changes as in F4) or fetch it and track `origin/<b>`. If a PR is given: run F7's PR checkout. If a file path is given: select it in Changes if it has changes, otherwise open it in the editor |
| `openRepo`, not in the list but found on disk | Look in the default clone folder for a matching remote; if found, offer to add it |
| `openRepo`, not on disk | Open the Clone dialog filled in with the URL and default destination. **Never clone without confirmation** |
| `openLocalRepo` | If the path is a Git repo, add it if needed and select it; otherwise show an error |

### 7.2 Checking incoming URLs

- The remote URL must be `https://github.com/<owner>/<repo>(.git)?`.
  - The owner and repo must match `[A-Za-z0-9._-]+`.
  - Credentials or ports in the URL are rejected.
  - Enterprise hosts are rejected until GitHub Enterprise Server is supported.
- `branch` must pass `git check-ref-format --branch` and must not start with `-`.
- `pr` must be a positive integer.
- `filepath` must be relative, normalised, contain no `..` parts and stay inside the repo after resolving.
- `openLocalRepo` paths must be absolute and must exist.
- Invalid URLs are logged and shown as a dismissible error ("This link couldn't be opened"). They never trigger any Git operation.

### 7.3 Registering the URL scheme

| | Windows 11 | Ubuntu |
|---|---|---|
| Where it's registered | `HKCU\Software\Classes\x-github-client` with `URL Protocol` = `""`, `DefaultIcon`, and `shell\open\command` = `"<exe>" "%1"` | `gh-rustop.desktop` with `MimeType=x-scheme-handler/x-github-client;` and `Exec=gh-rustop %u`, then `xdg-mime default gh-rustop.desktop x-scheme-handler/x-github-client` |
| Who registers it | The installer (per user), and again on start if the toggle is on and the entry is missing or points elsewhere | The `.deb` postinst installs the `.desktop` file; the per-user default is set on first run when the toggle is on |
| How the URL arrives | `argv[1]` | `argv[1]` |

**When GitHub Desktop is also installed:**

- Only one app can own the scheme. On start, if the toggle is on and another app owns it, gh-rustop shows a notice once: "GitHub Desktop is currently handling 'Open in Desktop' links. [Use gh-rustop] [Keep GitHub Desktop]".
- gh-rustop never takes the scheme silently after the user has chosen.
- Turning the toggle off removes gh-rustop's registration. It doesn't restore Desktop's; Desktop re-registers itself when it next starts.

**Not handled:**

- `x-github-desktop-auth://` (Desktop's sign-in callback) is never registered. gh-rustop signs in a different way (§8.1).
- Open question: on Ubuntu, GitHub.com may not show the "Open with GitHub Desktop" button, because GitHub doesn't ship Desktop for Linux. Check this in M1 (OQ-3). If the button is hidden, use the fallbacks below.

**Fallbacks on both OSes:**

- `gh-rustop open <github-url>` from the command line.
- "Open from URL…" (`Ctrl+Shift+O`), which accepts github.com repo, tree, blob or pull URLs.

### 7.4 Running as a single instance

1. **The first instance** creates an IPC endpoint:
   - Windows: named pipe `\\.\pipe\gh-rustop-<user-SID>`
   - Ubuntu: Unix socket `$XDG_RUNTIME_DIR/gh-rustop.sock`, mode `0600`
   - (the `interprocess` crate covers both)
2. **A later instance** connects, sends `{argv, cwd, activation_token}` as length-prefixed JSON and exits within 100 ms. It must never start a UI. If the socket file exists but nothing answers, delete it and become the first instance.
3. **Bringing the window to the front:**
   - **Windows:** the later instance calls `AllowSetForegroundWindow(<pid of first instance>)` before sending, so the first instance is allowed to come to the front.
   - **Ubuntu (Wayland):** the later instance forwards `XDG_ACTIVATION_TOKEN`, and the first instance uses it with `xdg_activation_v1`.
   - **Ubuntu (X11):** `_NET_ACTIVE_WINDOW`.
4. **AC:** clicking the button on GitHub.com while gh-rustop is running brings the existing window to the front with the right repo selected in ≤ 300 ms. Also test with gh-rustop closed (it must start and open the link).
   - **Ubuntu:** Firefox (snap, the default), Chromium (snap) and Google Chrome (.deb), on Wayland and X11.
   - **Windows:** Edge, Chrome, Firefox.

## 8. Accounts, auth and credentials

### 8.1 Signing in to GitHub

- **Primary method: GitHub OAuth Device Flow.**
  - gh-rustop uses its own OAuth App, with Device Flow enabled.
  - gh-rustop shows the user code, opens `https://github.com/login/device` and polls for completion.
  - No client secret ships with the app and no callback scheme is needed.
- **Fallback:** paste a fine-grained or classic personal access token, checked with `GET /user`.
- **Scopes:** `repo`, `read:org`, `workflow` (needed to push changes to workflow files). These are the same scopes Desktop requests.
- **Account model:** one account in v1, but stored as `Vec<Account>` with an `endpoint` field so GitHub Enterprise Server and multiple accounts can be added later without a migration.

### 8.2 Storing the token

- Use the `keyring` crate:
  - Windows: Credential Manager
  - Ubuntu: Secret Service via D-Bus (zbus)
- If no Secret Service is available, the token is kept in memory for the session only and a banner explains why. It is never written to disk in plain text.
- Tokens never appear in logs, diagnostics or error messages. Redaction happens in the logging layer and covers `ghp_`, `gho_`, `github_pat_` and URL user-info.

### 8.3 Credentials for Git operations

`gh-rustop` doubles as a small helper program for Git, through hidden subcommands that never start the UI:

| Subcommand | Set by | Does |
|---|---|---|
| `gh-rustop credential <get/store/erase>` | `-c credential.https://github.com.helper=` (clears the list) then `-c credential.https://github.com.helper="!'<exe>' credential"` on network calls | Supplies the signed-in account's token for github.com. Any other host falls through to the user's own helpers (for example Git Credential Manager) |
| `gh-rustop askpass <prompt>` | `GIT_ASKPASS`, `SSH_ASKPASS` | Sends the prompt to the running UI over IPC and returns what the user typed. Used for SSH key passphrases, unknown SSH host keys and non-GitHub HTTPS logins |
| `gh-rustop sequence-editor <plan>` | `GIT_SEQUENCE_EDITOR` | Replaces git's rebase plan with gh-rustop's (F6) |
| `gh-rustop editor <file>` | `GIT_EDITOR` | Gets a commit message from the UI over IPC (F5, F6) |

- These subcommands talk to the main instance with a one-time token passed in an environment variable, so other processes can't drive them.
- **If authentication fails** on push or fetch: show "Sign in again" for github.com, or show the Git output for other hosts.

## 9. Safety and security

### 9.1 Running Git safely

- The URL rules (§7.2) and argument rules (§5.4) apply everywhere.
- gh-rustop never runs `git clone` or `git submodule update` without the user confirming.
- **"Dubious ownership" errors** (common on Ubuntu with repos on shared drives) show the path and an **"Trust this folder"** button. That runs `git config --global --add safe.directory <path>` after the user confirms.
- Opening a repo runs no repo-defined code apart from what Git itself runs on `status` (for example a configured `core.fsmonitor`). This matches the Git CLI and is documented in the help.

### 9.2 Network

- All HTTPS uses `reqwest` with `rustls` and the platform's certificate store (`rustls-platform-verifier`), so corporate root certificates work.
- The only hosts contacted are `github.com`, `api.github.com`, `avatars.githubusercontent.com`, and the release-check endpoint (§11.3).

### 9.3 Backups before destructive operations

- **Before discarding changes:** save the files' current contents to `<data>/discarded/<repo-id>/<timestamp>/`. Keep them for 14 days and expose them in Settings › Advanced › "Recover discarded changes".
- **Before history rewrites** (F6), resets, and force pushes: create `refs/gh-rustop/backup/<timestamp>` pointing at the old HEAD.
  - Backups are listed in the History tab menu with "Restore".
  - They're pruned after 30 days or once there are more than 50 per repo.
  - They're never pushed: they live outside `refs/heads` and `refs/tags`, so normal pushes ignore them.

## 10. Errors, logging and diagnostics

- **Logging:** `tracing` with a rolling file appender in `<data>/logs/`, 5 files of 5 MB. The default level is `info`; Git command lines are logged at `debug`, with redaction.
- **Crashes:** a panic hook writes a crash report (backtrace, version, OS, last 200 log lines) to `<data>/crashes/`. On the next start gh-rustop offers "Copy report" and "Open issue" (a pre-filled GitHub issue URL). Nothing is sent automatically.
- **Error display:** every operation error appears as a dialog or banner with a plain explanation, the suggested fix (as buttons where possible), and an expandable "Git output" section.
- **"Copy diagnostics":** copies the versions of gh-rustop, Git, OS and GPU adapter, the settings (with secrets removed) and the last 500 log lines.

## 11. Packaging, installing and updates

### 11.1 Windows 11

- **Installer:** a per-user installer, so no admin rights are needed. Use WiX v4 (via `cargo-wix`) or Inno Setup; decide in M1.
  - Installs to `%LOCALAPPDATA%\Programs\gh-rustop`.
  - Adds a Start menu shortcut.
  - Registers the URL scheme in HKCU.
  - Registers an uninstall entry; uninstalling removes the scheme registration.
- **Code signing:** Authenticode via Azure Trusted Signing, about $10 a month (decide in OQ-2). Without signing, SmartScreen will warn users on first runs.
- **Git:** not bundled in v1. The first-run screen detects Git for Windows. If it's missing, the screen offers `winget install --id Git.Git -e` (run after the user confirms) or a download link, then checks again.
- **Later:** publish to winget after v1.

### 11.2 Ubuntu

- **Package:** a `.deb` built with `cargo-deb`.
  - Depends on: `git (>= 1:2.43)`, `libvulkan1`, `mesa-vulkan-drivers`, `libxkbcommon0`, `libwayland-client0`, `libxkbcommon-x11-0`, `libx11-xcb1`, `libfontconfig1`. Confirm the full list with `ldd` in M8.
  - Installs `/usr/bin/gh-rustop`, the `.desktop` file, icons in the hicolor theme, and an AppStream metainfo file.
- **Distribution: a signed apt repository** (built with `aptly` or `reprepro`, hosted on GitHub Pages). It's part of v1 because it's the most natural way to install and update on Ubuntu: users add the repo once and get updates through `apt upgrade` and the Software Updater, so the self-updater isn't needed on Ubuntu.
  - The install instructions add a `deb [signed-by=/usr/share/keyrings/gh-rustop.gpg] …` source; the repo signing key lives only in a GitHub Actions secret.
  - Each release's `.deb` is also attached to GitHub Releases for manual installs.
- **Optional AppImage** for other distros. It won't be tested.

### 11.3 Updates

- On start, and every 24 hours, check `GET /repos/<owner>/gh-rustop/releases/latest` with an ETag, at most once a day. Settings can turn this off.
- If a newer version exists, show a quiet "Update available" item that opens the release page. Automatic self-update is post-v1.
- **Ubuntu:** if gh-rustop was installed from the apt repo, it doesn't check; apt handles updates. (It detects this by checking for `/etc/apt/sources.list.d/gh-rustop.sources`.)

### 11.4 Builds

- GitHub Actions on `windows-2025` and `ubuntu-24.04` runs `fmt`, `clippy -D warnings`, tests and packaging.
- Builds a release artefact for each tag, with a checksum for each.
- Release profile: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"` for the UI binary, `strip = true`.

## 12. Testing

| Layer | What | Where |
|---|---|---|
| Unit tests | Parsers (porcelain v2, unified diff, rebase plan, progress lines, stderr error patterns), URL parsing and checks (§7.2), patch generation for partial commits | `crates/*/src`, plus property tests with `proptest` for the patch builder (apply(build(selection)) == expected) |
| Git integration tests | Each git operation against temp repos built by fixture scripts: CRLF and `autocrlf`, files with no final newline, renames, unborn branches, detached HEAD, conflicts of every kind, hooks that fail, signed commits (where a key is available), Unicode and long paths (Windows) | `crates/git/tests`, run on both OSes in CI |
| State tests | Action → state transitions with a fake git backend (operation queue, cancellation, stash markers, URL dispatch decisions) | `crates/state/tests`, no window needed |
| UI smoke tests | Launch, open a fixture repo, drive key flows through the toolkit's test context where it exists | Best effort; the manual checklist covers the rest |
| Performance | `cargo xtask bench` (§3.2). CI runs a cut-down set every night and fails if a metric gets more than 20 % worse than the saved baseline. Full runs on the reference machines at the end of each milestone | `crates/bench` |
| Manual | Release checklist in `docs/release-checklist.md`: the URL scheme in every browser listed in §7.4, Wayland and X11, the Ubuntu GPU matrix (§4), IBus input, mixed-DPI and fractional scaling, a fresh install from the apt repo, a system without Git | Before each release |

## 13. Milestones

Estimates are in **focused weeks** for one developer. Multiply by your own ratio if you work part-time. Each milestone ends with a perf run and a tagged pre-release.

| # | Milestone | Main deliverables | Exit criteria | Est. |
|---|---|---|---|---|
| M0 | Spike and baseline | Desktop baseline on both OSes; gpui prototype of the history list and the 20k-line diff, run on the Ubuntu GPU matrix and Windows; allocator comparison | gpui confirmed in `docs/adr/0001-ui-toolkit.md` (or switch to iced, with the blocker written down); prototype meets P3, P9 and P10 | 2 |
| M1 | Skeleton | Workspace, window with custom title bar, theme, saved settings and DB, `GitRunner`, Git detection and setup screen, repo list and add-local (portal folder picker), single instance, URL scheme registration plus `openLocalRepo` | Clicking a test `x-github-client://openLocalRepo/...` link brings the window up on both OSes, including from snap Firefox | 3 |
| M2 | Read-only viewer | Status, changes list, diff viewer (unified/split, syntax colours, word diff, large-diff limits, images), history list and commit detail, branch list, refresh model | **P1–P3 and P6–P10 met** | 5 |
| M3 | Committing and sync | Line selection, partial commits, amend, undo, discard (with backup), ignore; Device Flow sign-in and keyring; credential/askpass helpers; fetch, pull, push with progress; clone; `openRepo` | A full daily loop on a real GitHub repo, on both OSes | 5 |
| M4 | Branch workflows | Create, rename, delete, switch with leave/bring; stash list; merge and squash merge with preview; publish branch; compare view; editor, terminal and file-manager integrations | F4 and F8 ACs pass | 3 |
| M5 | Conflicts and rebase | State detection, conflict banner and list, ours/theirs, marker scan, continue/abort/skip, rebase onto, cherry-pick, in-app editor helper | F5 ACs pass, including the 200-file fixture | 4 |
| M6 | History editing | Reword, reorder, squash (drag and multi-select), drag cherry-pick, reset, revert, backup refs and Undo, warning for pushed commits | F6 ACs pass | 4 |
| M7 | PRs and checks | PR list, fork checkout, check status and re-run, create-PR handoff, rate-limit handling, PR checkout from `openRepo?pr=` | F7 ACs pass | 3 |
| M8 | Polish and v1.0 | Windows installer and signing, signed apt repo, update check, first-run setup, command palette, keymap file, error message pass, docs, full perf pass, manual checklist | Every P target and AC is green on both reference machines | 4 |
| | | | **Total** | **≈ 33** |

M2 is placed early on purpose. If the performance targets can't be met there, stop and rethink before building features on top.

## 14. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| gpui API churn (pre-1.0) | Upgrades break the UI | Pin versions; upgrade once per milestone; keep `state` free of UI code; iced is the documented fallback |
| GPU or driver problems on Ubuntu (NVIDIA proprietary on Wayland, old Intel iGPUs, VMs without Vulkan) | The app doesn't start or draws wrongly | Test the full Ubuntu GPU matrix (§4) in M0; `.deb` depends on `mesa-vulkan-drivers` so `lavapipe` is always available; show a clear error naming the missing piece; record GPU info in diagnostics. If gpui can't be made to work here, switch to iced (§5.2) |
| GPU problems on Windows (old drivers, RDP) | Same | Test over RDP in M0; same error handling |
| Memory target missed because of GPU and font memory | Misses P3 | Measure in M0 with an empty window first to learn the toolkit's own floor; adjust targets with evidence, not hope |
| Edge cases in the partial-commit patch builder | Wrong lines get committed, which is a correctness bug | Property tests plus a fixture corpus; after staging, check that `git diff --cached` matches the expected patch before committing, and abort if it doesn't |
| Clash over the URL scheme with GitHub Desktop | Links open the wrong app | Explicit toggle and notice (§7.3); never take the scheme silently |
| Code-signing cost or friction (Windows) | SmartScreen warnings put off users | Decide in OQ-2; Azure Trusted Signing is the cheapest real option |
| Doing everything alone, with a scope of ~34 weeks | Burnout, project stalls | Milestones each produce something usable. Cut order if needed: F7 re-run checks → F6 drag-and-drop (keep menu actions) → image diffs → split diff |
| GitHub API rate limits (5,000 requests per hour per user) | PR and check data goes stale | ETags (304 responses don't count against the limit), refresh only what's visible, back off |

## 15. Open questions

| ID | Question | Needed by |
|---|---|---|
| OQ-2 | Pay for Windows code signing (Azure Trusted Signing, about $10/month)? | M8 |
| OQ-3 | Does GitHub.com show "Open with GitHub Desktop" to Ubuntu browsers? If not, is a tiny browser extension or userscript that rewrites the button worth doing post-v1? | M1 (to check) |
| OQ-4 | Bundle MinGit on Windows (+~35 MB, matches Desktop) or keep requiring Git for Windows? | M8 |
| OQ-5 | Windows arm64 build in v1.x? | After v1 |
| OQ-6 | Licence for gh-rustop itself (MIT to match Desktop is the simplest choice) | M1 |

**Resolved:**

- *Name:* gh-rustop (2026-12-03).
- *Screen-reader support:* not needed (2026-12-03). The UI toolkit is now fixed as gpui, chosen for Ubuntu (§5.2).

---

## Appendix A — Default keyboard shortcuts

| Action | Shortcut |
|---|---|
| Changes tab / History tab / Pull requests tab | `Ctrl+1` / `Ctrl+2` / `Ctrl+3` |
| Switch repository | `Ctrl+T` |
| Branch picker | `Ctrl+B` |
| New branch | `Ctrl+Shift+N` |
| Commit | `Ctrl+Enter` (in the commit box) |
| Push / Pull / Fetch | `Ctrl+P` / `Ctrl+Shift+L` / `Ctrl+Shift+F` |
| Command palette | `Ctrl+Shift+P` |
| Open from URL | `Ctrl+Shift+O` |
| Open repo in editor / terminal / file manager | `Ctrl+Shift+A` / `` Ctrl+` `` / `Ctrl+Shift+E` |
| Toggle unified/split diff | `Ctrl+Shift+D` |
| Toggle selected line(s) or file | `Space` |
| Settings | `Ctrl+,` |

## Appendix B — Comparison with GitHub Desktop's architecture

| Concern | GitHub Desktop | gh-rustop |
|---|---|---|
| Runtime | Electron (Chromium + Node), several processes | One native process; Git runs as short-lived child processes |
| UI | React + DOM, CodeMirror for diffs | gpui, GPU-drawn, virtualised everywhere |
| Git | Bundled Git via `dugite`, everything through the CLI | System Git for writes and network; `gix` in-process for reads |
| State | Stores and IndexedDB | Plain Rust state + SQLite |
| Sign-in | OAuth web flow with `x-github-desktop-auth` callback | OAuth Device Flow (no callback, no secret shipped) |
| "Open in Desktop" | `x-github-client` handler | Same URLs and behaviour, behind an explicit toggle |
| Linux | Community fork only | Supported (Ubuntu) |
