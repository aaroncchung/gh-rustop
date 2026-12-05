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
        // `wt` splits its command line at `;`, so the folder goes in as the
        // working directory, never as an argument (R-51).
        v.push(Tool { id: "wt".into(), name: "Windows Terminal".into(), program: p, args: vec!["-d".into(), ".".into()] });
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
    spawn_detached_with(&tool.program, &terminal_args(tool, dir), Some(dir), true)
}

/// A terminal's arguments for `dir`, which is always the working directory
/// too. Terminals without a `%PATH%` argument get only the cwd. Windows
/// Terminal treats `;` anywhere in its arguments as a command separator, so
/// for `wt`, `wtd` and `WindowsTerminal` the folder is always `.` (the cwd),
/// even in saved or custom commands (R-51).
pub fn terminal_args(tool: &Tool, dir: &Path) -> Vec<String> {
    if !tool.args.iter().any(|a| a.contains("%PATH%")) {
        return tool.args.clone();
    }
    if is_windows_terminal(&tool.program) {
        return tool.args.iter().map(|a| a.replace("%PATH%", ".")).collect();
    }
    build_args(tool, dir)
}

fn is_windows_terminal(program: &Path) -> bool {
    // Both separators, so a Windows path is understood on any host.
    let name = program.to_string_lossy();
    let file = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    ["wt", "wtd", "windowsterminal"].iter().any(|n| stem.eq_ignore_ascii_case(n))
}

/// The plain form of a Windows verbatim path: `\\?\C:\x` → `C:\x`,
/// `\\?\UNC\srv\share` → `\\srv\share`; `None` for other verbatim or device
/// paths (`\\?\GLOBALROOT\…`, `\\.\…`). Paths without a prefix come back
/// unchanged. (`gh_rustop_git::repo::strip_verbatim_str` is the same; the
/// two crates don't depend on each other.)
pub fn strip_verbatim_str(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.get(..4).filter(|p| p.eq_ignore_ascii_case(r"UNC\")).map(|_| &rest[4..]) {
            return (!unc.is_empty() && !unc.starts_with('\\')).then(|| format!(r"\\{unc}"));
        }
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return Some(rest.to_string());
        }
        return None;
    }
    if s.starts_with(r"\\.\") || s.starts_with(r"\??\") {
        return None;
    }
    Some(s.to_string())
}

/// [`strip_verbatim_str`] for paths (`None` for non-UTF-8 verbatim paths).
pub fn strip_verbatim(p: &Path) -> Option<PathBuf> {
    match p.to_str() {
        Some(s) => strip_verbatim_str(s).map(PathBuf::from),
        None => {
            let lossy = p.to_string_lossy();
            (!lossy.starts_with(r"\\?\") && !lossy.starts_with(r"\\.\")).then(|| p.to_path_buf())
        }
    }
}

/// What `SHFileOperationW` may be given for a Recycle Bin move (R-6): an
/// absolute drive (`C:\…`) or UNC (`\\srv\share\…`) path, verbatim prefix
/// stripped, shorter than `MAX_PATH`, without wildcards or NULs, and with no
/// component ending in `.` or a space (a verbatim `\\?\C:\a.` names `a.`,
/// but once the prefix is gone Win32 trims it to `a`, a different folder).
/// Anything else is refused; it is never deleted another way.
#[cfg_attr(not(windows), allow(dead_code))]
fn recycle_bin_source(s: &str) -> Result<String, &'static str> {
    let plain = strip_verbatim_str(s).ok_or("this kind of path can't go to the Recycle Bin")?;
    let b = plain.as_bytes();
    let drive_abs = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/');
    let unc = plain.len() > 2 && (plain.starts_with(r"\\") || plain.starts_with("//")) && !plain[2..].starts_with(['\\', '/', '?', '.']);
    if !drive_abs && !unc {
        return Err("the path must be absolute");
    }
    if plain.contains(['*', '?', '\0']) {
        return Err("the path contains wildcard characters");
    }
    // `.` and `..` end in a dot too, so they're refused here as well.
    if plain.split(['\\', '/']).any(|c| c.ends_with(['.', ' '])) {
        return Err("a folder or file name ends in a dot or a space");
    }
    if plain.encode_utf16().count() >= 260 {
        return Err("the path is too long for the Recycle Bin");
    }
    Ok(plain)
}

/// Shows a file selected in the file manager (F8).
pub fn show_in_file_manager(path: &Path) -> Result<(), LaunchError> {
    #[cfg(windows)]
    {
        // Select the item with SHOpenFolderAndSelectItems (explorer's
        // `/select,` mis-parses commas); open the folder if that fails.
        if select_in_explorer(path).is_ok() {
            return Ok(());
        }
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
    if !valid_https_url(url) {
        return Err(LaunchError::Spawn("the browser".into(), std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid HTTPS URL")));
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

pub fn valid_https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    if rest.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host, port) = authority.split_once(':').map_or((authority, None), |(host, port)| (host, Some(port)));
    if port.is_some_and(|p| !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().is_err()) {
        return false;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    host.split('.')
        .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-') && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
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
            if ret <= 32 { Err(LaunchError::Spawn(url_owned, std::io::Error::other(format!("ShellExecuteW returned {ret} ({last_err})")))) } else { Ok(()) }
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
        let fail = |e: std::io::Error| LaunchError::Spawn("Recycle Bin".into(), e);
        if !path.is_absolute() {
            return Err(fail(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the path must be absolute")));
        }
        let source = path.to_str().ok_or("the path isn't valid Unicode").and_then(recycle_bin_source);
        let source = source.map_err(|why| fail(std::io::Error::new(std::io::ErrorKind::InvalidInput, why)))?;
        on_sta_thread("recycle-bin", move || shell_recycle(&source)).map_err(fail)
    }
}

/// Runs `f` on a fresh COM single-threaded-apartment thread (shell APIs
/// expect one) and waits for it.
#[cfg(windows)]
fn on_sta_thread<T: Send + 'static>(name: &str, f: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> std::io::Result<T> {
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            // SAFETY: initializes COM for this new thread only; balanced below.
            let hr = unsafe { CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32) };
            // S_OK or S_FALSE; never call the shell on a thread without COM.
            if hr < 0 {
                return Err(std::io::Error::other(format!("couldn't initialize COM ({hr:#x})")));
            }
            let out = f();
            // SAFETY: pairs with the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
            out
        })?
        .join()
        .map_err(|_| std::io::Error::other("the shell thread panicked"))?
}

/// Moves `source` (checked by [`recycle_bin_source`]) to the Recycle Bin
/// with no UI except the "can't recycle, delete permanently?" warning,
/// which aborts the operation unless the user agrees.
#[cfg(windows)]
fn shell_recycle(source: &str) -> std::io::Result<()> {
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    // pFrom is a list of NUL-terminated paths ending with an extra NUL.
    let from: Vec<u16> = source.encode_utf16().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: `op` is fully initialized and `from` outlives the call.
    let rc = unsafe { SHFileOperationW(&mut op) };
    let aborted = op.fAnyOperationsAborted;
    if rc != 0 {
        return Err(std::io::Error::other(format!("SHFileOperation failed ({rc:#x})")));
    }
    if aborted != 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "moving to the Recycle Bin was cancelled"));
    }
    Ok(())
}

/// Opens the item's folder in Explorer with the item selected.
#[cfg(windows)]
fn select_in_explorer(path: &Path) -> std::io::Result<()> {
    let plain = strip_verbatim(path).unwrap_or_else(|| path.to_path_buf());
    let wide: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        plain.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };
    on_sta_thread("show-in-explorer", move || {
        use windows_sys::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};
        // SAFETY: `wide` is NUL-terminated.
        let pidl = unsafe { ILCreateFromPathW(wide.as_ptr()) };
        if pidl.is_null() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "the shell couldn't find the item"));
        }
        // SAFETY: `pidl` is a valid absolute ID list; with no child items it
        // is the item to select.
        let hr = unsafe { SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0) };
        // SAFETY: `pidl` came from ILCreateFromPathW and is freed once.
        unsafe { ILFree(pidl) };
        if hr < 0 { Err(std::io::Error::other(format!("SHOpenFolderAndSelectItems failed ({hr:#x})"))) } else { Ok(()) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_url_validates_https_authority() {
        for url in ["https://github.com", "https://EXAMPLE.com:8443/path%20name?q=me@example.com#anchor", "https://localhost?q=1", "https://127.0.0.1:443/"] {
            assert!(valid_https_url(url), "{url:?}");
        }
        for url in [
            "http://example.com",
            "https://",
            "https:///example.com",
            "https://?example.com",
            "https://#example.com",
            "https://user@example.com",
            "https://example.com:",
            "https://example.com:99999",
            "https://example.com:+443",
            "https://example.com:abc",
            "https://:443",
            "https://exa_mple.com",
            "https://.example.com",
            "https://example..com",
            "https://-example.com",
            "https://example.com\\path",
            "https://example.com/a b",
            "https://example.com/a\n",
            "https://example.com/a\0",
        ] {
            assert!(!valid_https_url(url), "{url:?}");
            assert!(matches!(open_url(url), Err(LaunchError::Spawn(_, err)) if err.kind() == std::io::ErrorKind::InvalidInput), "{url:?}");
        }
    }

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

    fn tool(program: &str, args: &[&str]) -> Tool {
        Tool { id: "t".into(), name: "T".into(), program: program.into(), args: args.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn windows_terminal_never_gets_the_path() {
        let dir = Path::new(r"C:\repos\a;new-tab cmd");
        for program in [r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\wt.exe", "/x/WT.EXE", "wt"] {
            for args in [&["-d", "%PATH%"][..], &["-d", "."], &["new-tab", "--startingDirectory=%PATH%"]] {
                let got = terminal_args(&tool(program, args), dir);
                assert!(got.iter().all(|a| !a.contains(';') && !a.contains("repos")), "{program} {args:?} -> {got:?}");
            }
        }
        assert_eq!(terminal_args(&tool("wt.exe", &["-d", "%PATH%"]), dir), vec!["-d", "."]);
        // The other names Windows Terminal runs under.
        for program in [r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal_1.21\WindowsTerminal.exe", "windowsterminal", r"C:\x\wtd.exe", "WTD"] {
            assert!(is_windows_terminal(Path::new(program)), "{program}");
            assert_eq!(terminal_args(&tool(program, &["-d", "%PATH%"]), dir), vec!["-d", "."], "{program}");
        }
        // Other terminals still get the folder as one argument.
        assert_eq!(terminal_args(&tool("/usr/bin/konsole", &["--workdir", "%PATH%"]), dir), vec!["--workdir", r"C:\repos\a;new-tab cmd"]);
        assert_eq!(terminal_args(&tool("/usr/bin/xterm", &["-hold"]), dir), vec!["-hold"]);
        // `wtx` or `newt` aren't Windows Terminal.
        assert!(!is_windows_terminal(Path::new("/bin/wtx")));
        assert!(!is_windows_terminal(Path::new(r"C:\bin\newt.exe")));
    }

    #[test]
    fn strips_verbatim_prefixes() {
        let cases: &[(&str, Option<&str>)] = &[
            (r"\\?\C:\x", Some(r"C:\x")),
            (r"\\?\UNC\srv\share\x", Some(r"\\srv\share\x")),
            (r"\\?\unc\srv\share", Some(r"\\srv\share")),
            (r"\\?\GLOBALROOT\Device\HarddiskVolume1\x", None),
            (r"\\?\C:", None),
            (r"\\?\UNC\", None),
            (r"\\?\UN€x", None),
            (r"\\.\C:\x", None),
            (r"C:\x", Some(r"C:\x")),
            ("/home/me", Some("/home/me")),
        ];
        for (input, want) in cases {
            assert_eq!(strip_verbatim_str(input).as_deref(), *want, "{input:?}");
            assert_eq!(strip_verbatim(Path::new(input)), want.map(PathBuf::from), "{input:?}");
        }
        let long = format!(r"\\?\C:\{}", "a".repeat(400));
        assert_eq!(strip_verbatim_str(&long).as_deref(), Some(&long[4..]));
    }

    #[test]
    fn recycle_bin_sources_are_checked() {
        assert_eq!(recycle_bin_source(r"C:\repos\it’s; $(x)").unwrap(), r"C:\repos\it’s; $(x)");
        assert_eq!(recycle_bin_source(r"\\?\C:\repos\x").unwrap(), r"C:\repos\x");
        assert_eq!(recycle_bin_source(r"\\?\UNC\srv\share\x").unwrap(), r"\\srv\share\x");
        assert_eq!(recycle_bin_source(r"\\srv\share\x").unwrap(), r"\\srv\share\x");
        // Dots inside or at the start of a name are fine.
        assert_eq!(recycle_bin_source(r"C:\repos\.config\a.b").unwrap(), r"C:\repos\.config\a.b");
        for bad in [
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\x",
            r"\\.\C:\x",
            r"\\.\PhysicalDrive0",
            r"\\?\Volume{0000}\x",
            r"relative\x",
            r"\x",
            r"C:x",
            r"C:\repos\*",
            r"C:\repos\a?",
            "C:\\a\0b",
            "",
            // Trailing dots and spaces: Win32 would trim these to `foo`.
            r"\\?\C:\repos\foo.",
            r"\\?\C:\repos\foo ",
            r"\\?\C:\repos\foo.\bar",
            r"\\?\C:\repos\foo .. \bar",
            r"\\?\UNC\srv\share\foo.",
            r"C:\repos\foo.",
            r"C:\repos\foo \bar",
            r"C:\repos\.",
            r"C:\repos\..\x",
            r"\\srv\share.\x",
        ] {
            assert!(recycle_bin_source(bad).is_err(), "{bad:?}");
        }
        // MAX_PATH (260) includes the terminating NUL.
        assert!(recycle_bin_source(&format!(r"C:\{}", "a".repeat(257))).is_err());
        assert!(recycle_bin_source(&format!(r"\\?\C:\{}", "a".repeat(300))).is_err());
        assert!(recycle_bin_source(&format!(r"C:\{}", "a".repeat(256))).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn moves_a_folder_to_the_recycle_bin() {
        let d = tempfile::tempdir().unwrap();
        let victim = d.path().join("gh-rustop recycle test ’;$(x)");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("f.txt"), "x").unwrap();
        move_to_trash(&victim).unwrap();
        assert!(!victim.exists());
        // Never falls back to deleting: an unsupported path is refused.
        assert!(move_to_trash(Path::new(r"\\?\GLOBALROOT\Device\Nope")).is_err());
        assert!(move_to_trash(Path::new("relative")).is_err());
    }

    #[test]
    fn file_uris() {
        assert_eq!(file_uri(Path::new("/a b/c,d")), "file:///a%20b/c%2Cd");
    }
}
