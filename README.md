# gh-rustop

A fast, lightweight native Git client for Ubuntu and Windows 11, written in
Rust, with a familiar GitHub workflow and support for GitHub.com's "Open in
Desktop" links. Not affiliated with or endorsed by GitHub.

See [SPEC.md](SPEC.md) for the full specification.

## Features

- **Changes:** tick files or individual lines (click or drag in the diff
  gutter, or click a hunk header) and commit exactly that; amend, undo the
  last commit, co-authors, discard with a backup you can recover, ignore.
- **AI summaries:** choose a provider and model in Settings → AI summaries.
  Only **Generate message** sends checked changes, nearby lines and recent
  commit titles for an editable draft.
  See the [AI summary privacy policy](docs/ai-summary-privacy.txt).
- **Diffs:** unified or split, syntax colours, word highlights, expand
  context, large-diff guard, image previews.
- **History:** virtualised list over a streaming walk, search, commit
  details with signature checks, rename-aware file history and line-by-line
  blame, including the blame before a given commit. Use the file icon in
  History or right-click a file to inspect its committed version.
  Create branch/tag, checkout, revert, reset, reword, squash,
  reorder and cherry-pick, each with **Undo** backed by backup refs.
- **Branches:** switch (leave or bring your changes), create, rename,
  delete, merge, squash-merge, rebase, compare, stashes.
- **Sync:** fetch, pull (asks how to handle diverged branches), push, force
  push with lease, publish branch and repository.
- **Conflicts:** banner with Continue/Abort/Skip, use-a-side, merge tool,
  in-app commit-message editor for Git.
- **GitHub:** Device Flow or token sign-in (token kept in the system
  keychain), clone list, PR checkout including forks, checks with re-run.
- **Pull requests:** create, review (line comments, replies, approve or request
  changes), merge, close, and edit the title, description, labels and
  reviewers.
- **Links:** `x-github-client://` "Open in Desktop" links and
  `gh-rustop open <path-or-url>`; never clones or takes over the URL scheme
  without asking. Right-click a file or a line to copy its GitHub permalink.
- Command palette (`Ctrl+Shift+P`), configurable shortcuts (`keymap.toml`),
  light/dark/system theme.

## Building

Requires Rust (stable, edition 2024) and Git ≥ 2.43 at runtime.

Ubuntu 24.04 build dependencies:

```sh
sudo apt install build-essential pkg-config libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libvulkan-dev libx11-xcb-dev libxcb1-dev libfontconfig1-dev \
  libfreetype-dev libdbus-1-dev
```

Windows 11: the MSVC toolchain (Visual Studio Build Tools).

```sh
cargo run                      # debug build of the app
cargo build --release          # release build (fat LTO; slow)
cargo test --workspace
cargo deb -p gh-rustop         # Ubuntu package (needs `cargo install cargo-deb`)
```

### Development switches

| Variable | Effect |
|---|---|
| `GH_RUSTOP_HOME=<dir>` | Keep settings, database and logs under one folder |
| `GH_RUSTOP_NO_OS_INTEGRATION=1` | Skip URL-scheme registration, keychain and the update check |
| `GH_RUSTOP_LOG=<filter>` | Log filter (e.g. `debug`), overriding Settings › Advanced |
| `GH_RUSTOP_LOG_STDERR=1` | Also print log lines to stderr |
| `GH_RUSTOP_OAUTH_CLIENT_ID=<id>` | Use your own GitHub OAuth App (Device Flow enabled) for browser sign-in instead of gh-rustop's. Read at build time, then at runtime |

## Layout

| Crate | What |
|---|---|
| `crates/app` | The `gh-rustop` binary: startup, Git helper modes, single instance, logging, crash reports |
| `crates/ui` | The gpui window |
| `crates/state` | Controller: actions in, `AppState` snapshots out; no UI code |
| `crates/git` | Git backend: gix for reads, the Git CLI for writes |
| `crates/github` | GitHub REST/GraphQL client and Device Flow |
| `crates/store` | Settings file and SQLite database |
| `crates/platform` | Paths, IPC, keychain, URL scheme, launching tools |
| `crates/bench` | Performance measurements (`cargo xtask bench`, see `bench/README.md`) |

## Licence

MIT, see [LICENSE](LICENSE). Third-party notices are in
[THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES).
