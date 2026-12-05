# AGENTS.md

Behavioral rules for coding agents working in `gh-rustop`. For architecture, feature specs, benchmarks, and GUI testing details, read `SPEC.md`, `bench/README.md`, and `docs/computer-use-testing.md`.

## Behavior
- Asking me a question is better than making an incorrect assumption
- Critical peices of code must be reviewed before merging
- When addressing a code review you should push back on points you don't agree with from the reviewer model and you should not patch a point if doing so has a regression risk that outweighs the impact of the bug or if 
fixing the bug is not worth the additional lines of code.
- Do not chase minor issues when reviewing or addressing reviews unless they cause real issues
- When making changes always keep the version number for the project up to date.

## Verification & Workflow
- Run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` before finishing. While iterating, prefer fast targeted crate tests (e.g. `cargo test -p gh-rustop-git`).
- If you edit code gated by `#[cfg(feature = "bench")]`, also run `cargo clippy -p gh-rustop --all-targets --features bench -- -D warnings`.
- CI gates on both `ubuntu-24.04` (primary) and `windows-2025`. Whenever you touch OS-specific code (`crates/platform`, `crates/app`, `crates/bench`), check both `#[cfg(unix)]` and `#[cfg(windows)]` paths to avoid dead-code or platform breaks.
- Never test against real user repos or this checkout. Isolate manual runs with `GH_RUSTOP_HOME=<abs-tempdir>`, `GH_RUSTOP_NO_OS_INTEGRATION=1`, and (on Linux) a `0700` `GH_RUSTOP_RUNTIME_DIR`. Isolate unit/integration tests with `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL`, and local bare remotes (use `Fixture` in `crates/git/tests/common/mod.rs`).
- Never report performance numbers from debug builds. Do not overwrite tracked `bench/results/*.json` or `bench/README.md` unless explicitly asked to record a baseline.

## Architecture Boundaries
- Never depend on `gpui` or `gpui-component` in any crate below `crates/ui`. Keep all non-UI crates headless-testable.
- Keep `crates/ui` strictly unidirectional: read `Arc<AppState>` snapshots and dispatch `Action`s to `Controller`. Never invoke Git, SQLite, or HTTP from `crates/ui`.
- Never block the UI thread with file I/O, child processes, SQLite, or network calls (debug builds panic via `assert_not_ui_thread`).
- Do not bump pinned `gpui` / `gpui-component` versions in `Cargo.toml` unless explicitly asked.
- Never edit applied SQLite migrations; add new numbered migrations under `crates/store/migrations/`.
- Keep large state collections `Arc`-shared, keep perf telemetry behind `--features bench`, and never recursively watch working trees.

## Git, Concurrency & Data Safety
- Route every `git` CLI call through `GitRunner` (`crates/git/src/runner.rs`). Always pass `--` before paths, reject/escape user values starting with `-`, and prefix pathspecs with `:(literal)` (never set `--literal-pathspecs` or `GIT_LITERAL_PATHSPECS`, which break hooks; note `git diff --no-index` takes plain paths, not pathspecs).
- Never assume `.git` is a directory (worktrees and submodules use a file); always distinguish `git_dir` from `common_dir` via `RepoPaths`.
- Route all mutating Git work through the per-repo FIFO `WriteQueue` keyed by `common_dir`.
- Scope every async completion, confirmation prompt, and follow-up write to its originating `RepoId` (and expected `HEAD`/OID). Never assume `selected_repo` stayed the same while a job or dialog was open.
- Preserve data-safety invariants (`SPEC.md §5.5, §9.3`):
  - Build commits in a temporary index; never mutate the real index before a commit succeeds.
  - Back up affected files/refs before any destructive operation (discard, history rewrite, rebase, reset, branch delete, stash drop, force push, Undo).
  - Always pass `--no-update-refs` on rebases and use explicit full refspecs with `--force-with-lease=<remote-ref>:<expected-oid>` on force pushes.
- Keep helper startup precedence intact (`crates/app/src/main.rs`): `credential`, `sequence-editor`, `editor`, and askpass modes must never start the UI or touch the single-instance socket.

## Security & Branding
- Never log tokens, credentials, or askpass/credential-helper payloads; route logs, Git error output, diagnostics, and crash reports through `crates/platform/src/redact.rs`.
- Never allow local paths, auto-cloning, or unvalidated refs/paths through `x-github-client://` links (`open <path>` is CLI-only), and never silently claim the URL scheme.
- Spawn external editors and terminals directly without a shell; on Windows resolve native `.exe` binaries rather than `.cmd`/`.bat` wrappers.
- Never name the app "GitHub Desktop" or use GitHub's logos; preserve MIT attribution in `THIRD_PARTY_LICENSES` for any logic ported from GitHub Desktop.

## Subagents/Models
- Gemini 4 Neon and Opus 5.5 are allowed to make decisions and architectural choices
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can write code, but Opus 5.5 and Gemini 4 Neon should be considered more capable and used for more complex implementations
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can all review code. Any significant findings should have at least 2 models agree about it
