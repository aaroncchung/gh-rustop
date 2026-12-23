# Release checklist

Run before tagging each release (SPEC §12, "Manual"). Tick every row on both
operating systems unless it says otherwise.

Push the `v*` tag as soon as the commit is on `main`. There's no need to wait for
CI: the release waits for that run and publishes its packages.

## Build

- [ ] `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` pass on Ubuntu and Windows
- [ ] `cargo about generate` output reviewed and shipped with THIRD_PARTY_LICENSES
- [ ] Version bumped in the workspace `Cargo.toml` and `packaging/linux/io.github.gh_rustop.metainfo.xml`
- [ ] Release profile build; installer ≤ 35 MB (P13)
- [ ] Windows: `.pdb` kept with the release artefacts

## "Open in Desktop" links (§7.4)

With gh-rustop running, and again with it closed:

- [ ] Ubuntu, Wayland: Firefox (snap), Chromium (snap), Google Chrome (.deb)
- [ ] Ubuntu, X11: Firefox (snap), Chromium (snap), Google Chrome (.deb)
- [ ] Windows: Edge, Chrome, Firefox
- [ ] The existing window comes to the front with the right repo selected in ≤ 300 ms
- [ ] With GitHub Desktop (or the Linux fork) installed and owning the scheme, gh-rustop asks and never takes it silently
- [ ] An unknown repo opens the clone dialog and nothing is cloned without confirming

## Ubuntu

- [ ] GPU matrix (§4): Intel iGPU (Mesa), AMD (Mesa), NVIDIA proprietary on Wayland, a VM without Vulkan (lavapipe)
- [ ] IBus input (e.g. Japanese/Chinese) in the commit message box
- [ ] Mixed-DPI monitors and fractional scaling (125 %, 150 %)
- [ ] Fresh install from the apt repository; `apt upgrade` picks up the new version
- [ ] Update check is skipped when installed from the apt repository

## Windows

- [ ] Per-user installer: no admin prompt; Start menu shortcut; uninstall removes the scheme registration if it still points at gh-rustop
- [ ] No console window from the Start menu or a link
- [ ] Over RDP

## No Git

- [ ] On a system without Git, the first-run screen explains what to install and "Check again" works after installing

## Performance

- [ ] `cargo xtask bench` on both reference machines; results committed under `bench/results/` and `bench/README.md` regenerated
- [ ] Every P target for the milestone is green
