# Graph panel

Status: first version shipped in 0.2.4. Mockup: [`mockups/graph-tab.html`](mockups/graph-tab.html).

The Graph panel (rail item after History, `Ctrl+6`) draws every branch, remote branch and tag of the open repository as one lane graph. Pull requests from the F7 list are labelled on their head commits.

## What it does

- **Side panel.** "All" or "Current" (HEAD's branch, its upstream and the default branch), plus Remotes and Tags toggles. Below that come lists of local branches, remote branches, open PRs and tags. Clicking one scrolls to its commit and selects it, laying out more rows first if needed (up to 20,000 more).
- **Graph rows.** Each row shows the lanes and commit dot, ref labels (the checked-out branch filled), PR labels with their check state, the summary, author, date and short SHA. HEAD's dot is a ring, and merge commits are hollow. Clicking a PR label opens it in the Pull requests panel.
- **Commit pane.** Below the graph, in a resizable split, is the selected commit: the same header, file list and diff as History.
- **Commit menu.** Right-clicking a row opens the same menu as History: create branch, create tag, check out, cherry-pick, revert, reset, edit message, copy SHA and view on GitHub.
- **Keys.** Up/Down, Home and End move the selection.

## How it works

- `gh_rustop_git::graph`: one `HistoryWalk` from every wanted ref tip (topological with a commit-graph, otherwise by commit date). `Lanes::place` assigns each commit a lane and records the segments crossing its row: a lane passing through, a lane ending at the commit, or an edge from the commit to a parent's lane. Rows are laid out in chunks of 500, and a chunk never changes once built.
- Without a commit-graph, commit-date order can put a parent before one of its children when timestamps are equal (scripted commits, several branches rebased in the same second). The layout reads 256 commits ahead and places a commit only once none of its children is still waiting, so such ties are fixed up. A tie spanning more than that drops the edge rather than leaving a lane open forever.
- `GraphState` (in `RepoState`) holds the chunks in an `Arc`. The UI loads more when it scrolls near the end. The UI paints only visible rows, each from its own segments, in a `canvas` inside a `uniform_list`.
- When a refresh finds that the refs or HEAD changed, the graph is marked stale. The next render rebuilds it, and the old one stays on screen until the new one is ready.
- Nothing loads until the panel is opened. The graph stays in memory, like History, until the repo is closed.

## Later

These are in the mockup but not built yet:

1. **PR ranges.** Selecting a PR would highlight its commits (`merge-base(base, head)..head`) and show a PR card with checks and review state in the commit pane.
2. **Merged and closed PRs.** These would be labelled on merge commits. F7 only loads open PRs, so this needs another query.
3. **Per-ref show/hide.** An eye on each side-panel row, and a "Custom" scope.
4. **Search in the graph,** by message, author or SHA, dimming the rows that don't match.
5. **Stashes and uncommitted changes as rows,** drawn as a square and a dashed node on HEAD's lane.
6. **Unpushed commits drawn hollow,** like History's ↑ marker.
7. **Stable branch colours.** Colours now follow lanes, so a rebuild can recolour a branch.
8. **Keeping the scroll position** when a stale graph is rebuilt (after a fetch or commit).
9. **Drag and drop** of a branch label to merge or rebase.
