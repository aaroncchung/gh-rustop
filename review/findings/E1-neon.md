## Unit E1 — Untrusted input: links, IPC, launching (Gemini 4 Neon)

Reviewed at commit 713dde5 (provider ran `gemini-4-neon-high`). Raw reviewer report,
lightly condensed, not yet verified. Overlap with Sol's E1′ is noted per finding.

### Findings

#### E1-1 · critical · high  (= E1b-1)
- **Where:** crates/platform/src/launch.rs:407-419
- **Defect:** Windows `move_to_trash` interpolates the path into a PowerShell `-Command` single-quoted string, escaping only U+0027. PowerShell also treats U+2018/2019/201A/201B as single-quote delimiters; all are valid NTFS name characters.
- **Scenario:** Remove a repo whose path contains `’` followed by `;` and PowerShell syntax → the string closes early and the rest runs as PowerShell.
- **Spec:** §9.1. **Test:** path with U+2019 and `;`; assert no extra statements (or pass the path out-of-band via env var / `IFileOperation`).

#### E1-2 · critical · high  (⊃ E1b-6, E1b-7)
- **Where:** crates/platform/src/ipc.rs:113-138, :155-165, :295-316
- **Defect:** On Windows the single-instance pipe and `HelperServer` use `create_sync()` with the default pipe DACL (read for Everyone/Anonymous), the instance pipe is named from spoofable `USERNAME` rather than the SID, and there are no read timeouts on listener or forwarding client.
- **Scenario:** (1) Another local user pre-creates `\\.\pipe\gh-rustop-<victim>`; the victim's `create_sync()` gets `PermissionDenied`, is treated as "primary exists", connects to the attacker's pipe without checking the server owner, sends argv/cwd/pid and exits. (2) Another user opens the pipe and idles; the single-threaded `serve` blocks in `read_msg` forever, and so does the forwarder's `read_exact(&mut ack)`.
- **Spec:** §7.4. **Test:** check the pipe DACL grants only the current SID and the name encodes the SID; idle client must not block a second client's ack.

#### E1-3 · high · high  (= E1b-8)
- **Where:** crates/platform/src/url.rs:209-223; crates/state/src/links.rs:150-161
- **Defect:** `resolve_inside` falls back to a lexical `ParentDir` check when `canonicalize` fails (missing leaf, dangling symlink) without canonicalising the deepest existing ancestor.
- **Scenario:** Tracked symlink `link -> ~/.config/autostart` (or `.git/hooks`), or dangling `escape -> ~/.bashrc`; link `?filepath=link/new.desktop` → editor opened on a path outside the repo.
- **Spec:** §7.2. **Test:** `resolve_inside(root, "link/nonexistent.txt")` and `resolve_inside(root, "dangling")` return `None`.

#### E1-4 · high · high  (new)
- **Where:** crates/platform/src/launch.rs:112-114, :263-268
- **Defect:** Windows Terminal is launched as `wt.exe -d <repo path>`. `wt` treats `;` as a subcommand separator, and Rust's Windows arg quoting doesn't escape `;` or quote args without spaces.
- **Scenario:** Repo at `C:\repos\proj;new-tab`, "Open in Terminal" → `wt` splits at `;` and runs the suffix as a new subcommand.
- **Spec:** §9.1. **Test:** wt args for a path containing `;` must not contain it raw; or use `-d .` with `current_dir`.

#### E1-5 · high · high  (new)
- **Where:** crates/platform/src/url.rs:139-160, :183-205
- **Defect:** `validate_filepath` blocks `.git` by exact case-insensitive match only, missing Win32 trailing-dot/space normalisation (`.git.`, `.git `). `parse_github_remote` strips `.git` case-sensitively and `valid_name_component` doesn't reject `.git`, so repo names `.git.git` / `.GIT` pass.
- **Scenario:** Windows link `?filepath=.git./config` opens `.git\config` in the editor. `…/o/.git.git` pre-fills the clone destination as `<folder>/.git`.
- **Spec:** §7.2. **Test:** those inputs are rejected.

#### E1-6 · high · high  (= E1b-12)
- **Where:** crates/platform/src/scheme.rs:79-100
- **Defect:** `desktop_exec_quote` doesn't escape `%` as `%%`, misses the first-pass string-value backslash escaping, and doesn't reject `\n`/`\r`.
- **Scenario:** Exe under `/home/u/100%dev/` → `%` treated as a field code; a newline in the path injects extra `.desktop` keys.
- **Spec:** §7.3. **Test:** `desktop_entry` on a path with `%u`, `"`, `\` and `\n`.

#### E1-7 · high · high  (= E1b-10, plus Linux case)
- **Where:** crates/platform/src/scheme.rs:25-41, :176-186, :208-215; crates/state/src/links.rs:211-215
- **Defect:** Windows `status()` reads only HKCU and decides ownership with `contains("gh-rustop")` over the whole `reg query` output. On Linux, `status()` ignores `xdg-mime` failures and returns `Nobody`.
- **Scenario:** HKLM handler silently overridden; another app under `C:\Users\gh-rustop\…` is reported as ours and deleted on unregister; `xdg-mime` failure → silent registration.
- **Spec:** §7.3. **Test:** mocked `reg query` output → `Other`; check HKCR/HKLM; `xdg-mime` failure must not register.

#### E1-8 · high · high  (≈ E1b-5, plus race)
- **Where:** crates/platform/src/dirs.rs:64-86; crates/platform/src/ipc.rs:94-95, :275-276
- **Defect:** Unix `runtime_dir()` accepts `XDG_RUNTIME_DIR`/`GH_RUSTOP_RUNTIME_DIR` after only `is_dir()` (no absolute/owner/0700 check). The `/tmp/gh-rustop-<uid>` fallback does `exists()` then `create()` without handling `AlreadyExists`. Sockets are bound before `chmod 0600`.
- **Scenario:** `XDG_RUNTIME_DIR=/tmp` (minimal containers/WSL) → another user can pre-create the lock, squat the socket, or connect in the bind→chmod window and send a forged `["open", "/attacker/repo"]`. Two simultaneous first launches → the second exits 1 on `AlreadyExists` instead of forwarding.
- **Spec:** §7.4. **Test:** 0777 tempdir is rejected; two concurrent `runtime_dir()` calls both succeed.

#### E1-9 · medium · high  (= E1b-9 + E1b-2)
- **Where:** crates/state/src/links.rs:137-181
- **Defect:** `run_followup` starts the checkout asynchronously then runs `filepath` immediately; `checkout_pull_ref` force-fetches into `refs/heads/pr/N` with no backup.
- **Spec:** §7.1, §9.3. **Test:** see E1b-9 / X-2.

#### E1-10 · medium · high  (new)
- **Where:** crates/platform/src/url.rs:265-299, :336-342; crates/platform/src/launch.rs:324-336
- **Defect:** `normalize_remote`/`owner_repo_of` don't run `valid_name_component` on owner/repo; `launch::open_url` checks only `starts_with("https://")`.
- **Scenario:** Repo config `url = https://github.com/o/..` or `…/o/r?foo=bar#` or `…/o/r" --flag` → owner/repo interpolated into authenticated `api.github.com/repos/{o}/{n}/…` requests (path/query injection) and into browser URLs with quotes/control chars.
- **Spec:** §7.2, §9.1. **Test:** those return `None`; `open_url("https://github.com/o/r\nfoo")` errors.

#### E1-11 · medium · high  (new)
- **Where:** crates/platform/src/ipc.rs:22-32, :279-291, :302-314
- **Defect:** `HelperServer` spawns an unbounded thread per connection with no read timeout; `read_msg` allocates `vec![0; n]` for an untrusted length prefix up to 16 MiB before reading.
- **Scenario:** Any client that can connect (any local user on Windows, per E1-2) sends a 16 MiB length and stalls, repeatedly → 16 MiB and one thread leaked per connection, no token needed.
- **Spec:** §7.4, §8.3. **Test:** send a 16 MiB header with no body; server times out and frees.

#### E1-12 · medium · high  (= E1b-11)
- **Where:** crates/app/src/main.rs:89-94; crates/platform/src/ipc.rs:114-138
- **Defect:** The forwarded activation token and pid are dropped before the UI; Windows never calls `AllowSetForegroundWindow` for the primary.
- **Spec:** §7.4 steps 3-4.

#### E1-13 · medium · high  (new)
- **Where:** crates/app/src/main.rs:10, :47-77
- **Defect:** Windows release builds use `windows_subsystem = "windows"` but never `AttachConsole(ATTACH_PARENT_PROCESS)`.
- **Scenario:** `gh-rustop --help` / `--version` / a failing `open` from PowerShell prints nothing.
- **Spec:** §11.1. **Test:** run a release build with `--version` from a console and check stdout.

#### E1-14 · low · high  (new)
- **Where:** crates/platform/src/dirs.rs:17-21; crates/platform/src/scheme.rs:65-72
- **Defect:** Empty (and, for XDG, relative) `GH_RUSTOP_HOME`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME` are accepted instead of ignored.
- **Scenario:** `XDG_CONFIG_HOME=""` → `mimeapps.list` written into the current directory; `GH_RUSTOP_HOME=""` → data in cwd.
- **Spec:** §5.8, §7.3. **Test:** those values fall back to defaults.

### Test gaps
- `dirs.rs` has no tests (`GH_RUSTOP_HOME`, `runtime_dir()` ownership/permissions, concurrent creation).
- Windows IPC and scheme registration untested (`ipc.rs` tests are `cfg(all(test, unix))`).
- `launch.rs`: no tests for `move_to_trash`, `open_terminal`, `open_url`.
- `url.rs`: no negative tests for missing targets under symlinks, dangling symlinks, `.git.`/`.git `, `.git.git`/`.GIT`, malformed remotes in `owner_repo_of`.
- `links.rs`: only `parse_launch` is tested; not the confirmation flow, follow-up ordering, `checkout_pull_ref` or `check_scheme`.

### Files reviewed
crates/platform/src/{url,scheme,ipc,launch,dirs}.rs, crates/state/src/links.rs, crates/app/src/main.rs — all reviewed.
