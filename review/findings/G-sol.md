## Unit G — Build, CI, packaging, bench (GPT-6.2 Sol, effort low)

Reviewed at commit 713dde5. Raw reviewer report, condensed, not yet verified except where noted.

### Findings

#### G-1 · ~~high~~ · **REFUTED**
- **Where:** .github/workflows/ci.yml:94; crates/bench/src/fixtures.rs:18
- **Claim:** CI's `cargo clippy -- -D warnings` fails on a `nonminimal_bool` warning seen in Phase 0, so tagged builds never package.
- **Check:** `cargo clippy -p gh-rustop-bench --all-targets -- -D warnings` passes locally. The warning only appears under `-W clippy::pedantic` (Phase 0's extra lints), which CI doesn't enable.

#### G-2 · high · high
- **Where:** .github/workflows/ci.yml:106, :113
- **Defect:** Release jobs use actions by mutable ref (`dtolnay/rust-toolchain@stable`, `Swatinem/rust-cache@v2`, …), not pinned SHAs.
- **Scenario:** A compromised upstream tag changes what a tagged release build runs; CI then hashes and uploads tampered output.
- **Test:** require every external `uses:` to be a full commit SHA.

#### G-3 · high · high
- **Where:** .github/workflows/ci.yml:23, :47
- **Defect:** No `permissions:` block (inherits repo defaults) and `actions/checkout` persists credentials for later steps, which run project build scripts and tests.
- **Scenario:** With read/write workflow defaults, code built on a same-repo PR can reuse the checkout token to write to the repo.
- **Test:** set `permissions: contents: read` and `persist-credentials: false`; verify no token is available during build.

#### G-4 · medium · high
- **Where:** .github/workflows/ci.yml:134; docs/release-checklist.md:35
- **Defect:** Windows packaging produces a bare exe + checksum; no per-user installer, Start-menu shortcut, uninstall entry or URL-scheme cleanup (§11.1).
- **Spec:** §11.1, §11.4.

#### G-5 · medium · high
- **Where:** .github/workflows/ci.yml:126, :142
- **Defect:** `.deb` is uploaded only as an Actions artifact; no GitHub Release attachment or signed apt repo (§11.2).
- **Spec:** §11.2.

#### G-6 · medium · high
- **Where:** .github/workflows/ci.yml:153; crates/bench/src/main.rs:167, :196
- **Defect:** Nightly bench collects no allocation counts, usually has no app to sample memory from, reads no saved baseline, and exits 0 for any values — the §12 "fail on >20 % memory/allocation regression" gate doesn't exist.
- **Spec:** §3.2, §12. **Test:** baseline + sample 25 % worse must exit nonzero.

#### G-7 · medium · high
- **Where:** Cargo.toml:59; .github/workflows/ci.yml:139
- **Defect:** Release profile leaves debug info off, so no Windows `.pdb` is produced; the upload step lists it but doesn't require it.
- **Spec:** §11.4.

#### G-8 · medium · high
- **Where:** crates/bench/src/measure.rs:178; crates/bench/src/main.rs:165, :181
- **Defect:** Windows bench reports neither Private Working Set nor Commit size; no driver for the busy-session workload on either OS (P3/P4 unmeasured).
- **Spec:** §3.2.

#### G-9 · medium · high  (consequence of E1b-6 / E1-2)
- **Where:** crates/bench/src/measure.rs:98; crates/bench/src/main.rs:153; crates/platform/src/ipc.rs:113
- **Defect:** The Windows instance pipe is keyed on `USERNAME`, so the bench's temporary profile shares the normal app's endpoint.
- **Scenario:** With gh-rustop open, `cargo xtask bench --quick` forwards fixture paths into the user's running app and can exit 0 with P1/P2 missing.

#### G-10 · medium · high
- **Where:** xtask/src/main.rs:24; crates/bench/src/main.rs:136
- **Defect:** `xtask bench` builds into Cargo's configured target dir but always launches `target/release/...`.
- **Scenario:** `CARGO_TARGET_DIR=/tmp/x` → current source is built, a stale binary is benchmarked.

#### G-11 · low · high
- **Where:** vendor/xattr/src/sys/mod.rs:12, :37; vendor/xattr/src/util.rs:33
- **Defect:** The only source change vs upstream xattr 0.2.3 replaces `ENOATTR` with `ENODATA` for every platform. They differ on macOS/NetBSD, and `libc` has no `ENODATA` on FreeBSD.
- **Scenario:** Not reachable for the shipped targets (Ubuntu, Windows); would break macOS/BSD builds or behaviour.

#### G-12 · low · high
- **Where:** crates/bench/src/main.rs:183
- **Defect:** Results file is named by UTC date + OS only; a quick run overwrites a same-day full run.

### Test gaps
- No release smoke test requiring each platform's installer, checksum and Windows symbols.
- No tests for bench regression thresholds, missing measurements or failed app startup.
- No bench tests for alternate target dirs, concurrent app instances, same-day reruns.
- No fixture validation (diff size, conflict count).

### Files reviewed
.github/workflows/ci.yml, Cargo.toml, .cargo/config.toml, docs/release-checklist.md, packaging/linux/* (desktop and AppStream validators passed), crates/app/Cargo.toml (package metadata), crates/bench/*, xtask/*, vendor/xattr (every file diffed against registry xattr 0.2.3).
