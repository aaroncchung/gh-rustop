# Unit briefs

SPEC line ranges are for `sed -n 'A,Bp' SPEC.md`.

## Wave 1 (high risk)

### A — Running Git (process boundary)
- Files: `crates/git/src/{runner,errors,progress,repo,guard,lib}.rs`, `crates/app/src/helpers.rs`
- SPEC: §5.3 (192-201), §5.4 (202-249), §8.3 (679-703), §9.1 (706-712)
- Focus: every `GitRunner` rule in §5.4 — finding Git (Windows registry PATH re-read,
  fallback paths), environment (locale vars, `LC_ALL` removed, ASKPASS/SSH_ASKPASS,
  `GIT_TERMINAL_PROMPT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`), `core.quotepath=false`,
  `CREATE_NO_WINDOW`, `--` before paths, `:(literal)` on pathspecs, values starting with
  `-`, `--pathspec-from-file` for long lists, per-call success exit codes, stdin handling,
  deadlocks reading stdout/stderr, cancellation/kill of child processes, timeouts,
  progress-line parsing, and stderr → typed error matching (wrong match = misleading
  error). `helpers.rs` is the askpass / editor helper mode the app runs as when Git calls
  back into it: check what it trusts from its environment and arguments.

### B — Commit flow (data-loss risk)
- Files: `crates/git/src/{commit,patch,diff,status}.rs`, `crates/state/src/changes.rs`,
  `crates/git/tests/commit.rs`
- SPEC: §5.4 diff/status rows (202-249), §5.5 (250-274), F2 (355-393), §12 (785-795)
- Focus: the temporary-index commit, steps 1-8 of §5.5, in order: HEAD recorded, seeding
  (`read-tree` / `--empty` on unborn), adding fully selected files incl. deletions and
  both sides of renames, building partial-file patches from selected lines
  (`--unidiff-zero`), the cached-diff verification, the HEAD-moved check, the parent check
  after commit (normal and amend, unborn), syncing the real index for paths taken from the
  new commit (`--no-renames`), the persisted pending sync and its retry conditions, and
  cleanup of temp index files. Patch builder edge cases: no final newline, CRLF, mode-only
  changes, binary, renames, adjacent/overlapping hunks, selecting only deletions or only
  additions, lines at file start/end, empty files, symlinks. Diff and porcelain-v2 parser
  edge cases: paths with spaces/newlines/non-UTF-8, `-z` parsing, rename/copy records,
  unmerged entries, submodules, `\ No newline at end of file`.

### C1 — History rewrites and Undo (data-loss risk)
- Files: `crates/git/src/{backup,rebase,refs,history}.rs`, `crates/state/src/history.rs`
- SPEC: §5.7 history (293-314), F3 (394-403), F6 (469-499), §9.3 (718-737)
- Focus: a backup ref for **every** ref an operation changes (incl. cherry-pick onto
  another branch, branch delete, stash drop, Undo itself); backup id format and ref-name
  validity; the DB record of old/new OIDs; Undo only when every ref still has its recorded
  new OID; the right reset mode per action (`--soft` + index sync for amend, `--mixed` for
  reset-to-here, `--keep` for other rewrites); `update-ref --stdin` with expected OIDs for
  refs not checked out (incl. refs checked out in *another* worktree); restoring stashes
  via `git stash store`; pruning (30 days / 50 per repo); hiding backup refs from labels.
  Rebase todo generation for reword/squash/reorder (merges in range, `#` lines in
  messages), sequence-editor handoff. History walk paging, topo vs date order, rebuilding
  evicted pages from stored ids, search.

### E1 — Untrusted input: links, IPC, launching (security)
- Files: `crates/platform/src/{url,scheme,ipc,launch,dirs}.rs`, `crates/state/src/links.rs`,
  `crates/app/src/main.rs`
- SPEC: §7 (567-647), §9.1 (706-712), §11.1-11.2 (747-770)
- Focus: `x-github-client://` and `gh-rustop open <path-or-url>` parsing and validation
  (§7.2): host/owner/repo charset, percent-decoding tricks, path traversal, `..`, option
  injection (`-` prefixes) into Git, `file://`/`ext::`/`ssh://-o...` transports, local
  paths given as URLs. A link must never clone or add a repo without the user confirming.
  Single-instance IPC (§7.4): socket/pipe location and permissions, who can connect,
  message framing and size limits, what a forged message can trigger. URL-scheme
  registration (`.desktop` file, Windows registry): quoting of the exe path and `%u`/`%1`,
  never taking over the scheme without asking. Launching editors/terminals/file manager:
  shell injection via repo paths or user-configured commands, Windows `cmd` quoting.
  `dirs.rs`: `GH_RUSTOP_HOME` and path handling.

## Wave 2 (medium/low risk)

### C2 — Branches, sync, conflicts
- Files: `crates/git/src/{ops,conflict}.rs`, `crates/state/src/{branches,sync,conflicts}.rs`,
  `crates/git/tests/ops.rs`
- SPEC: F4 (404-425), F5 (426-468), §5.6 background fetch (275-292), §9.3 force push (718-737)

### D — Controller, concurrency, storage
- Files: `crates/state/src/{controller,action,model,repos,watch,lib}.rs`,
  `crates/store/src/*`, `crates/state/tests/controller.rs`
- SPEC: §5.1 (134-162), §5.3 (192-201), §5.6 (275-292), §5.8 (315-332), F1 (337-354)

### E2 — GitHub, auth, secrets
- Files: `crates/github/src/lib.rs`, `crates/state/src/{github,templates}.rs`,
  `crates/platform/src/{keychain,redact,logbuf}.rs`, `crates/app/src/{logging,crash}.rs`
- SPEC: F7 (500-529), §8 (648-703), §9.2 (713-717), §10 (738-744)

### F — UI
- Files: `crates/ui/src/*`
- SPEC: §5.2-5.3 (164-201), §5.7 (293-314), F9-F10 (539-566), Appendix A (846-862)

### G — Build, CI, packaging, bench
- Files: `.github/workflows/ci.yml`, `packaging/**`, `crates/bench/**`, `xtask/**`,
  `vendor/xattr` (diff against upstream xattr 0.2.3 in `~/.cargo/registry` if present),
  root `Cargo.toml`, `.cargo/config.toml`, `docs/release-checklist.md`
- SPEC: §3.2 (72-92), §11 (745-784)

## Phase 2 — Cross-crate invariants (X)
Not a file unit. Trace these through the whole workspace with grep:
1. Every repo-changing Action goes through the per-repo write queue keyed by the
   **common dir** (§5.3), including actions started from links, dialogs and retries.
2. Every destructive operation listed in §9.3 makes its backup **before** it runs.
3. Every Git process is spawned through `GitRunner` (grep for `Command::new`,
   `tokio::process`, `std::process` outside `crates/git/src/runner.rs`).
4. Untrusted strings — URL/IPC input, branch/ref names from remotes, PR head refs and
   fork URLs from the GitHub API, `settings.toml`, `keymap.toml`, repo config — never reach
   Git arguments, file paths or launched processes without the §5.4/§7.2 checks.
5. The UI thread never blocks on file I/O, processes or network (§5.3).
6. The GitHub token never appears in logs, crash reports, error banners, process
   arguments or child-process environments where it isn't needed (§8, §10).
7. `state` and below never depend on the UI toolkit (§5.1).
