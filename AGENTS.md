# AGENTS.md

Before finishing, run `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`, and bump `[workspace.package].version` (`cargo xtask check-version` verifies it).

## Safety
- Manual runs never touch real repos or this checkout: set `GH_RUSTOP_HOME=<abs-tempdir>` and `GH_RUSTOP_NO_OS_INTEGRATION=1`.
- Never log tokens or credential/askpass payloads; route logs and Git errors through `crates/platform/src/redact.rs`.
- Back up affected files and refs before any destructive operation (discard, rewrite, rebase, reset, branch delete, stash drop, force push, Undo).

## Process
- Asking me a question is better than making an incorrect assumption.
- Critical code must be reviewed before merging.
- When addressing a review, push back on points you disagree with. Skip a fix if its regression risk outweighs the bug, or if the bug isn't worth the extra lines. Don't chase minor issues.

## Subagents/Models
- Gemini 4 Neon and Opus 5.5 are allowed to make decisions and architectural choices
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can write code, but Opus 5.5 and Gemini 4 Neon should be considered more capable and used for more complex implementations
- GPT 6.2 Sol, Gemini 4 Neon, and Opus 5.5 can all review code. Any significant findings should have at least 2 models agree about it
