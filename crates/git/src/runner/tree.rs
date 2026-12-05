//! Keeps a `git` child and every process it starts together, so cancelling a
//! call also stops the helpers, hooks and filters Git started (R-55).
//!
//! - **Unix:** the child calls `setsid()` before `exec`, so it leads a new
//!   session and process group with no controlling terminal. Cancelling
//!   sends `SIGKILL` to the whole group. Without a terminal, a helper that
//!   tries to prompt on `/dev/tty` (ssh with no askpass, a terminal editor)
//!   fails at once instead of being stopped by `SIGTTIN` and hanging.
//! - **Windows:** the child is put in a Job Object right after it starts.
//!   Cancelling calls `TerminateJobObject`. The job doesn't use
//!   `KILL_ON_JOB_CLOSE`, so a daemon Git starts on a normal run (the
//!   built-in fsmonitor, say) keeps running after the call, as it does on
//!   Unix where only a cancelled call kills its group.
//!
//! A call that finished normally never kills anything: [`ProcessTree::disarm`]
//! is called once the child has been reaped.

/// The process tree of one `git` child; kills it on drop unless disarmed.
pub(super) struct ProcessTree {
    #[cfg(unix)]
    pgid: Option<i32>,
    #[cfg(windows)]
    job: Option<job::Job>,
    armed: bool,
}

impl ProcessTree {
    /// Sets up `cmd` so the child starts its own process group (Unix).
    pub(super) fn configure(cmd: &mut tokio::process::Command) {
        #[cfg(unix)]
        {
            // SAFETY: `setsid` is async-signal-safe and touches no memory of
            // the parent; it can only fail if the child already leads a
            // process group, which a freshly forked child never does.
            unsafe {
                cmd.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
            }
        }
        #[cfg(not(unix))]
        let _ = cmd;
    }

    /// Takes charge of a freshly spawned child.
    pub(super) fn attach(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        {
            // `setsid` made the child the leader: its pid is the group id.
            Self { pgid: child.id().and_then(|p| i32::try_from(p).ok()), armed: true }
        }
        #[cfg(windows)]
        {
            let job = child.raw_handle().and_then(|h| match job::Job::with_process(h) {
                Ok(j) => Some(j),
                Err(e) => {
                    // An enclosing job that forbids nesting: fall back to
                    // killing only `git` itself (`kill_on_drop`).
                    tracing::debug!(error = %e, "couldn't put git in a job object");
                    None
                }
            });
            Self { job, armed: true }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = child;
            Self { armed: true }
        }
    }

    /// The child exited and was reaped: leave whatever it left behind alone
    /// (and never signal a process group id that could be reused).
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }

    /// Kills the whole tree now (the child is reaped by the caller).
    pub(super) fn kill(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.filter(|p| *p > 1) {
            // SAFETY: plain syscall; the group exists until its leader is
            // reaped, which hasn't happened while armed.
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(windows)]
mod job {
    use std::io;
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// An unnamed Job Object holding one `git` and its descendants.
    pub(super) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel handle usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub(super) fn with_process(process: RawHandle) -> io::Result<Self> {
            // SAFETY: no security attributes and no name: a private job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            // Processes that ask to leave the job (CREATE_BREAKAWAY_FROM_JOB)
            // may; otherwise their CreateProcess would fail. BREAKAWAY_OK is
            // an extended limit: the basic information class rejects it.
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            // SAFETY: the pointer and size describe `limits`, which outlives the call.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `process` is the live child's handle, owned by tokio's
            // `Child` for at least as long as this call.
            if unsafe { AssignProcessToJobObject(job.0, process as HANDLE) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub(super) fn terminate(&self) {
            // SAFETY: valid job handle owned by `self`.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: we own the handle and close it once.
            unsafe { CloseHandle(self.0) };
        }
    }
}
