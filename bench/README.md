# Performance & Resource Evals

Cross-OS (Ubuntu + Windows 11) performance and resource-usage evaluation suite for the SPEC §3 targets, built for both human benchmarking and autonomous optimization agent loops. Everything is driven by `gh-rustop-bench` via `cargo xtask`:

```sh
# Headless microbenchmarks and allocations (Ubuntu and Windows CI)
cargo xtask eval --tier micro --out /tmp/cand.json

# Short GUI and resource eval (bench-fast profile)
cargo xtask eval --tier gui --out /tmp/cand.json

# Full release eval (60 s idle, 30 s recovery, real repos)
cargo xtask eval --tier full --repo "medium=path/to/medium" --repo "large=path/to/large" --out target/eval-full.json

# Agent-loop statistical comparison (Mann-Whitney U + IQR separation + regression veto)
cargo xtask eval-compare /tmp/base.json /tmp/cand.json

# Side-by-side Ubuntu + Windows scorecard
cargo xtask eval-merge /tmp/ubuntu.json /tmp/windows.json

# Check recorded budgets and invariants
cargo xtask eval-gate /tmp/cand.json

# Legacy aliases
cargo xtask bench --quick
cargo xtask fixtures
cargo xtask bench-table
```

For repeat runs, build the app with `cargo build --release -p gh-rustop --features bench` and add `--no-build` to the full eval while the binary matches the source. Record build and eval time separately. The Windows full eval took about four minutes with the binaries and fixtures ready.

On Windows, confirm the app renders, gets focus, and can read the cursor in the interactive desktop session. Run `git status` on each fixture as the eval account. For ownership errors, regenerate the fixtures as that account or set `GIT_CONFIG_GLOBAL` to a temporary config with exact `safe.directory` entries.

## How It Works

- **Zero production overhead:** all startup phase traces, frame timers, and the Bench Control IPC server live behind `--features bench` and are compiled out of normal release binaries.
- **Fast iteration profile (`bench-fast`):** inherits `release` (`-O3`, `panic = "abort"`) with `lto = "thin"` and `codegen-units = 16` for rapid agent edit→build→eval loops. Final gating uses `--profile release` (`lto = "fat"`).
- **Isolated execution:** runs with a disposable `GH_RUSTOP_HOME`, `GH_RUSTOP_NO_OS_INTEGRATION=1`, `GH_RUSTOP_RUNTIME_DIR` (Linux, preserving `WAYLAND_DISPLAY` / D-Bus), and a per-run SID/UID-verified `GH_RUSTOP_BENCH_ENDPOINT`.
- **Native cross-OS resource tracking (no PowerShell/WMI/Python subprocesses):**
  - **Ubuntu:** `/proc/<pid>/smaps_rollup` (PSS, RSS, Private_Dirty, Swap), `/proc/<pid>/smaps` categorized memory attribution (`binary`, `heap_anon`, `gpu_driver`, `fonts_and_libs`, `sqlite`, `other`), `/proc/<pid>/stat` CPU %, context switches, FDs, inotify watches, threads, and `/proc/<pid>/io`.
  - **Windows:** Win32 **Job Object** wrapping the spawned app tree (capturing cumulative CPU, I/O, peak memory, and spawned `git.exe` counts even for short-lived children), `PROCESS_MEMORY_COUNTERS_EX2` (Private Working Set, Working Set, Commit), `VirtualQueryEx` memory attribution, handle/GDI/USER object counts, and threads.
- **Report coverage:** exit code `0` can accompany skipped scenarios. Check `notes` and verify the expected metrics and invariants for the tier before comparing or gating. A recorded invariant failure exits with code `3`.

## Repos

| Name | Repo | Source |
|---|---|---|
| `small` | ~500 commits, 60 files, commit-graph, plus a 5,000-line diff in `diff5k.rs` | generated |
| `dirty` | 12,000 files, 10,000 modified, 2,000 untracked | generated |
| `conflict` | a merge leaving 200 conflicted files | generated |
| `busy` | 2,000 commits, commit-graph, plus a 20,000-line diff in `diff20k.rs` (P4) | generated |
| `medium_synth` | 5,000 commits, 1,200 files, 10 branches, commit-graph (offline proxy) | generated |
| `medium` | `rust-lang/cargo` (pinned commit) | **you** pass `--repo medium=<path>` |
| `large` | `torvalds/linux` (pinned tag) | **you** pass `--repo large=<path>` |

The eval never clones anything. Generated repos live in `bench/fixtures/repos/` (ignored by Git); see `bench/fixtures/README.md`.

## What Is Measured

| Metric | Target | How |
|---|---|---|
| `P1.first_start_ms` | ≤ 600 ms | Fresh-profile launch. Run it first after reboot for the cold-start target. |
| `P2.warm_start_ms` | ≤ 250 ms | Median of warm launches (1 warmup discarded) + phase breakdown |
| `P3.idle_mem_mb` | ≤ 90 MB | Process-tree PSS (Ubuntu) / Private Working Set (Windows) + RSS/Commit + memory attribution |
| `P4.busy_peak_mem_mb` / `P4.recovery_delta_over_p3_mb` | ≤ 160 MB / ≤ +20 MB | Automated Bench IPC busy script (3 repos, deep history, 20k diff, 20 tab switches) + recovery + leak slope |
| `P6.repo_switch_header_ms` | ≤ 100 ms | Bench IPC `SelectRepo` header paint latency |
| `P7.status_ms.<repo>` / `P7.focus_refresh_ui_ms` | ≤ 150 ms | Git-layer `status` (Tier 1 + alloc) + end-to-end focus-regain paint (Tier 2) |
| `P8.history_first_page_ms.<repo>` / `P8.history_ui_first_page_ms` | ≤ 150 ms | First 500-row page (Tier 1 + alloc) + live History tab paint (Tier 2) |
| `P9.scroll_*_p95_ms` | ≤ 16.67 ms | Bench IPC scroll timings. Verify presented frames on a 60 Hz display for the zero-drop target. |
| `P10.diff_plain_*` / `P10.diff_syntax_ui_ms.5k` | ≤ 60 ms / ≤ 250 ms | 5k diff plain paint + tree-sitter `SyntaxCache` completion + `word_diff` microbench |
| `P11.typing_p95_ms` | ≤ 16 ms | Character-by-character commit-box input-to-paint latency on 12k-file `dirty` repo |
| `P12.idle_cpu_pct` / `P12.unfocused_cpu_pct` | ~0 % (≤ 0.5 %) | Process-tree CPU % + idle render count while focused & unfocused |
| `P13.binary_mb` / `P13.deb_mb` | ≤ 35 MB | Stripped binary & `.deb` package size |

Still manual: `P5` (side-by-side comparison with GitHub Desktop / `shiftkey/desktop`).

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
