# Common brief for every reviewer

You are one of several reviewers doing a read-only bug review of **gh-rustop**, a native
Rust Git client (gpui UI, gix for reads, the Git CLI for writes). Each reviewer owns one
unit of the codebase. Other units are covered by other reviewers, so stay inside yours
unless you are tracing a call that is needed to prove a finding.

Repo root: `/home/aaronmsi/Documents/GitHub/gh-rustop` (branch `review/full-codebase`).

## Context to read first (keep it short)
- `README.md` "Layout" table: what each crate does.
- The SPEC.md line ranges listed in your unit brief (`sed -n 'A,Bp' SPEC.md`). SPEC.md is
  the source of truth for intended behaviour; a deviation from it is a finding.
- Phase 0 output in `review/phase0/` (clippy pedantic, test results, layering check).
  Don't re-report lint-level issues that are already there.
- For crates your unit *calls*, read only their `lib.rs` and grep for the signatures you
  need. Don't read whole neighbouring crates.

## Rules
- **Read only.** Do not edit, create or delete any file in the repo. Do not commit.
- **Do not run `cargo build`, `cargo test` or `cargo clippy`.** Other reviewers share the
  same `target/` directory and you would block each other. Phase 0 results are provided.
- You *may* run `git` experiments in a fresh temp directory (`mktemp -d`) to confirm how
  Git behaves (exit codes, pathspec handling, porcelain output). Never in the repo.
- Pinned dependency versions (gix 0.91, gpui 0.2.2, gpui-component 0.5.1, reqwest 0.13,
  rusqlite 0.43, notify 9, keyring 4, interprocess 2) may be newer than your training
  data. **Do not flag API misuse of a dependency without checking its source** under
  `~/.cargo/registry/src/*/<crate>-<version>/`.
- Check `#[cfg(windows)]` / `#[cfg(unix)]` code paths too; the app ships on Ubuntu and
  Windows 11.
- No style nits, naming, formatting or "consider refactoring" comments. Only things that
  produce wrong behaviour, data loss, a security hole, a crash/hang, a spec violation, or
  a real performance problem against the SPEC targets.
- Cover **every file in your unit**, and list them under "Files reviewed". If you ran out
  of time on a file, say so rather than implying it was reviewed.

## Output (your final message, markdown, nothing else)

```
## Unit <id> — <name> (<model>)

### Findings
#### <id>-1 · <critical|high|medium|low> · <confidence: high|medium|low>
- **Where:** path/to/file.rs:LINE (and other lines if needed)
- **Defect:** one or two sentences.
- **Failure scenario:** concrete inputs/state → wrong result. Be specific.
- **Spec:** § reference, or "none".
- **Test that would prove it:** one or two sentences describing a test.

(at most 15 findings, most severe first)

### Test gaps
(at most 5 bullets: important behaviour with no test)

### Files reviewed
(every file in your unit; mark any you only skimmed)
```

Severity guide: **critical** = data loss, corrupted repo, or exploitable from untrusted
input; **high** = wrong commit content/refs, security weakness, crash in a common flow;
**medium** = wrong behaviour in an edge case, spec violation with limited impact;
**low** = minor wrong behaviour. Only report a finding if you can describe a concrete
failure scenario. Say "low" confidence when you are unsure instead of overstating.
