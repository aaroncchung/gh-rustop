# Full-codebase review

Read-only bug review of the whole workspace, split into units by risk. Briefs are in
`briefs/`, raw reviewer reports in `findings/`, automated checks in `phase0/`.

## Plan

| Phase | Unit | Model · effort | Status |
|---|---|---|---|
| 0 | Automated checks (clippy pedantic, tests, layering) | — | done · layering OK, 100/100 non-UI tests pass, ~800 style-only pedantic lints |
| 1 · wave 1 | B Commit flow | Gemini 4 Neon · high | done · 13 findings (1 critical, 5 high); 9 overlap with B′ |
| 1 · wave 1 | B′ Commit flow (second opinion) | GPT-6.2 Sol · high | done · 15 findings (1 critical, 10 high) |
| 1 · wave 1 | E1 Links, IPC, launching | Gemini 4 Neon · high | done · 14 findings (2 critical, 6 high); 8 overlap with E1′ |
| 1 · wave 1 | E1′ Links, IPC, launching (second opinion) | GPT-6.2 Sol · high | done · 14 findings (1 critical, 4 high) |
| 1 · wave 1 | A Running Git | Gemini 4 Neon · high | done · 15 findings (4 high) |
| 1 · wave 1 | C1 History rewrites and Undo | Gemini 4 Neon · high | done · 15 findings (1 critical, 7 high) |
| 2 | X Cross-crate invariants | Claude Opus 5.5 · high | done · 9 findings (2 high); invariants 1–5 violated, 6–7 hold |
| 1 · wave 2 | D Controller, concurrency, storage | Gemini 4 Neon · high | done · 15 findings (7 high) |
| 1 · wave 2 | C2 Branches, sync, conflicts | GPT-6.2 Sol · high | done · 15 findings (4 critical, 5 high); C2-9 confirmed |
| 1 · wave 2 | E2 GitHub, auth, secrets | GPT-6.2 Sol · high | done · 15 findings (4 high); E2-1 confirmed |
| 1 · wave 2 | F UI | GPT-6.2 Sol · medium | done · 15 findings (5 high); F-5 confirmed |
| 1 · wave 2 | G Build, CI, packaging | GPT-6.2 Sol · low | done · 12 findings (2 high); G-1 refuted |
| 3 | Verify, deduplicate, write failing tests | Claude Opus 5.5 · high | done · 141 unique issues (51 confirmed, 10 plausible, 3 refuted); 12 ignored failing tests; see FINDINGS.md |

`cargo-audit`, `cargo-deny` and `cargo-machete` were not installed, so dependency
advisories and unused dependencies are not covered by Phase 0.
