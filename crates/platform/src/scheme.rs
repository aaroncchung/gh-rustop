//! Registering the `x-github-client` URL scheme (§7.3).
//!
//! gh-rustop never takes the scheme silently: `status()` tells the caller who
//! owns it, and the UI asks before `register()` when another app does.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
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
    /// The query failed, so the owner isn't known (R-53). Never registered
    /// over: that could take the scheme from another app silently.
    Unknown(String),
}

/// Who handles `x-github-client` links. `exe` is this gh-rustop, compared
/// against the registered command on Windows.
#[cfg(not(windows))]
pub fn status(exe: &Path) -> SchemeOwner {
    let _ = exe;
    match xdg_mime() {
        Ok(mut cmd) => owner_from_xdg_mime(cmd.args(["query", "default", MIME]).output()),
        Err(e) => SchemeOwner::Unknown(format!("couldn't find the XDG folders: {e}")),
    }
}

/// `xdg-mime` with `XDG_CONFIG_HOME` and `XDG_DATA_HOME` pinned to the
/// absolute folders gh-rustop uses itself (R-133). `xdg-mime` would honor an
/// empty or relative value (or a relative `HOME`) and write `mimeapps.list`
/// under the working directory.
#[cfg(not(windows))]
fn xdg_mime() -> io::Result<Command> {
    Ok(xdg_mime_command(config_home()?, data_home()?))
}

#[cfg(not(windows))]
fn xdg_mime_command(config: PathBuf, data: PathBuf) -> Command {
    let mut cmd = Command::new("xdg-mime");
    cmd.env("XDG_CONFIG_HOME", config).env("XDG_DATA_HOME", data);
    cmd
}

#[cfg(not(windows))]
fn owner_from_xdg_mime(out: io::Result<std::process::Output>) -> SchemeOwner {
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                SchemeOwner::Nobody
            } else if s == DESKTOP_FILE {
                SchemeOwner::Us
            } else {
                SchemeOwner::Other(s)
            }
        }
        Ok(o) => SchemeOwner::Unknown(format!("xdg-mime query failed ({})", o.status)),
        Err(e) => SchemeOwner::Unknown(format!("couldn't run xdg-mime: {e}")),
    }
}

/// Makes gh-rustop the per-user default handler, writing its hidden
/// handler entry first.
#[cfg(not(windows))]
pub fn register(exe: &Path) -> std::io::Result<()> {
    let entry = desktop_entry(exe)?;
    let apps = data_home()?.join("applications");
    std::fs::create_dir_all(&apps)?;
    std::fs::write(apps.join(DESKTOP_FILE), entry)?;
    let _ = Command::new("update-desktop-database").arg(&apps).status();
    let st = xdg_mime()?.args(["default", DESKTOP_FILE, MIME]).status()?;
    if st.success() { Ok(()) } else { Err(std::io::Error::other("xdg-mime failed")) }
}

/// Removes gh-rustop from the scheme's default and lists it under
/// `[Removed Associations]` (xdg-mime can't remove a default).
#[cfg(not(windows))]
pub fn unregister(exe: &Path) -> std::io::Result<()> {
    let _ = exe;
    let path = config_home()?.join("mimeapps.list");
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::write(&path, edit_mimeapps(&content))
}

#[cfg(not(windows))]
fn data_home() -> io::Result<PathBuf> {
    xdg_dir(std::env::var_os("XDG_DATA_HOME"), home, ".local/share")
}

#[cfg(not(windows))]
fn config_home() -> io::Result<PathBuf> {
    xdg_dir(std::env::var_os("XDG_CONFIG_HOME"), home, ".config")
}

/// An XDG base folder: the variable if it's non-empty and absolute (the
/// spec says to ignore anything else, R-133), or `<home>/<default>`.
#[cfg_attr(windows, allow(dead_code))]
fn xdg_dir(value: Option<std::ffi::OsString>, home: impl FnOnce() -> io::Result<PathBuf>, default: &str) -> io::Result<PathBuf> {
    match crate::dirs::absolute(value) {
        Some(p) => Ok(p),
        None => Ok(home()?.join(default)),
    }
}

/// The home folder; an error rather than a relative fallback, so nothing
/// is ever written under the working directory.
#[cfg(not(windows))]
fn home() -> io::Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|b| b.home_dir().to_path_buf())
        .filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "couldn't find the home folder"))
}

/// The program of a shell `open` command: the quoted first token, or for an
/// unquoted command the text up to the first `.exe` followed by a space (as
/// CreateProcess reads `C:\Program Files\App\app.exe %1`), else the first
/// word. `None` for an empty command or an unterminated quote.
#[cfg_attr(not(windows), allow(dead_code))]
fn handler_program(cmd: &str) -> Option<&str> {
    let cmd = cmd.trim_start();
    if let Some(rest) = cmd.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(&rest[..end]).filter(|p| !p.is_empty());
    }
    // ASCII lowercasing keeps byte offsets.
    let lower = cmd.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(".exe") {
        let end = from + i + 4;
        if lower[end..].chars().next().is_none_or(char::is_whitespace) {
            return Some(&cmd[..end]);
        }
        from = end;
    }
    cmd.split_whitespace().next()
}

/// Who a registered `open` command belongs to: [`SchemeOwner::Us`] only if
/// its program is the same file as `exe` (not a substring match, R-53);
/// [`SchemeOwner::Nobody`] if it names an absolute program that no longer
/// exists (or nothing at all), so it can be replaced. Any other error
/// checking the program (access denied, I/O) is [`SchemeOwner::Unknown`]:
/// a program we can't see may still be installed, so it's never replaced.
#[cfg_attr(not(windows), allow(dead_code))]
fn classify_handler(cmd: &str, exe: &Path, case_insensitive: bool) -> SchemeOwner {
    let Some(program) = handler_program(cmd) else { return SchemeOwner::Nobody };
    let program = Path::new(program);
    if !program.is_absolute() {
        // Found through a search path we don't replicate: not ours to take.
        return SchemeOwner::Other(cmd.trim().to_string());
    }
    let target = match std::fs::canonicalize(program) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return SchemeOwner::Nobody,
        Err(e) => return SchemeOwner::Unknown(format!("couldn't check the link handler's program ({}): {e}", program.display())),
    };
    let ours = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let same = if case_insensitive { target.to_string_lossy().to_lowercase() == ours.to_string_lossy().to_lowercase() } else { target == ours };
    if same { SchemeOwner::Us } else { SchemeOwner::Other(cmd.trim().to_string()) }
}

pub fn desktop_entry(exe: &Path) -> io::Result<String> {
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=gh-rustop\nComment=Opens \"Open in Desktop\" links in gh-rustop\nExec={} %u\nIcon=gh-rustop\nTerminal=false\nNoDisplay=true\nMimeType={MIME};\nStartupNotify=true\nStartupWMClass=gh-rustop\n",
        desktop_exec_quote(exe)?
    ))
}

fn desktop_exec_quote(exe: &Path) -> io::Result<String> {
    let s = exe
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid executable path for the desktop entry"))?;
    let s = s.replace('%', "%%");
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        return Ok(s);
    }
    let mut q = String::from("\"");
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '`' | '$') {
            q.push('\\');
        }
        q.push(c);
    }
    q.push('"');
    // The desktop entry reader unescapes the string value before parsing Exec.
    Ok(q.replace('\\', "\\\\"))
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
const HKCU_KEY: &str = r"Software\Classes\x-github-client";
#[cfg(windows)]
const USER_CHOICE: &str = r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\x-github-client\UserChoice";
#[cfg(windows)]
const PROG_ID: &str = "x-github-client";

/// Minimal registry access (no `reg.exe` child processes).
#[cfg(windows)]
mod reg {
    use std::io;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegSetValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(rc: WIN32_ERROR) -> io::Result<()> {
        if rc == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(rc as i32)) }
    }

    /// A string value (`REG_SZ`, or `REG_EXPAND_SZ` expanded); `None` if the
    /// key or the value doesn't exist. `value: None` is the default value.
    pub(super) fn get_sz(root: HKEY, subkey: &str, value: Option<&str>) -> io::Result<Option<String>> {
        let sub = wide(subkey);
        let name = value.map(wide);
        let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
        let mut buf: Vec<u16> = vec![0; 512];
        for _ in 0..4 {
            let mut bytes = u32::try_from(buf.len() * 2).map_err(io::Error::other)?;
            // SAFETY: `sub`/`name` are NUL-terminated; `buf` has `bytes`
            // writable bytes; the type out-pointer may be null.
            let rc = unsafe { RegGetValueW(root, sub.as_ptr(), name_ptr, RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes) };
            match rc {
                ERROR_SUCCESS => {
                    buf.truncate((bytes as usize / 2).min(buf.len()));
                    while buf.last() == Some(&0) {
                        buf.pop();
                    }
                    return Ok(Some(String::from_utf16_lossy(&buf)));
                }
                ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
                // `bytes` now holds the size needed.
                ERROR_MORE_DATA => buf.resize((bytes as usize).div_ceil(2) + 1, 0),
                rc => return Err(io::Error::from_raw_os_error(rc as i32)),
            }
        }
        Err(io::Error::other("the registry value kept changing size"))
    }

    pub(super) fn set_sz(root: HKEY, subkey: &str, value: Option<&str>, data: &str) -> io::Result<()> {
        let sub = wide(subkey);
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `sub` is NUL-terminated; `key` is a valid out-pointer.
        check(unsafe {
            RegCreateKeyExW(root, sub.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, std::ptr::null(), &mut key, std::ptr::null_mut())
        })?;
        let name = value.map(wide);
        let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
        let data = wide(data);
        let len = u32::try_from(data.len() * 2).map_err(io::Error::other)?;
        // SAFETY: `key` is open with KEY_SET_VALUE; `data` is `len` bytes
        // including the terminating NUL, as REG_SZ requires.
        let rc = unsafe { RegSetValueExW(key, name_ptr, 0, REG_SZ, data.as_ptr().cast(), len) };
        // SAFETY: `key` came from RegCreateKeyExW and is closed once.
        unsafe { RegCloseKey(key) };
        check(rc)
    }

    pub(super) fn delete_tree(root: HKEY, subkey: &str) -> io::Result<()> {
        let sub = wide(subkey);
        // SAFETY: `sub` is NUL-terminated.
        match unsafe { RegDeleteTreeW(root, sub.as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            rc => Err(io::Error::from_raw_os_error(rc as i32)),
        }
    }
}

/// Who handles `x-github-client` links (R-53): the per-user `UserChoice`
/// first, then the effective `HKEY_CLASSES_ROOT` handler (the merged
/// HKCU + HKLM view), whose program must be the same file as `exe` to count
/// as ours.
#[cfg(windows)]
pub fn status(exe: &Path) -> SchemeOwner {
    use windows_sys::Win32::System::Registry::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER};
    match reg::get_sz(HKEY_CURRENT_USER, USER_CHOICE, Some("ProgId")) {
        Ok(Some(p)) if !p.is_empty() && !p.eq_ignore_ascii_case(PROG_ID) => return SchemeOwner::Other(p),
        Ok(_) => {}
        Err(e) => return SchemeOwner::Unknown(format!("couldn't read the link handler choice: {e}")),
    }
    match reg::get_sz(HKEY_CLASSES_ROOT, r"x-github-client\shell\open\command", None) {
        Ok(Some(cmd)) => classify_handler(&cmd, exe, true),
        Ok(None) => SchemeOwner::Nobody,
        Err(e) => SchemeOwner::Unknown(format!("couldn't read the link handler: {e}")),
    }
}

#[cfg(windows)]
pub fn register(exe: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER as HKCU;
    let exe = crate::launch::strip_verbatim(exe).unwrap_or_else(|| exe.to_path_buf());
    let exe =
        exe.to_str().filter(|s| !s.contains('"')).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid executable path for the link handler"))?;
    reg::set_sz(HKCU, HKCU_KEY, None, "URL:x-github-client")?;
    reg::set_sz(HKCU, HKCU_KEY, Some("URL Protocol"), "")?;
    reg::set_sz(HKCU, &format!(r"{HKCU_KEY}\DefaultIcon"), None, &format!("\"{exe}\",0"))?;
    reg::set_sz(HKCU, &format!(r"{HKCU_KEY}\shell\open\command"), None, &format!("\"{exe}\" \"%1\""))?;
    // A per-user choice in Default Apps wins over the class key just
    // written; report it rather than claim success (R-53).
    match reg::get_sz(HKCU, USER_CHOICE, Some("ProgId")) {
        Ok(Some(p)) if !p.is_empty() && !p.eq_ignore_ascii_case(PROG_ID) => Err(io::Error::other(format!(
            "Windows Default Apps sends x-github-client links to \"{p}\", which overrides gh-rustop. Choose gh-rustop for x-github-client in Settings > Apps > Default apps."
        ))),
        Ok(_) => Ok(()),
        Err(e) => Err(io::Error::new(e.kind(), format!("couldn't confirm the Windows Default Apps choice for links: {e}"))),
    }
}

/// Deletes the HKCU key, but only if its command runs this `exe`.
#[cfg(windows)]
pub fn unregister(exe: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER as HKCU;
    if let Some(cmd) = reg::get_sz(HKCU, &format!(r"{HKCU_KEY}\shell\open\command"), None)? {
        if classify_handler(&cmd, exe, true) == SchemeOwner::Us {
            reg::delete_tree(HKCU, HKCU_KEY)?;
        }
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
    fn handler_program_takes_the_first_token() {
        assert_eq!(handler_program(r#""C:\Program Files\gh-rustop\gh-rustop.exe" "%1""#), Some(r"C:\Program Files\gh-rustop\gh-rustop.exe"));
        assert_eq!(handler_program(r#"  "C:\a b\x.exe""#), Some(r"C:\a b\x.exe"));
        assert_eq!(handler_program(r"C:\Program Files\App\App.EXE %1"), Some(r"C:\Program Files\App\App.EXE"));
        assert_eq!(handler_program(r"C:\tools\app.exe"), Some(r"C:\tools\app.exe"));
        // `.exe` inside a folder name isn't the end of the program.
        assert_eq!(handler_program(r"C:\x.exe.d\app.exe %1"), Some(r"C:\x.exe.d\app.exe"));
        assert_eq!(handler_program("/usr/bin/gh-rustop %u"), Some("/usr/bin/gh-rustop"));
        assert_eq!(handler_program(r#""unterminated %1"#), None);
        assert_eq!(handler_program(r#""" %1"#), None);
        assert_eq!(handler_program("   "), None);
    }

    #[test]
    fn classify_handler_matches_the_exact_program() {
        let d = tempfile::tempdir().unwrap();
        let ours = d.path().join("gh-rustop");
        let evil = d.path().join("gh-rustop-evil");
        let other = d.path().join("github-desktop");
        for f in [&ours, &evil, &other] {
            std::fs::write(f, "").unwrap();
        }
        let q = |p: &Path| format!("\"{}\" \"%1\"", p.display());
        assert_eq!(classify_handler(&q(&ours), &ours, false), SchemeOwner::Us);
        assert_eq!(classify_handler(&format!("{} %1", ours.display()), &ours, false), SchemeOwner::Us);
        // A substring of another program's path isn't ours.
        assert_eq!(classify_handler(&q(&evil), &ours, false), SchemeOwner::Other(q(&evil)));
        assert_eq!(classify_handler(&q(&other), &ours, false), SchemeOwner::Other(q(&other)));
        // A handler whose program is gone can be replaced.
        assert_eq!(classify_handler(&q(&d.path().join("missing")), &ours, false), SchemeOwner::Nobody);
        assert_eq!(classify_handler(&q(&d.path().join("gone").join("app")), &ours, false), SchemeOwner::Nobody);
        assert_eq!(classify_handler("", &ours, false), SchemeOwner::Nobody);
        // A bare name found on a search path isn't ours to take.
        assert_eq!(classify_handler("gh-rustop %1", &ours, false), SchemeOwner::Other("gh-rustop %1".into()));
        // Case-insensitive file systems compare names case-insensitively.
        let upper = ours.to_string_lossy().replace("gh-rustop", "GH-RUSTOP");
        assert_eq!(classify_handler(&format!("\"{}\"", ours.display()), Path::new(&upper), true), SchemeOwner::Us);
    }

    #[test]
    fn xdg_dirs_ignore_empty_and_relative_values() {
        let home_dir = if cfg!(windows) { PathBuf::from(r"C:\home\me") } else { PathBuf::from("/home/me") };
        let xdg_data = if cfg!(windows) { PathBuf::from(r"C:\xdg\data") } else { PathBuf::from("/xdg/data") };
        let xdg_config = if cfg!(windows) { PathBuf::from(r"C:\xdg\config") } else { PathBuf::from("/xdg/config") };
        let home = || Ok(home_dir.clone());
        assert_eq!(xdg_dir(None, home, ".local/share").unwrap(), home_dir.join(".local/share"));
        assert_eq!(xdg_dir(Some("".into()), home, ".local/share").unwrap(), home_dir.join(".local/share"));
        assert_eq!(xdg_dir(Some("rel/data".into()), home, ".config").unwrap(), home_dir.join(".config"));
        assert_eq!(xdg_dir(Some(xdg_data.as_os_str().to_owned()), home, ".local/share").unwrap(), xdg_data);
        let no_home = || Err(io::Error::new(io::ErrorKind::NotFound, "no home"));
        assert_eq!(xdg_dir(Some("".into()), no_home, ".config").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(xdg_dir(Some(xdg_config.as_os_str().to_owned()), no_home, ".config").unwrap(), xdg_config);
    }

    /// A program we can't look at may still exist: never taken over.
    #[cfg(unix)]
    #[test]
    fn classify_handler_permission_errors_are_unknown() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid() has no preconditions; root ignores permissions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let ours = d.path().join("gh-rustop");
        std::fs::write(&ours, "").unwrap();
        let locked = d.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("other-app"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = classify_handler(&format!("\"{}\" \"%1\"", locked.join("other-app").display()), &ours, false);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(got, SchemeOwner::Unknown(_)), "{got:?}");
    }

    #[cfg(unix)]
    #[test]
    fn xdg_mime_gets_absolute_xdg_folders() {
        let cmd = xdg_mime_command(PathBuf::from("/home/me/.config"), PathBuf::from("/home/me/.local/share"));
        let envs: Vec<_> = cmd.get_envs().map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned()))).collect();
        assert!(envs.contains(&("XDG_CONFIG_HOME".into(), Some("/home/me/.config".into()))), "{envs:?}");
        assert!(envs.contains(&("XDG_DATA_HOME".into(), Some("/home/me/.local/share".into()))), "{envs:?}");
    }

    #[cfg(unix)]
    #[test]
    fn xdg_mime_failure_is_unknown() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};
        let out = |code: i32, stdout: &str| Ok(Output { status: ExitStatus::from_raw(code << 8), stdout: stdout.into(), stderr: Vec::new() });
        assert!(matches!(owner_from_xdg_mime(Err(io::Error::from(io::ErrorKind::NotFound))), SchemeOwner::Unknown(_)));
        assert!(matches!(owner_from_xdg_mime(out(4, "")), SchemeOwner::Unknown(_)));
        assert_eq!(owner_from_xdg_mime(out(0, "\n")), SchemeOwner::Nobody);
        assert_eq!(owner_from_xdg_mime(out(0, "gh-rustop-url-handler.desktop\n")), SchemeOwner::Us);
        assert_eq!(owner_from_xdg_mime(out(0, "github-desktop.desktop\n")), SchemeOwner::Other("github-desktop.desktop".into()));
    }

    #[test]
    fn desktop_entry_quotes() {
        let e = desktop_entry(Path::new("/opt/my apps/gh-rustop")).unwrap();
        assert!(e.contains("Exec=\"/opt/my apps/gh-rustop\" %u"));
        assert!(e.contains("MimeType=x-scheme-handler/x-github-client;"));
    }

    #[test]
    fn desktop_entry_escapes_field_codes_and_quoted_args() {
        let entry = desktop_entry(Path::new("/opt/my%u apps/gh\\\"$`rustop")).unwrap();
        assert_eq!(entry.lines().find(|line| line.starts_with("Exec=")), Some(r#"Exec="/opt/my%%u apps/gh\\\\\\"\\$\\`rustop" %u"#));
    }

    #[test]
    fn desktop_entry_rejects_control_characters() {
        for c in ['\n', '\r', '\0', '\t', '\u{7f}'] {
            let path = format!("/opt/gh{c}rustop");
            assert_eq!(desktop_entry(Path::new(&path)).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }
}
