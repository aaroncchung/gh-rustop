# Benchmark fixtures

Generate synthetic repos in `bench/fixtures/repos/`:

```sh
cargo xtask fixtures
```

The verified Windows run used `rust-lang/cargo` at `356927216a2d746168cf76e5e88cc3f4b58e029d` and `torvalds/linux` at `v6.12` (`adc218676eef25575469234709c2d87185ca223a`). Pass them with `--repo medium=<path> --repo large=<path>`. Name the directories `medium` and `large` so the runner assigns the medium status and large history budgets.

On Windows, set sparse checkout exclusions for Linux's reserved names and both paths in each case collision before checkout. If Git rejects excluded paths, pass `-c core.protectNTFS=false` only to the checkout of this pinned fixture. Keep full history, confirm `git status --short` is clean, and record exclusions with the results.
