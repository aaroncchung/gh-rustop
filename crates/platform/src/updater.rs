//! Self-updater primitives: install-mode detection, release asset selection,
//! SHA-256 verification, atomic binary replacement, installer handoff and
//! single-instance relaunch coordination.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use sha2::{Digest, Sha256};

/// Maximum accepted size for a `SHA256SUMS-*.txt` file (1 MiB).
pub const MAX_CHECKSUMS_BYTES: u64 = 1024 * 1024;
/// Maximum accepted size for a downloaded installer or binary (256 MiB).
pub const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
/// Internal flag passed to a relaunched gh-rustop instance so it waits for
/// the outgoing instance to exit and release its single-instance lock.
pub const RELAUNCH_AFTER_ARG_PREFIX: &str = "--relaunch-after=";
/// Apt source file installed by the official Ubuntu repository (§11.2, §11.3).
pub const APT_SOURCES_PATH: &str = "/etc/apt/sources.list.d/gh-rustop.sources";
/// Marker embedded in backup filenames created by portable self-updates so
/// cleanup never touches user-created `*.old` backups.
const PORTABLE_BACKUP_MARKER: &str = ".gh-rustop-update-old.";
/// Installed executable path produced by the `.deb` package (`crates/app/Cargo.toml`).
#[cfg(target_os = "linux")]
const DEB_INSTALLED_EXE: &str = "/usr/bin/gh-rustop";

/// How this installation of gh-rustop is packaged and updated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InstallKind {
    /// Windows per-user Inno Setup install (`unins*.exe` next to `gh-rustop.exe`).
    WindowsInnoSetup,
    /// Windows standalone portable `gh-rustop.exe` in a user-writable folder.
    WindowsPortable,
    /// Ubuntu install managed by `/etc/apt/sources.list.d/gh-rustop.sources`.
    LinuxAptRepo,
    /// Ubuntu/Debian system `.deb` install updated via `pkexec apt-get install`.
    LinuxDeb,
    /// Linux standalone binary in a user-writable folder.
    LinuxBinary,
    /// Cannot self-install in place; opens the GitHub Release page instead.
    #[default]
    ManualOnly,
}

impl InstallKind {
    /// Whether in-app download, verification and installation is supported.
    pub fn can_self_install(self) -> bool {
        matches!(self, Self::WindowsInnoSetup | Self::WindowsPortable | Self::LinuxDeb | Self::LinuxBinary)
    }

    /// Human-readable description shown in the Update dialog.
    pub fn label(self) -> &'static str {
        match self {
            Self::WindowsInnoSetup => "Windows installer",
            Self::WindowsPortable => "Windows portable",
            Self::LinuxAptRepo => "Ubuntu apt repository",
            Self::LinuxDeb => "Debian package",
            Self::LinuxBinary => "Standalone binary",
            Self::ManualOnly => "Manual download",
        }
    }

    /// Release checksum manifest corresponding to this install kind.
    pub fn checksums_asset_name(self) -> Option<&'static str> {
        match self {
            Self::WindowsInnoSetup | Self::WindowsPortable => Some("SHA256SUMS-windows.txt"),
            Self::LinuxDeb | Self::LinuxBinary => Some("SHA256SUMS-linux.txt"),
            Self::LinuxAptRepo | Self::ManualOnly => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("update cancelled")]
    Cancelled,
    #[error("checksum verification failed: {0}")]
    ChecksumMismatch(String),
    #[error("{0}")]
    Failed(String),
}

/// Detects how `exe` was installed on this machine.
pub fn detect_install_kind(exe: &Path) -> InstallKind {
    #[cfg(windows)]
    {
        if std::env::consts::ARCH != "x86_64" {
            return InstallKind::ManualOnly;
        }
        let Some(dir) = exe.parent() else {
            return InstallKind::ManualOnly;
        };
        if has_inno_uninstaller(dir) {
            return InstallKind::WindowsInnoSetup;
        }
        if dir_is_writable(dir) {
            return InstallKind::WindowsPortable;
        }
        InstallKind::ManualOnly
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::consts::ARCH != "x86_64" {
            return InstallKind::ManualOnly;
        }
        if let Some(dir) = exe.parent() {
            if !is_system_bin_dir(dir) && dir_is_writable(dir) {
                return InstallKind::LinuxBinary;
            }
        }
        if is_deb_installed_exe(exe) {
            if Path::new(APT_SOURCES_PATH).exists() {
                return InstallKind::LinuxAptRepo;
            }
            if has_linux_deb_tools() {
                return InstallKind::LinuxDeb;
            }
        }
        InstallKind::ManualOnly
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = exe;
        InstallKind::ManualOnly
    }
}

/// Pure helper checking for Inno Setup's `uninsNNN.exe` beside `gh-rustop.exe`.
pub fn has_inno_uninstaller(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { return false };
        let lower = s.to_ascii_lowercase();
        lower.starts_with("unins") && lower.ends_with(".exe") && lower.len() == 12 && lower[5..8].bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(any(target_os = "linux", test))]
fn is_system_bin_dir(dir: &Path) -> bool {
    matches!(dir.to_str(), Some("/usr/bin" | "/bin" | "/usr/sbin" | "/sbin" | "/usr/local/bin" | "/usr/local/sbin"))
}

#[cfg(target_os = "linux")]
fn is_deb_installed_exe(exe: &Path) -> bool {
    exe == Path::new(DEB_INSTALLED_EXE)
        && (Path::new("/var/lib/dpkg/info/gh-rustop.list").is_file() || Path::new("/var/lib/dpkg/info/gh-rustop:amd64.list").is_file())
}

#[cfg(target_os = "linux")]
fn has_linux_deb_tools() -> bool {
    Path::new("/bin/sh").is_file()
        && find_in_path("pkexec").is_some()
        && find_in_path("apt-get").is_some()
        && find_in_path("sha256sum").is_some()
        && find_in_path("mktemp").is_some()
}

#[cfg(target_os = "linux")]
fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

#[cfg(any(windows, target_os = "linux"))]
fn dir_is_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".gh-rustop-write-probe-{}-{}", std::process::id(), rand::random::<u32>()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Checks that an asset filename is a single safe basename with no path separators,
/// traversal segments, leading dash or control characters.
pub fn is_safe_asset_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.starts_with('-')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(|c| c.is_control())
}

/// Picks the release package asset matching `kind` and `version` (without leading `v`).
pub fn select_asset_name<'a>(kind: InstallKind, version: &str, asset_names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let names: Vec<&'a str> = asset_names.into_iter().filter(|n| is_safe_asset_filename(n)).collect();
    match kind {
        InstallKind::WindowsInnoSetup => {
            let exact = format!("gh-rustop-{version}-setup.exe");
            names.into_iter().find(|n| n.eq_ignore_ascii_case(&exact))
        }
        InstallKind::WindowsPortable => names.into_iter().find(|n| n.eq_ignore_ascii_case("gh-rustop.exe")),
        InstallKind::LinuxDeb => {
            let prefix = format!("gh-rustop_{version}");
            names.into_iter().find(|n| n.starts_with(&prefix) && n.ends_with("_amd64.deb") && matches!(n.as_bytes().get(prefix.len()), Some(b'-' | b'_')))
        }
        InstallKind::LinuxBinary => names.into_iter().find(|n| *n == "gh-rustop-linux-x86_64"),
        InstallKind::LinuxAptRepo | InstallKind::ManualOnly => None,
    }
}

/// Validates that `hex` is a 64-character hexadecimal SHA-256 digest and returns
/// it lowercased.
pub fn normalize_sha256_hex(hex: &str) -> Option<String> {
    let trimmed = hex.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) { Some(trimmed.to_ascii_lowercase()) } else { None }
}

/// Parses a GNU/PowerShell `SHA256SUMS-*.txt` manifest (`<hash>  <filename>`).
/// Rejects malformed lines, unsafe filenames and conflicting duplicate entries.
pub fn parse_sha256sums(text: &str) -> Result<HashMap<String, String>, String> {
    let mut map = HashMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash_raw = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim();
        let Some(hash) = normalize_sha256_hex(hash_raw) else {
            return Err(format!("invalid SHA-256 digest on line {}", idx + 1));
        };
        let fname = rest.strip_prefix('*').unwrap_or(rest);
        let fname = fname.strip_prefix("./").unwrap_or(fname);
        if !is_safe_asset_filename(fname) {
            return Err(format!("invalid filename on line {}", idx + 1));
        }
        if let Some(prev) = map.insert(fname.to_string(), hash.clone()) {
            if prev != hash {
                return Err(format!("conflicting SHA-256 entries for {fname}"));
            }
        }
    }
    if map.is_empty() {
        return Err("checksum manifest contains no entries".into());
    }
    Ok(map)
}

/// Staging path inside `updates_dir` for a verified release package.
pub fn staging_path(updates_dir: &Path, version: &str, asset_name: &str) -> io::Result<PathBuf> {
    if version.is_empty()
        || version.len() > 64
        || version.starts_with(['.', '-'])
        || !version.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+' | b'_'))
    {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid release version string"));
    }
    if !is_safe_asset_filename(asset_name) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "invalid release asset filename"));
    }
    Ok(updates_dir.join(format!("v{version}")).join(asset_name))
}

/// Opens a regular file without following symlinks.
fn open_regular_file(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("{} is not a regular file", path.display())));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    let opened_meta = file.metadata()?;
    if !opened_meta.file_type().is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, format!("{} is not a regular file", path.display())));
    }
    Ok(file)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes the lowercase hex SHA-256 digest of a regular file (never following symlinks).
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = open_regular_file(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Verifies that `path` is a regular file whose SHA-256 matches `expected_hex`.
pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> io::Result<()> {
    let expected = normalize_sha256_hex(expected_hex).ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "expected SHA-256 digest is malformed"))?;
    let actual = sha256_file(path)?;
    if actual != expected {
        return Err(io::Error::new(ErrorKind::InvalidData, format!("expected {expected}, got {actual}")));
    }
    Ok(())
}

/// Copies a regular file from `src` to a brand-new file at `dst` (`create_new`),
/// verifying SHA-256 of the exact bytes written so there is no TOCTOU gap.
#[cfg(any(windows, unix))]
fn copy_verified_to_new(src: &Path, dst: &Path, expected_hex: &str, executable: bool) -> Result<(), ApplyError> {
    let expected = normalize_sha256_hex(expected_hex).ok_or_else(|| ApplyError::ChecksumMismatch("expected SHA-256 digest is malformed".into()))?;
    let mut reader = open_regular_file(src).map_err(|e| ApplyError::Failed(format!("couldn't read staged update: {e}")))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if executable { 0o755 } else { 0o600 });
    }
    let _ = executable;
    let mut writer = opts.open(dst).map_err(|e| ApplyError::Failed(format!("couldn't stage new executable: {e}")))?;
    let res: Result<String, ApplyError> = (|| {
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buf).map_err(|e| ApplyError::Failed(format!("couldn't read staged update: {e}")))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n]).map_err(|e| ApplyError::Failed(format!("couldn't write new executable: {e}")))?;
        }
        writer.flush().map_err(|e| ApplyError::Failed(format!("couldn't flush new executable: {e}")))?;
        writer.sync_all().map_err(|e| ApplyError::Failed(format!("couldn't sync new executable: {e}")))?;
        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt;
            writer.set_permissions(fs::Permissions::from_mode(0o755)).map_err(|e| ApplyError::Failed(format!("couldn't mark new executable runnable: {e}")))?;
        }
        Ok(hex_lower(&hasher.finalize()))
    })();
    drop(writer);
    match res {
        Ok(actual) if actual == expected => Ok(()),
        Ok(actual) => {
            let _ = fs::remove_file(dst);
            Err(ApplyError::ChecksumMismatch(format!("expected {expected}, got {actual}")))
        }
        Err(e) => {
            let _ = fs::remove_file(dst);
            Err(e)
        }
    }
}

/// Applies a staged, SHA-256-verified update and triggers relaunch of the new
/// version. Once this returns `Ok(())`, the caller should quit the current app
/// promptly so the relaunched instance takes over cleanly.
pub fn apply_update(kind: InstallKind, exe: &Path, staged_path: &Path, expected_sha256: &str) -> Result<(), ApplyError> {
    if !staged_path.is_absolute() {
        return Err(ApplyError::Failed("staged update path must be absolute".into()));
    }
    verify_file_sha256(staged_path, expected_sha256).map_err(|e| ApplyError::ChecksumMismatch(e.to_string()))?;

    match kind {
        InstallKind::WindowsInnoSetup => apply_windows_inno(staged_path),
        InstallKind::WindowsPortable => apply_windows_portable(exe, staged_path, expected_sha256),
        InstallKind::LinuxBinary => apply_linux_binary(exe, staged_path, expected_sha256),
        InstallKind::LinuxDeb => apply_linux_deb(exe, staged_path, expected_sha256),
        InstallKind::LinuxAptRepo | InstallKind::ManualOnly => {
            Err(ApplyError::Failed("automatic installation is not available for this install method".into()))
        }
    }
}

#[cfg(windows)]
fn apply_windows_inno(installer_path: &Path) -> Result<(), ApplyError> {
    use std::process::{Command, Stdio};
    // `/SILENT` keeps the update hands-free with a progress bar while still
    // displaying native error dialogs if installation fails (unlike `/VERYSILENT /SUPPRESSMSGBOXES`).
    Command::new(installer_path)
        .args(["/SP-", "/SILENT", "/NORESTART", "/CLOSEAPPLICATIONS", "/RELAUNCH=1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ApplyError::Failed(format!("couldn't launch installer: {e}")))?;
    Ok(())
}

#[cfg(not(windows))]
fn apply_windows_inno(_installer_path: &Path) -> Result<(), ApplyError> {
    Err(ApplyError::Failed("Windows installer can only run on Windows".into()))
}

#[cfg(windows)]
fn apply_windows_portable(exe: &Path, staged_path: &Path, expected_sha256: &str) -> Result<(), ApplyError> {
    let backup_path = replace_windows_portable_file(exe, staged_path, expected_sha256)?;
    if let Err(err) = spawn_relaunch(exe) {
        // Roll back the swap if launching the replacement executable failed.
        let failed_new = exe.with_file_name(format!("{}.failed.{}", exe.file_name().and_then(|n| n.to_str()).unwrap_or("gh-rustop.exe"), std::process::id()));
        let _ = fs::rename(exe, &failed_new);
        let _ = fs::rename(&backup_path, exe);
        let _ = fs::remove_file(&failed_new);
        return Err(err);
    }
    Ok(())
}

#[cfg(not(windows))]
fn apply_windows_portable(_exe: &Path, _staged_path: &Path, _expected_sha256: &str) -> Result<(), ApplyError> {
    Err(ApplyError::Failed("Windows portable swap can only run on Windows".into()))
}

/// Replaces `exe` on Windows by renaming the running binary aside (`*.old`)
/// and moving the verified new binary into place. Returns the backup path.
#[cfg(any(windows, test))]
pub(crate) fn replace_windows_portable_file(exe: &Path, staged_path: &Path, expected_sha256: &str) -> Result<PathBuf, ApplyError> {
    let dir = exe.parent().ok_or_else(|| ApplyError::Failed("executable has no parent folder".into()))?;
    let name = exe.file_name().and_then(|n| n.to_str()).ok_or_else(|| ApplyError::Failed("executable filename is invalid".into()))?;
    let pid = std::process::id();
    let nonce = rand::random::<u32>();
    let new_path = dir.join(format!("{name}.new.{pid}.{nonce}"));
    copy_verified_to_new(staged_path, &new_path, expected_sha256, true)?;

    let backup_path = dir.join(format!("{name}{PORTABLE_BACKUP_MARKER}{pid}.{nonce}"));

    if let Err(e) = fs::rename(exe, &backup_path) {
        let _ = fs::remove_file(&new_path);
        return Err(ApplyError::Failed(format!("couldn't move current executable aside: {e}")));
    }
    if let Err(e) = fs::rename(&new_path, exe) {
        let _ = fs::rename(&backup_path, exe);
        let _ = fs::remove_file(&new_path);
        return Err(ApplyError::Failed(format!("couldn't place new executable: {e}")));
    }
    Ok(backup_path)
}

#[cfg(unix)]
fn apply_linux_binary(exe: &Path, staged_path: &Path, expected_sha256: &str) -> Result<(), ApplyError> {
    replace_unix_binary_file(exe, staged_path, expected_sha256)?;
    spawn_relaunch(exe)
}

#[cfg(not(unix))]
fn apply_linux_binary(_exe: &Path, _staged_path: &Path, _expected_sha256: &str) -> Result<(), ApplyError> {
    Err(ApplyError::Failed("Unix binary replacement can only run on Unix".into()))
}

/// Atomically replaces `exe` on Unix using a verified sibling temp file + `rename(2)`.
#[cfg(any(unix, test))]
pub(crate) fn replace_unix_binary_file(exe: &Path, staged_path: &Path, expected_sha256: &str) -> Result<(), ApplyError> {
    let dir = exe.parent().ok_or_else(|| ApplyError::Failed("executable has no parent folder".into()))?;
    let name = exe.file_name().and_then(|n| n.to_str()).ok_or_else(|| ApplyError::Failed("executable filename is invalid".into()))?;
    let new_path = dir.join(format!(".{name}.new.{}.{}", std::process::id(), rand::random::<u32>()));
    copy_verified_to_new(staged_path, &new_path, expected_sha256, true)?;
    if let Err(e) = fs::rename(&new_path, exe) {
        let _ = fs::remove_file(&new_path);
        return Err(ApplyError::Failed(format!("couldn't replace executable: {e}")));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_linux_deb(exe: &Path, deb_path: &Path, expected_sha256: &str) -> Result<(), ApplyError> {
    use std::process::{Command, Stdio};
    let Some(fname) = deb_path.file_name().and_then(|n| n.to_str()) else {
        return Err(ApplyError::Failed("invalid .deb path".into()));
    };
    if !is_safe_asset_filename(fname) || !fname.ends_with(".deb") {
        return Err(ApplyError::Failed("staged file is not a valid .deb package".into()));
    }
    let expected = normalize_sha256_hex(expected_sha256).ok_or_else(|| ApplyError::ChecksumMismatch("expected SHA-256 digest is malformed".into()))?;
    // Copy the .deb into a root-owned temp dir and verify its SHA-256 *as root*
    // before passing it to `apt-get install`, closing the TOCTOU window across
    // the Polkit privilege boundary. User paths are passed strictly as positional
    // arguments (`$1`, `$2`), never interpolated into shell syntax.
    const ROOT_INSTALL_SCRIPT: &str = "\
set -eu
test -f \"$1\"
test ! -L \"$1\"
d=$(mktemp -d /tmp/gh-rustop-deb.XXXXXX)
trap 'rm -rf \"$d\"' EXIT
cp -- \"$1\" \"$d/pkg.deb\"
test -f \"$d/pkg.deb\"
test ! -L \"$d/pkg.deb\"
printf '%s  %s\\n' \"$2\" \"$d/pkg.deb\" | sha256sum -c --status -
chmod 0755 \"$d\"
chmod 0644 \"$d/pkg.deb\"
apt-get install -y -- \"$d/pkg.deb\"
";
    let out = Command::new("pkexec")
        .args(["/bin/sh", "-c", ROOT_INSTALL_SCRIPT, "gh-rustop-updater"])
        .arg(deb_path)
        .arg(&expected)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| ApplyError::Failed(format!("couldn't run pkexec apt-get install: {e}")))?;
    if out.status.success() {
        spawn_relaunch(exe)?;
        return Ok(());
    }
    // Polkit exits 126 when the user dismisses the authentication dialog.
    if out.status.code() == Some(126) {
        return Err(ApplyError::Cancelled);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let detail = if !stderr.trim().is_empty() { stderr.trim() } else { stdout.trim() };
    let msg =
        if detail.is_empty() { format!("package installation failed (exit code {})", out.status.code().unwrap_or(-1)) } else { crate::redact::redact(detail) };
    Err(ApplyError::Failed(msg))
}

#[cfg(not(target_os = "linux"))]
fn apply_linux_deb(_exe: &Path, _deb_path: &Path, _expected_sha256: &str) -> Result<(), ApplyError> {
    Err(ApplyError::Failed(".deb installation is only supported on Linux".into()))
}

#[cfg(any(windows, unix))]
fn spawn_relaunch(exe: &Path) -> Result<(), ApplyError> {
    use std::process::{Command, Stdio};
    Command::new(exe)
        .arg(format!("{RELAUNCH_AFTER_ARG_PREFIX}{}", std::process::id()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| ApplyError::Failed(format!("couldn't relaunch gh-rustop: {e}")))?;
    Ok(())
}

/// Parses `--relaunch-after=<pid>` when it is the sole CLI argument.
pub fn parse_relaunch_after_arg(args: &[OsString]) -> Option<u32> {
    if args.len() != 2 {
        return None;
    }
    let s = args[1].to_str()?;
    let pid_str = s.strip_prefix(RELAUNCH_AFTER_ARG_PREFIX)?;
    pid_str.parse::<u32>().ok().filter(|&pid| pid > 0)
}

/// Waits up to `timeout` for `pid` to exit so the relaunched instance does not
/// collide with the outgoing instance's single-instance lock.
pub fn wait_for_pid_exit(pid: u32, timeout: Duration) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        // SAFETY: OpenProcess/WaitForSingleObject/CloseHandle are standard Win32 calls.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !handle.is_null() {
                let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
                WaitForSingleObject(handle, ms);
                CloseHandle(handle);
            }
        }
    }
    #[cfg(unix)]
    {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if unix_pid_exited(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, timeout);
    }
}

#[cfg(unix)]
fn unix_pid_exited(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else { return true };
    // SAFETY: kill(pid, 0) sends no signal; it only checks existence.
    let rc = unsafe { libc::kill(raw, 0) };
    if rc == -1 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if matches!(parse_proc_stat_state(&stat), Some('Z' | 'X' | 'x')) {
                return true;
            }
        }
    }
    false
}

/// Extracts the single-letter process state from Linux `/proc/<pid>/stat`,
/// skipping past the last `')'` so process names containing spaces or parens
/// never confuse parsing.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_state(stat: &str) -> Option<char> {
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.trim_start().chars().next()
}

/// Best-effort cleanup of leftover updater-owned backup binaries beside `exe`
/// after a Windows portable self-update swap. Never deletes user-created `*.old` files.
pub fn cleanup_old_exe_backups(exe: &Path) {
    if let (Some(dir), Some(name)) = (exe.parent(), exe.file_name().and_then(|n| n.to_str())) {
        let prefix = format!("{name}{PORTABLE_BACKUP_MARKER}");
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let Some(s) = fname.to_str() else { continue };
                if s.starts_with(&prefix) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Best-effort cleanup of leftover updater backups beside `exe` and stale
/// staged update files inside `updates_dir` (keeping `keep_version`, if any).
/// Pass `prune_kept_parts = false` when a download for `keep_version` is active
/// or starting so its `.part.*` file is never disturbed.
pub fn cleanup_old_updates(exe: &Path, updates_dir: &Path, keep_version: Option<&str>, prune_kept_parts: bool) {
    cleanup_old_exe_backups(exe);
    let keep_dir = keep_version.map(|v| format!("v{v}"));
    if let Ok(entries) = fs::read_dir(updates_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let fname = entry.file_name();
            let Some(s) = fname.to_str() else { continue };
            if keep_dir.as_deref() == Some(s) {
                if prune_kept_parts {
                    if let Ok(inner) = fs::read_dir(&path) {
                        for f in inner.flatten() {
                            if f.file_name().to_str().is_some_and(|n| n.ends_with(".part") || n.contains(".part.")) {
                                let _ = fs::remove_file(f.path());
                            }
                        }
                    }
                }
                continue;
            }
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_sha256sums_and_rejects_bad_ones() {
        let h1 = "a".repeat(64);
        let h2 = "0123456789abcdef".repeat(4);
        let text = format!("# comment\n\n{h1}  gh-rustop.exe\n{} *./gh-rustop-0.2.1-setup.exe\n", h2.to_ascii_uppercase());
        let map = parse_sha256sums(&text).unwrap();
        assert_eq!(map.get("gh-rustop.exe").map(String::as_str), Some(h1.as_str()));
        assert_eq!(map.get("gh-rustop-0.2.1-setup.exe").map(String::as_str), Some(h2.as_str()));

        // Duplicate identical entry is fine; conflicting duplicate fails.
        assert!(parse_sha256sums(&format!("{h1}  a.exe\n{h1}  a.exe\n")).is_ok());
        assert!(parse_sha256sums(&format!("{h1}  a.exe\n{h2}  a.exe\n")).is_err());

        // Path traversal, short hashes and empty manifests fail.
        assert!(parse_sha256sums(&format!("{h1}  ../evil.exe\n")).is_err());
        assert!(parse_sha256sums(&format!("{h1}  sub/evil.exe\n")).is_err());
        assert!(parse_sha256sums(&format!("{h1}  -flag.exe\n")).is_err());
        assert!(parse_sha256sums("deadbeef  a.exe\n").is_err());
        assert!(parse_sha256sums("").is_err());
    }

    #[test]
    fn selects_expected_release_asset_per_install_kind() {
        let win_assets = ["gh-rustop.exe", "gh-rustop-0.2.1-setup.exe", "gh_rustop.pdb", "SHA256SUMS-windows.txt"];
        assert_eq!(select_asset_name(InstallKind::WindowsInnoSetup, "0.2.1", win_assets), Some("gh-rustop-0.2.1-setup.exe"));
        assert_eq!(select_asset_name(InstallKind::WindowsPortable, "0.2.1", win_assets), Some("gh-rustop.exe"));
        assert_eq!(select_asset_name(InstallKind::ManualOnly, "0.2.1", win_assets), None);

        let linux_assets = ["gh-rustop_0.2.1-1_amd64.deb", "gh-rustop-linux-x86_64", "SHA256SUMS-linux.txt"];
        assert_eq!(select_asset_name(InstallKind::LinuxDeb, "0.2.1", linux_assets), Some("gh-rustop_0.2.1-1_amd64.deb"));
        assert_eq!(select_asset_name(InstallKind::LinuxBinary, "0.2.1", linux_assets), Some("gh-rustop-linux-x86_64"));
        assert_eq!(select_asset_name(InstallKind::LinuxAptRepo, "0.2.1", linux_assets), None);

        // Doesn't confuse 0.2.1 with 0.2.10.
        assert_eq!(select_asset_name(InstallKind::LinuxDeb, "0.2.1", ["gh-rustop_0.2.10-1_amd64.deb"]), None);
    }

    #[test]
    fn detects_inno_uninstaller() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_inno_uninstaller(dir.path()));
        fs::write(dir.path().join("unins000.exe"), b"fake").unwrap();
        assert!(has_inno_uninstaller(dir.path()));
    }

    #[test]
    fn staging_path_blocks_traversal() {
        let base = Path::new("/tmp/updates");
        assert!(staging_path(base, "0.2.1", "gh-rustop.exe").is_ok());
        assert!(staging_path(base, "../0.2.1", "gh-rustop.exe").is_err());
        assert!(staging_path(base, "0.2.1", "../evil.exe").is_err());
        assert!(staging_path(base, "-0.2.1", "gh-rustop.exe").is_err());
    }

    #[test]
    fn verify_and_replace_portable_and_unix_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gh-rustop.exe");
        let staged = dir.path().join("staged.exe");
        fs::write(&exe, b"old-version").unwrap();
        fs::write(&staged, b"new-version").unwrap();
        let good_sha = sha256_file(&staged).unwrap();
        let bad_sha = "0".repeat(64);

        assert!(verify_file_sha256(&staged, &good_sha).is_ok());
        assert!(verify_file_sha256(&staged, &bad_sha).is_err());

        // Bad checksum leaves exe untouched.
        assert!(matches!(replace_windows_portable_file(&exe, &staged, &bad_sha), Err(ApplyError::ChecksumMismatch(_))));
        assert_eq!(fs::read(&exe).unwrap(), b"old-version");

        // Good checksum replaces exe and keeps backup.
        let backup = replace_windows_portable_file(&exe, &staged, &good_sha).unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new-version");
        assert_eq!(fs::read(&backup).unwrap(), b"old-version");

        // Cleanup removes updater-created backups and stale partials, but preserves user-created `.old*` backups.
        let user_backup = dir.path().join("gh-rustop.exe.old.0.2.0");
        fs::write(&user_backup, b"user-rollback").unwrap();
        let updates_dir = dir.path().join("updates");
        fs::create_dir_all(updates_dir.join("v0.1.0")).unwrap();
        fs::create_dir_all(updates_dir.join("v0.2.1")).unwrap();
        fs::write(updates_dir.join("v0.2.1").join("gh-rustop.exe.part.123.456"), b"partial").unwrap();
        fs::write(updates_dir.join("v0.2.1").join("gh-rustop.exe"), b"complete").unwrap();
        cleanup_old_updates(&exe, &updates_dir, Some("0.2.1"), true);
        assert!(!backup.exists());
        assert!(user_backup.exists(), "must never remove user-created .old backups");
        assert!(!updates_dir.join("v0.1.0").exists());
        assert!(!updates_dir.join("v0.2.1").join("gh-rustop.exe.part.123.456").exists());
        assert!(updates_dir.join("v0.2.1").join("gh-rustop.exe").exists());

        // Unix atomic replacement test.
        let unix_exe = dir.path().join("gh-rustop-bin");
        fs::write(&unix_exe, b"old-unix").unwrap();
        replace_unix_binary_file(&unix_exe, &staged, &good_sha).unwrap();
        assert_eq!(fs::read(&unix_exe).unwrap(), b"new-version");
    }

    #[test]
    fn parses_relaunch_after_arg() {
        let ok = [OsString::from("gh-rustop"), OsString::from("--relaunch-after=12345")];
        assert_eq!(parse_relaunch_after_arg(&ok), Some(12345));
        let zero = [OsString::from("gh-rustop"), OsString::from("--relaunch-after=0")];
        assert_eq!(parse_relaunch_after_arg(&zero), None);
        let extra = [OsString::from("gh-rustop"), OsString::from("--relaunch-after=123"), OsString::from("open")];
        assert_eq!(parse_relaunch_after_arg(&extra), None);
    }

    #[test]
    fn parses_proc_stat_state_with_parens_in_comm() {
        assert_eq!(parse_proc_stat_state("1234 (gh (rustop)) Z 1 1234 1234"), Some('Z'));
        assert_eq!(parse_proc_stat_state("1234 (gh-rustop) S 1 1234 1234"), Some('S'));
        assert_eq!(parse_proc_stat_state("malformed"), None);
    }

    #[test]
    fn system_bin_dirs_are_detected() {
        assert!(is_system_bin_dir(Path::new("/usr/bin")));
        assert!(is_system_bin_dir(Path::new("/usr/local/bin")));
        assert!(!is_system_bin_dir(Path::new("/home/user/.local/bin")));
    }
}
