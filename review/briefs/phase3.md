# Phase 3 brief — verify, deduplicate, prove

You are the final reviewer. Twelve reviewers (Gemini 4 Neon, GPT-6.2 Sol, Claude Opus 5.5)
produced 167 raw findings in `review/findings/*.md` against commit 713dde5. Many are
duplicates across models. Sol's precision is known to be low; Neon sometimes overstates.
Your job is to turn this into a trustworthy, ranked list. **Do not fix any bug.**

Repo: `/home/aaronmsi/Documents/GitHub/gh-rustop`, branch `review/full-codebase`.
Read `review/README.md`, `review/briefs/common.md` (rules), and `review/phase0/SUMMARY.md`.

## Steps

1. **Deduplicate.** Group findings that describe the same root cause (e.g. B2-2 = X-1;
   X-2 = E1b-2 = E1-9b; B2-4 = B-5 ⊂ D-1; E1-1 = E1b-1). Give each unique issue an id
   `R-<n>` and list the source ids it merges. Three are already confirmed by the
   orchestrator: F-5, E2-1, C2-9. One is refuted: G-1.

2. **Verify every critical and high issue** by reading the cited code (and running Git in
   a `mktemp -d` scratch repo where that settles a Git-behaviour question). Verdicts:
   - **CONFIRMED** — you traced the code path and the failure follows.
   - **REFUTED** — the code does not do what was claimed; say why in one line.
   - **PLAUSIBLE** — the code matches the claim but the trigger depends on timing,
     platform (Windows-only) or environment you cannot exercise; say what's missing.
   Medium/low issues: deduplicate only, mark them `unverified`, unless checking one takes
   under a minute.

3. **Prove the worst ones with failing tests.** For up to **12** CONFIRMED issues, picking
   data loss / repo corruption / security first, add a test that fails on the current
   code:
   - Put it in the existing test files where possible (`crates/git/tests/commit.rs`,
     `crates/git/tests/ops.rs`, `crates/state/tests/controller.rs`, or a `#[cfg(test)]`
     module in the file under test). Reuse the existing fixture helpers.
   - Mark each new test `#[ignore = "review R-<n>: <one-line defect>"]` so the normal
     suite stays green; it must fail when run with `--ignored`.
   - Run it: `cargo test -p <crate> --test <file> <name> -- --ignored` (or `--lib`). Record
     the failure message. If it unexpectedly passes, downgrade the verdict and delete or
     rewrite the test.
   - The `gh-rustop` app and `gh-rustop-ui` crates can't be test-linked on this machine
     (`libxcb1-dev` missing), so don't put tests there.
   - Don't change non-test code.

4. **Write `review/FINDINGS.md`**: a short summary at the top (counts by verdict and
   severity, the 10 most important confirmed issues in one line each), then one section
   per unique issue, ordered by severity then verdict:
   ```
   ### R-<n> · <severity> · <CONFIRMED|PLAUSIBLE|REFUTED|unverified> · <short title>
   - Sources: <ids>
   - Where: path:line
   - Defect / failure scenario: 2–4 sentences, merged from the sources.
   - Evidence: what you checked; test name if one exists.
   - Fix direction: one sentence (do not implement).
   ```
   Put REFUTED issues in a short table at the end.

5. **Commit as you go** (the user's usage may run out). Commit `review/FINDINGS.md` after
   deduplication, again after every ~10 verdicts, and after each test or pair of tests.
   Commit messages start with `review:` and end with the line
   `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never commit anything outside
   `review/` except the new tests. Don't push.

Finish with a final message giving: verdict counts, the list of tests added (name + R-id +
whether it fails as expected), and the top 10 confirmed issues.
