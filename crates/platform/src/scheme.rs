//! Registering the `x-github-client` URL scheme (§7.3).
//!
//! gh-rustop never takes the scheme silently: `status()` tells the caller who
//! owns it, and the UI asks before `register()` when another app does.

use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::process::Command;

/// A hidden, user-level entry used only as the link handler. The menu entry
/// installed by the `.deb` (`gh-rustop.desktop`) lists no `MimeType`, so
/// installing the package never makes gh-rustop a handler on its own.
pub const DESKTOP_FILE: &str = "gh-rustop-url-handler.desktop";
const MIME: &str = "x-scheme-handler/x-github-client";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemeOwner {
    Us,
    Nobody,
    /// Another app, e.g. GitHub Desktop (its desktop file or command).
    Other(String),
}

#[cfg(not(windows))]
pub fn status() -> SchemeOwner {
    let out = Command::new("xdg-mime").args(["query", "default", MIME]).output();
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                SchemeOwner::Nobody
            } else if s == DESKTOP_FILE {
                SchemeOwner::Us
            } else {
                SchemeOwner::Other(s)
            }
        }
        Err(_) => SchemeOwner::Nobody,
    }
}

/// Makes gh-rustop the per-user default handler, writing its hidden
/// handler entry first.
#[cfg(not(windows))]
pub fn register(exe: &Path) -> std::io::Result<()> {
    let apps = data_home().join("applications");
    std::fs::create_dir_all(&apps)?;
    std::fs::write(apps.join(DESKTOP_FILE), desktop_entry(exe))?;
    let _ = Command::new("update-desktop-database").arg(&apps).status();
    let st = Command::new("xdg-mime").args(["default", DESKTOP_FILE, MIME]).status()?;
    if st.success() { Ok(()) } else { Err(std::io::Error::other("xdg-mime failed")) }
}

/// Removes gh-rustop from the scheme's default and lists it under
/// `[Removed Associations]` (xdg-mime can't remove a default).
#[cfg(not(windows))]
pub fn unregister() -> std::io::Result<()> {
    let path = config_home().join("mimeapps.list");
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::write(&path, edit_mimeapps(&content))
}

#[cfg(not(windows))]
fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share"))
}

#[cfg(not(windows))]
fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"))
}

#[cfg(not(windows))]
fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn desktop_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=gh-rustop\nComment=Opens \"Open in Desktop\" links in gh-rustop\nExec={} %u\nIcon=gh-rustop\nTerminal=false\nNoDisplay=true\nMimeType={MIME};\nStartupNotify=true\nStartupWMClass=gh-rustop\n",
        desktop_exec_quote(&exe.to_string_lossy())
    )
}

fn desktop_exec_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.to_string()
    } else {
        let mut q = String::from("\"");
        for c in s.chars() {
            if "\"`$\\".contains(c) {
                q.push('\\');
            }
            q.push(c);
        }
        q.push('"');
        q
    }
}

/// Edits mimeapps.list section by section (§7.3).
pub fn edit_mimeapps(content: &str) -> String {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut saw_removed = false;
    let mut added_removed_entry = false;
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            if section == "[Removed Associations]" && !added_removed_entry {
                out.push(format!("{MIME}={DESKTOP_FILE};"));
                added_removed_entry = true;
            }
            section = t.to_string();
            if section == "[Removed Associations]" {
                saw_removed = true;
            }
            out.push(line.to_string());
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            if k.trim() == MIME {
                let rest: Vec<&str> = v.split(';').filter(|x| !x.is_empty() && *x != DESKTOP_FILE).collect();
                match section.as_str() {
                    "[Default Applications]" | "[Added Associations]" => {
                        if !rest.is_empty() {
                            out.push(format!("{MIME}={};", rest.join(";")));
                        }
                        continue;
                    }
                    "[Removed Associations]" => {
                        let mut all = rest.clone();
                        all.push(DESKTOP_FILE);
                        out.push(format!("{MIME}={};", all.join(";")));
                        added_removed_entry = true;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        out.push(line.to_string());
    }
    if section == "[Removed Associations]" && !added_removed_entry {
        out.push(format!("{MIME}={DESKTOP_FILE};"));
        added_removed_entry = true;
    }
    if !saw_removed {
        if !out.is_empty() && !out.last().map(|l| l.is_empty()).unwrap_or(true) {
            out.push(String::new());
        }
        out.push("[Removed Associations]".into());
        out.push(format!("{MIME}={DESKTOP_FILE};"));
    }
    let _ = added_removed_entry;
    let mut s = out.join("\n");
    s.push('\n');
    s
}

#[cfg(windows)]
const KEY: &str = r"HKCU\Software\Classes\x-github-client";

#[cfg(windows)]
fn reg_command() -> Command {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new("reg");
    cmd.stdin(Stdio::null()).creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(windows)]
pub fn status() -> SchemeOwner {
    let out = reg_command().args(["query", &format!(r"{KEY}\shell\open\command"), "/ve"]).output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).to_lowercase();
            if s.contains("gh-rustop") { SchemeOwner::Us } else { SchemeOwner::Other(s.trim().to_string()) }
        }
        _ => SchemeOwner::Nobody,
    }
}

#[cfg(windows)]
pub fn register(exe: &Path) -> std::io::Result<()> {
    use std::process::Stdio;
    let exe = exe.to_string_lossy();
    let cmds: Vec<Vec<String>> = vec![
        vec!["add".into(), KEY.into(), "/ve".into(), "/d".into(), "URL:x-github-client".into(), "/f".into()],
        vec!["add".into(), KEY.into(), "/v".into(), "URL Protocol".into(), "/d".into(), "".into(), "/f".into()],
        vec!["add".into(), format!(r"{KEY}\DefaultIcon"), "/ve".into(), "/d".into(), format!("\"{exe}\",0"), "/f".into()],
        vec!["add".into(), format!(r"{KEY}\shell\open\command"), "/ve".into(), "/d".into(), format!("\"{exe}\" \"%1\""), "/f".into()],
    ];
    for c in cmds {
        let st = reg_command().args(&c).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
        if !st.success() {
            return Err(std::io::Error::other("reg add failed"));
        }
    }
    Ok(())
}

/// Deletes the HKCU key, but only if it still points at gh-rustop.
#[cfg(windows)]
pub fn unregister() -> std::io::Result<()> {
    use std::process::Stdio;
    if status() == SchemeOwner::Us {
        reg_command().args(["delete", KEY, "/f"]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_mimeapps() {
        let input = "[Default Applications]\nx-scheme-handler/x-github-client=gh-rustop-url-handler.desktop;\ntext/plain=gedit.desktop;\n";
        let out = edit_mimeapps(input);
        assert_eq!(
            out,
            "[Default Applications]\ntext/plain=gedit.desktop;\n\n[Removed Associations]\nx-scheme-handler/x-github-client=gh-rustop-url-handler.desktop;\n"
        );
        let input2 = "[Default Applications]\nx-scheme-handler/x-github-client=github-desktop.desktop;gh-rustop-url-handler.desktop;\n[Removed Associations]\ntext/x=y.desktop;\n";
        let out2 = edit_mimeapps(input2);
        assert!(out2.contains("x-scheme-handler/x-github-client=github-desktop.desktop;\n"));
        assert!(out2.ends_with("[Removed Associations]\ntext/x=y.desktop;\nx-scheme-handler/x-github-client=gh-rustop-url-handler.desktop;\n"));
    }

    #[test]
    fn desktop_entry_quotes() {
        let e = desktop_entry(Path::new("/opt/my apps/gh-rustop"));
        assert!(e.contains("Exec=\"/opt/my apps/gh-rustop\" %u"));
        assert!(e.contains("MimeType=x-scheme-handler/x-github-client;"));
    }
}
