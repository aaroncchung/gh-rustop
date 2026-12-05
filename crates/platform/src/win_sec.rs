//! Security plumbing for the local pipes (R-7).
//!
//! Pipe names, the pipe SDDL and the data-folder key are plain string code
//! and compile everywhere, so they're tested on Linux too. The Windows half
//! finds the user's SID, checks who owns a pipe, connects to a pipe without
//! sending a byte before the server is verified, and puts deadlines on pipe
//! I/O with `CancelIoEx`/`CancelSynchronousIo` (named pipes have no
//! read/write timeouts).

use std::path::Path;

/// Security descriptor for our pipes: owned by `sid`, with a protected DACL
/// that grants `sid` (and nobody else) full access.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn pipe_sddl(sid: &str) -> String {
    format!("O:{sid}D:P(A;;GA;;;{sid})")
}

/// 64-bit FNV-1a.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// A stable key for a data folder: FNV-1a over its lowercased UTF-16 form.
/// One running instance per data folder, so a `GH_RUSTOP_HOME` profile
/// (tests, the bench) never forwards into the user's running app.
pub(crate) fn data_dir_key(data: &Path) -> u64 {
    let lower = data.to_string_lossy().to_lowercase();
    let bytes: Vec<u8> = lower.encode_utf16().flat_map(u16::to_le_bytes).collect();
    fnv1a64(&bytes)
}

/// `gh-rustop-<sid>-<key>`: per user (by SID, not the reusable user name)
/// and per data folder.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn instance_pipe_name(sid: &str, data: &Path) -> String {
    format!("gh-rustop-{sid}-{:016x}", data_dir_key(data))
}

/// `gh-rustop-helper-<sid>-<32 random hex>`: unguessable, unlike a PID.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn helper_pipe_name(sid: &str) -> String {
    use rand::RngExt;
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("gh-rustop-helper-{sid}-{hex}")
}

#[cfg(windows)]
pub(crate) use imp::*;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        DuplicateHandle, ERROR_PIPE_BUSY, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{
        EqualSid, GetLengthSid, GetTokenInformation, IsValidSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
    use windows_sys::Win32::System::IO::{CancelIoEx, CancelSynchronousIo};
    use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, THREAD_TERMINATE};

    /// The current user's SID: its bytes (8-byte aligned, as `EqualSid`
    /// expects a well-formed `SID`) and its `S-1-5-…` string form.
    pub(crate) struct UserSid {
        buf: Vec<u64>,
        pub(crate) string: String,
    }

    impl UserSid {
        fn as_psid(&self) -> PSID {
            self.buf.as_ptr().cast_mut().cast::<c_void>()
        }
    }

    /// The user of this process's token (`TokenUser`).
    pub(crate) fn current_user_sid() -> io::Result<UserSid> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no
        // closing; `token` is a valid out-pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken succeeded, so we own this handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut len = 0u32;
        // SAFETY: a size query: null buffer of length 0, `len` is valid.
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, std::ptr::null_mut(), 0, &mut len) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 storage keeps TOKEN_USER (pointer-aligned) correctly aligned.
        let mut info = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `info` holds at least `len` writable bytes.
        if unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, info.as_mut_ptr().cast(), len, &mut len) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: on success the buffer starts with a TOKEN_USER whose SID
        // points into the same buffer, which outlives these uses.
        let psid = unsafe { (*info.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `psid` comes from the token information above.
        if psid.is_null() || unsafe { IsValidSid(psid) } == 0 {
            return Err(io::Error::other("the process token has no valid user SID"));
        }
        // SAFETY: `psid` is a valid SID (checked above).
        let sid_len = unsafe { GetLengthSid(psid) } as usize;
        let mut buf = vec![0u64; sid_len.div_ceil(8)];
        // SAFETY: `psid` is `sid_len` readable bytes and `buf` at least that
        // many writable ones; they don't overlap.
        unsafe { std::ptr::copy_nonoverlapping(psid.cast::<u8>(), buf.as_mut_ptr().cast::<u8>(), sid_len) };
        let mut wide: *mut u16 = std::ptr::null_mut();
        // SAFETY: `psid` is valid; `wide` receives a LocalAlloc'd string.
        if unsafe { ConvertSidToStringSidW(psid, &mut wide) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: ConvertSidToStringSidW returned a NUL-terminated string,
        // freed right after with LocalFree as documented.
        let string = unsafe {
            let s = wide_to_string(wide);
            LocalFree(wide.cast());
            s
        };
        Ok(UserSid { buf, string })
    }

    /// # Safety
    /// `p` must point to a NUL-terminated UTF-16 string.
    unsafe fn wide_to_string(p: *const u16) -> String {
        let mut n = 0;
        // SAFETY: the caller guarantees a terminating NUL.
        while unsafe { *p.add(n) } != 0 {
            n += 1;
        }
        // SAFETY: the `n` units before the NUL are readable.
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
    }

    /// Fails with `PermissionDenied` unless `handle`'s owner is `own`.
    pub(crate) fn verify_pipe_owner(handle: HANDLE, own: &UserSid) -> io::Result<()> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `handle` is an open pipe handle with READ_CONTROL (implied
        // by GENERIC_READ); all out-pointers are valid or null.
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        // SAFETY: `owner` points into `sd` (alive until LocalFree below) and
        // `own` is a valid SID.
        let same = !owner.is_null() && unsafe { EqualSid(owner, own.as_psid()) } != 0;
        // SAFETY: GetSecurityInfo allocated `sd` with LocalAlloc.
        unsafe { LocalFree(sd) };
        if same { Ok(()) } else { Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe isn't owned by this user")) }
    }

    /// Connects to `\\.\pipe\<name>` and checks that the current user owns it
    /// before anything is written. Identification-level impersonation only,
    /// so a rogue server can't act as us. Returns the pipe and the server PID.
    pub(crate) fn connect_pipe(name: &str, own: &UserSid) -> io::Result<(File, u32)> {
        let path: Vec<u16> = format!(r"\\.\pipe\{name}").encode_utf16().chain(std::iter::once(0)).collect();
        for attempt in 0..2 {
            // SAFETY: `path` is NUL-terminated; no security attributes or template.
            let h = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_NONE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    std::ptr::null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE {
                let e = io::Error::last_os_error();
                if attempt == 0 && e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                    // SAFETY: `path` is NUL-terminated.
                    unsafe { WaitNamedPipeW(path.as_ptr(), 2000) };
                    continue;
                }
                return Err(e);
            }
            // SAFETY: CreateFileW succeeded, so we own this handle.
            let h = unsafe { OwnedHandle::from_raw_handle(h) };
            verify_pipe_owner(h.as_raw_handle(), own)?;
            let mut pid = 0u32;
            // SAFETY: `h` is an open client pipe handle; `pid` is valid.
            if unsafe { GetNamedPipeServerProcessId(h.as_raw_handle(), &mut pid) } == 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok((File::from(h), pid));
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "the pipe stayed busy"))
    }

    /// Runs `f` (blocking I/O on `handle`) with a deadline: past `timeout`,
    /// pending I/O is cancelled (again every 50 ms until `f` returns), so a
    /// silent peer can't hold us forever. Both kinds of pipe handle are
    /// covered: `CancelIoEx` on the handle for overlapped `interprocess`
    /// pipes, and `CancelSynchronousIo` on this thread for the synchronous
    /// client pipes from [`connect_pipe`] (`CancelIoEx` doesn't reach a
    /// thread blocked in synchronous I/O).
    ///
    /// The watchdog is stopped and joined before this returns, even if `f`
    /// panics, so it never touches `handle` (which must stay open until this
    /// returns) or this thread's later I/O. If the watchdog can't be set up,
    /// `f` isn't run: an error, never unbounded I/O.
    pub(crate) fn with_deadline<T>(handle: HANDLE, timeout: Duration, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let thread = current_thread_handle()?;
        let raw_handle = handle as usize;
        let raw_thread = thread.as_raw_handle() as usize;
        let (tx, rx) = mpsc::channel::<()>();
        let watchdog = std::thread::Builder::new().name("pipe-deadline".into()).spawn(move || {
            let mut wait = timeout;
            while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(wait) {
                // SAFETY: the guard below keeps both handles open until this
                // thread is joined; a failed cancel (nothing pending) is fine.
                unsafe {
                    CancelIoEx(raw_handle as HANDLE, std::ptr::null());
                    CancelSynchronousIo(raw_thread as HANDLE);
                }
                wait = Duration::from_millis(50);
            }
        })?;
        let _guard = WatchdogGuard { stop: Some(tx), watchdog: Some(watchdog), _thread: thread };
        f()
    }

    /// A real handle to the calling thread (the pseudo-handle from
    /// `GetCurrentThread` means "the caller" in whichever thread uses it),
    /// with only the right `CancelSynchronousIo` needs.
    fn current_thread_handle() -> io::Result<OwnedHandle> {
        let mut h: HANDLE = std::ptr::null_mut();
        // SAFETY: pseudo-handles for this process and thread; `h` is a valid
        // out-pointer.
        let ok = unsafe { DuplicateHandle(GetCurrentProcess(), GetCurrentThread(), GetCurrentProcess(), &mut h, THREAD_TERMINATE, 0, 0) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DuplicateHandle succeeded, so we own this handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(h) })
    }

    /// Stops and joins the deadline watchdog on drop (also while unwinding),
    /// before the thread handle it uses is closed.
    struct WatchdogGuard {
        stop: Option<mpsc::Sender<()>>,
        watchdog: Option<std::thread::JoinHandle<()>>,
        // Dropped after `drop` below has joined the watchdog.
        _thread: OwnedHandle,
    }

    impl Drop for WatchdogGuard {
        fn drop(&mut self) {
            // Disconnecting the channel ends the watchdog's loop.
            drop(self.stop.take());
            if let Some(w) = self.watchdog.take() {
                let _ = w.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sddl_grants_only_the_user() {
        assert_eq!(pipe_sddl("S-1-5-21-1-2-3-1001"), "O:S-1-5-21-1-2-3-1001D:P(A;;GA;;;S-1-5-21-1-2-3-1001)");
    }

    #[test]
    fn fnv1a64_matches_reference_values() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn pipe_names_are_per_user_and_per_data_dir() {
        let sid = "S-1-5-21-1-2-3-1001";
        let a = instance_pipe_name(sid, Path::new(r"C:\Users\me\AppData\Local\gh-rustop"));
        // Windows paths are case-insensitive: same folder, same instance.
        assert_eq!(a, instance_pipe_name(sid, Path::new(r"c:\users\ME\appdata\local\GH-RUSTOP")));
        assert_ne!(a, instance_pipe_name(sid, Path::new(r"C:\Temp\bench\data")));
        assert_ne!(a, instance_pipe_name("S-1-5-21-1-2-3-1002", Path::new(r"C:\Users\me\AppData\Local\gh-rustop")));
        assert!(a.starts_with("gh-rustop-S-1-5-21-1-2-3-1001-"));
        assert_eq!(a.len(), "gh-rustop-S-1-5-21-1-2-3-1001-".len() + 16);

        let h1 = helper_pipe_name(sid);
        let h2 = helper_pipe_name(sid);
        assert_ne!(h1, h2);
        let suffix = h1.strip_prefix("gh-rustop-helper-S-1-5-21-1-2-3-1001-").unwrap();
        assert_eq!(suffix.len(), 32);
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn distinct_app_dirs_give_distinct_keys() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        assert_ne!(data_dir_key(&a.path().join("data")), data_dir_key(&b.path().join("data")));
        assert_eq!(data_dir_key(&a.path().join("data")), data_dir_key(&a.path().join("data")));
    }

    #[cfg(windows)]
    #[test]
    fn current_user_sid_is_a_sid() {
        let sid = current_user_sid().unwrap();
        assert!(sid.string.starts_with("S-1-"), "{}", sid.string);
    }
}
