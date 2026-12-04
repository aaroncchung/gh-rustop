## Unit F — UI (GPT-6.2 Sol, effort medium)

Reviewed at commit 713dde5. Raw reviewer report, condensed, not yet verified except where noted.

### Findings

#### F-1 · high · high
- **Where:** crates/ui/src/dialogs.rs:351, :586, :623
- **Defect:** Rendering gives controller prompts priority, but the Enter handler gives local modals priority, so a prompt can hide a destructive confirmation that still receives Enter.
- **Scenario:** Discard Changes dialog open for `notes.txt`; a forwarded link raises an Add Repository prompt; Enter on the visible prompt dispatches `DiscardFiles`.
- **Spec:** F2, F10. **Test:** `Prompt::AddFoundRepo` over `Modal::ConfirmDiscard`, send Enter, only the prompt's action is sent.

#### F-2 · high · high
- **Where:** crates/ui/src/dialogs.rs:169, :508; crates/state/src/changes.rs:260
- **Defect:** Discard Lines stores raw line indices when the dialog opens and applies them to whatever diff is current on confirm.
- **Scenario:** Open Discard Lines on one insertion; external edit moves a different insertion to that index; refresh; confirm → the new insertion is discarded.
- **Spec:** F2.

#### F-3 · high · high
- **Where:** crates/ui/src/diff.rs:60, :456, :517
- **Defect:** Split-view drag selects a contiguous range of *unified* indices; unified order (deletions before additions) differs from the visible split rows.
- **Scenario:** 3-line replacement; drag from right gutter row 1 to left gutter row 2 → row 3's deletion is toggled too, changing the partial commit.
- **Spec:** F2.

#### F-4 · high · high
- **Where:** crates/ui/src/diff.rs:376, :497, :517
- **Defect:** Mouse-up is only received while hovering the diff; releasing outside leaves an active drag with no file/diff identity, applied on the next mouse-up anywhere in a diff.
- **Scenario:** drag in A, release over the file list, open B, click B's text → B's lines toggled with A's range.
- **Spec:** F2.

#### F-5 · high · high — **CONFIRMED**
- **Where:** crates/ui/src/dialogs.rs:426 (with :819; app_view.rs:321, :678; dialogs.rs:254, :784)
- **Defect:** All New Branch entry points open with `from_current: true`, so `from_current || !self.flag` is always true; the "Start from the default branch" checkbox has no effect (the dialog note still says "Starts from the default branch").
- **Scenario:** on `feature` (one ahead of `main`), create `release` with the box checked → `release` starts at `feature`.
- **Spec:** F4. **Check:** confirmed by reading dialogs.rs:420-426 and :812-829.

#### F-6 · medium · high
- **Where:** crates/ui/src/diff.rs:301, :313
- **Defect:** Image previews compute dimensions for the label but hand the original bytes to gpui, which decodes full size; the 16-MP preview limit isn't enforced on decode.
- **Scenario:** before/after of a 5000×5000 PNG → ~200 MB of pixel buffers.
- **Spec:** §5.7, P4.

#### F-7 · medium · high
- **Where:** crates/ui/src/history.rs:52; crates/git/src/history.rs:169
- **Defect:** Rendering a cached history row takes the author-table mutex that the page builder holds across up to 500 commit reads.
- **Scenario:** scroll near a page boundary while the next page loads from cold storage → render waits; scrolling stalls.
- **Spec:** §5.3, P9.

#### F-8 · medium · high
- **Where:** crates/ui/src/diff.rs:41, :337, :424
- **Defect:** Full split layout and change-pair map built on open even in unified mode; word diff recomputed on every render (twice per paired split row) on the UI thread.
- **Scenario:** scroll a 20,000-line dense split diff → tokenisation + histogram diff each frame.
- **Spec:** §5.3, P9, P10.

#### F-9 · medium · high
- **Where:** crates/ui/src/changes.rs:261; crates/ui/src/dialogs.rs:1209; crates/state/src/branches.rs:321
- **Defect:** The Changes tab's stash Discard button and the Stashes dialog's Drop button drop immediately with no confirmation (a backup is made).
- **Spec:** F4, F5.

#### F-10 · medium · high
- **Where:** crates/ui/src/app_view.rs:399; crates/ui/src/history.rs:73; crates/state/src/history.rs:146
- **Defect:** End in History clamps to the known rows and never dispatches `WalkAllHistory`.
- **Spec:** §5.7, F10.

#### F-11 · medium · high
- **Where:** crates/ui/src/sidebar.rs:144; crates/state/src/repos.rs:336, :918
- **Defect:** Sidebar "Show in File Manager" selects the repo and immediately sends an implicit-target open; selection clears the current repo during discovery, so the open can have no target.
- **Spec:** F1.

#### F-12 · medium · high
- **Where:** crates/ui/src/dialogs.rs:75, :130; crates/ui/src/app_view.rs:226
- **Defect:** Opening Settings clears the Git identity inputs, which are refilled only when the identity differs from the last snapshot.
- **Scenario:** open Settings › Git, close, reopen → name and email blank.
- **Spec:** F9.

#### F-13 · medium · high
- **Where:** crates/ui/src/keymap.rs:149
- **Defect:** Defaults for an action named in `keymap.toml` are dropped before the replacement is validated; a rejected binding removes the shortcut entirely.
- **Scenario:** `keys = "control-shift-p"` for CommandPalette → gpui rejects it and `Ctrl+Shift+P` no longer works.
- **Spec:** F10, Appendix A.

#### F-14 · medium · high
- **Where:** crates/ui/src/app_view.rs:260; crates/ui/src/syntax.rs:61
- **Defect:** Highlighting is requested for both retained diffs each update; the single-entry cache ends keyed to History, so the visible Changes diff loses syntax colours.
- **Spec:** §5.7, P10.

#### F-15 · medium · high
- **Where:** crates/ui/src/keymap.rs:69; crates/ui/src/changes.rs:62; crates/ui/src/diff.rs:452
- **Defect:** No keyboard path to select individual lines; Space toggles the whole file.
- **Spec:** F2, F10, Appendix A.

### Test gaps
- Hunk clicks/drags across hunk boundaries in both layouts, then expand context; same lines stay selected.
- Diff refresh or repo switch during a drag can't apply stale indices.
- Enter/Escape go to the visible modal when a prompt arrives over a local dialog.
- Keyboard navigation over an evicted history page; cached-row render time during page load.
- Effective shortcuts and labels for valid, malformed and overlapping overrides.

### Files reviewed
All of crates/ui/src: app_view, changes, dialogs, diff, fuzzy, history, keymap, lib, prs, sidebar, syntax, util.
