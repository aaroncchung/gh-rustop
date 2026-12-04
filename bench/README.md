# Benchmarks

Measurements for the performance targets in SPEC §3. Everything is driven by
the `gh-rustop-bench` crate:

```sh
cargo xtask bench --quick                       # synthetic fixtures only
cargo xtask bench --repo medium=~/src/cargo --repo large=~/src/linux
cargo xtask fixtures                            # (re)generate the synthetic repos
cargo xtask bench-table                         # rebuild the table below
```

`cargo xtask bench` builds `gh-rustop` in release mode with the `bench`
feature, which prints `GH_RUSTOP_READY <ms-since-process-start>` when the
first repo view with data is drawn, then runs `gh-rustop-bench run`.

The app is started with an isolated profile (`GH_RUSTOP_HOME`) and
`GH_RUSTOP_NO_OS_INTEGRATION=1`, so a bench run never touches your settings,
keychain or URL-scheme registration. It does open the window several times.

## Repos

| Name | Repo | Source |
|---|---|---|
| small | ~500 commits, 60 files, plus a 5,000-line diff in `diff5k.rs` | generated |
| medium | `rust-lang/cargo` (pinned commit) | **you** pass `--repo medium=<path>` |
| large | `torvalds/linux` (pinned tag) | **you** pass `--repo large=<path>` |
| dirty | 12,000 files, 10,000 modified, 2,000 untracked | generated |
| conflict | a merge leaving 200 conflicted files | generated |

The bench never clones anything. Generated repos live in
`bench/fixtures/repos/` (ignored by Git); see `bench/fixtures/README.md`.

## What is measured

| Metric | Target | How |
|---|---|---|
| `P1.first_start_ms` | P1 ≤ 600 ms | First launch on a fresh profile, ready signal. A true cold start needs a reboot or dropped caches first |
| `P2.warm_start_ms` | P2 ≤ 250 ms | Median of the following launches |
| `P3.idle_pss_mb` | P3 ≤ 90 MB | PSS summed over the process tree after 60 s idle (10 s with `--quick`), Linux only for now |
| `P7.status_ms.<repo>` | P7 ≤ 150 ms (medium, clean) | `git status` as the app runs it |
| `P8.history_first_page_ms.<repo>` | P8 ≤ 150 ms (large) | Start a walk and build the first 500-row page |
| `P10.diff_plain_ms.5k` | P10 ≤ 60 ms | Load and parse a 5,000-line working-tree diff |

Not yet automated: P4 (busy session, needs a debug IPC command), P5 (Desktop
comparison, done by screen recording), P9 (frame times), P11 (typing latency),
P12 (idle CPU), P13 (installer size). Windows memory (Private Working Set via
PDH) is not implemented yet.

## Reference machines

Record the exact specs here when running the gating benchmarks:

1. Ubuntu 24.04: CPU, RAM, GPU, compositor —
2. Windows 11: CPU, RAM, GPU —

## Results

<!-- results:start -->

| Metric | 2026-12-04 windows | 2026-12-04 linux (quick) |
|---|---:|---:|
| `P1.first_start_ms` | 1325.0 | 133.0 |
| `P10.diff_lines.5k` | 5001.0 | 5001.0 |
| `P10.diff_plain_ms.5k` | 92.7 | 3.1 |
| `P2.warm_start_ms` | 924.0 | 89.0 |
| `P3.idle_pss_mb` | – | 85.3 |
| `P3.idle_rss_mb` | – | 97.7 |
| `P7.status_ms.conflict` | 100.4 | 2.7 |
| `P7.status_ms.dirty` | 1720.6 | 35.6 |
| `P7.status_ms.medium` | 646.0 | – |
| `P7.status_ms.small` | 121.4 | 2.2 |
| `P8.history_first_page_ms.dirty` | 10.2 | 0.4 |
| `P8.history_first_page_ms.large` | 59.0 | – |
| `P8.history_first_page_ms.medium` | 21.1 | – |
| `P8.history_first_page_ms.small` | 19.5 | 4.6 |

<!-- results:end -->
