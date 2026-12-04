## Unit E2 — GitHub, auth, secrets (GPT-6.2 Sol)

Reviewed at commit 713dde5. Raw reviewer report, condensed, not yet verified except where noted.

### Findings

#### E2-1 · high · high — **CONFIRMED**
- **Where:** crates/platform/src/redact.rs:49; crates/app/src/logging.rs:94; crates/git/src/runner.rs:312
- **Defect:** `redact_userinfo` ends the authority at `'` (also `"`), which are legal in URL user-info, so it misses the `@` and leaves credentials intact.
- **Scenario:** Clone `https://u:pa'ss@host/r.git` with debug logging and a clone slower than 500 ms → the password is in the log file, and in diagnostics and crash reports that include the log tail.
- **Spec:** §8.2, §10. **Check:** confirmed by reading redact.rs:43-60: `u:pa` has no `@`, so it and the trailing `'ss@host` are copied unchanged.

#### E2-2 · high · high
- **Where:** crates/state/src/github.rs:75, :161, :214
- **Defect:** PAT sign-in and sign-out don't cancel a pending Device Flow task; its completion still replaces the account and writes its token to the keychain.
- **Scenario:** Start Device Flow as Alice, sign in with Bob's PAT (or sign out), then finish authorising Alice in the browser → app switches to Alice.
- **Spec:** §8.1, §8.2.

#### E2-3 · high · high
- **Where:** crates/state/src/model.rs:270; crates/state/src/github.rs:541
- **Defect:** Branch header picks the first PR whose head branch *name* matches, ignoring head repository, and can match a name before the explicit `pr/<n>`.
- **Scenario:** Alice's #12 and Bob's #34 both from branch `fix`; check out `pr/12` → header shows #34's checks and "re-run" targets #34.
- **Spec:** F7.

#### E2-4 · high · high  (related to E1b-4)
- **Where:** crates/state/src/github.rs:417, :473
- **Defect:** Any GitHub remote named `upstream` is treated as the fork parent without checking the fork relationship, and the F7 per-repo base override isn't implemented.
- **Scenario:** Non-fork project with `upstream` pointing at a dependency → PR tab lists the dependency's PRs; checkout fetches its branch.
- **Spec:** F7.

#### E2-5 · medium · high
- **Where:** crates/github/src/lib.rs:203, :262
- **Defect:** The HTTP client follows redirects without checking the §9.2 host allowlist. reqwest strips Authorization cross-origin, but a 307/308 replays the Device Flow POST body (with the device code).
- **Spec:** §8.1, §9.2. **Test:** off-list redirect from a stub must be refused before the second request.

#### E2-6 · medium · high
- **Where:** crates/github/src/lib.rs:350, :449; crates/state/src/github.rs:427
- **Defect:** `Retry-After` ignored; the controller doesn't enforce `RateLimited`'s reset time, so Refresh immediately sends another request.
- **Spec:** F7.

#### E2-7 · medium · high
- **Where:** crates/state/src/github.rs:551, :565; crates/ui/src/dialogs.rs:1243
- **Defect:** Re-run tries every failed third-party suite; 403/404 refusals are recorded by suite id but the UI looks them up by PR number; success toast shown even if all are refused.
- **Spec:** F7.

#### E2-8 · medium · high
- **Where:** crates/state/src/github.rs:93; crates/platform/src/keychain.rs:21; crates/state/src/controller.rs:218
- **Defect:** `finish_sign_in` does synchronous keychain I/O on the controller loop; Secret Service can block waiting for an unlock prompt.
- **Scenario:** Ubuntu, locked keyring, unanswered prompt → controller stops processing every action.
- **Spec:** §5.3, §8.2.

#### E2-9 · medium · high
- **Where:** crates/state/src/github.rs:50, :93
- **Defect:** When a replacement sign-in falls back to memory (keychain write fails), the previously persisted account pointer stays, so a restart silently restores the older account.
- **Spec:** §8.1, §8.2.

#### E2-10 · medium · high
- **Where:** crates/state/src/github.rs:83; crates/ui/src/dialogs.rs:493, :514
- **Defect:** PAT sign-in closes the dialog before validation; errors are shown only inside that dialog.
- **Scenario:** revoked PAT → dialog closes, still signed out, no visible error.
- **Spec:** §8.1, §10.

#### E2-11 · medium · high
- **Where:** crates/github/src/lib.rs:186, :289, :346
- **Defect:** Pagination stops silently at 2,000 open PRs / 3,000 clone candidates; each PR fetches only its first 100 checks.
- **Scenario:** PR with 120 checks, only failure is #110 → rollup red, failing check not listed, no re-run offered.
- **Spec:** F1, F7.

#### E2-12 · medium · high
- **Where:** crates/github/src/lib.rs:350, :497; crates/state/src/github.rs:446
- **Defect:** GraphQL errors are discarded whenever `data.repository` exists; partial results published as a successful refresh.
- **Scenario:** resource-limit error nulls a check rollup → a known failing status is replaced by an empty list.
- **Spec:** F7.

#### E2-13 · medium · high
- **Where:** crates/app/src/crash.rs:9; crates/app/src/main.rs:81
- **Defect:** Crash reports are written but never surfaced at startup (no "Copy report", no prefilled issue).
- **Spec:** §10.

#### E2-14 · low · high
- **Where:** crates/state/src/github.rs:147, :154
- **Defect:** Device Flow expiry is computed after the browser launcher returns and checked only before sleeping, so a poll can start after expiry.
- **Spec:** §8.1.

#### E2-15 · low · high
- **Where:** crates/app/src/logging.rs:45
- **Defect:** An event larger than the 5 MB file limit is written whole into the freshly rotated file.
- **Spec:** §10.

### Test gaps
- End-to-end Device Flow with consecutive `slow_down` then success.
- Keychain round-trip and missing-backend fallback on Ubuntu and Windows; persisted UI state contains no token.
- Redaction for all token prefixes in URL paths/queries and Authorization headers across log, diagnostics and crash output.
- SAML-required and OAuth-app-restricted orgs in the clone flow.
- Re-running a failed Actions job with a Device Flow token and a fine-grained PAT.

### Files reviewed
crates/github/src/lib.rs, crates/state/src/{github,templates}.rs, crates/platform/src/{keychain,redact,logbuf}.rs, crates/app/src/{logging,crash}.rs — all reviewed.
