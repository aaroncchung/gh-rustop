//! Giving memory the app is done with back to the system.

/// Hands back memory the app holds but isn't using. On Windows that's mostly
/// what the graphics driver filled in while starting: about 14 MB that is
/// never read again, but can't be freed. Pages still in use come back the
/// next time they're touched, which costs a few ms once.
pub fn release_unused() {
    // SAFETY: both take plain values and only affect this process.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
}
