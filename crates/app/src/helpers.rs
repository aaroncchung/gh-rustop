//! Helper modes Git runs (§8.3). None of these start the UI or touch the
//! single-instance socket; they talk to the running UI over the helper
//! endpoint named in the environment.
//!
//! What passes through here (passwords, tokens, messages) is never logged.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gh_rustop_platform::ipc::{HelperRequest, HelperResponse, helper_call};

const SUBCOMMANDS: &[&str] = &["credential", "sequence-editor", "editor"];

/// Set by `GitRunner` next to `GIT_ASKPASS`/`SSH_ASKPASS` (§8.3).
const ASKPASS_MARKER: &str = "GH_RUSTOP_ASKPASS";

/// Runs a helper mode if `args` asks for one and returns its exit code.
/// `args` come from `args_os`, so a non-UTF-8 argument never panics (R-81).
pub fn dispatch(args: &[OsString]) -> Option<i32> {
    dispatch_with(args, std::env::var_os(ASKPASS_MARKER).is_some_and(|v| v == "1"))
}

fn dispatch_with(args: &[OsString], askpass_marker: bool) -> Option<i32> {
    // 1. A helper subcommand always wins.
    match args.get(1).and_then(|a| a.to_str()) {
        Some("credential") => return Some(credential(&args.get(2).map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|| "get".into()))),
        Some("sequence-editor") => {
            let (Some(plan), Some(todo)) = (args.get(2), args.get(3)) else { return Some(2) };
            return Some(match gh_rustop_git::rebase::sequence_editor_main(Path::new(plan), Path::new(todo)) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("gh-rustop: couldn't write the rebase plan: {e}");
                    1
                }
            });
        }
        Some("editor") => {
            let Some(file) = args.get(2) else { return Some(2) };
            return Some(editor(Path::new(file)));
        }
        _ => {}
    }
    // 2. Askpass: Git and OpenSSH run `GIT_ASKPASS`/`SSH_ASKPASS` as one
    //    program path with the prompt as its only argument, so askpass can't
    //    have a subcommand (§8.3). Hooks and editors inherit the marker, so
    //    an argument a person or script would pass instead is a normal start.
    if askpass_marker && args.len() == 2 && is_askpass_prompt(&args[1]) {
        return Some(askpass(&args[1].to_string_lossy()));
    }
    None
}

/// Whether `arg` can be an askpass prompt rather than one of our own
/// arguments: no Git or SSH prompt is an option (`--version`, R-81), a
/// helper subcommand, `open`, `help` or an `x-github-client:` link.
fn is_askpass_prompt(arg: &OsStr) -> bool {
    let a = arg.to_string_lossy();
    !(a.starts_with('-') || SUBCOMMANDS.contains(&&*a) || a == "open" || a == "help" || a.starts_with("x-github-client:"))
}

fn credential(action: &str) -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    // Anything other than an answer means "no credentials from us": Git then
    // asks the next helper (or fails). Never an error exit for `get`.
    if let Ok(HelperResponse::Text(t)) = helper_call(HelperRequest::Credential { action: action.to_string(), input }) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(t.as_bytes());
        let _ = out.flush();
    }
    0
}

fn askpass(prompt: &str) -> i32 {
    match helper_call(HelperRequest::Askpass { prompt: prompt.to_string() }) {
        Ok(HelperResponse::Text(t)) => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{t}");
            let _ = out.flush();
            0
        }
        _ => 1,
    }
}

/// The `git` that started us, so config reads match its version: the exact
/// one gh-rustop ran (`GH_RUSTOP_GIT_EXE`), else the one in Git's exec path;
/// otherwise the one `GitRunner` would find, never a bare `git` from the
/// current folder (R-130).
fn git_program() -> PathBuf {
    if let Some(p) = std::env::var_os(gh_rustop_git::runner::GIT_EXE_ENV).map(PathBuf::from) {
        if p.is_absolute() && p.is_file() {
            return p;
        }
    }
    if let Some(p) = std::env::var_os("GIT_EXEC_PATH") {
        let exe = if cfg!(windows) { "git.exe" } else { "git" };
        let candidate = PathBuf::from(p).join(exe);
        if candidate.is_file() {
            return candidate;
        }
    }
    gh_rustop_git::GitRunner::find(None).map(|r| r.git_path().to_path_buf()).unwrap_or_else(|| PathBuf::from("git"))
}

/// Runs a read-only `git` command in Git's own environment (so it reads the
/// config of the repository Git is working on), with no prompts.
fn git_output(args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(git_program());
    cmd.args(args).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string()).filter(|s| !s.is_empty())
}

fn git_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("GIT_DIR") {
        let p = PathBuf::from(d);
        return Some(if p.is_absolute() { p } else { std::env::current_dir().ok()?.join(p) });
    }
    git_output(&["rev-parse", "--absolute-git-dir"]).map(PathBuf::from)
}

/// The comment string Git used in `template` (§8.3).
fn comment_string(template: &str) -> String {
    let version = git_output(&["version"]).and_then(|v| gh_rustop_git::runner::GitVersion::parse(&v));
    let setting = git_output(&["config", "--get-regexp", comment_setting_keys(version)]).and_then(|out| last_comment_setting(&out));
    resolve_comment(setting.as_deref(), template)
}

/// `core.commentString` is new in Git 2.45; older Git ignores it (R-56).
/// An unknown version reads both, as a current Git would.
fn comment_setting_keys(version: Option<gh_rustop_git::runner::GitVersion>) -> &'static str {
    const COMMENT_STRING: gh_rustop_git::runner::GitVersion = gh_rustop_git::runner::GitVersion { major: 2, minor: 45, patch: 0 };
    match version {
        Some(v) if v < COMMENT_STRING => r"^core\.commentchar$",
        _ => r"^core\.comment(char|string)$",
    }
}

/// `core.commentChar` and `core.commentString` are one setting under two
/// names, so the one set last wins; `auto` in either doesn't hide the other
/// (R-56). `out` is `git config --get-regexp` output, in config order.
fn last_comment_setting(out: &str) -> Option<String> {
    out.lines().filter_map(|l| l.split_once(' ').map(|(_, v)| v.to_string())).rfind(|v| !v.is_empty())
}

fn resolve_comment(setting: Option<&str>, template: &str) -> String {
    match setting {
        Some("auto") => auto_comment(template),
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "#".into(),
    }
}

/// The characters Git tries, in order, for `core.commentChar=auto`.
const AUTO_CANDIDATES: &str = "#;@!$%^&|:";

/// The comment character Git picked for `core.commentChar=auto` (R-56).
///
/// Git (`adjust_comment_line_char`) uses `#` unless the message contains
/// one, otherwise the first candidate that starts no line of the message,
/// and then appends its comment block with it. So, reading from the bottom:
///
/// 1. a `-v` scissors line, or Git's trailing comment block (lines that are
///    blank or start with the candidate, through to the end) holding its
///    hint ("Please enter the commit message ... Lines starting with ';'
///    will be ignored"), gives the candidate, if Git could have picked it
///    for the message above the block;
/// 2. otherwise there's no comment block (`--no-status`): Git's own pick for
///    the whole text, which by definition starts none of its lines, so no
///    line of the message is stripped.
fn auto_comment(template: &str) -> String {
    let lines: Vec<&str> = template.lines().collect();
    for c in AUTO_CANDIDATES.chars() {
        if lines.iter().any(|l| l.strip_prefix(c).is_some_and(|rest| rest.trim() == gh_rustop_git::conflict::SCISSORS_LINE)) {
            return c.to_string();
        }
        let start = lines.iter().rposition(|l| !(l.trim().is_empty() || l.starts_with(c))).map_or(0, |i| i + 1);
        let (message, block) = lines.split_at(start);
        let quoted = format!("'{c}'");
        let hint = block.iter().any(|l| l.starts_with(c) && l.contains("Please enter"))
            && block.iter().any(|l| l.starts_with(c) && l.contains(&quoted) && l.contains("will be ignored"));
        if hint && auto_pick(message) == c {
            return c.to_string();
        }
    }
    auto_pick(&lines).to_string()
}

/// Git's `core.commentChar=auto` pick for a message.
fn auto_pick(lines: &[&str]) -> char {
    if !lines.iter().any(|l| l.contains('#')) {
        return '#';
    }
    AUTO_CANDIDATES.chars().find(|c| !lines.iter().any(|l| l.starts_with(*c))).unwrap_or('#')
}

/// Git's message file, decoded lossily so a non-UTF-8 message isn't
/// replaced with an empty one (R-78).
fn read_message(file: &Path) -> String {
    std::fs::read(file).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn editor(file: &Path) -> i32 {
    let content = read_message(file);
    // A message gh-rustop already knows (F6 reword/squash): use it as is, so
    // lines starting with `#` survive (Git runs with commit.cleanup=whitespace).
    if let Some(dir) = std::env::var_os(gh_rustop_git::rebase::MESSAGES_ENV) {
        if let Some(gd) = git_dir() {
            if let Some(m) = gh_rustop_git::rebase::prepared_message(Path::new(&dir), &gd) {
                return if std::fs::write(file, m).is_ok() { 0 } else { 1 };
            }
        }
    }
    let initial = gh_rustop_git::conflict::strip_comments(&content, &comment_string(&content));
    let file_name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match helper_call(HelperRequest::Editor { initial, file_name }) {
        Ok(HelperResponse::Text(m)) => {
            if std::fs::write(file, m).is_ok() {
                0
            } else {
                1
            }
        }
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn normal_starts_are_not_helpers() {
        for marker in [false, true] {
            assert_eq!(dispatch_with(&args(&["gh-rustop"]), marker), None);
            assert_eq!(dispatch_with(&args(&["gh-rustop", "open", "."]), marker), None);
            assert_eq!(dispatch_with(&args(&["gh-rustop", "x-github-client://openRepo/https://github.com/a/b"]), marker), None);
        }
    }

    // R-81: a hook that inherited the askpass marker runs `gh-rustop --version`.
    #[test]
    fn inherited_askpass_marker_does_not_hijack_options() {
        for a in ["--version", "-V", "--help", "-h", "help", "open", "editor"] {
            assert!(!is_askpass_prompt(OsStr::new(a)), "{a}");
        }
        assert_eq!(dispatch_with(&args(&["gh-rustop", "--version"]), true), None);
        assert_eq!(dispatch_with(&args(&["gh-rustop", "help"]), true), None);
        for prompt in ["Password for 'https://u@example.com': ", "Enter passphrase for key '/home/u/.ssh/id_ed25519': ", "(u@h) Password: "] {
            assert!(is_askpass_prompt(OsStr::new(prompt)), "{prompt}");
        }
        // No helper endpoint in tests, so the askpass call itself fails.
        assert_eq!(dispatch_with(&args(&["gh-rustop", "Username for 'https://example.com': "]), true), Some(1));
        assert_eq!(dispatch_with(&args(&["gh-rustop", "Username for 'https://example.com': "]), false), None);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_do_not_panic() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'x', 0xff]);
        assert_eq!(dispatch_with(&[OsString::from("gh-rustop"), bad.clone()], false), None);
        assert_eq!(dispatch_with(&[OsString::from("gh-rustop"), OsString::from("editor")], false), Some(2));
        assert_eq!(dispatch_with(&[OsString::from("gh-rustop"), bad], true), Some(1));
    }

    #[test]
    fn helper_subcommands_need_their_arguments() {
        assert_eq!(dispatch_with(&args(&["gh-rustop", "sequence-editor"]), false), Some(2));
        assert_eq!(dispatch_with(&args(&["gh-rustop", "editor"]), true), Some(2));
    }

    // R-56: Git picked `;` because the message has a `#123` line.
    #[test]
    fn comment_char_auto_follows_the_template() {
        let template = "#123 fix the thing\n\n; Please enter the commit message for your changes. Lines starting\n; with ';' will be ignored, and an empty message aborts the commit.\n;\n; On branch main\n";
        assert_eq!(resolve_comment(Some("auto"), template), ";");
        assert_eq!(gh_rustop_git::conflict::strip_comments(template, &resolve_comment(Some("auto"), template)), "#123 fix the thing");

        // No `#` in the message: Git keeps `#`.
        let plain = "fix\n\n# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored.\n";
        assert_eq!(resolve_comment(Some("auto"), plain), "#");

        // No comment block (`--no-status`): Git's pick strips no line.
        for message in ["#1 a\n;2 b\n@ user line\n", "#1 a\n; user line\n", "#1 a\n@ x\n", "fix\n#123\n", ""] {
            let c = auto_comment(message);
            assert_eq!(gh_rustop_git::conflict::strip_comments(message, &c), message.trim_end(), "{message:?} with {c:?}");
        }
        assert_eq!(auto_comment("#1 a\n; user line\n"), "@");
        assert_eq!(auto_comment("fix\n"), "#");
        assert_eq!(auto_comment(""), "#");
    }

    // R-56: a user line near the top that looks like Git's hint doesn't win
    // over the real comment block at the bottom.
    #[test]
    fn comment_char_auto_reads_the_block_at_the_bottom() {
        let template = "#1 fix\n; Lines starting with ';' will be ignored, says the doc\n@x\n\n! Please enter the commit message for your changes. Lines starting\n! with '!' will be ignored, and an empty message aborts the commit.\n!\n! On branch main\n";
        assert_eq!(auto_comment(template), "!");
        assert_eq!(gh_rustop_git::conflict::strip_comments(template, "!"), "#1 fix\n; Lines starting with ';' will be ignored, says the doc\n@x");
        // A hint-looking last line without Git's block (`--no-status`).
        let message = "#1 fix\n; Lines starting with ';' will be ignored\n";
        assert_eq!(auto_comment(message), "@");
        // `commit -v`: the diff below the scissors line isn't comments.
        let verbose = "#1 fix\n\n; Please enter the commit message for your changes. Lines starting\n; with ';' will be ignored.\n; ------------------------ >8 ------------------------\n; Do not modify or remove the line above.\ndiff --git a/x b/x\n+#y\n";
        assert_eq!(auto_comment(verbose), ";");
        assert_eq!(gh_rustop_git::conflict::strip_comments(verbose, ";"), "#1 fix");
    }

    // R-56: Git 2.43 and 2.44 ignore `core.commentString`.
    #[test]
    fn comment_string_needs_git_2_45() {
        use gh_rustop_git::runner::GitVersion;
        let v = |minor| Some(GitVersion { major: 2, minor, patch: 0 });
        assert_eq!(comment_setting_keys(v(43)), r"^core\.commentchar$");
        assert_eq!(comment_setting_keys(v(44)), r"^core\.commentchar$");
        assert_eq!(comment_setting_keys(v(45)), r"^core\.comment(char|string)$");
        assert_eq!(comment_setting_keys(None), r"^core\.comment(char|string)$");
    }

    #[test]
    fn comment_char_and_string_are_one_setting() {
        assert_eq!(last_comment_setting("core.commentchar ;\ncore.commentstring auto").as_deref(), Some("auto"));
        assert_eq!(last_comment_setting("core.commentstring auto\ncore.commentchar ;").as_deref(), Some(";"));
        assert_eq!(last_comment_setting("core.commentstring //").as_deref(), Some("//"));
        assert_eq!(last_comment_setting(""), None);
        assert_eq!(resolve_comment(Some("//"), "x"), "//");
        assert_eq!(resolve_comment(None, "; x"), "#");
    }

    // R-78: a Latin-1 message isn't emptied.
    #[test]
    fn non_utf8_messages_are_read_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("COMMIT_EDITMSG");
        std::fs::write(&f, b"caf\xe9 fix\n# comment\n").unwrap();
        let m = read_message(&f);
        assert_eq!(gh_rustop_git::conflict::strip_comments(&m, "#"), "caf\u{FFFD} fix");
    }
}
