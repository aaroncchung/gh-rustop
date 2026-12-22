# Performance & Resource Evals

Cross-OS (Ubuntu + Windows 11) performance and resource-usage evaluation suite for the SPEC §3 targets, built for both human benchmarking and autonomous optimization agent loops. Everything is driven by `gh-rustop-bench` via `cargo xtask`:

```sh
# Headless microbenchmarks and allocations (Ubuntu and Windows CI)
cargo xtask eval --tier micro --out /tmp/cand.json

# Short GUI and resource eval (bench-fast profile)
cargo xtask eval --tier gui --out /tmp/cand.json

# Full release eval (60 s idle, recovery up to 30 s, real repos)
cargo xtask eval --tier full --repo "medium=path/to/medium" --repo "large=path/to/large" --out target/eval-full.json

# Rerun only what you're changing: scenario names, `micro` / `gui`, or SPEC ids
cargo xtask eval --tier gui --only P9,P10 --out /tmp/cand.json

# Agent-loop statistical comparison (Mann-Whitney U + IQR separation + regression veto)
cargo xtask eval-compare /tmp/base.json /tmp/cand.json

# Interleaved A/B: base and candidate builds alternate each round, samples are pooled
cargo xtask eval-ab --base-app /tmp/base/gh-rustop --cand-app target/bench-fast/gh-rustop --only P9 --rounds 3

# Side-by-side Ubuntu + Windows scorecard
cargo xtask eval-merge /tmp/ubuntu.json /tmp/windows.json

# Check recorded budgets and invariants
cargo xtask eval-gate /tmp/cand.json

# Legacy aliases & cleanup
cargo xtask bench --quick
cargo xtask fixtures
cargo xtask bench-table
cargo xtask prune              # keep warm debug cache (drop .pdb/.o/stale); clear bench-fast & release intermediates
cargo xtask prune --all        # also clear debug intermediates, keeping final binaries
```

Scenarios: micro `status`, `history`, `diff`, `refs`, `state`; GUI `size`, `startup`, `idle`, `switch`, `focus`, `diff_ui`, `changes_ui`, `cpu`, `busy`, `recovery`, `leak`. `--only recovery` also runs `busy` and `idle`, which it depends on. Interactive scenarios always open every repo so state matches an unfiltered run, but compare a filtered run only with runs that used the same filter (`compare` warns otherwise).

Prefer `eval-ab` over comparing against an old report: both builds run on the same machine, minutes apart, in alternating order, so thermal and background drift cancel, and every metric gets at least one sample per round. Copy the base binary aside before editing (`cp target/bench-fast/gh-rustop /tmp/base/`). Micro scenarios run inside the harness, so A/B them with `--base-harness` (a copy of `target/bench-fast/gh-rustop-bench` from the base code); otherwise restrict `--only` to GUI scenarios. Pooled reports and each round's report land in `--out-dir` (a temp dir by default). p95-gated metrics are tested on the per-round p95s when there are 3+ rounds per side, otherwise with a bootstrap of the p95 difference.

`--save-baseline` refuses `--only`: a saved baseline must cover every micro scenario so later compares leave none unchecked.

For repeat runs, build the app with `cargo build --release -p gh-rustop --features bench` and add `--no-build` to the full eval while the binary matches the source. Record build and eval time separately. The Windows full eval took about four minutes with the binaries and fixtures ready.

On Windows, confirm the app renders, gets focus, and can read the cursor in the interactive desktop session. Run `git status` on each fixture as the eval account. For ownership errors, regenerate the fixtures as that account or set `GIT_CONFIG_GLOBAL` to a temporary config with exact `safe.directory` entries.

## How It Works

- **Zero production overhead:** all startup phase traces, frame timers, and the Bench Control IPC server live behind `--features bench` and are compiled out of normal release binaries.
- **Fast iteration profile (`bench-fast`):** inherits `release` (`-O3`, `panic = "abort"`) with `lto = false` and `codegen-units = 16` for rapid agent edit→build→eval loops without LTO bitcode bloat in `deps/`. Final gating builds the app with `--profile release` (`lto = "fat"`). The harness itself is always `bench-fast`, so micro-tier timings always come from `bench-fast`. Pass `--prune` to `cargo xtask eval` (or run `cargo xtask prune` after an eval session) to drop intermediate eval build artifacts while keeping the final binaries. Note: `bench-fast` switched from `lto = "thin"` to `lto = false` in v0.2.21, so avoid comparing new `bench-fast` runs directly against earlier `2026-12-06` baselines (prefer `eval-ab` or record fresh baselines).
- **Isolated Git config:** the harness sets `GIT_CONFIG_NOSYSTEM=1` and a throwaway `GIT_CONFIG_GLOBAL` (`safe.directory = *`, `core.autocrlf = false`, plus `core.fscache = true` on Windows to match Git for Windows' default system config) for itself, fixture generation and the spawned app, so personal settings (`core.fsmonitor`, hooks, `autocrlf`) can't move the numbers and no `safe.directory` setup is needed.
- **Fixture stamps:** each generated fixture gets `bench/fixtures/repos/<name>.stamp` once it is complete. A missing or outdated stamp regenerates that fixture.
- **Isolated execution:** runs with a disposable `GH_RUSTOP_HOME`, `GH_RUSTOP_NO_OS_INTEGRATION=1`, `GH_RUSTOP_RUNTIME_DIR` (Linux, preserving `WAYLAND_DISPLAY` / D-Bus), and a per-run SID/UID-verified `GH_RUSTOP_BENCH_ENDPOINT`.
- **Native cross-OS resource tracking (no PowerShell/WMI/Python subprocesses):**
  - **Ubuntu:** `/proc/<pid>/smaps_rollup` (PSS, RSS, Private_Dirty, Swap), `/proc/<pid>/smaps` categorized memory attribution (`binary`, `heap_anon`, `gpu_driver`, `fonts_and_libs`, `sqlite`, `other`), `/proc/<pid>/stat` CPU %, context switches, FDs, inotify watches, threads, and `/proc/<pid>/io`.
  - **Windows:** Win32 **Job Object** wrapping the spawned app tree (capturing cumulative CPU, I/O, peak memory, and spawned `git.exe` counts even for short-lived children), `PROCESS_MEMORY_COUNTERS_EX2` (Private Working Set, Working Set, Commit), `VirtualQueryEx` memory attribution, handle/GDI/USER object counts, and threads.
- **Report coverage:** a scenario whose IPC step fails records a failed `invariant.scenario.<name>` (exit code `3`) instead of dropping its metrics. `compare` also rejects a candidate missing a metric whose scenario ran. Selecting GUI scenarios without a display or app binary fails `invariant.gui.display` / `invariant.gui.app_found`; scenarios skipped for lack of a repo appear in `notes`.
- **Per-scenario cost:** the report's `scenarios` map holds each scenario's wall time and the `git` spawns and `git` wall time it caused (from `GitRunner` counters in bench builds, so short-lived `git` runs count on Linux too).

## Reading results

- **Gated statistic:** most metrics gate on the median. Per-frame and per-key metrics (`P9.*_p95_ms`, `P11.typing_p95_ms`) keep every sample and gate on p95, so `compare` can test them.
- **Frame time vs render time:** `P9.*_p95_ms` and `P11.typing_p95_ms` are frame-cycle times (the interval between gpui frame callbacks, which fire before drawing and presenting), so they snap to the display refresh (about 16.7 ms at 60 Hz). For the CPU cost that code changes move, read `*.render_ms` (`AppView::render` time; excludes gpui layout and paint) and `*.ui_allocs_per_frame` / `P11.typing.ui_allocs_per_key` (UI-thread allocations, steady across runs). `*.dropped_pct` counts frame cycles over 25 ms, a missed-refresh heuristic for 60 Hz displays; at higher refresh rates a single missed refresh stays under it.
- **Redraws and CPU:** `--only cpu` measures elapsed time per redraw and process-tree CPU time per focus refresh. Redraws run back to back without presenting. On Windows the harness requests the fastest cores.
- **Memory after startup:** the app hands unused memory back to the OS 5 s after a window opens and after 10 s in the background, so `P3.*` readings depend on when they are taken. For memory in use, read `P4.busy_peak_mem_mb` and the commit metrics.
- **Single readings:** a latency or CPU metric with one sample (`P1.first_start_ms`, `P8.history_ui_first_page_ms`, `P12.*`) is reported as `NOISY` in `compare` instead of improved or regressed; budgets still gate. Use `P1.fresh_profile_start_ms` (up to 3 fresh profiles) and `P3.idle_settled_mb` (settled memory after each warm start) for tested signals.
- **Git floor:** `micro.status_git_only_ms.<repo>` is bare `git status` with the same arguments. The gap to `P7.status_ms.<repo>` is our parse and pipeline cost.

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
| `P3.idle_mem_mb` | ≤ 90 MB | Process-tree PSS (Ubuntu) / Private Working Set (Windows) + RSS/Commit + memory attribution; `P3.idle_settled_mb` adds one settled reading per warm start |
| `P4.busy_peak_mem_mb` / `P4.recovery_delta_over_p3_mb` | ≤ 160 MB / ≤ +20 MB | Automated Bench IPC busy script (3 repos, deep history, 20k diff, 20 tab switches) + recovery (stops once stable and within budget; `P4.recovery_settle_ms`) + leak slope |
| `P6.repo_switch_header_ms` | ≤ 100 ms | Bench IPC `SelectRepo` header paint latency |
| `P7.status_ms.<repo>` / `P7.focus_refresh_ui_ms` | ≤ 150 ms | Git-layer `status` (Tier 1 + alloc) + end-to-end focus-regain paint (Tier 2) |
| `P8.history_first_page_ms.<repo>` / `P8.history_ui_first_page_ms` | ≤ 150 ms | First 500-row page (Tier 1 + alloc) + live History tab paint (Tier 2) |
| `P9.scroll_*_p95_ms` | ≤ 16.67 ms | Bench IPC scroll timings. Verify presented frames on a 60 Hz display for the zero-drop target. |
| `P10.diff_plain_*` / `P10.diff_syntax_ui_ms.5k` | ≤ 60 ms / ≤ 250 ms | 5k diff plain paint + tree-sitter `SyntaxCache` completion + `word_diff` microbench |
| `P11.typing_p95_ms` | ≤ 16 ms | Character-by-character commit-box input-to-paint latency on 12k-file `dirty` repo |
| `P12.idle_cpu_pct` / `P12.unfocused_cpu_pct` | ~0 % (≤ 0.5 %) | Process-tree CPU % + idle render count while focused & unfocused |
| `redraw.*_ms` | – | Mean elapsed time per redraw during cursor blink, typing, or diff or history scrolling |
| `cpu.focus_refresh_ms` / `cpu.focus_refresh_processes` | – | Process-tree CPU time and processes started per focus regain |
| `cpu.warm_start_ms` | – | Process-tree CPU time through the ready signal during a warm start (`--only startup`) |
| `P13.binary_mb` / `P13.deb_mb` | ≤ 35 MB | Stripped binary & `.deb` package size |

Still manual: `P5` (side-by-side comparison with GitHub Desktop / `shiftkey/desktop`).

## Reference machines

Record the exact specs here when running the gating benchmarks:

1. Ubuntu 24.04: CPU, RAM, GPU, compositor —
2. Windows 11: CPU, RAM, GPU —

## Results

<!-- results:start -->

| Metric | 2026-12-06 windows (quick) | 2026-12-06 linux (quick) | 2026-12-04 windows | 2026-12-04 linux (quick) |
|---|---:|---:|---:|---:|
| `P1.first_start_ms` | – | – | 1325.0 | 133.0 |
| `P10.diff_lines.5k` | 5001.0 | 5001.0 | 5001.0 | 5001.0 |
| `P10.diff_plain_ms.5k` | 72.3 | 3.8 | 92.7 | 3.1 |
| `P2.warm_start_ms` | – | – | 924.0 | 89.0 |
| `P3.idle_pss_mb` | – | – | – | 85.3 |
| `P3.idle_rss_mb` | – | – | – | 97.7 |
| `P7.status_ms.busy` | 67.4 | 4.4 | – | – |
| `P7.status_ms.conflict` | 54.1 | 2.2 | 100.4 | 2.7 |
| `P7.status_ms.dirty` | 107.0 | 41.9 | 1720.6 | 35.6 |
| `P7.status_ms.medium` | – | – | 646.0 | – |
| `P7.status_ms.medium_synth` | 110.2 | 5.9 | – | – |
| `P7.status_ms.small` | 53.8 | 2.7 | 121.4 | 2.2 |
| `P8.history_first_page_ms.busy` | 8.9 | 2.5 | – | – |
| `P8.history_first_page_ms.dirty` | 6.9 | 0.4 | 10.2 | 0.4 |
| `P8.history_first_page_ms.large` | – | – | 59.0 | – |
| `P8.history_first_page_ms.medium` | – | – | 21.1 | – |
| `P8.history_first_page_ms.medium_synth` | 13.3 | 2.6 | – | – |
| `P8.history_first_page_ms.small` | 14.8 | 2.5 | 19.5 | 4.6 |
| `micro.diff_plain_ms.20k` | 88.3 | 9.7 | – | – |
| `micro.history_10pages_ms.medium_synth` | 112.0 | 24.0 | – | – |
| `micro.refs_read_ms.medium_synth` | 17.8 | 0.8 | – | – |
| `micro.refs_read_ms.small` | 14.6 | 0.5 | – | – |
| `micro.state_open_ready_ms.dirty` | 188.4 | 57.2 | – | – |
| `micro.state_open_ready_ms.small` | 156.0 | 11.3 | – | – |
| `micro.state_snapshot_clone_us.dirty` | 1.6 | 0.5 | – | – |
| `micro.status_git_only_ms.busy` | 63.8 | 4.4 | – | – |
| `micro.status_git_only_ms.conflict` | 55.8 | 2.0 | – | – |
| `micro.status_git_only_ms.dirty` | 92.8 | 36.6 | – | – |
| `micro.status_git_only_ms.medium_synth` | 118.0 | 5.9 | – | – |
| `micro.status_git_only_ms.small` | 60.2 | 2.6 | – | – |
| `micro.word_diff_500pairs_ms` | 1.2 | 0.8 | – | – |

<!-- results:end -->
