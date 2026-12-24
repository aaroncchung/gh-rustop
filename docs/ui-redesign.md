# UI redesign plan

Status: phases 0–8 implemented on branch `ui-redesign` (2026-12-05), version 0.2.0.
Notes from the build: the Stashes panel also lists other stashes and offers the existing Restore (pop), Apply and Drop for them; nothing new was added for arbitrary stashes at the time (it has since gained their files and diffs). The Windows screenshot pass ran at 150 % scale only; the Linux run is still to do.
**Chosen design: option B's layout ("Editor rail") with option A's colours.** Decided: keep file tabs, the Stashes panel covers only the branch stash at first, and the version moves to the status bar. It's dark-first, and a light palette comes later, built from the same tokens.
Mockup: `ui-options.html` (scratchpad; copy into `docs/` if we keep it). Choose "B layout + A colours" there.

## Goals

1. Looks deliberate and consistent: one set of sizes, colours, icons and spacing used everywhere.
2. No visual bugs: nothing clipped, wrapped, misaligned, overlapping or stale.
3. Lightweight comes before flashy. The Linux idle-memory baseline is 85.3 MB against the 90 MB P3 budget, so the redesign must not add memory, and it must keep idle CPU at about 0 % (P12).

## What's wrong today

Found by running v0.1.8 (`small` fixture, Windows, dark theme) and reading `crates/ui`.

Visual bugs
- Sidebar repo row: the selected row shows name and branch in a fixed 28 px row, so the branch line spills past the row's background (`sidebar.rs:116`).
- History rows don't fill the list width, so each row's bottom border stops where its text ends (the row `v_flex` in `history.rs` has no `w_full`).
- The tab bar starts flush against the sidebar border.
- Tooltips stay on screen over modals ("Branches (Ctrl+B)" stays visible above the branch dialog). A file row's "Modified" tooltip covers the file name.
- Modals have no backdrop.
- Command palette: the last visible row is cut through the middle, there's a heading and a Cancel button it doesn't need, and shortcuts show as `ctrl-shift-c`.
- Picker lists stop at 300 items (`dialogs.rs:982`), so branch 301 and later can't be found without typing a filter.
- Text sizes are mixed: the "Amend" label is large while "Co-authors…" is extra small, and modal buttons are much bigger than the buttons in the panes.
- Diff: deleted lines get a saturated red background, word highlights are bright red blocks, and the line-pick gutter is a solid 20 px blue bar.
- The Changes tab shows "Select a file to see its changes" even when there are files.
- The Pull requests tab repeats its own heading, and it's shown for repos that aren't on GitHub.
- Unicode glyphs (☰ ✕ + ● ↓ ↑) are drawn in place of icons.
- The busy spinner only shows after 300 ms if something else happens to trigger a render (`app_view.rs:581`).

Resource problems in the render path
- `render_file_list` and its `uniform_list` callback each clone the whole `Vec<FileChange>` on every frame. On the 12,000-file `dirty` fixture that's a large deep copy every frame while you scroll.
- `cx.theme().clone()` runs 31 times in `crates/ui`, including once per visible row.
- Every row builds tooltip and context-menu closures with several `String` clones during render (history rows clone the OID nine times).
- Modal lists aren't virtualised.

## Layout

```
┌ gr │ 📁 small › ⑂ feature/parser ▾ │      [🔍 Search or run a command   Ctrl Shift P]      │ – □ ×   title bar 34
├ [notice bar, only when needed: one line, coloured left stripe, actions on the right]
├────┬──────────────────────────┬────────────────────────────────────────────────────────────
│ 📄5│ CHANGES           ▣ ⋯    │ [📄 tokenizer.rs src ×][📄 lib.rs]                   file tabs 34
│ 🕘 │ ☑ 4 of 5 files selected  │ +9 −4 · 2 hunks          [Unified|Split] ¶ ⇕ <>       diff header 32
│ ⑂PR│ ▾ src                    │ @@ -38,12 +38,17 @@
│ ⑂  │   ☑ tokenizer.rs     M   │ 38 38    pub fn next_token…
│ ▣  │   ☑ lib.rs           M   │▌40       − let c = self.peek()?;   (▌ = line picked for commit)
│    │ ▾ src/lexer              │
│    │ ⊸ Committed "…"   Undo   │
│ ⚙  │ [Summary] [Description]  │
│ AR │ [Commit 4 files to main] │                                       [✓ Pushed 2 commits ×]
├────┴──────────────────────────┴────────────────────────────────────────────────────────────
└ ⑂ feature/parser  ↑2 ↓0 Push  fetched 3m ago  PR #42 ✓          9 of 13 lines picked  v0.2.0   status bar 24
```

- **Title bar (34 px).** App mark; a breadcrumb where the repo name opens the repo picker and the branch name opens the branch picker; a command box in the centre (380 px wide) that opens the palette; window controls. The version moves to the status bar.
- **Activity rail (44 px).** Changes (with a count badge), History, Pull requests, Branches, Stashes, then Settings and Account at the bottom. The active item gets a 2 px accent bar on its left edge. Clicking the active item hides the side panel, and `Ctrl+Shift+B` does the same. `Ctrl+1` to `Ctrl+3` keep their meaning, and `Ctrl+4` and `Ctrl+5` are new.
- **Side panel** (290 px, resizable from 240 to 480 px). A header in small caps with action icons, then the panel's content.
- **Main area.** File tabs, a diff header, then the diff, or the main view for whichever panel is active.
- **Status bar (24 px).** On the left: branch (opens the branch picker), sync (shows the action and ↑/↓ counts and runs it; shows its own progress, "Pushing 45 %" with a spinner), last fetch time, and the PR's checks (open the checks view). On the right: progress for other operations, lines picked (Changes only), and the version. The bell and line-ending items in the mockup are left out, because they would be new features.
- **Notices** are one bar style: 34 px, a 3 px stripe in the severity colour, an icon, one line of text, actions on the right. Long Git output expands on click. At most 2 bars show at once, plus "N more".
- **Undo** sits at the bottom of the Changes panel, just above the commit box.
- **Pickers.** The palette, repo picker and branch picker share one frame. It drops down under the command box: 560 px wide, a filter input, virtualised rows in sections, and a footer with keyboard hints and secondary actions. Esc closes it, and there's no Cancel button.
- **Dialogs** (confirmations, forms, settings) share one frame: a title with a close icon, the body, and a footer with buttons on the right. Destructive actions are red. There's a backdrop behind the dialog.

## Design system: `crates/ui/src/kit/`

One module that every screen uses. No raw `px()` sizes or colours outside it.

**Palette** (A's colours). A `Copy` struct built once per frame, which replaces the 31 `cx.theme().clone()` calls. It's applied by overriding gpui-component's `ThemeColor`, so inputs, menus and tooltips match. The pinned gpui and gpui-component versions don't change.

| Token | Value | Use |
|---|---|---|
| `s0` | #16181c | diff, main area |
| `s1` | #1b1e23 | title bar, rail, side panel, status bar, popovers |
| `s2` / `s3` | #23272d / #2b3038 | hover / pills, chips |
| `sel` | #243248 | selected row |
| `border` / `border_strong` | #2a2e35 / #363b44 | dividers / control outlines |
| `fg` / `muted` / `faint` | #e6e8eb / #9aa1ab / #6b727d | text |
| `accent` | #4c8dff (on accent: #ffffff) | primary, focus, rail indicator, pick bar |
| `ok` / `bad` / `warn` | #3fb67b / #f0645a / #d9a23b | status, diff signs |
| diff line add / del | ok / bad at 11 % | line background |
| diff word add / del | ok / bad at 34 % | changed words |
| hunk header | accent at 7 % | hunk row |
| syntax | kw #c792ea · fn #82aaff · type #ffcb6b · number #f78c6c · string #c3e88d · comment #6b727d | diff text |

**Metrics.** One struct per density (comfortable / compact):

| | Comfortable | Compact |
|---|---|---|
| Title bar | 34 | 32 |
| Rail width / item | 44 / 40 | 40 / 36 |
| Side panel header | 34 | 30 |
| File tabs / diff header | 34 / 32 | 30 / 28 |
| List and tree rows | 24 | 22 |
| Diff line | 20 | 18 |
| Status bar | 24 | 22 |
| Text: body / secondary / caption | 13 / 12 / 11 | same |
| Diff text (mono) | 12.5 | 12 |

Spacing is on a 4 px grid. Controls have a 4 px radius and popovers 8 px.

**Icons.** gpui-component's bundled Lucide set (86 SVGs, already in the binary), plus about 10 extra Lucide SVGs (git-branch, git-commit, git-pull-request, git-merge, archive, file, history, sliders, arrow-up/down variants) served by a small `AssetSource` layered over `gpui_component_assets`. That adds about 5 KB. Record the Lucide ISC license in `THIRD_PARTY_LICENSES`. The bundled `github.svg` is never used.

**Fonts.** Keep the system UI font and the current monospace font. Nothing gets bundled.

**Components**: `icon_button`, `rail_item`, `panel_header`, `tree_row`, `list_row`, `file_tab`, `status_item`, `button` (primary / outline / ghost / danger, two sizes), `checkbox` (tri-state), `status_badge` (M/A/D/R/!), `ref_tag`, `initials_avatar`, `segmented`, `notice_bar`, `empty_state`, `kbd`, `toast`, `picker_frame`, `dialog_frame`.

Rules every component follows
- Single-line text always truncates with an ellipsis. Only body paragraphs wrap.
- Fixed-height rows lay out their content to fit that height. Every list row is `w_full`.
- Opening an overlay clears tooltips, and tooltips never draw over an overlay.
- Shortcuts render as `kbd` keycaps from the keymap.
- At 720 px (the minimum window width): the side panel narrows to 240 px, the command box shrinks to an icon, status items drop from the right (version, then lines picked), file tabs scroll sideways, and labels shorten ("Amend", co-authors as an icon).

## Panels

**Changes** (`Ctrl+1`)
- Header: "CHANGES", stash all, and a ⋯ menu (discard all, flat list or tree, ignore rules).
- A select-all row: tri-state checkbox, "4 of 5 files selected".
- The tree:
  - Folders collapse. A chain of folders that each hold only one folder shows as one row ("src/lexer").
  - Rows: checkbox, file name, status badge. Folder rows have a tri-state checkbox for their files.
  - It's built once per status update and cached as flattened rows in an `Arc`, never per frame, and drawn with `uniform_list`.
  - A flat list is available from the ⋯ menu and saved as a setting.
- The first file is selected on load and after a commit. The list keeps its height when it's empty ("Nothing to commit").
- Undo bar, then the commit box:
  - Summary, description, and an Amend checkbox and Co-authors button on one line.
  - A full-width "Commit N files to **branch**" button. When a commit is blocked, the reason shows inline.
  - A protected-branch warning shows inside the box.
- Main area, no changes: an empty state with next steps (Push, Publish, Create PR, Open in editor, Show in file manager).

**History** (`Ctrl+2`)
- Header: "HISTORY", compare (opens the Branches panel in compare mode), and ⋯.
- Search box, then one-line rows: initials avatar, summary, ref tags, relative time.
- Main area: a commit tab, a detail header (summary, body, author, SHA chip, parents, +/−), the commit's files (resizable, about 30 % at most), and its diff.

**Pull requests** (`Ctrl+3`)
- Side panel: open PRs (number, title, author, checks badge), or the closed ones. The current branch's PR is pinned at the top.
- Main area: a header with Check out, Review, Merge, Open on GitHub and a ⋯ menu, then Conversation, Files and Checks tabs. Files is the file list over the diff, with comment threads under their lines.
- For a repo that isn't on GitHub, the rail item is greyed out with a tooltip explaining why.

**Branches** (`Ctrl+4`, new panel, built only from existing actions)
- Side panel: filter, then Local and Remote sections in a virtualised list. The current branch comes first.
- The context menu holds the existing branch actions (switch, rename, delete, merge into current, squash, rebase onto, compare).
- Main area: the selected branch's compare view (commits ahead and behind, from the existing `CompareState`) with Switch, Merge and Rebase buttons.
- `Ctrl+B` still opens the quick branch picker.

**Stashes** (`Ctrl+5`, new panel; see decision 2)
- Side panel: `stashes` from `RepoState` (message, branch, age).
- Main area: the branch stash gets Restore and Discard, using the existing actions and backup.
- Applying any other stash, or showing a stash's diff, needs new state and Git work, so that waits for a later step.

**File tabs** (see decision 1). Recently viewed files, at most 8. Tabs only hold a path: only the active diff is ever loaded (§5.7 holds), and switching tabs reloads the diff, which is fast (P10). Middle-click or × closes a tab. In History, the tab is the commit.

**Diff**
- Header: +/− counts, number of hunks, a Unified | Split control, and icon buttons for hide whitespace, more context and open in editor.
- Line colours use the soft tints in the palette.
- Line picking: a picked changed line gets a 3 px accent bar at the left edge of its line-number gutter, and an unpicked line gets nothing. Clicking or dragging in the gutter toggles lines, and keyboard picking works as it does now. The keyboard cursor is a subtle highlight on its row.
- Large diff, binary file and image states use `empty_state`.

**Settings** opens as a dialog from the rail, with its left navigation kept and every section built from one `setting_row`. **Account**: the initials avatar opens a small menu with the signed-in user, Sign out and Settings › Accounts.

## Resource rules (part of the done criteria)

- Lists never clone their data during render. `WorkingStatus.files` becomes `Arc<[FileChange]>` (or rows borrow from the snapshot), and the tree rows are an `Arc` cache keyed by the status generation.
- `Palette` and `Metrics` are `Copy` and built once per frame.
- Long lists use `uniform_list`: tree, history, branches, PRs, the diff and the pickers, with no item cap.
- Context menus capture one `Arc<str>` or an index and build their items when the menu opens. Tooltips are only created where text can actually be truncated.
- File tabs hold only paths, and only the active diff is in memory.
- No animations other than the busy spinner. The 300 ms progress delay uses a single spawned timer.
- Shadows only on popovers, the picker and toasts. No blur or gradients.
- No new crates. The only new assets are about 10 SVG icons.
- Gate: release build with `--features bench`, P3 and P12 no worse than the current baseline on Linux and Windows. P10 should improve, and we check that it does.

## Phases

Each phase builds, passes `fmt`, `clippy` and `test`, and gets a patch version bump. The redesign finishes at 0.2.0. Work happens on a branch in its own worktree.

0. **Palette and render-path fixes** (0.1.9). The palette is applied to the existing screens and to gpui-component. Remove the per-frame `Vec` and theme clones and the per-frame scans over every file. No layout changes, so the perf numbers can be measured on their own. Metrics, icons and components join `kit` in the phase that first uses them, so there's never unused code.
1. **Shell.** Title bar with breadcrumb and command box, rail, resizable side panel, status bar with sync and progress, notice bar, toasts, overlay and tooltip rules. The old sidebar and tab bar are removed.
2. **Changes.** Tree and flat list, select-all, commit box, undo bar, auto-select, the empty state.
3. **Diff and file tabs.** Colours, gutter pick bar, header, hunk rows, states, tabs.
4. **History.** Rows, the commit view, the compare entry point.
5. **Pickers and dialogs.** Shared frames. Palette, repo and branch pickers virtualised. Settings rows and the account menu.
6. **Pull requests and Branches panels.** The PR list and checks view; the branch list and compare view.
7. **Stashes panel** (branch stash only, see decision 2), then compact density and 720 px passes.
8. **Verification.**
   - A screenshot matrix: {1200×780, 720×480} × {comfortable, compact} × {100 %, 150 % scale} on Windows, plus a Linux run, on the `small`, `dirty` and `conflict` fixtures.
   - Release bench P1, P3, P10 and P12 compared with the baseline.
   - An Opus 5.5 + GPT 6.2 Sol review loop on phases 1 and 5, because they touch the focus and overlay handling and the repo-scoped modals (R-159).

Out of scope: real avatar images, a full commit graph (since built separately as the Graph panel, `docs/graph-tab.md`), animations, a custom font, a notification centre, and applying arbitrary stashes.
