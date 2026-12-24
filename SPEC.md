# gh-rustop — a native Rust Git client

**Status:** Draft v0.3 · **Date:** 2026-12-03 · **Team:** one developer · **Primary platform:** Ubuntu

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
3. **"Open in Desktop" links** (`x-github-client://`) work from GitHub.com in every browser listed in §7.4 (on Ubuntu, subject to OQ-3).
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

These targets are the reason for the project. Each target becomes a gate at the milestone in its **Gated from** column, once the feature it measures exists. From then on, every milestone must still meet it before moving on.

### 3.1 Targets

Measured on the reference machines (§3.3) using the "medium" benchmark repo unless a row says otherwise.

| # | Metric | Target | Gated from |
|---|---|---|---|
| P1 | Cold start to an interactive repo view with data (first run after reboot) | ≤ 600 ms | M2 |
| P2 | Warm start | ≤ 250 ms | M2 |
| P3 | Idle memory: one repo open, Changes tab, window visible, 60 s after start | ≤ 90 MB total for the app's process tree | M2 |
| P4 | Memory after a "busy session" script (§3.2) | ≤ 160 MB, and back to within 20 MB of that run's measured P3 within 30 s of closing the diff | M2 |
| P5 | Memory compared with GitHub Desktop doing the same thing | ≤ 30 % of Desktop's total (all Electron processes) | M2 |
| P6 | Switching repos: the repo's header and saved summary (§5.7) shown | ≤ 100 ms; the changes list then fills in from a background status refresh | M2 |
| P7 | Status refresh when the window regains focus (medium repo, clean tree) | ≤ 150 ms from focus to the UI updated | M2 |
| P8 | First page of history (large repo, about 1.3 M commits) | ≤ 150 ms | M2 |
| P9 | Scrolling history or a diff | No dropped frames at 60 Hz (each frame ≤ 16.6 ms) on the reference machines | M2 |
| P10 | Opening a diff of ≤ 5,000 lines | ≤ 60 ms plain text; syntax colours ≤ 250 ms (they appear progressively) | M2 |
| P11 | Typing in the commit message box | ≤ 16 ms from keypress to the character on screen | M3 |
| P12 | CPU when idle or unfocused | about 0 %. The only timers are the background fetch (§5.6) and the PR-list refresh (F7), both only while focused, the daily update check (§11.3), and retry back-offs after a failure | M2 |
| P13 | Installer size (not counting Git) | ≤ 35 MB | M8 |

### 3.2 How to measure

The `bench` crate (`crates/bench`, run with `cargo xtask bench`) drives all measurements so the numbers can be repeated. Its fixtures and results live in the top-level `bench/` folder.

- **Ready signal.** Built with `--features bench`, gh-rustop logs `GH_RUSTOP_READY <ms-since-process-start>` when it first draws a repo view that has data in it. This signal gates P1 and P2 and tracks regressions.
  - **Comparison with Desktop** (§1, "open faster"): GitHub Desktop has no such signal, so both apps are timed the same way, from a 60 fps screen recording: from the launch click to the first frame where the repo view is filled in. Take the median of 5 runs for each app.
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
- **M0 prototype workloads.** The M0 spike has no repo view, so it uses its own workloads and doesn't gate on the release targets above. Load the first page of the 1.3 M-commit history (checked against P8), scroll it and a 20,000-line diff (checked against P9), and open a 5,000-line diff (checked against P10). These three are pass/fail. Also record idle memory twice, with an empty window (the toolkit's own floor) and with both screens loaded, and compare both with the P3 budget. The allocator comparison (§5.7) uses a prototype busy script: scroll history to commit 50,000, then open and close the 20,000-line diff.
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
- **File and folder pickers** use the XDG desktop portal (`ashpd`), so they're the native GNOME dialogs. Portal "Open URI" opens links in the browser. "Show in file manager" is covered in F8.
- **Text input:** IBus input methods (CJK, emoji picker) must work in every text field, on Wayland (`text-input-v3`) and on X11 (XIM).
- **Snap browsers.** Firefox and Chromium are snaps on Ubuntu. They pass custom URL schemes to the desktop through the portal, which then launches gh-rustop's `.desktop` handler. This path must be tested (§7.4).
- **GPU drivers.** Ubuntu desktop installs Mesa's Vulkan drivers by default. The supported matrix is Intel and AMD on Mesa, NVIDIA on the proprietary driver (Wayland and X11), and VMs using `lavapipe`.

**Why Git 2.43 or later:** gh-rustop relies on `merge-tree --write-tree` (to preview merges), `rebase --no-update-refs` (F6) and `--pathspec-from-file` (§5.4). 2.43 is also what Ubuntu 24.04 ships, so it's the oldest version tested. At startup it checks `git --version` and shows a blocking setup screen if Git is missing or too old.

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
│  ├── github     REST + GraphQL client (reqwest + rustls), device-flow OAuth, PR/checks │
│  ├── store      SQLite (rusqlite, bundled): repo list, caches, drafts, recovery state  │
│  └── platform   URL scheme, keychain, IPC, editors/terminals, file manager, paths      │
└────────────────────────────────────────────────────────────────────────────────────────┘
```

Cargo workspace layout: `crates/{app,ui,state,git,github,store,platform,bench}` plus `xtask/`.

Hard rule: `state` and everything below it must not depend on the UI toolkit. That keeps the app logic testable without a window (§12) and makes it cheap to switch toolkits if the M0 spike fails.

Snapshots must be cheap to take: large collections (the changes list, history pages, the open diff) are `Arc`-shared, never copied. Text being typed (the commit message, filter boxes) lives in the toolkit's input widget and reaches `state` debounced, so a keypress never waits on a reducer (P11).

**Repository paths.** gh-rustop never assumes `<repo>/.git` is a directory: in linked worktrees and submodules it's a file. gix resolves two directories, and the rest of this spec uses them by name:

- the **git dir** holds `HEAD`, `index`, `MERGE_HEAD`, `rebase-*` and the temporary index (§5.5)
- the **common dir** holds refs, `packed-refs` and `config`. Outside a linked worktree it's the same as the git dir.

**Repository formats.** On open, gh-rustop reads the repo's `extensions.*` config. If the repo uses something the gix read path doesn't support, it shows "This repository format isn't supported yet" instead of opening with wrong data. Examples are the `reftable` ref backend, or SHA-256 if gix's support turns out incomplete; M0 checks both.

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

The history prototype walks the large repo with gix in topological order using its commit-graph (§5.7), and checks the first page against P8.

gpui passes if those screens meet the M0 prototype workloads (§3.2) on the reference machines and start correctly on every machine in the matrix. M0 also confirms four smaller things that are expensive to discover late:

- IBus input (CJK and the emoji picker) in a text field, on Wayland and on X11 (§4)

- dropping a folder from the file manager onto the window (F1)
- raising the window with an activation token on Wayland (§7.4)
- how much the ~25 bundled tree-sitter grammars (§5.7) add to the binary, measured against P13

### 5.3 Threading and concurrency

- **UI thread:** only builds views and handles input. It never does file I/O, runs processes or makes network calls. Debug builds panic if a blocking call happens on the UI thread (a guard in `git` and `store`).
- **Background executor:** CPU work (parsing, syntax highlighting, diff layout) goes through a small `Executor` trait defined in `state`. The app implements it with gpui's background executor, so `state` and `git` never name the toolkit (§5.1).
- **I/O:** child processes and HTTP run on a small `tokio` runtime with 2 worker threads. Results come back to the UI as messages.
- **Operation queue per repo:**
  - Commands that change the repo (commit, checkout, rebase and so on) run **one at a time** per repo. The queue is keyed by the common dir (§5.1), so linked worktrees of one repo share a queue, because they share branches and stashes.
  - Read commands (status, log, diff) run in parallel and can be **cancelled when outdated**: a newer status refresh cancels the old one, and selecting a different file cancels the pending diff.
- **Feedback:** any operation over 300 ms shows a progress indicator and, where Git provides it, a percentage (fetch, push, clone, rebase "3 of 12").

### 5.4 Git backend

**Hybrid approach:** fast reads happen in-process, and anything that changes the repo or uses the network runs the real `git`. That keeps hooks, credential helpers, LFS filters, `fsmonitor`, `includeIf`, signing and every other config option working exactly as they do for the user.

| Area | Backend | Notes |
|---|---|---|
| Refs, branches, tags, HEAD, upstream, ahead/behind | `gix` | Cached and rebuilt when the git dir or common dir changes (§5.6) |
| Walking history (pages), commit metadata, search by message/author/SHA | `gix` | Page size 500, first-parent off. Order is covered in §5.7 |
| Blob contents (for syntax context and "expand context") | `gix` | |
| Status | `git status --porcelain=v2 -z --branch --untracked-files=all` | Honours fsmonitor and the untracked cache. Run with `GIT_OPTIONAL_LOCKS=0`, so status never takes `index.lock` while another tool is working. The trade-off is that status can't save refreshed file stats or caches, so gh-rustop runs `git update-index -q --refresh` after its own write operations to keep them current |
| Diffs | `git diff --no-ext-diff --no-textconv --patch-with-raw -z --no-color --src-prefix=a/ --dst-prefix=b/ --no-relative -M HEAD -- <path>` | For a rename, both the old and the new path are passed, so it diffs as a rename rather than a new file. The prefix and `--no-relative` flags override user config (`diff.noprefix`, `diff.mnemonicPrefix`, `diff.relative`) that would change the headers the parser and patch builder rely on. `--no-textconv` keeps the output applicable as a patch; files that only diff through a textconv filter show as binary. Untracked files use `--no-index` with plain file paths (it takes paths, not pathspecs, so no `:(literal)` prefix). It exits with 1 when the files differ, which counts as success; real failures are detected from stderr. On a branch with no commits yet, diff against the empty tree (`git hash-object -t tree --stdin` with empty stdin, which also works in SHA-256 repos) instead of `HEAD`. Respects `.gitattributes`. Output is streamed and parsed as it arrives |
| Commit, checkout, merge, rebase, cherry-pick, stash, reset, revert, tag | `git` CLI | Commit message is passed on stdin (`-F -`) |
| fetch, pull, push, clone | `git` CLI with `--progress` | Progress is parsed from stderr |
| Merge preview | `git merge-tree --write-tree --name-only --messages -z HEAD <branch>` | Exit 0 means no conflicts and 1 means conflicts (both count as success here); anything else is an error. Shows "N conflicted files" before you merge. It compares the two commits only; uncommitted changes are dealt with before the merge starts (F5) |

**Process rules** (one `GitRunner` type applies all of these):

- **Finding Git:**
  - A path set in Settings wins.
  - **Windows:** otherwise look in `PATH`, then `%ProgramFiles%\Git\cmd\git.exe`, then `%LOCALAPPDATA%\Programs\Git\cmd\git.exe` (a per-user install). `PATH` is re-read from the registry each time, so a Git installed while gh-rustop is running is found.
  - **Ubuntu:** `PATH`.
- **Environment for every call:**
  - `GIT_TERMINAL_PROMPT=0`
  - `LANGUAGE=C`, `LC_MESSAGES=C`, and `LC_ALL` removed, because it would override `LC_MESSAGES` (so error messages can be parsed). `LANG` and `LC_CTYPE` are left alone so file names keep their encoding
  - `GIT_ASKPASS` and `SSH_ASKPASS` set to the absolute path of the gh-rustop executable, plus `GH_RUSTOP_ASKPASS=1` and `SSH_ASKPASS_REQUIRE=force` (§8.3)
  - `-c core.quotepath=false`
  - `GIT_EDITOR` set to gh-rustop's editor helper (§8.3), so a `--continue` never falls back to a terminal editor. `GIT_SEQUENCE_EDITOR` is set for every rebase
- **Windows:** start processes with `CREATE_NO_WINDOW` so no console flashes up.
- **Arguments:**
  - Always put `--` before paths. Any user-supplied value that starts with `-` is rejected or escaped.
  - `--` alone doesn't stop Git from reading paths as patterns: `git add -- 'notes[1].txt'` also stages `notes1.txt`. Every path passed where Git expects a pathspec is prefixed with `:(literal)`.
  - Don't use `--literal-pathspecs` or `GIT_LITERAL_PATHSPECS` instead. Git passes that setting to hooks through the environment, which breaks hooks that use glob pathspecs.
  - Path lists go through `--pathspec-from-file=- --pathspec-file-nul` on stdin where the command supports it, so thousands of paths don't exceed the Windows command-line limit (32 K characters).
- **Results:** every call returns `{exit_code, stdout, stderr, duration}`. Each caller says which exit codes mean success, because some aren't 0 (`diff --no-index` returns 1 when files differ). Calls slower than 500 ms are logged at `debug`.
- **Errors:** `git/errors.rs` turns known stderr patterns into typed errors with friendly messages and fixes:
  - authentication failed
  - push rejected because it's not a fast-forward
  - dubious ownership (`safe.directory`)
  - `index.lock` exists
  - hook failed
  - commit signing failed (often a terminal-only `pinentry`, which can't prompt because gh-rustop has no terminal; the fix suggests a graphical pinentry)
  - no upstream set
  - merge conflict
  - rebase in progress
  - path too long (Windows)
  - LFS missing
  - anything unrecognised falls back to "Git said: …" with the full output shown.

### 5.5 How changes become a commit

As in Desktop, the index (staging area) is an internal detail. The user chooses changes with checkboxes, whole files or individual lines. A commit contains exactly what's checked, whatever the real index holds, plus anything a pre-commit hook adds (as on the command line). The real index isn't touched unless the commit succeeds.

On commit, gh-rustop builds the commit in a **temporary index** (`GIT_INDEX_FILE=<git dir>/gh-rustop-index-<random>`, §5.1) and:

1. Records the HEAD OID, then seeds the temporary index from it: `git read-tree <HEAD>`, or `git read-tree --empty` on a branch with no commits yet.
2. Runs `git add` with the fully selected files (literal pathspecs, §5.4). Deleted files are staged as deletions. For a rename, both the old and the new path are passed, so the old path is removed from the temporary index instead of being kept alongside the new one.
3. For partly selected files, builds a patch from the selected lines and applies it with `git apply --cached --unidiff-zero --whitespace=nowarn -`.
4. Checks that `git diff --cached` on the temporary index, against the recorded HEAD (or the empty tree on a branch with no commits yet, §5.4), matches the expected selection, and aborts if it doesn't (§14).
5. Checks that HEAD still has the recorded OID. If another tool moved it, aborts with "The branch changed outside gh-rustop; review your changes and try again".
6. Runs `git commit -F -` with the temporary index, adding `--amend` or `Co-authored-by:` trailers when needed. Hooks see the temporary index through `GIT_INDEX_FILE`, so hooks that inspect or re-stage files work on what's being committed.
   - Then it checks the new commit's parent: for a normal commit, it must be the recorded HEAD (or no parent on a branch with no commits yet); for `--amend`, it must be the recorded HEAD's parent (or no parent when amending the first commit). If it isn't, another tool committed in the gap after step 5, and the new commit's tree would undo that commit's changes. gh-rustop then shows a warning with **Undo commit** (§9.3) instead of carrying on silently.
7. **On success:** syncs the real index for the committed paths only (`git reset -q -- <paths>`, literal pathspecs). Staged changes to other paths stay as they were.
   - The committed paths are taken from the new commit, not from the selection: `git diff --name-only --no-renames -z <recorded HEAD> HEAD` (the empty tree on a first commit). A pre-commit hook may have staged extra files into the temporary index (formatters, lockfile updaters), and those need syncing too. `--no-renames` lists both sides of a rename; with rename detection only the new path would be listed, and the old one would stay in the real index.
   - If the sync fails (for example a stale `index.lock`), the commit stands, but the real index still holds the old versions, so `git status` would show the commit as staged-to-revert. gh-rustop saves the pending sync (paths and new HEAD) in the database, shows an error with **Retry**, and retries on every refresh and on restart until it succeeds.
   - A retry runs only while HEAD still equals the saved new HEAD and the real index entries for those paths are unchanged since the failure (they're recorded with the pending sync). Otherwise the retry is dropped with a notice, because running it then would wipe staging done in the meantime.
8. **On failure or cancel** (hook rejected, signing failed, the app quit): deletes the temporary index. The real index is unchanged. The working tree is unchanged too, unless a hook edited files before failing; those edits show in the Changes list. Temporary index files left behind by a crash are deleted at startup.

The operation queue (§5.3) stops gh-rustop's own operations from overlapping. A Git command run in another tool in the short gap between steps 5 and 6 can't be prevented (any Git client has the same limit), but step 6's parent check detects a commit made in that gap.

If the user staged things in another tool, gh-rustop tells them once per repo: "gh-rustop commits what's checked. Changes you staged elsewhere stay staged but aren't included unless they're checked."

Status (§5.4) lists a file if HEAD, the index or the working tree differ, but diffs compare HEAD with the working tree. So a file can be listed with an empty diff: it was staged in another tool and the working copy was then changed back to match HEAD. Its diff says "Nothing to commit: this file only differs in the staging area" and its checkbox is disabled.

### 5.6 Refreshing and watching for changes

- **What triggers a status refresh:**
  - the window gains focus
  - one of gh-rustop's own operations finishes
  - a change in the git dir (HEAD, index, `MERGE_HEAD`, `rebase-*`) or the common dir (refs, `packed-refs`), §5.1
- **Watching:** use `notify` on the selected repo's git dir and common dir **only**. The working tree is never watched recursively, which avoids running out of inotify watches on large repos.
  - What is watched:
    - the git dir and common dir themselves, non-recursively (covering `HEAD`, `index`, `MERGE_HEAD` and `packed-refs`)
    - `<common dir>/refs`, recursively, because branch names like `feature/x` live in subfolders
    - `rebase-merge/` or `rebase-apply/` while one exists
  - `objects/` and `logs/` aren't watched, so fetch and gc don't cause event storms. Events for gh-rustop's own temporary index files (`gh-rustop-index-*`, §5.5) and for lock files are ignored.
  - Other repos aren't watched. Their sidebar summaries (§5.7) are refreshed one at a time in the background when the window gains focus, at most once every 5 minutes per repo.
  - The one exception: while a conflict is in progress, each conflicted file is watched on its own (not recursively), so the marker scan (F5) re-runs when the user saves a resolution.
  - Watching runs only while the window is focused.
  - Events are batched over 150 ms.
- **Background fetch:** fetch the selected repo every 30 minutes while focused (configurable, or off), and when focus returns if the last fetch was more than 10 minutes ago. Back off exponentially when a fetch fails.

### 5.7 Memory strategy (needed to hit P3 and P4)

- **History:** keep commits in fixed 500-row pages in an LRU cache of 8 pages per repo.
  - Each row is compact: object ID (20 bytes; 32 in a SHA-256 repo), interned author index, timestamp, and a summary stored in the page's own string arena, which is freed with the page.
  - **Order.** A topological walk has to visit every commit before it can return the first one, unless the repo has a commit-graph file, whose generation numbers let gix stream the walk. With a commit-graph, history is in topological order. Without one, it's in commit-date order, which streams, so P8 still holds. After its own clones, gh-rustop runs `git commit-graph write --reachable --split` and sets `fetch.writeCommitGraph=true` in the repo, so the file stays current. It offers the same in a dismissible notice for large repos that lack one. If M0 finds that the pinned gix can't stream a topological walk even with a commit-graph, history uses commit-date order everywhere.
  - **Paging back.** The walk itself can't jump to page *k*, so gh-rustop keeps the object IDs of every commit walked so far (about 1 MB at commit 50,000, the P4 script, and about 26 MB for all 1.3 M commits of the large repo). An evicted page is rebuilt from those IDs without walking again.
  - The total commit count isn't known up front. The scrollbar grows as pages load, and `End` walks the rest in the background with progress shown. A bench step presses `End` on the large repo and runs a full search, then checks memory against P4's 160 MB.
- **Diffs:** keep **only the diff that's open.** Store it as one byte buffer plus an index of line offsets, not one `String` per line.
  - Syntax colours are stored as runs, only for lines near the viewport (±2 screens).
  - Closing or switching the diff frees everything.
- **Size limits:**
  - Diffs over 2 MB or 20,000 lines show "Large diff, load anyway?" (bench builds skip this prompt).
  - Binary files show size and type only.
  - Images (png, jpg, gif, webp, bmp) up to 20 MB and 16 megapixels are shown before/after side by side.
    - Dimensions are read from the file header first; bigger images show size and type only.
    - JPEG is decoded at reduced scale. Other formats are decoded in full and scaled down to the displayed size straight away, and only the scaled copy is kept.
- **Repos that aren't selected:** drop all their state except a ~1 KB summary (name, path, branch, ahead/behind, changed-file count) that is saved for the sidebar.
- **Avatars:** looked up by author email from `avatars.githubusercontent.com`, using the same email lookup Desktop uses (confirm the URL in M2). `<id>+<login>@users.noreply.github.com` addresses map straight to the account. Request 64 px images; LRU cap of 300 images or 6 MB; cached on disk. Authors without an avatar, and all authors while offline, show their initials.
- **Syntax highlighting:** tree-sitter grammars load the first time each language is used. v1 bundles about 25 common languages (Rust, TS/JS, Python, Go, C/C++, C#, Java, Kotlin, Ruby, PHP, Swift, Shell, PowerShell, HTML, CSS, JSON, YAML, TOML, Markdown, SQL, Dockerfile, Lua, Dart, Zig, XML). Other files show without colours.
- **Fonts:** use one bundled UI font and one bundled monospace font, plus system fallback for missing characters (CJK, emoji).
- **Memory allocator:** M0 compares the system allocator with `mimalloc` on the prototype workloads (§3.2) and keeps whichever uses less memory. M2 checks the choice again against P3 and P4.

### 5.8 Storing data

- **Locations** (the `directories` crate's `BaseDirs` plus `gh-rustop`; `ProjectDirs` would add `config` and `data` subfolders on Windows):
  - Windows: config in `%APPDATA%\gh-rustop`; data, cache and logs in `%LOCALAPPDATA%\gh-rustop`
  - Ubuntu: `~/.config/gh-rustop`, `~/.local/share/gh-rustop`, `~/.cache/gh-rustop`
- `settings.toml`: user settings, readable and hand-editable. `keymap.toml` (F10) sits next to it.
- `gh-rustop.db` (SQLite, WAL mode) holds:
  - the repo list and its groups
  - repo summaries (for instant start, P1 and P6)
  - commit message drafts per repo and branch
  - PR and check caches with timestamps
  - the history-editing backups list (§9.3)
  - pending index syncs (§5.5), and in-progress squash merges and stash applies (F5)
  - per-repo answers the user asked gh-rustop to remember (how to pull, force-push warnings)
  - saved UI state (below)
  - Database changes are numbered migrations in `crates/store/migrations/`.
- **Saved UI state** (in the database): selected repo, open tab, sidebar and pane sizes, window position and size.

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
- **Create a repo:** `git init`, with optional README, `.gitignore` template and licence (templates are bundled, so this works offline), and "Publish to GitHub" (public or private, with optional organisation). If the GitHub repo is created but the first push fails, the local repo is kept and the push can be retried.
- **Sidebar:**
  - repos grouped by owner (GitHub repos) or under "Other"
  - fuzzy filter
  - each row shows the branch, ahead/behind counts and a dot if there are uncommitted changes
- **Repo actions:** remove from list (with an option to also move the folder to the Trash or Recycle Bin, confirmed; it's never deleted outright), "Show in file manager", "Open in editor", "Open in terminal", "View on GitHub".
- **AC:** the sidebar for 200 repos renders in a single frame. Removing a repo frees its state, which can be checked with a debug memory dump.

### F2. Changes and committing

- **Changes list:**
  - a checkbox per file, plus "select all"
  - shows status (added, modified, deleted, renamed, conflicted)
  - virtualised: 12,000 entries scroll at 60 fps (the "dirty" repo)
  - Renames show as renamed only when Git reports them, which needs the rename staged (for example by `git mv`). A file moved in the file manager shows as a deletion plus a new file. Check both to commit the move.
- **Diff view:**
  - unified or split
  - word-level highlights within changed lines (`imara-diff` on paired lines)
  - "hide whitespace changes"
  - expand context up and down
  - tab width setting
  - mode-only changes show "File mode changed from 100644 to 100755"; symlinks show their target path as text
- **Picking lines:**
  - click a line's gutter to toggle it
  - drag to toggle a range
  - click a hunk handle to toggle the whole hunk
  - Selection is remembered per file across refreshes **while the file's content is unchanged**. If the file changes, selection goes back to "all lines".
- **Per-file actions:**
  - discard changes (confirmed, and backed up, §9.3)
  - discard selected lines (backs the file up, then applies the reverse patch of those lines to the working tree with `git apply -R`)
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
- After a new commit, an "Undo" banner runs "Undo last commit" (F6) and puts the message back in the box. After an amend, the banner's Undo restores the commit as it was before the amend (§9.3).
- Warns before committing to a protected branch. It checks the `protected` flag from the GitHub branches API and the branch rules API (`GET /repos/{o}/{r}/rules/branches/{branch}`), because a branch restricted only by a ruleset may not be reported as `protected`.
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
  - create, rename, delete (with an option to also delete the remote branch). Deleting a branch that isn't merged needs a second confirmation, and its tip is backed up (§9.3).
- **Switching with uncommitted changes:** choose "Leave my changes on <current>" (an automatic stash whose message is `!!gh-rustop<branch>` with the angle brackets included, for example `!!gh-rustop<main>`) or "Bring my changes to <new>". gh-rustop also recognises stashes made by GitHub Desktop (`!!GitHub_Desktop<main>`, same format) so the two apps work together.
  - When you switch back to a branch that has one of these stashes, the Changes tab shows a "Stashed changes" entry with **Restore** and **Discard** (confirmed). Restoring is a stash pop and can conflict (F5).
- **Sync button:** Fetch, Pull or Push depending on the state, with ahead/behind counts.
  - "Publish branch" sets the upstream.
  - Push always names the remote and both branches in full (`git push <remote> refs/heads/<local>:refs/heads/<upstream-branch>`). That works whatever `push.default` is set to, including when the names differ (fork PR branches, F7). Full ref names mean a tag with the same name can't be matched.
  - Force push is offered when the branch has diverged from its upstream, for example after a history rewrite. Its confirmation lists the upstream commits that will be overwritten.
    - It uses `--force-with-lease=refs/heads/<upstream-branch>:<expected-oid>`. The lease names the remote branch, which can differ from the local one (F7).
    - `<expected-oid>` is the upstream OID the confirmation's list was built from, not whatever a later background fetch wrote. If the lease fails, gh-rustop fetches and shows the confirmation again with the new commits.
- **Diverged branches when pulling:** if `pull.rebase` isn't set, ask "Merge" or "Rebase" and offer to remember the answer for this repo.
- **Merge into current:** shows the result of the merge preview (§5.4) first ("No conflicts" / "N conflicted files"). Options are regular merge or squash merge (`--squash`, then commit).
- **Stash:**
  - a stash list per repo: view the diff, apply, pop, drop (confirmed, and backed up, §9.3)
  - "Stash all changes" from the Changes tab
  - "Stash selected changes" stashes just the ticked files and lines, with an optional name. It's an ordinary stash whose base commit is HEAD plus the lines that weren't picked, so it holds only the picked lines and plain `git stash pop` still reads it.
  - one file of a stash can be put back on its own; the stash is kept
  - renaming a branch in gh-rustop keeps its stashes with it. The stash message can't change, so the new name is saved per stash OID in the database.
  - applying or popping with uncommitted changes merges the stash's files into them without touching the index. If the same lines clash, nothing changes and gh-rustop offers to stash the current changes first.
  - untracked files are included (`-u`)
- **AC:** switching branches with changes never loses them, including when the stash conflicts on restore (that leads into F5). A stash that conflicts stays in the stash list until the conflicts are resolved.

### F5. Conflicts, merge, rebase and cherry-pick

- **Starting an operation:** gh-rustop starts a merge, rebase, cherry-pick or revert only when there are no uncommitted changes, and offers to stash them first. A stash apply/pop does the same only when it clashes with those changes (F4). That is what lets Abort return exactly to the starting state.
  - Every rebase gh-rustop starts (F3's "Rebase current onto", pull with rebase, F6) runs with `--no-update-refs` (`-c rebase.updateRefs=false` for `git pull --rebase`) and makes a backup first (§9.3).
- **Detecting state:** read `MERGE_HEAD`, `rebase-merge/`, `rebase-apply/`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, plus unmerged entries in status. This works whether the operation was started in gh-rustop or outside it.
  - Two conflicted states leave no state file: a squash merge (`git merge --squash` writes only `SQUASH_MSG`) and an applied stash. When gh-rustop starts one of these, it saves the operation (kind, starting HEAD, stash OID) in the database, so it knows what's in progress after a restart.
  - Unmerged entries with `SQUASH_MSG` and no `MERGE_HEAD` count as a squash merge. Unmerged entries with no other clue are shown as "Conflicts" with Abort only. That Abort runs `git reset --merge` after a confirmation saying the earlier state can't be restored exactly.
- **Conflict banner:** shows what is in progress with **Continue**, **Abort** and, during a rebase or a multi-commit cherry-pick, **Skip** (`git rebase --skip` / `git cherry-pick --skip`). Each operation recovers differently:

| Operation | Continue | Abort |
|---|---|---|
| Merge | Stage resolved files, `git commit --no-edit` | `git merge --abort` |
| Squash merge | Read `SQUASH_MSG` (Git's comment lines removed) into the commit box, run `git reset -q` to unstage the resolved tree and remove `SQUASH_MSG`, clear the saved operation record, and close the banner. The changes then return cleanly to the Changes list (without triggering §5.5's "staged elsewhere" notice), and the user commits normally (§5.5) | `git reset --merge` (`merge --abort` fails because there's no `MERGE_HEAD`) |
| Rebase (step k of n) | Stage resolved files, `git rebase --continue` | `git rebase --abort` |
| Cherry-pick / revert | Stage resolved files, `git cherry-pick --continue` / `git revert --continue` | `git cherry-pick --abort` / `git revert --abort` |
| Stash apply or pop | Stage resolved files, then unstage the stash's paths (`git reset -q` on those paths) so the changes return to the Changes list. For a pop, drop the stash entry after confirming. Find the entry by the stash OID saved at the start, not by position, because `stash@{0}` may have changed since. | `git reset --merge`, then delete the untracked files the stash restored. The stash's third parent lists them, and they're saved with the operation record at the start. None of them existed before, because Git refuses to overwrite untracked files. The stash entry is still in the list (Git keeps it when a pop conflicts) |

- **Conflicted files list:** each file offers:
  - "Use the version from <name>", once for each side. Names come from the operation, never Git's "ours" and "theirs", which swap meaning during a rebase:

    | Operation | `--ours` side | `--theirs` side |
    |---|---|---|
    | Merge, squash merge | current branch | the branch being merged |
    | Rebase | the branch being rebased onto, plus commits already replayed | the commit being replayed (its summary) |
    | Cherry-pick | current branch | the commit being picked |
    | Revert | current branch | "before <commit>": the reverted commit's parent, which is the version the revert brings back |
    | Stash | current branch | "your stashed changes" |

  - "Open in editor"
  - "Open in merge tool" (only if `merge.tool` is set)
- **Resolving:** the set of conflicted files comes from the unmerged entries in the index.
  - A text file counts as resolved in the UI once it no longer contains conflict markers (honouring the `conflict-marker-size` attribute). Only lines that start with a marker count. gh-rustop scans in the background and re-scans when the file changes on disk while the window is focused (§5.6).
  - A file that legitimately contains marker lines (test fixtures, docs about Git) can be marked resolved by hand from its context menu.
  - Git still treats such a file as unmerged until it's staged, so **Continue** stages the marker-free files with `git add` before running the operation's continue command.
  - Binary files and files Git doesn't treat as text never count as resolved by scanning. The user must pick a side.
  - Deleted/modified conflicts offer "Keep file" or "Delete file".
- **Continue** is disabled while any unmerged path is unresolved by the rules above. Its tooltip names the files.
- Rebase and cherry-pick open their commit-message editing inside gh-rustop (`GIT_EDITOR`, §8.3), never in a terminal editor.
- **AC:**
  - The "conflict" fixture (200 files) can be resolved and continued.
  - For every row of the recovery table, aborting an operation gh-rustop started returns exactly to the state before it, including untracked files restored by a `-u` stash. The test checks HEAD, refs, the working tree, untracked files and the stash list.
  - "Use the version from <name>" picks the named side during a rebase.

### F6. History editing

All of these work only on commits that aren't merge commits, on the current branch.

- Reword, reorder and squash also need every commit from the edited one up to HEAD to be a non-merge commit. Otherwise they're disabled with a tooltip, because `git rebase -i` would flatten the merge.
- Each action first creates a backup of every ref it will change (§9.3) and offers **Undo** when it finishes (§9.3 says how each one is undone).
- "Undo last commit" is the exception: it has no Undo, because its changes and message are back in the commit box and committing again redoes it.

| Action | How you do it | What runs |
|---|---|---|
| Amend last commit | Toggle in the commit box | `git commit --amend` |
| Undo last commit | Button on the latest commit / after-commit banner | `git reset --soft HEAD~1` (or `git update-ref -d HEAD` if it's the branch's first commit, which has no parent). Then the real index is synced for the commit's paths with `git reset -q -- <paths>` (on an unborn branch this removes them from the index), as in §5.5 step 7, so the changes come back unstaged instead of triggering the "staged elsewhere" notice. The message goes back into the box |
| Reword | Context menu → "Edit message…" | Rebase plan with `reword` (message supplied via `GIT_EDITOR`) |
| Reorder | Drag a commit to a new position, or context menu → "Move up" / "Move down" | Rebase plan, reordered |
| Squash | Drag commit A onto commit B, or multi-select → "Squash…" | Rebase plan using `squash`. gh-rustop shows the combined message to edit, and the editor helper (§8.3) gives Git the edited text |
| Cherry-pick onto another branch | Drag commit(s) onto a branch in the picker, or context menu → "Cherry-pick onto branch…" | Switches to the target branch (asking about uncommitted changes as in F4), runs `git cherry-pick <oids>` there and stays on it. Conflicts go into the F5 flow |
| Reset to here | Context menu | `git reset --mixed`: the commits' changes come back as uncommitted changes. `--soft` would leave them staged, which this app doesn't show, and `--hard` is never offered |
| Revert | Context menu | `git revert --no-edit <oid>` |

- **How rebases run:** gh-rustop writes the rebase plan and runs `GIT_SEQUENCE_EDITOR="'<exe>' sequence-editor '<plan-file>'" git rebase -i --no-update-refs <base>` (quoted as in §8.3), with `--root` instead of `<base>` when the range starts at the branch's first commit. The `sequence-editor` subcommand replaces git's plan with gh-rustop's.
  - `--no-update-refs` overrides any `rebase.updateRefs` setting. Otherwise other branches pointing into the rewritten range would move as well, which history editing on the current branch should never do.
- **Already-pushed commits:** if a rewrite touches commits that are already on the upstream, a warning says a force push will be needed. You can tick "Don't warn for this repo" to skip it.
- **AC:**
  - Every action can be undone with one click while the backup exists and no ref it changed has moved since (§9.3).
  - Undoing an amend brings the amended changes back as uncommitted changes; nothing is lost.
  - Rewriting the current branch never moves another branch, even with `rebase.updateRefs=true`.
  - A reword whose message has a line starting with `#` (such as `#123 fix`) keeps that line.
  - Reword, reorder and squash are disabled when the range up to HEAD contains a merge commit.
  - Conflicts during reorder or squash go into the F5 flow.
  - Signed-commit config (`commit.gpgsign`) is respected, because the real git CLI does the commits.

### F7. Pull requests and checks

- **Which GitHub repo:** if the repo is a fork with a remote for its parent (F1 adds `upstream`), PRs belong to the parent repo. Otherwise they belong to the repo `origin` points at. Repo settings can override this. Below, the **base remote** is the remote for that repo.
- **PR list** for the current repo:
  - open PRs, or the 30 closed and merged ones that changed last; filter by author or text
  - each row shows draft status, review status and an overall CI check summary
  - fetched with **one paged GraphQL query** (100 PRs per page, following the cursor), asking for `isDraft`, `reviewDecision`, and the head commit's `statusCheckRollup`. The REST pulls list has no review or check data, so REST would need about three more calls per PR.
  - updated when the tab opens and every 5 min while it's visible and the window is focused. GraphQL has no ETags, so nothing is fetched while the tab is hidden
- **Check out a PR:**
  - PRs from the same repo track `<base remote>/<head>` with a local branch of the same name.
  - PRs from a fork add the remote `gh-rustop-fork-<owner>`, using the same protocol (HTTPS or SSH) as the base remote. gh-rustop fetches it and creates a local branch `pr/<n>` (the name GitHub.com's links use, §7.1) tracking the fork's head branch, so a maintainer can push back if the fork allows edits (push uses an explicit refspec, F4).
  - If the local branch name already exists and tracks something else, gh-rustop asks for another name, suggesting `pr/<n>-2`.
  - If the fork has been deleted (the API returns no head repo), gh-rustop fetches `refs/pull/<n>/head` from the base remote into `pr/<n>` with no upstream, and doesn't offer push.
  - Fork remotes that no local branch tracks are removed after 30 days unused.
- **Branch header:** shows the PR number and title, plus CI status from the same GraphQL `statusCheckRollup`, which covers check runs and commit statuses together. It refreshes when the branch changes, after a push or fetch, and with the PR list's 5-minute refresh.
  - A popover lists each check with its result and duration, links to its logs, and has **Re-run failed checks**:
    - GitHub Actions runs: `POST /repos/{o}/{r}/actions/runs/{id}/rerun-failed-jobs`. The run ID comes from the check suite's `workflowRun` in the same GraphQL query. This works with v1's OAuth or PAT token when the user has write access.
    - Other check suites: GitHub documents writes to the Checks API as GitHub App only, and v1 doesn't use a GitHub App. gh-rustop tries `POST /repos/{o}/{r}/check-suites/{id}/rerequest` only when the suite is `rerequestable`. On `403` or `404` it hides the button for that provider and links to its details page instead.
- **Review a PR.** The selected PR has three tabs:
  - **Conversation:** the description, comments, reviews and line threads in time order, and a box to comment. Markdown is rendered without loading images, and only HTTPS links can be clicked; other links show as text.
  - **Files:** the changed files with their +/− and comment counts, over the diff from the merge base to the head, read from local Git (fetched first when missing). Threads show under their line and can be replied to and resolved. Clicking or dragging over line numbers opens a comment on them, which is either posted now or added to the review.
  - **Checks:** the check list described above.
  - Comments added to a review are stored on this computer until **Review…** posts them together, as a comment, an approval or a request for changes. GitHub accepts neither of the last two on your own PR.
- **Manage a PR:**
  - **Merge…** offers the methods the repo allows (merge commit, squash, rebase) or says why the PR can't be merged. It sends the head commit that was shown, so GitHub refuses if someone has pushed since. Deleting the remote branch afterwards is optional, keeps a backup ref (§9.3), and isn't offered while another open PR targets that branch.
  - close, reopen, convert to draft, mark as ready
  - edit the title, description, labels and reviewers. If the text changed on GitHub meanwhile, saving is refused.
  - Nothing is sent again by itself when it isn't known whether GitHub received it.
- **Create a PR:**
  - a form with the title, description, base branch and a draft option
  - first publishes the branch if needed, and warns about commits that aren't pushed
  - **Open on GitHub instead** opens `https://github.com/<o>/<r>/compare/<base>...<head>?expand=1` for the base remote's repo in the browser. When the branch is in a fork, `<head>` is `<fork-owner>:<branch>`. Branch names are URL-encoded.
- **AC:**
  - A PR from a fork checks out correctly and a pull afterwards works.
  - In a fork clone with an `upstream` remote, the PR list shows the parent's PRs and checkout works.
  - Check status matches GitHub.com within one refresh.
  - Re-running failed Actions jobs works with a Device Flow token and with a fine-grained PAT.
  - API rate limit hits (`403`/`429`) show a non-blocking notice and back off.
  - A deleted-fork PR checks out read-only from `refs/pull/<n>/head`.
  - Comments added to a review survive a restart, and each is posted once.
  - What was typed stays when GitHub refuses it.

### F8. Integrations

- **Editor:** detects VS Code (stable and Insiders), VSCodium, Zed, Sublime Text, JetBrains Toolbox IDEs, Notepad++ (Windows), Kate and gedit (Ubuntu). A custom command with `%PATH%` substitution is also allowed. It's split into arguments once when saved and run without a shell, and `%PATH%` becomes the file's absolute path as one argument, so a file name can't add flags or shell commands. On Windows, `.cmd` and `.bat` wrappers run through `cmd.exe`, where `%` expansion can't be safely escaped and Rust's `Command` rejects un-escapable arguments (CVE-2024-24576). Detected editors therefore resolve their native `.exe` directly (for example `Code.exe` rather than `bin\code.cmd`), and tests include file names with `&`, `%` and `^`. If a user configures a custom `.cmd` or `.bat` command and launching fails on an un-escapable path, gh-rustop shows a clear error suggesting the editor's `.exe` instead.
- **Terminal:**
  - Windows: Windows Terminal, PowerShell 7, PowerShell, Command Prompt, Git Bash
  - Ubuntu: GNOME Terminal, Ptyxis, Konsole, Alacritty, kitty, WezTerm
  - or a custom command, started in the repo folder
- **File manager:** Windows uses `SHOpenFolderAndSelectItems` (`explorer /select,` mis-parses paths with commas). Ubuntu uses `org.freedesktop.FileManager1.ShowItems` over D-Bus, falling back to the portal's "Open directory", then `xdg-open` on the parent folder.

### F9. Settings

Settings has these sections:

- **Accounts:** sign in and out, shows the signed-in user.
- **Git:** `user.name` and `user.email` (global, and per repo on the repo's settings page), default branch name for new repos, default clone folder, path to Git.
- **Integrations:** editor, terminal.
- **Appearance:** System, Light or Dark; UI density (comfortable or compact).
- **Behaviour:**
  - fetch interval
  - confirmations (discard, force push, remove repo)
  - the default for "Leave changes" vs "Bring changes" when switching
  - how to pull when branches have diverged
- **Diffs:** unified or split by default, hide whitespace, tab width, large-diff threshold.
- **Advanced:**
  - "Handle 'Open in GitHub Desktop' links" toggle (§7), on by default
  - check for updates (§11.3)
  - "Recover discarded changes" (§9.3)
  - log level
  - "Copy diagnostics"
  - "Open logs folder"

### F10. Keyboard and other UI basics

- Everything can be done from the keyboard. Focus is always visible. Every list supports arrow keys, Home/End and type-ahead.
- Command palette (`Ctrl+Shift+P`) lists every action that can run right now.
- Default shortcuts are listed in Appendix A and can be changed in `keymap.toml`.

## 7. "Open in GitHub Desktop" links

### 7.1 URLs gh-rustop accepts

These match Desktop's `app/src/lib/parse-app-url.ts` (MIT), which accepts `openRepo` with `branch`, `pr` and `filepath`. Save real links copied from GitHub.com as test fixtures in M1.

```
x-github-client://openRepo/<https-remote-url>[?branch=<b>][&pr=<n>][&filepath=<p>]
```

**Local paths are CLI-only.** `gh-rustop open <path>` adds and selects a local repo. It can never be reached through the URL scheme: opening a repo can run repo-configured commands (§9.1), so a web page must not be able to choose which local folder gets opened. An `x-github-client://` argument is only ever parsed as a URL, never as a subcommand.

| Action | What gh-rustop does |
|---|---|
| `openRepo`, repo already in the list (matched by normalised remote URL across all remotes) | Bring the window to the front, select the repo, then run the follow-up below |
| `openRepo`, not in the list but found on disk | Look in the default clone folder for a matching remote; if found, offer to add it, then run the follow-up |
| `openRepo`, not on disk | Open the Clone dialog filled in with the URL and default destination. **Never clone without confirmation.** Run the follow-up once the clone finishes |
| `gh-rustop open <path>` (CLI only) | Resolve against the caller's working directory; if the path is a Git repo, add it if needed and select it; otherwise show an error |
| `gh-rustop open <github-url>` (CLI only) | Parse a `github.com` repo, tree, blob or pull URL through the same `openRepo` flow above (as in `Ctrl+Shift+O`, §7.3) |

**Follow-up for `openRepo`.** The `branch`, `pr` and `filepath` values are kept with the pending request through the add or clone step. They're dropped only if the user cancels.

1. **If `pr` is given, it wins.** Run F7's PR checkout and ignore `branch`. For a PR from a fork, GitHub.com sends `branch=pr/<n>`, which isn't a real branch name. Desktop rejects a `pr` link whose `branch` doesn't have the form `pr/<digits>`. gh-rustop is stricter: `branch` must be absent or name the same number (§7.2).
2. **Otherwise, if `branch` is given:** check it out (asking about uncommitted changes as in F4) or fetch it and track `<remote>/<b>` from the remote whose URL matched.
3. **Then, if `filepath` is given:** select the file in Changes if it has changes, otherwise open it in the editor.

### 7.2 Checking incoming URLs

- The remote URL must be `https://github.com/<owner>/<repo>(.git)?`.
  - The owner and repo must match `[A-Za-z0-9._-]+`, and neither may be `.`, `..`, or empty once a trailing `.git` is removed. The repo name becomes the clone folder, so these would escape the clone destination. Windows reserved names (`CON`, `NUL`, `COM1` and so on) and names ending in `.` are rejected too.
  - Credentials or ports in the URL are rejected.
  - Enterprise hosts are rejected until GitHub Enterprise Server is supported.
- `branch` must pass `git check-ref-format refs/heads/<b>` and must not start with `-`. (Not `--branch`, which expands `@{-1}` to a previous branch.)
- `pr` must be a positive integer. If `pr` is present, `branch` must be absent or exactly `pr/<same number>`.
- `filepath` must be relative, normalised, contain no `..` or `.git` parts and stay inside the repo after resolving. Rooted (`\x`), drive-relative (`C:x`) and UNC forms are rejected, because Rust treats some of them as relative on Windows.
- `gh-rustop open` accepts either a `github.com` URL (validated by the rules above) or a local path (resolved against the caller's `cwd`, canonicalised, and required to exist).
- Invalid URLs are logged and shown as a dismissible error ("This link couldn't be opened"). They never trigger any Git operation.

### 7.3 Registering the URL scheme

| | Windows 11 | Ubuntu |
|---|---|---|
| Where it's registered | `HKCU\Software\Classes\x-github-client` with `URL Protocol` = `""`, `DefaultIcon`, and `shell\open\command` = `"<exe>" "%1"` | `gh-rustop.desktop` with `MimeType=x-scheme-handler/x-github-client;` and `Exec=gh-rustop %u`, then `xdg-mime default gh-rustop.desktop x-scheme-handler/x-github-client` |
| Who registers it | The installer (per user) and gh-rustop on start, when the toggle is on and the entry is missing. If the entry points at another app, the notice below asks first | The `.deb` ships the `.desktop` file (postinst refreshes the desktop database). On start, when the toggle is on and no other app is the default, gh-rustop sets the per-user default; otherwise the notice below asks first |
| How the URL arrives | `argv[1]` | `argv[1]` |

**When GitHub Desktop is also installed:**

- Only one app can own the scheme. On start, if the toggle is on and another app owns it, gh-rustop shows a notice once: "GitHub Desktop is currently handling 'Open in Desktop' links. [Use gh-rustop] [Keep GitHub Desktop]". "Keep GitHub Desktop" turns the toggle off.
- gh-rustop never takes the scheme silently, including at install. If Desktop takes it back later (it re-registers itself when it starts), the notice appears again on gh-rustop's next start, with "Don't ask again".
- Turning the toggle off removes gh-rustop's registration. It doesn't restore Desktop's; Desktop re-registers itself when it next starts.
  - Windows: delete the HKCU key, but only if its command still points at gh-rustop.
  - Ubuntu: `xdg-mime` can set a default but can't remove one, so gh-rustop edits `$XDG_CONFIG_HOME/mimeapps.list` (default `~/.config`) section by section. It removes `gh-rustop.desktop` from the scheme's entry in `[Default Applications]` and adds it under `[Removed Associations]`.
  - Ubuntu also needs one more step: the installed `.desktop` file still advertises the scheme. So while the toggle is off, gh-rustop ignores incoming links and shows "Open in Desktop links are turned off", with a button to turn them on.

**Not handled:**

- `x-github-desktop-auth://` (Desktop's sign-in callback) is never registered. gh-rustop signs in a different way (§8.1).
- Open question: on Ubuntu, GitHub.com may not show the "Open with GitHub Desktop" button, because GitHub doesn't ship Desktop for Linux. Check this in M1 (OQ-3). If the button is hidden, use the fallbacks below.

**Fallbacks on both OSes:**

- `gh-rustop open <github-url>` from the command line.
- "Open from URL…" (`Ctrl+Shift+O`), which accepts github.com repo, tree, blob or pull URLs.

### 7.4 Running as a single instance

1. **The first instance** creates an IPC endpoint:
   - Windows: named pipe `\\.\pipe\gh-rustop-<user-SID>-<key>`, where `<key>` is a 64-bit FNV-1a hash of the lowercased data folder (so a `GH_RUSTOP_HOME` profile is its own instance), created with `FILE_FLAG_FIRST_PIPE_INSTANCE` and the security descriptor `O:<SID>D:P(A;;GA;;;<SID>)` (only the current user). The SID in the name only prevents collisions; access comes from that DACL. A forwarding instance connects with identification-level impersonation and checks that the pipe's owner is its own SID before sending anything. The helper pipe is `gh-rustop-helper-<SID>-<32 random hex>` with the same descriptor.
   - Ubuntu: Unix socket `$XDG_RUNTIME_DIR/gh-rustop.sock`, mode `0600`. Whoever holds an `flock` on `$XDG_RUNTIME_DIR/gh-rustop.lock` is the first instance. If `XDG_RUNTIME_DIR` is unset, both files go in `/tmp/gh-rustop-<uid>/`, created with mode `0700` and checked to be owned by the user.
   - (The `interprocess` crate covers both. The Windows security descriptor, and `GetNamedPipeServerProcessId` for step 3, may need `windows-sys` directly; check this in M1.)
2. **A later instance** connects, sends `{argv, cwd, activation_token}` as length-prefixed JSON and exits within 100 ms of the first instance acknowledging it. It must never start a UI. On Ubuntu, if it gets the lock, any socket file left behind is stale: it deletes the file and becomes the first instance. The lock stops two instances starting together from both doing this. If it can neither get the lock nor connect, the first instance is still starting: it retries the connection for up to 2 s, then exits with the error logged.
3. **Bringing the window to the front:**
   - **Windows:** the later instance calls `AllowSetForegroundWindow(<pid of first instance>)` before sending, so the first instance is allowed to come to the front.
   - **Ubuntu (Wayland):** the later instance forwards `XDG_ACTIVATION_TOKEN`, and the first instance uses it with `xdg_activation_v1`.
   - **Ubuntu (X11):** `_NET_ACTIVE_WINDOW`.
   - If the platform refuses (no activation token from the browser or portal, or Windows foreground rules), the window asks for attention instead, with an urgency hint or a taskbar flash.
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
- **Scopes:** `repo`, `read:org` (organisation memberships for the clone list) and `workflow` (needed to push changes to workflow files). Desktop requests `repo`, `user` and `workflow`. gh-rustop doesn't need `user`, which includes write access to the profile.
- **Fine-grained PAT permissions** (listed on the sign-in screen): Contents read/write, Metadata read, Pull requests read/write (read is enough to only view them), Commit statuses read, Checks read, Actions read/write (to re-run jobs), Workflows read/write, and Administration read/write (only to publish new repos).
  - **Limits, also shown on the sign-in screen:**
    - A fine-grained PAT covers one owner (your account or one organisation), so the clone list shows only that owner's repos.
    - GitHub doesn't document fine-grained PATs for every Checks endpoint, and M3 must check whether one can create repos.
    - Device Flow or a classic PAT is recommended for anyone who works across organisations.
- **Organisation access:**
  - Organisations that restrict OAuth App access must approve gh-rustop's OAuth App before their repos appear. Desktop's app is often already approved; gh-rustop's won't be. The clone list says so and links to the request page.
  - Organisations with SAML SSO answer API calls with `403` and an `X-GitHub-SSO` header. gh-rustop shows "Authorise for <org>" with the URL from that header, instead of a generic error.
- **Account model:** one account in v1, but stored as `Vec<Account>` with an `endpoint` field so GitHub Enterprise Server and multiple accounts can be added later without a migration.

### 8.2 Storing the token

- Use the `keyring` crate:
  - Windows: Credential Manager
  - Ubuntu: Secret Service via D-Bus (zbus)
- If no Secret Service is available, the token is kept in memory for the session only and a banner explains why. It is never written to disk in plain text.
- Tokens never appear in logs, diagnostics, crash reports or error messages.
  - One redaction filter applies to everything gh-rustop writes or shows: log lines, Git output in error dialogs, "Copy diagnostics" and crash reports.
  - It covers `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`, `Authorization` headers and URL user-info.
  - What passes through askpass and the credential helper is never logged, because typed passwords have no prefix to recognise.

### 8.3 Credentials for Git operations

`gh-rustop` doubles as a small helper program for Git, through hidden subcommands that never start the UI:

| Subcommand | Set by | Does |
|---|---|---|
| `gh-rustop credential <get/store/erase>` | `-c credential.https://github.com.helper=` (clears the list) then `-c credential.https://github.com.helper="!'<exe>' credential"` on network calls, **only while signed in**. Signed out, nothing is added, so the user's own helpers still handle github.com | Supplies the signed-in account's token for github.com. Any other host falls through to the user's own helpers (for example Git Credential Manager) |
| askpass mode: `<exe> <prompt>` with `GH_RUSTOP_ASKPASS=1` | `GIT_ASKPASS`, `SSH_ASKPASS` = the absolute path of the executable | Sends the prompt to the running UI over IPC and returns what the user typed. Used for SSH key passphrases, unknown SSH host keys and non-GitHub HTTPS logins |
| `gh-rustop sequence-editor <plan> <todo>` | `GIT_SEQUENCE_EDITOR="'<exe>' sequence-editor '<plan>'"`; Git appends its todo file's path | Overwrites Git's todo file with gh-rustop's plan (F6) |
| `gh-rustop editor <file>` | `GIT_EDITOR="'<exe>' editor"` | Gets a commit message from the UI over IPC (F5, F6) and writes it over Git's file. When gh-rustop already knows the message (an F6 reword/squash the user edited, or a replayed commit's own message read with gix), it supplies that text directly so `#` lines are preserved; otherwise (for example, an externally started interactive rebase `squash`), it pre-fills the in-app editor from `<file>` with Git's comment lines stripped (using `core.commentChar`/`core.commentString`). Commands that use the editor run with `-c commit.cleanup=whitespace`, so lines starting with `#` (such as `#123 fix`) in the submitted message are kept |

- **Why askpass has no subcommand:** Git and OpenSSH run `GIT_ASKPASS` and `SSH_ASKPASS` directly as one program path, with the prompt as the only argument. A value like `gh-rustop askpass` would be read as a file name containing a space. `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` and credential helpers starting with `!` go through a shell, so they can carry a subcommand.
- **Quoting:** that shell is POSIX `sh`, including Git for Windows' bundled one. Quote `<exe>` and `<plan>` for it: wrap each in `'…'` and write any `'` inside as `'\''`. Windows paths can contain spaces and apostrophes (`C:\Users\O'Brien\…`). On Windows, also write them with forward slashes.
- **Startup order in `main`:**
  1. A helper subcommand in `argv[1]` (`credential`, `sequence-editor`, `editor`) always wins.
  2. Askpass mode applies only when `GH_RUSTOP_ASKPASS=1` is set and there is exactly one argument that isn't a subcommand, because hooks and editors that Git starts inherit that variable.
  3. Anything else is a normal start: `open <path-or-url>`, an `x-github-client://` URL, or no arguments. It is forwarded to a running instance (§7.4) or starts the UI.
  - No helper mode ever starts the UI or uses the single-instance socket. Helpers use their own endpoint, described next.
- **Helper endpoint and token:** helpers talk to the main instance over a separate helper endpoint, using a random token passed in an environment variable.
  - Each Git operation gets its own token, valid until that Git process exits.
  - A token only allows the helpers its operation needs: the credential helper only for network operations, the editors only for commands that edit messages or plans.
  - Hooks and filters that Git starts inherit the token too, so it limits which operations can reach the helpers, not which processes can.
  - A token can't be single-use, because one operation can call a helper several times (askpass for a username and then a password, or the editor once per `reword` in a rebase).
- **If authentication fails** on push or fetch: show "Sign in again" for github.com, or show the Git output for other hosts.

## 9. Safety and security

### 9.1 Running Git safely

- The URL rules (§7.2) and argument rules (§5.4) apply everywhere.
- gh-rustop never runs `git clone` or `git submodule update` without the user confirming.
- **"Dubious ownership" errors** (common on Ubuntu with repos on shared drives) show the path and an **"Trust this folder"** button. That runs `git config --global --add safe.directory <path>` after the user confirms.
- Opening a repo runs no repo-defined code apart from what Git itself runs on `status` (for example a configured `core.fsmonitor`). This matches the Git CLI and is documented in the help. Because of this, a repo is only ever added by an explicit action in the app or on the command line, never by a link alone (§7.1). Those actions are the folder picker, drag and drop, the folder scan, clone, `gh-rustop open`, or a confirmed `openRepo` prompt.

### 9.2 Network

- All HTTPS uses `reqwest` with `rustls` and the platform's certificate store (`rustls-platform-verifier`), so corporate root certificates work.
- gh-rustop's own HTTP client contacts only `github.com`, `api.github.com` (including the release check, §11.3) and `avatars.githubusercontent.com`. Git itself contacts whatever remotes each repo uses.

### 9.3 Backups before destructive operations

- **Before discarding changes:** save the files' current contents to `<data>/discarded/<repo-id>/<id>/`. Keep them for 14 days and expose them in Settings › Advanced › "Recover discarded changes".
  - If one discard would back up more than 100 MB, gh-rustop says so and asks before discarding without a backup.
- **Before history rewrites:** record **every ref the operation will change**, not only HEAD. This covers F6 actions, every rebase (F5), resets, cherry-picks onto another branch, branch deletes, stash drops, and Undo itself.
  - Examples: the current branch, the target branch of a drag cherry-pick, a deleted branch, or a dropped stash.
  - For a dropped stash, the backup points at the stash commit, and Restore puts it back with `git stash store`.
  - For each ref, create `refs/gh-rustop/backup/<id>/<refname>` pointing at its old OID. Save a backup record in the database with each ref's old OID and, once the operation finishes, its new OID. Either can be empty: a ref that didn't exist before, or one the operation deleted.
  - `<id>` is a UTC time with no colons plus a random suffix, for example `20261203T163006Z-3f9a`. Colons aren't allowed in ref names, and the suffix keeps two backups in the same second apart.
- **Before a force push:** back up the remote-tracking ref it overwrites in the same way, so the old remote commits stay reachable. A force push has **no Undo**: moving the local ref back wouldn't change GitHub, and the next fetch would overwrite it. "Restore" on this backup creates a local branch at the old commit. Putting it back on GitHub is a new force push the user confirms.
- **Undo** is offered only while every ref in the record still has its recorded new OID. If any has moved (a new commit, a pull, another tool), Undo is disabled and its tooltip says which ref changed. Undo makes its own backup first, so it can itself be reversed from the backups list. It puts each ref back to its old OID in the way that fits the action:
  - **Amend:** `git reset --soft <old>`, then the real index is synced for the amended paths as in §5.5 step 7. The changes that were amended in come back as uncommitted changes. (`--keep` would put the working tree back to the old commit and lose them.)
  - **Reset to here:** `git reset --mixed <old>`.
  - **Other rewrites of the checked-out branch** (reword, reorder, squash, rebase, cherry-pick, revert): `git reset --keep <old>`, which refuses rather than overwrite uncommitted changes. For a drag cherry-pick onto another branch (F6), Undo resets the target branch and stays on it (the original branch's ref was never moved).
  - **Branches not checked out in any worktree:** one `git update-ref --stdin` transaction that checks each ref's expected new OID, so either every ref moves back or none does.
- Backups are listed in the History tab menu with "Restore", which works like Undo but asks for confirmation first, and makes a new backup when a ref has moved since.
  - They're pruned after 30 days or once there are more than 50 per repo.
  - They're never pushed: they live outside `refs/heads` and `refs/tags`, so normal pushes ignore them.
  - Tools that list every ref (`git log --all`, `gitk --all`) do show them. gh-rustop leaves them out of its own branch and tag labels.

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
  - Registers an uninstall entry. Uninstalling removes the scheme registration if it still points at gh-rustop.
- **Executable type:** built for the Windows GUI subsystem, so no console window appears when it's started from the Start menu or a link.
  - `gh-rustop open` run from a terminal attaches to that terminal (`AttachConsole(ATTACH_PARENT_PROCESS)`) to print messages.
  - The helper modes (§8.3) use the pipes Git gives them, which works in the GUI subsystem.
- **Code signing:** Authenticode via Azure Trusted Signing, about $10 a month (decide in OQ-2). Without signing, SmartScreen will warn users on first runs.
- **Git:** not bundled in v1. The first-run screen detects Git for Windows. If it's missing, the screen offers `winget install --id Git.Git -e` (run after the user confirms; it installs machine-wide, so Windows asks for admin rights) or a download link, then checks again (§5.4 re-reads `PATH` from the registry).
- **Later:** publish to winget after v1.

### 11.2 Ubuntu

- **Package:** a `.deb` built with `cargo-deb`.
  - Depends on: `git (>= 1:2.43)`, `libvulkan1`, `mesa-vulkan-drivers`, `libxkbcommon0`, `libwayland-client0`, `libxkbcommon-x11-0`, `libx11-xcb1`, `libfontconfig1`. Confirm the full list with `ldd` in M8.
  - Installs `/usr/bin/gh-rustop`, the `.desktop` file, icons in the hicolor theme, and an AppStream metainfo file.
- **Distribution: a signed apt repository** (built with `aptly` or `reprepro`, hosted on GitHub Pages). It's part of v1 because it's the most natural way to install and update on Ubuntu: users add the repo once and get updates through `apt upgrade` and the Software Updater, so the self-updater isn't needed on Ubuntu.
  - The install instructions add `/etc/apt/sources.list.d/gh-rustop.sources` in deb822 format (`Types: deb`, `URIs: …`, `Signed-By: /usr/share/keyrings/gh-rustop.gpg`). The repo signing key lives only in a GitHub Actions secret.
  - Each release's `.deb` is also attached to GitHub Releases for manual installs.
- **Optional AppImage** for other distros. It won't be tested.

### 11.3 Updates

- On start, and every 24 hours, check `GET /repos/<owner>/gh-rustop/releases/latest` with an ETag, at most once a day. Settings can turn this off.
- If a newer version exists, show a quiet "Update available" item that opens the release page. Automatic self-update is post-v1.
- **Ubuntu:** if gh-rustop was installed from the apt repo, it doesn't check; apt handles updates. (It detects this by checking for `/etc/apt/sources.list.d/gh-rustop.sources`.)

### 11.4 Builds

- GitHub Actions on `windows-2025` and `ubuntu-24.04` runs `fmt`, `clippy -D warnings`, tests and packaging.
- Every commit on `main` is packaged alongside its checks, with a checksum for each file. A tag publishes those packages once that run has passed. If there's no passing run for the tagged commit, the tag builds and tests it first.
- Release profile: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"` (set per profile; there is one binary), `strip = "debuginfo"`.
  - On Ubuntu, `strip = "debuginfo"` keeps the symbol table, so crash-report backtraces (§10) show function names instead of bare addresses. `strip = true` would remove it.
  - On Windows (MSVC), function names come from the `.pdb` file. CI keeps it for each release so crash reports can be symbolicated.

## 12. Testing

| Layer | What | Where |
|---|---|---|
| Unit tests | Parsers (porcelain v2, unified diff, rebase plan, progress lines, stderr error patterns), URL parsing and checks (§7.2), patch generation for partial commits | `crates/*/src`, plus property tests with `proptest` for the patch builder (apply(build(selection)) == expected) |
| Git integration tests | Each git operation against temp repos built by fixture scripts: CRLF and `autocrlf`, files with no final newline, renames, mode-only changes, symlinks, unborn branches (including undoing the first commit), detached HEAD, linked worktrees, hooks that stage extra files during commit, conflicts of every kind (including squash merge and stash pop), hooks that fail (the real index must be unchanged afterwards), pathspec characters in file names (`[` on both OSes; `*`, `?` and `:` on Ubuntu only, since Windows forbids them), Windows reserved names and case-only renames, signed commits (where a key is available), undo after amend, aborting a conflicted `-u` stash, reword messages with lines starting `#`, history edits over a range containing a merge, forks with an `upstream` remote, Unicode and long paths (Windows) | `crates/git/tests`, run on both OSes in CI |
| State tests | Action → state transitions with a fake git backend (operation queue, cancellation, stash markers, URL dispatch decisions) | `crates/state/tests`, no window needed |
| UI smoke tests | Launch, open a fixture repo, drive key flows through the toolkit's test context where it exists | Best effort; the manual checklist covers the rest |
| Performance | `cargo xtask bench` (§3.2). CI does not run the bench: hosted runners' timings are too noisy, and allocation counts change with the runner's environment. Full runs on the reference machines at the end of each milestone gate the timing targets | `crates/bench` |
| Manual | Release checklist in `docs/release-checklist.md`: the URL scheme in every browser listed in §7.4, Wayland and X11, the Ubuntu GPU matrix (§4), IBus input, mixed-DPI and fractional scaling, a fresh install from the apt repo, a system without Git | Before each release |

## 13. Milestones

Estimates are in **focused weeks** for one developer. Multiply by your own ratio if you work part-time. Each milestone ends with a perf run and a tagged pre-release.

| # | Milestone | Main deliverables | Exit criteria | Est. |
|---|---|---|---|---|
| M0 | Spike and baseline | Desktop baseline on both OSes; gpui prototype of the history list and the 20k-line diff, run on the Ubuntu GPU matrix and Windows; allocator comparison; gix checks (SHA-256, reftable, streaming topological walk) | gpui confirmed in `docs/adr/0001-ui-toolkit.md` (or switch to iced, with the blocker written down); prototype meets the M0 workloads (§3.2) | 2 |
| M1 | Skeleton | Workspace, window with custom title bar, theme, saved settings and DB, `GitRunner`, Git detection and setup screen, repo list and add-local (portal folder picker), single instance, URL scheme registration, URL parsing and checks (§7.2), `openRepo` for repos already in the list, `gh-rustop open <path>` | Clicking a real `openRepo` link copied from GitHub.com selects that repo, in every browser in §7.4 on both OSes. If GitHub.com hides the button on Ubuntu (OQ-3), the link is clicked from a local test page instead. All saved GitHub.com links, including a fork PR link, parse to the expected action | 3 |
| M2 | Read-only viewer | Status, changes list, diff viewer (unified/split, syntax colours, word diff, large-diff limits, images), history list, search and commit detail, branch list, refresh model | Every target gated from M2 is met (§3.1) | 5 |
| M3 | Committing and sync | Line selection, partial commits, amend, undo, discard (with backup), ignore, co-author picker, protected-branch warning; backup refs and Undo for amend (§9.3); Device Flow sign-in and keyring; credential/askpass helpers; fetch, pull, push with progress; clone; create and publish a repo; `openRepo` follow-ups (file, clone and add) | A full daily loop on a real GitHub repo, on both OSes; P11 met | 6 |
| M4 | Branch workflows | Create, rename, delete, switch with leave/bring; stash list; merge and squash merge with preview; publish branch; compare view; `openRepo` branch follow-up; editor, terminal and file-manager integrations | F4 and F8 ACs pass, except stash conflicts (checked in M5) | 3 |
| M5 | Conflicts and rebase | State detection, conflict banner and list, ours/theirs, marker scan, continue/abort/skip, rebase onto, cherry-pick, in-app editor helper | F5 ACs pass, including the 200-file fixture, and F4's stash-conflict AC | 4 |
| M6 | History editing | Reword, reorder, squash (drag and multi-select), drag cherry-pick, reset, revert, Undo for every action, warning for pushed commits | F6 ACs pass | 4 |
| M7 | PRs and checks | PR list, fork checkout, check status and re-run (Actions jobs, plus other suites where GitHub allows it), create-PR handoff, rate-limit handling, PR checkout from `openRepo?pr=` | F7 ACs pass | 3 |
| M8 | Polish and v1.0 | Windows installer and signing, signed apt repo, update check, first-run setup, command palette, keymap file, error message pass, docs, full perf pass, manual checklist | Every P target and AC is green on both reference machines | 4 |
| | | | **Total** | **≈ 34** |

M2 is placed early on purpose. If the performance targets can't be met there, stop and rethink before building features on top.

## 14. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| gpui API churn (pre-1.0) | Upgrades break the UI | Pin versions; upgrade once per milestone; keep `state` free of UI code; iced is the documented fallback |
| GPU or driver problems on Ubuntu (NVIDIA proprietary on Wayland, old Intel iGPUs, VMs without Vulkan) | The app doesn't start or draws wrongly | Test the full Ubuntu GPU matrix (§4) in M0; `.deb` depends on `mesa-vulkan-drivers` so `lavapipe` is always available; show a clear error naming the missing piece; record GPU info in diagnostics. If gpui can't be made to work here, switch to iced (§5.2) |
| GPU problems on Windows (old drivers, RDP) | Same | Test over RDP in M0; same error handling |
| Memory target missed because of GPU and font memory | Misses P3 | Measure in M0 with an empty window first to learn the toolkit's own floor; adjust targets with evidence, not hope |
| Edge cases in the partial-commit patch builder | Wrong lines get committed, which is a correctness bug | Property tests plus a fixture corpus; after staging into the temporary index, check that `git diff --cached` matches the expected selection before committing, and abort if it doesn't (§5.5) |
| Clash over the URL scheme with GitHub Desktop | Links open the wrong app | Explicit toggle and notice (§7.3); never take the scheme silently |
| Code-signing cost or friction (Windows) | SmartScreen warnings put off users | Decide in OQ-2; Azure Trusted Signing is the cheapest real option |
| Doing everything alone, with a scope of ~34 weeks | Burnout, project stalls | Milestones each produce something usable. Cut order if needed: F7 re-run checks → F6 drag-and-drop (keep menu actions) → image diffs → split diff |
| GitHub API rate limits (REST: 5,000 requests per hour per user; GraphQL: a separate 5,000-point budget) | PR and check data goes stale | ETags on REST calls (304 responses don't count against the limit), one GraphQL query for the PR list, refresh only what's visible, back off |

## 15. Open questions

| ID | Question | Needed by |
|---|---|---|
| OQ-2 | Pay for Windows code signing (Azure Trusted Signing, about $10/month)? | M8 |
| OQ-3 | Does GitHub.com show "Open with GitHub Desktop" to Ubuntu browsers? If not, is a tiny browser extension or userscript that rewrites the button worth doing post-v1? | M1 (to check) |
| OQ-4 | Bundle MinGit on Windows (+~35 MB, matches Desktop) or keep requiring Git for Windows? | M8 |
| OQ-5 | Windows arm64 build in v1.x? | After v1 |
| OQ-6 | Licence for gh-rustop itself (MIT to match Desktop is the simplest choice) | M1 |

**Resolved:**

- *OQ-1, name:* gh-rustop (2026-12-03).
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
| Pick lines in the Changes diff | `→` from the file list, then `↑`/`↓` (changed line), `Space` (line), `Enter` (hunk); `←`/`Esc` back |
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
