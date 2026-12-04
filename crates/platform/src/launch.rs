//! Editors, terminals, the file manager and the browser (F8).
//!
//! Everything runs without a shell. Custom commands are split into
//! arguments once when saved; `%PATH%` becomes one argument.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub id: String,
    pub name: String,
    /// The executable (native `.exe` on Windows, never a `.cmd` wrapper).
    pub program: PathBuf,
    /// Arguments before the path; `%PATH%` is substituted if present,
    /// otherwise the path is appended.
    pub args: Vec<String>,
}

fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

#[cfg(not(windows))]
pub fn detect_editors() -> Vec<Tool> {
    let mut v = Vec::new();
    let cands: &[(&str, &str, &[&str])] = &[
        ("vscode", "Visual Studio Code", &["code"]),
        ("vscode-insiders", "Visual Studio Code Insiders", &["code-insiders"]),
        ("vscodium", "VSCodium", &["codium"]),
        ("zed", "Zed", &["zed", "zeditor"]),
        ("sublime", "Sublime Text", &["subl"]),
        ("kate", "Kate", &["kate"]),
        ("gedit", "gedit", &["gedit", "gnome-text-editor"]),
    ];
    for (id, name, bins) in cands {
        if let Some(p) = bins.iter().find_map(|b| which(b)) {
            v.push(Tool { id: id.to_string(), name: name.to_string(), program: p, args: vec![] });
        }
    }
    // JetBrains Toolbox shell scripts.
    if let Some(home) = std::env::var_os("HOME") {
        let dir = PathBuf::from(home).join(".local/share/JetBrains/Toolbox/scripts");
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                v.push(Tool { id: format!("jetbrains-{n}"), name: format!("JetBrains {n}"), program: e.path(), args: vec![] });
            }
        }
    }
    v
}

#[cfg(windows)]
pub fn detect_editors() -> Vec<Tool> {
    let mut v = Vec::new();
    let la = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_default();
    let cands: Vec<(&str, &str, Vec<PathBuf>)> = vec![
        ("vscode", "Visual Studio Code", vec![la.join("Programs/Microsoft VS Code/Code.exe"), pf.join("Microsoft VS Code/Code.exe")]),
        ("vscode-insiders", "Visual Studio Code Insiders", vec![la.join("Programs/Microsoft VS Code Insiders/Code - Insiders.exe")]),
        ("vscodium", "VSCodium", vec![la.join("Programs/VSCodium/VSCodium.exe"), pf.join("VSCodium/VSCodium.exe")]),
        ("zed", "Zed", vec![la.join("Programs/Zed/Zed.exe")]),
        ("sublime", "Sublime Text", vec![pf.join("Sublime Text/sublime_text.exe")]),
        ("notepad++", "Notepad++", vec![pf.join("Notepad++/notepad++.exe")]),
    ];
    for (id, name, paths) in cands {
        if let Some(p) = paths.into_iter().find(|p| p.is_file()) {
            v.push(Tool { id: id.into(), name: name.into(), program: p, args: vec![] });
        }
    }
    v
}

#[cfg(not(windows))]
pub fn detect_terminals() -> Vec<Tool> {
    let cands: &[(&str, &str, &str, &[&str])] = &[
        ("gnome-terminal", "GNOME Terminal", "gnome-terminal", &["--working-directory=%PATH%"]),
        ("ptyxis", "Ptyxis", "ptyxis", &["--new-window", "--working-directory=%PATH%"]),
        ("konsole", "Konsole", "konsole", &["--workdir", "%PATH%"]),
        ("alacritty", "Alacritty", "alacritty", &["--working-directory", "%PATH%"]),
        ("kitty", "kitty", "kitty", &["--directory", "%PATH%"]),
        ("wezterm", "WezTerm", "wezterm", &["start", "--cwd", "%PATH%"]),
    ];
    cands
        .iter()
        .filter_map(|(id, name, bin, args)| {
            which(bin).map(|p| Tool { id: id.to_string(), name: name.to_string(), program: p, args: args.iter().map(|s| s.to_string()).collect() })
        })
        .collect()
}

#[cfg(windows)]
pub fn detect_terminals() -> Vec<Tool> {
    let mut v = Vec::new();
    if let Some(p) = which("wt") {
        v.push(Tool { id: "wt".into(), name: "Windows Terminal".into(), program: p, args: vec!["-d".into(), "%PATH%".into()] });
    }
    if let Some(p) = which("pwsh") {
        v.push(Tool { id: "pwsh".into(), name: "PowerShell 7".into(), program: p, args: vec!["-NoExit".into()] });
    }
    if let Some(p) = which("powershell") {
        v.push(Tool { id: "powershell".into(), name: "PowerShell".into(), program: p, args: vec!["-NoExit".into()] });
    }
    if let Some(p) = which("cmd") {
        v.push(Tool { id: "cmd".into(), name: "Command Prompt".into(), program: p, args: vec![] });
    }
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_default();
    let gb = pf.join("Git/git-bash.exe");
    if gb.is_file() {
        v.push(Tool { id: "git-bash".into(), name: "Git Bash".into(), program: gb, args: vec!["--cd=%PATH%".into()] });
    }
    v
}

/// Splits a custom command line into arguments (POSIX-ish quoting:
/// '…' literal, "…" with \" and \\ escapes).
pub fn split_command(s: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_arg = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_arg = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => cur.push(ch),
                    }
                }
            }
            '"' => {
                in_arg = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.peek() {
                            Some('"') | Some('\\') => cur.push(chars.next().unwrap()),
                            _ => cur.push('\\'),
                        },
                        ch => cur.push(ch),
                    }
                }
            }
            c if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            }
            c => {
                in_arg = true;
                cur.push(c);
            }
        }
    }
    if in_arg {
        args.push(cur);
    }
    Some(args)
}

/// A custom tool from a saved command line.
pub fn custom_tool(command_line: &str) -> Option<Tool> {
    let mut parts = split_command(command_line)?;
    if parts.is_empty() {
        return None;
    }
    let program = PathBuf::from(parts.remove(0));
    Some(Tool { id: "custom".into(), name: "Custom".into(), program, args: parts })
}

/// Builds the argument list: `%PATH%` is replaced inside each argument
/// (never re-split); if no argument mentions it, the path is appended.
pub fn build_args(tool: &Tool, path: &Path) -> Vec<String> {
    let p = path.to_string_lossy();
    let mut has = false;
    let mut args: Vec<String> = tool
        .args
        .iter()
        .map(|a| {
            if a.contains("%PATH%") {
                has = true;
                a.replace("%PATH%", &p)
            } else {
                a.clone()
            }
        })
        .collect();
    if !has {
        args.push(p.into_owned());
    }
    args
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("couldn't start {0}: {1}")]
    Spawn(String, std::io::Error),
    #[error("This path can't be passed safely to a .cmd or .bat command. Configure the editor's .exe instead.")]
    UnsafeBatchArgument,
}

fn spawn_detached_with(program: &Path, args: &[String], cwd: Option<&Path>, new_console: bool) -> Result<(), LaunchError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    // On Windows, a new interactive console needs its own standard handles;
    // redirecting them to NUL leaves cmd.exe/PowerShell without a usable prompt.
    if !(cfg!(windows) && new_console) {
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    }
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(if new_console { CREATE_NEW_CONSOLE } else { CREATE_NO_WINDOW });
    }
    #[cfg(not(windows))]
    let _ = new_console;
    match cmd.spawn() {
        Ok(mut child) => {
            // Reap it in the background so it doesn't linger as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Err(LaunchError::UnsafeBatchArgument),
        Err(e) => Err(LaunchError::Spawn(program.display().to_string(), e)),
    }
}

fn spawn_detached(program: &Path, args: &[String], cwd: Option<&Path>) -> Result<(), LaunchError> {
    spawn_detached_with(program, args, cwd, false)
}

pub fn open_in_editor(tool: &Tool, path: &Path) -> Result<(), LaunchError> {
    spawn_detached(&tool.program, &build_args(tool, path), path.parent())
}

pub fn open_terminal(tool: &Tool, dir: &Path) -> Result<(), LaunchError> {
    let args = build_args(tool, dir);
    // Terminals that don't take a directory argument get it as cwd.
    let args = if tool.args.iter().any(|a| a.contains("%PATH%")) { args } else { tool.args.clone() };
    spawn_detached_with(&tool.program, &args, Some(dir), true)
}

/// Shows a file selected in the file manager (F8).
pub fn show_in_file_manager(path: &Path) -> Result<(), LaunchError> {
    #[cfg(windows)]
    {
        // SHOpenFolderAndSelectItems via explorer's /select is avoided because
        // it mis-parses commas; open the folder instead when the API isn't
        // reachable from here.
        let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
        spawn_detached(Path::new("explorer.exe"), &[dir.to_string_lossy().into_owned()], None)
    }
    #[cfg(not(windows))]
    {
        let uri = file_uri(path);
        // 1. org.freedesktop.FileManager1.ShowItems over D-Bus.
        let ok = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("['{uri}']"),
                "",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Ok(());
        }
        // 2/3. Open the parent folder.
        let dir = if path.is_dir() { path } else { path.parent().unwrap_or(path) };
        spawn_detached(Path::new("xdg-open"), &[dir.to_string_lossy().into_owned()], None)
    }
}

pub fn file_uri(path: &Path) -> String {
    let mut s = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// Opens a web URL in the browser. Only https URLs are allowed.
pub fn open_url(url: &str) -> Result<(), LaunchError> {
    if !url.starts_with("https://") {
        return Err(LaunchError::Spawn(url.into(), std::io::Error::other("only https URLs are opened")));
    }
    #[cfg(windows)]
    {
        shell_open_url(url)
    }
    #[cfg(not(windows))]
    {
        spawn_detached(Path::new("xdg-open"), &[url.to_string()], None)
    }
}

#[cfg(windows)]
fn shell_open_url(url: &str) -> Result<(), LaunchError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut std::ffi::c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const SW_SHOWNORMAL: i32 = 1;

    // ShellExecuteW handlers can rely on COM STA; run on a fresh thread so we
    // never collide with an MTA worker thread or block the caller's event loop.
    let url_owned = url.to_string();
    std::thread::Builder::new()
        .name("open-url".into())
        .spawn(move || {
            let hr = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            let should_uninit = hr >= 0;
            let op: Vec<u16> = OsStr::new("open").encode_wide().chain(std::iter::once(0)).collect();
            let target: Vec<u16> = OsStr::new(&url_owned).encode_wide().chain(std::iter::once(0)).collect();
            let ret = unsafe { ShellExecuteW(std::ptr::null_mut(), op.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) };
            let last_err = std::io::Error::last_os_error();
            if should_uninit {
                unsafe { CoUninitialize() };
            }
            if ret <= 32 {
                Err(LaunchError::Spawn(url_owned, std::io::Error::other(format!("ShellExecuteW returned {ret} ({last_err})"))))
            } else {
                Ok(())
            }
        })
        .map_err(|e| LaunchError::Spawn(url.into(), e))?
        .join()
        .map_err(|_| LaunchError::Spawn(url.into(), std::io::Error::other("browser launcher thread panicked")))?
}

/// Moves a folder to the Trash / Recycle Bin (F1 "remove repo"), never
/// deleting it outright.
pub fn move_to_trash(path: &Path) -> Result<(), LaunchError> {
    #[cfg(not(windows))]
    {
        let ok = Command::new("gio").args(["trash", "--"]).arg(path).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        if ok {
            return Ok(());
        }
        Err(LaunchError::Spawn("gio trash".into(), std::io::Error::other("moving to the Trash failed")))
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let script = format!(
            "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('{}','OnlyErrorDialogs','SendToRecycleBin')",
            path.to_string_lossy().replace('\'', "''")
        );
        let ok = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok { Ok(()) } else { Err(LaunchError::Spawn("Recycle Bin".into(), std::io::Error::other("failed"))) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_commands() {
        assert_eq!(split_command("code --wait %PATH%").unwrap(), vec!["code", "--wait", "%PATH%"]);
        assert_eq!(split_command("'/opt/My Editor/ed' -n \"%PATH%\"").unwrap(), vec!["/opt/My Editor/ed", "-n", "%PATH%"]);
        assert!(split_command("'unterminated").is_none());
    }

    #[test]
    fn path_is_one_argument() {
        let t = custom_tool("ed --goto %PATH%").unwrap();
        let args = build_args(&t, Path::new("/r/a b; rm -rf x & %y% ^z.txt"));
        assert_eq!(args, vec!["--goto", "/r/a b; rm -rf x & %y% ^z.txt"]);
        let t = custom_tool("ed").unwrap();
        assert_eq!(build_args(&t, Path::new("/x")), vec!["/x"]);
    }

    #[test]
    fn file_uris() {
        assert_eq!(file_uri(Path::new("/a b/c,d")), "file:///a%20b/c%2Cd");
    }
}
