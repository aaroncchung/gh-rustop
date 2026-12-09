# Triaged Findings — `v0.2.8` (`adc5666`)

Triage of `FINDINGS.md` (84 findings; that file is left unchanged). This list cuts minor nitpicks, fixes that add more code than they're worth, and races or edge cases a real user won't hit.

Facts checked in code before cutting:
- Commit, stash, fetch and other buttons are `.disabled(busy)`, so in-app queuing rarely puts an op behind a branch switch.
- `create_commit` already rejects a moved HEAD OID (`commit.rs:427`).
- The window-activation event already triggers a refresh (`app_view.rs:180`).
- `rotate()` closes its own log handle before renaming (`app/src/logging.rs:46`).
- `send_prompt` always scopes to `state.selected` (`dialogs.rs:369`).

## Keep (19)

### Data loss
| ID | Fix |
|---|---|
| **V2-2** | Rename discard overwrites a recreated `old_path` with no backup. Add `old_path` to the backup set. |
| **V2-14** | `Unknown` conflicts (for example, a terminal `git stash pop`) offer Abort, which runs `reset --merge` with no backup and drops staged work. Hide Abort for `Unknown`. |
| **V2-13** (encoding part only) | `append_gitignore` turns any read error into `""`, so a UTF-16 `.gitignore` (the Windows PowerShell 5 default for `echo >`) gets wiped. Treat only `NotFound` as empty. Skip the symlink hardening. |
| **M-14** | `init_repo` overwrites an existing `.gitignore`/`LICENSE`. Skip existing files the same way `README.md` already is. |

### Conflicts
| ID | Fix |
|---|---|
| **M-10** | UD/DU delete/modify conflicts show as already resolved, so Continue silently keeps the file. Treat them as unresolved until the user picks a side. |
| **M-11** | Continue drops resolved-as-deleted paths through the `.exists()` filter and then fails on unmerged entries. Don't filter `Deleted && marked_resolved`. |

### UI behavior users will hit
| ID | Fix |
|---|---|
| **V2-15** | Enter does the opposite of the primary button on `PullDiverged` and `SwitchWithChanges`. |
| **V2-16** | Multi-select Squash/Cherry-pick follows click order. Sort by walk index. |
| **V2-7** | With a missing repo selected, every prompt answer is dropped (`is_current` fails), so link prompts like `AddFoundRepo`/`CloneForLink` trap the UI. Check the prompt's own repo scope instead. |
| **M-27** | Global `CTX_APP` shortcuts fire over modals and prompts (they can replace modals or unmask Askpass input). Gate them while an overlay is open. |
| **M-29** | `Panel::Graph` isn't in `has_diff`, so list focus gets bounced every render and Graph keyboard navigation is dead. |
| **M-30** | A blob/tree tag (git/git, linux) empties the whole Graph. Skip non-commit tips. |
| **M-32** | With Graph filters on, every refresh rebuilds the graph from chunk 0. Filter `snap.labels` before comparing. |
| **M-33** | Move up/down while searching skips hidden commits. Disable it while a search is active. |

### Git config interop (common power-user settings)
| ID | Fix |
|---|---|
| **M-1** | `commit.verbose=true` puts the full diff into the rebase commit message. Truncate at the scissors line. |
| **M-3** | `log.showSignature=true` breaks parsed `git log` output (amend backup, Undo). Add `--no-show-signature`. |

### Release / install
| ID | Fix |
|---|---|
| **V2-3** (version check only) | Fail CI when the tag doesn't match the `Cargo.toml` version; a mismatch causes an update loop for every user. Skip the prerelease part, since no prerelease tags are used. |
| **V2-19** | `UsePreviousTasks` re-registers `x-github-client://` on silent updates after the user opted out. Set `UsePreviousTasks=no`. |

### Dev isolation
| ID | Fix |
|---|---|
| **M-24** | Sign-in/out ignores `GH_RUSTOP_NO_OS_INTEGRATION`, so isolated test runs can clobber the real keychain entry. Add an `if self.os_integration` guard. |

## Deferred (decided 2026-12-08)
- **V2-1** (manifest signing): deferred. This is hardening; it needs a compromised GitHub release or a trusted MITM CA, and adds key management in CI.
- **V2-18** (`{app}` in a `[Tasks]` Check may abort setup when GitHub Desktop is installed): deferred until a Windows smoke test reproduces it.

Fix order (agreed): data loss + conflicts (6), then UI (8), then the rest.

## Dropped (63)

**Live-HEAD race family (V2-5, V2-10, V2-11, V2-12, M-17):** each needs an external terminal branch switch inside the gap between a click and the queued job starting. Busy-gating keeps in-app ops from queuing behind a switch, and commits already reject a moved OID.

**Other unrealistic races:**
- V2-8: index.lock removed while a write holds it; concurrent global config writes.
- V2-17: external repo switch while a context menu is open.
- M-5 and M-6: an external `MERGE_HEAD` or an external staging change mid-job.
- M-8: a second rewrite queued behind a paused rebase.
- M-13: two link-triggered clones at once.
- M-16: quit during the step 6→7 window.
- M-31: a one-frame drag race.

**Unrealistic environments:**
- V2-6: symlinked images pointing to a FIFO or `/dev/zero`.
- V2-9: a non-UTF-8 `mimeapps.list`.
- V2-13: the symlink half.
- M-2: an inherited `GIT_DIR`.
- M-9: multi-value `branch.merge`.
- M-12: a partial `-u` stash abort.
- M-19: Windows verbatim paths, only in the link-open path.
- M-20: concatenated credentialed URLs in logs.
- M-22: a broken `SSL_CERT_FILE`.
- M-25: a fork URL that changes protocol.
- M-26: an external process holding the log open on Windows.

**Minor impact or self-healing:**
- V2-4: the new binary already failed execve, so it's broken either way.
- M-4: selection reset on `-w` toggle (line numbers change anyway).
- M-7: transient memory spike on huge diffs.
- M-15: the next window focus refreshes anyway.
- M-21: worst case is a re-login.
- M-23: a repeat "expired" notice until the user signs in again.
- M-28: needs a prompt on top of the SignIn modal.

**Hardening nitpicks:** M-18 (pin CI tool versions), V2-3's prerelease flag.

**All 32 Appendix A Lows.**
