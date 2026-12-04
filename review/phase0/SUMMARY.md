# Phase 0 summary

Run on Ubuntu (local), commit 713dde5, cargo 1.100.1, Git 2.53.0.

## Layering (`layering.txt`)
`state`, `git`, `github`, `store` and `platform` have no gpui in their normal
dependency tree, and none of the lower crates depend on `state` or `ui`. SPEC §5.1 holds.

## Clippy pedantic (`clippy-pedantic.txt`)
Exit 0 with the project's lints (`-D warnings` is not used here). About 800 pedantic
warnings, all style-level: missing `# Errors` docs (158), `map().unwrap_or()` (101),
`#[must_use]` candidates (148), missing trailing semicolons (51), redundant closures,
wildcard imports, needless pass-by-value. None point at a correctness bug, so reviewers
were told not to report them. One future-incompatibility note: `proc-macro-error2 v2.0.1`
(transitive, via gpui).

## Tests
- `cargo test --workspace` stopped at link time (log not kept). The `gh-rustop` (app) and
  `gh-rustop-ui` test binaries need `-lxcb`, and `libxcb1-dev` is not installed on this
  machine (it is in the README's build dependencies). Local environment issue, not a
  code bug; CI installs it.
- `tests-nonui.txt`: the same run without those two crates: **all 100 tests pass**
  (git unit 32, git `commit` 16, git `ops` 11, state unit 5, state `controller` 13,
  platform 16, github 4, store 3, bench 2). The unit tests in `crates/app` and `crates/ui`
  were not run.

## Not run
`cargo-audit`, `cargo-deny` and `cargo-machete` are not installed, so dependency
advisories, licence checks and unused dependencies are not covered.
