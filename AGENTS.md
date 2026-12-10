# AGENTS.md

`cargo test --workspace` runs `xtask/tests/invariants.rs`, which enforces the layering, Git-safety and migration rules; CI adds fmt, clippy on Ubuntu and Windows, and a version-bump check. Their failure messages say what to do. This file covers only what they can't check.

## Workflow
- Before finishing, run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`, and bump `[workspace.package].version` (`cargo xtask check-version` verifies it). While iterating, use `cargo test -p <crate>`.
- When you touch `#[cfg(unix)]` or `#[cfg(windows)]` code, keep both arms compiling and used, even if you can only build one.
- Manual runs never touch real repos or this checkout. Set `GH_RUSTOP_HOME=<abs-tempdir>`, `GH_RUSTOP_NO_OS_INTEGRATION=1` and, on Linux, a `0700` `GH_RUSTOP_RUNTIME_DIR`. Tests use isolated Git config and local bare remotes (`Fixture` in `crates/git/tests/common/mod.rs`).
- Don't overwrite `bench/results/*.json` or `bench/README.md` unless asked to record a baseline.

## Invariants
- Mutating Git work goes through the per-repo FIFO `WriteQueue` keyed by `common_dir`. Pass `--` before paths, and run user values through `reject_option_like` and `literal_pathspec`.
- Scope every async completion, prompt and follow-up write to its originating `RepoId` (and expected HEAD/OID). `selected_repo` may have changed while a job or dialog was open.
- Back up affected files and refs before any destructive operation: discard, history rewrite, rebase, reset, branch delete, stash drop, force push, Undo. Build commits in a temporary index.
- The `credential`, `sequence-editor`, `editor` and askpass modes never start the UI or touch the single-instance socket.
- Never log tokens or credential/askpass payloads. Route logs, Git errors and crash reports through `crates/platform/src/redact.rs`.
- `x-github-client://` links never accept local paths, never auto-clone, and never pass unvalidated refs or paths.
- Never call the app "GitHub Desktop" or use GitHub's logos.

## Process
- Asking me a question is better than making an incorrect assumption.
- Critical code must be reviewed before merging.
- When addressing a review, push back on points you disagree with. Skip a fix if its regression risk outweighs the bug, or if the bug isn't worth the extra lines. Don't chase minor issues.

## Subagents/Models
- Gemini 4 Neon and Opus 5.5 are allowed to make decisions and architectural choices
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can write code, but Opus 5.5 and Gemini 4 Neon should be considered more capable and used for more complex implementations
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can all review code. Any significant findings should have at least 2 models agree about it
