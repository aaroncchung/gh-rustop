//! Helper modes Git runs (§8.3). None of these start the UI or touch the
//! single-instance socket; they talk to the running UI over the helper
//! endpoint named in the environment.
//!
//! What passes through here (passwords, tokens, messages) is never logged.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use gh_rustop_platform::ipc::{HelperRequest, HelperResponse, helper_call};

const SUBCOMMANDS: &[&str] = &["credential", "sequence-editor", "editor"];

/// Runs a helper mode if `args` asks for one and returns its exit code.
pub fn dispatch(args: &[String]) -> Option<i32> {
    // 1. A helper subcommand always wins.
    match args.get(1).map(String::as_str) {
        Some("credential") => return Some(credential(args.get(2).map(String::as_str).unwrap_or("get"))),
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
    // 2. Askpass: exactly one argument that isn't a subcommand, with the
    //    marker variable (hooks and editors inherit it, hence the checks).
    if std::env::var("GH_RUSTOP_ASKPASS").as_deref() == Ok("1")
        && args.len() == 2
        && !SUBCOMMANDS.contains(&args[1].as_str())
        && !args[1].starts_with("x-github-client:")
        && args[1] != "open"
    {
        return Some(askpass(&args[1]));
    }
    None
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

/// The `git` that started us, so config reads match its version.
fn git_program() -> PathBuf {
    if let Some(p) = std::env::var_os("GIT_EXEC_PATH") {
        let exe = if cfg!(windows) { "git.exe" } else { "git" };
        let candidate = PathBuf::from(p).join(exe);
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("git")
}

fn git_output(args: &[&str]) -> Option<String> {
    let mut cmd = Command::new(git_program());
    cmd.args(args);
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

fn comment_string() -> String {
    git_output(&["config", "core.commentString"]).or_else(|| git_output(&["config", "core.commentChar"])).filter(|c| c != "auto").unwrap_or_else(|| "#".into())
}

fn editor(file: &Path) -> i32 {
    let content = std::fs::read_to_string(file).unwrap_or_default();
    // A message gh-rustop already knows (F6 reword/squash): use it as is, so
    // lines starting with `#` survive (Git runs with commit.cleanup=whitespace).
    if let Some(dir) = std::env::var_os(gh_rustop_git::rebase::MESSAGES_ENV) {
        if let Some(gd) = git_dir() {
            if let Some(m) = gh_rustop_git::rebase::prepared_message(Path::new(&dir), &gd) {
                return if std::fs::write(file, m).is_ok() { 0 } else { 1 };
            }
        }
    }
    let initial = gh_rustop_git::conflict::strip_comments(&content, &comment_string());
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
    use super::dispatch;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn normal_starts_are_not_helpers() {
        // No marker variable is set in tests, so these are normal starts.
        assert_eq!(dispatch(&args(&["gh-rustop"])), None);
        assert_eq!(dispatch(&args(&["gh-rustop", "open", "."])), None);
        assert_eq!(dispatch(&args(&["gh-rustop", "x-github-client://openRepo/https://github.com/a/b"])), None);
    }

    #[test]
    fn helper_subcommands_need_their_arguments() {
        assert_eq!(dispatch(&args(&["gh-rustop", "sequence-editor"])), Some(2));
        assert_eq!(dispatch(&args(&["gh-rustop", "editor"])), Some(2));
    }
}
