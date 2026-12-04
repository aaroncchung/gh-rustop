## Unit A — Running Git (Gemini 4 Neon)

Reviewed at commit 713dde5 (provider ran `gemini-4-neon-high`). Raw reviewer report,
condensed, not yet verified.

### Findings

#### A-1 · high · high
- **Where:** crates/git/src/errors.rs:155-158 (also :110; crates/git/src/ops.rs:632-635)
- **Defect:** `classify()` matches `detected dubious ownership in repository at '` anywhere in stderr, including `remote:` lines, and extracts the quoted path without requiring a local `fatal:` line or rejecting `*`. The friendly message also doesn't show the path (§9.1 says it must).
- **Scenario:** A malicious server prints `remote: detected dubious ownership in repository at '*'` on fetch/push/clone → "Trust this folder" runs `git config --global --add safe.directory *`, disabling the ownership check for every repo on the machine.
- **Spec:** §9.1, §5.4. **Test:** `classify("remote: ... at '*'\nfatal: Could not read from remote repository.", "")` must not return `DubiousOwnership(Some("*"))`; the real message must include the path.

#### A-2 · high · high
- **Where:** crates/git/src/runner.rs:302-308 (and :267-317)
- **Defect:** `run()` awaits `stdout.read_to_end()` before `child.wait()` and the stderr task to EOF, with no deadline after exit.
- **Scenario:** A grandchild that inherits the pipes and outlives git (SSH `ControlPersist` master, backgrounded hook, gpg-agent, fsmonitor daemon) keeps them open → `run()` hangs forever and the repo's write queue deadlocks.
- **Spec:** §5.3, §5.4. **Test:** hook spawning `sleep 30 &` with inherited stdio; `run()` returns promptly.

#### A-3 · high · high
- **Where:** crates/git/src/runner.rs:241, :272-301
- **Defect:** Cancellation relies only on `kill_on_drop(true)` (no process group / Job Object), and the stdin/stderr `JoinHandle`s are dropped without `abort()`.
- **Scenario:** Cancelling an outdated read or network op kills only `git`; `git-remote-https`, `ssh`, `git-lfs`, filters, `pack-objects` keep running, and the detached stderr task keeps calling the cancelled op's progress callback.
- **Spec:** §5.3. **Test:** drop `run()` on a command whose child keeps writing progress; assert the child dies and callbacks stop.

#### A-4 · high · high
- **Where:** crates/app/src/helpers.rs:107-109, :122
- **Defect:** `comment_string()` ignores `core.commentChar = auto` / `core.commentString = auto` and falls back to `#`; the `!= "auto"` filter applied after `.or_else` lets `commentString = auto` hide a configured `commentChar`.
- **Scenario:** With `commentChar = auto`, squash/reword a message with a `#123` line → Git uses `;`; the helper strips the user's `#123` lines and keeps Git's `; Please enter...` lines, which are committed verbatim (Git runs with `commit.cleanup=whitespace`).
- **Spec:** §8.3. **Test:** that config and file; `#123 fix` kept, `;` lines stripped.

#### A-5 · medium · high
- **Where:** crates/git/src/repo.rs:69-85; crates/git/src/runner.rs:332-337
- **Defect:** Windows `dunce_canonicalize` keeps `\\?\` for UNC and ≥260-char paths, and `sh_quote_path` turns `\` into `/`, producing `//?/UNC/...` which Win32 doesn't recognise.
- **Scenario:** Repo on `\\server\share\repo` or a long path → `GIT_SEQUENCE_EDITOR` gets an unreadable plan path; every F6 rebase fails.
- **Spec:** §8.3, §5.1.

#### A-6 · medium · high
- **Where:** crates/git/src/repo.rs:96-116
- **Defect:** `check_format()` returns `None` at the first valueless boolean key in `[extensions]` (`split_once('=')?`), doesn't strip quotes or inline comments, rejects `relativeWorktrees` (supported by gix 0.91), ignores `repositoryformatversion`.
- **Scenario:** `[extensions] worktreeConfig` followed by `refStorage = reftable` (or quoted/commented value) → reftable repo let through to gix. Git 2.48+ repo with `relativeWorktrees = true` wrongly refused.
- **Spec:** §5.1, §5.4.

#### A-7 · medium · high
- **Where:** crates/git/src/errors.rs:155-158
- **Defect:** Dubious-ownership path extraction uses `split('\'').next()`, truncating paths containing `'`.
- **Scenario:** `C:/Users/O'Brien/repo` → "Trust this folder" trusts `C:/Users/O`; the repo stays untrusted.
- **Spec:** §9.1.

#### A-8 · medium · high
- **Where:** crates/git/src/errors.rs:171 (also :111, :138)
- **Defect:** `IndexLocked` matches `Unable to create` + `.lock`, so every lock file and non-"File exists" error (e.g. Permission denied) becomes "index.lock exists".
- **Scenario:** `packed-refs.lock` or `refs/heads/main.lock` exists → app offers "Remove index.lock" (deletes the wrong file).
- **Spec:** §5.4. **Test:** those stderr samples must not classify as `IndexLocked`.

#### A-9 · medium · high
- **Where:** crates/git/src/errors.rs:169
- **Defect:** `PushRejectedNonFastForward` matches any `Updates were rejected because`.
- **Scenario:** pushing an existing tag ("the tag already exists in the remote") → told to pull first.
- **Spec:** §5.4.

#### A-10 · medium · high
- **Where:** crates/git/src/progress.rs:67-100
- **Defect:** `parse_line()` returns `Some(Progress)` for any line with `:` and `%` even when the number doesn't parse, and accepts any `prefix: <int>` line.
- **Scenario:** `fatal: unable to access 'https://github.com/org/my%20repo.git/'` or `remote: visit https://x/a%20b` overwrite the progress label with bogus phases.
- **Spec:** §5.3, §5.4.

#### A-11 · medium · high
- **Where:** crates/app/src/helpers.rs:112
- **Defect:** `editor()` reads the edit file with `read_to_string(..).unwrap_or_default()`; any invalid UTF-8 byte empties it.
- **Scenario:** latin1 commit message, or non-UTF-8 filename in the `# modified:` block → in-app editor opens blank.
- **Spec:** §8.3.

#### A-12 · medium · high
- **Where:** crates/git/src/runner.rs:348-359, :381-399
- **Defect:** Windows `find_git()` skips the process `PATH` whenever the registry PATH is readable, and decodes `reg.exe` output as UTF-8 though it's in the OEM codepage. Unix checks `is_file()` but not the execute bit.
- **Scenario:** Windows user `José` → registry PATH garbled, Git installed only in process PATH (Scoop/MSYS2) never found. Ubuntu: a non-executable `git` file earlier in PATH shadows `/usr/bin/git`.
- **Spec:** §5.4.

#### A-13 · medium · high
- **Where:** crates/git/src/runner.rs:270, :289, :303, :309-310
- **Defect:** Every `spawn()` error becomes `GitNotFound`; stdout/stderr read errors are ignored (truncated output returned as `Ok`); signal termination becomes `exit_code: -1` with no signal info.
- **Scenario:** repo folder deleted/unmounted while open → "Git couldn't be found". OOM kill → "Git said: " with nothing.
- **Spec:** §5.4.

#### A-14 · medium · high  (overlaps E1b-13)
- **Where:** crates/app/src/helpers.rs:16, :38-45; crates/app/src/main.rs:40
- **Defect:** With inherited `GH_RUSTOP_ASKPASS=1`, `dispatch()` treats any single argument as an askpass prompt unless it's lowercase `x-github-client:`, `open` or a subcommand — `--help`, `--version`, uppercase scheme URLs fall through. Args come from `env::args()`, which panics on non-UTF-8.
- **Scenario:** a hook running `gh-rustop --version` pops a password dialog titled "--version". Git calling `gh-rustop editor <file>` in a non-UTF-8 repo path panics and aborts the Git operation.
- **Spec:** §8.3.

#### A-15 · low · high
- **Where:** crates/git/src/runner.rs:222-228
- **Defect:** `GIT_EDITOR`, `GIT_ASKPASS`, `SSH_ASKPASS`, `SSH_ASKPASS_REQUIRE` are set only when a helper is configured; otherwise they're inherited.
- **Scenario:** `HelperServer::start()` fails at startup → `rebase --continue` runs the user's terminal editor or `vi` and hangs.
- **Spec:** §5.4.

### Test gaps
- `runner.rs`: no tests for spawning, `pathspecs_stdin` (empty list, `[`/`:`/leading `-`), `ok_codes`, drop-cancellation, stderr progress streaming.
- `find_git()`: no tests for configured-path precedence, non-executable `git`, Windows registry lookup / `expand_env`.
- `helpers.rs`: no tests for `askpass`, `credential`, `editor` (prepared messages, comment char, non-UTF-8), or `dispatch` with `GH_RUSTOP_ASKPASS=1`.
- `errors.rs`: no adversarial tests (`remote:` spoofing, apostrophes, non-index locks, tag push rejection, real hook/SSH-signing stderr).
- `guard.rs`/`repo.rs`: nothing asserts the UI-thread guard fires (`discover`, `check_format`, `GitRunner::find` don't call it); `check_format` lacks tests for valueless keys, quoted/commented values, `relativeWorktrees`.

### Files reviewed
crates/git/src/{runner,errors,progress,repo,guard,lib}.rs, crates/app/src/helpers.rs — all reviewed.
