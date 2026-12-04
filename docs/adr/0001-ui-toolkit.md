# ADR 0001: UI toolkit

- **Status:** accepted (provisional until the M0 measurements are recorded)
- **Date:** 2026-12-03

## Context

gh-rustop has to start fast, use little memory and scroll huge lists and
diffs without dropping frames (SPEC §3), first on Ubuntu (Wayland and X11)
and then on Windows 11. SPEC §5.2 names gpui as the toolkit and iced as the
fallback, to be confirmed by the M0 spike.

## Decision

Use **gpui 0.2.2** with **gpui-component 0.5.1**, both pinned exactly in the
workspace `Cargo.toml` and upgraded on purpose once per milestone.

- gpui draws on the GPU (Vulkan via `blade` on Linux, DirectX on Windows),
  supports Wayland and X11, client-side decorations and IME, and has
  `uniform_list` for virtualised lists, which the history list, changes list
  and diff view are built on.
- gpui-component supplies the title bar, inputs, buttons, checkboxes, tabs,
  context menus, resizable panes, the theme system and the tree-sitter
  highlighter used for diff syntax colours.
- The `state` crate has no UI code, so a switch to iced would replace only
  `crates/ui`.

## What was checked

- The app builds and runs on Ubuntu 24.04 under GNOME (Wayland and XWayland).
  A debug build reached the first repo view with data in ~550 ms on a fresh
  profile and ~80 ms warm under X11 (`GH_RUSTOP_READY`).
- Known issue: gpui 0.2.2 pulls `xattr` 0.2.3, which no longer builds against
  current `libc` on Linux; `vendor/xattr` carries a one-constant fix via
  `[patch.crates-io]`.

## Still to do (M0 exit)

- Record the M0 workloads (P8 first history page on the 1.3 M-commit repo,
  P9 scrolling, P10 5,000-line diff) on both reference machines with
  `cargo xtask bench`, and the idle-memory floor of an empty window.
- Run the Ubuntu GPU matrix (§4) and Windows over RDP.
- If any is a blocker, write it down here and switch to iced.
