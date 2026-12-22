//! Windows Win32 / Job Object process-tree sampler and memory attribution.
//!
//! Uses a Win32 Job Object to track cumulative CPU, I/O, peak memory, and
//! child process count (including short-lived `git.exe` children) plus
//! `PROCESS_MEMORY_COUNTERS_EX2` for accurate Private Working Set (§3.2).

use std::collections::{HashMap, HashSet};
use std::os::windows::io::AsRawHandle;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAndIoAccountingInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQueryEx};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetMappedFileNameW, K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION, SYSTEM_CPU_SET_INFORMATION_0_0};
use windows_sys::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetGuiResources, GetProcessHandleCount, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS, OpenProcess,
    PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_VM_READ, SetProcessAffinityMask,
};

use super::{HostInfo, MemoryBreakdown, ResourceSample};

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(h: HANDLE) -> Option<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE { None } else { Some(Self(h)) }
    }
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid non-null Win32 handle owned exclusively by this guard.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

// SAFETY: Win32 Job handles are kernel objects safe to query/terminate across threads.
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

pub struct JobHandle {
    handle: OwnedHandle,
}

impl JobHandle {
    pub fn attach(child: &Child) -> Option<Self> {
        // SAFETY: creating an unnamed job object with default security.
        let job = OwnedHandle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        // SAFETY: zeroed JOBOBJECT_EXTENDED_LIMIT_INFORMATION is valid.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: valid job handle and matching struct size.
        let _ = unsafe {
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        let proc_handle = child.as_raw_handle() as HANDLE;
        // SAFETY: child is alive and we own a valid job handle.
        if unsafe { AssignProcessToJobObject(job.raw(), proc_handle) } == 0 {
            return None;
        }
        Some(Self { handle: job })
    }

    pub fn accounting(&self) -> Option<(f64, u64, u64, u32, u64)> {
        // SAFETY: zeroed Win32 POD structs are valid.
        let mut info: JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle.raw(),
                JobObjectBasicAndIoAccountingInformation,
                (&raw mut info).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let ext_ok = unsafe {
            QueryInformationJobObject(
                self.handle.raw(),
                JobObjectExtendedLimitInformation,
                (&raw mut ext).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        // Win32 time units are 100-nanosecond intervals.
        let cpu_100ns = info.BasicInfo.TotalUserTime.saturating_add(info.BasicInfo.TotalKernelTime).max(0) as u64;
        let cpu_secs = cpu_100ns as f64 / 10_000_000.0;
        let peak_kb = if ext_ok != 0 { (ext.PeakJobMemoryUsed / 1024) as u64 } else { 0 };
        Some((cpu_secs, info.IoInfo.ReadTransferCount, info.IoInfo.WriteTransferCount, info.BasicInfo.TotalProcesses, peak_kb))
    }

    pub fn terminate(&self) {
        // SAFETY: terminating our own child job object.
        unsafe {
            TerminateJobObject(self.handle.raw(), 1);
        }
    }
}

fn collect_tree_pids(root: u32) -> Vec<(u32, u32)> {
    // SAFETY: taking a system-wide process snapshot.
    let Some(snap) = OwnedHandle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return vec![(root, 0)];
    };
    // SAFETY: POD struct initialized with dwSize as required by Win32.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut threads: HashMap<u32, u32> = HashMap::new();
    // SAFETY: valid snapshot handle and initialized entry buffer.
    if unsafe { Process32FirstW(snap.raw(), &mut entry) } != 0 {
        loop {
            let pid = entry.th32ProcessID;
            let ppid = entry.th32ParentProcessID;
            threads.insert(pid, entry.cntThreads);
            if pid != ppid {
                children.entry(ppid).or_default().push(pid);
            }
            if unsafe { Process32NextW(snap.raw(), &mut entry) } == 0 {
                break;
            }
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    while let Some(p) = stack.pop() {
        if !seen.insert(p) {
            continue;
        }
        if let Some(&t) = threads.get(&p) {
            out.push((p, t));
            if let Some(cs) = children.get(&p) {
                stack.extend(cs.iter().copied());
            }
        }
    }
    out
}

fn filetime_to_secs(ft: FILETIME) -> f64 {
    let v = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    v as f64 / 10_000_000.0
}

fn open_proc(pid: u32, want_vm_read: bool) -> Option<OwnedHandle> {
    let access = if want_vm_read { PROCESS_QUERY_INFORMATION | PROCESS_VM_READ } else { PROCESS_QUERY_LIMITED_INFORMATION };
    // SAFETY: OpenProcess returns null on failure, checked by OwnedHandle::new.
    OwnedHandle::new(unsafe { OpenProcess(access, 0, pid) }).or_else(|| OwnedHandle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }))
}

/// Returns `(private_ws_kb, working_set_kb, private_commit_kb, shared_commit_kb, peak_ws_kb)`.
fn query_memory_kb(handle: HANDLE) -> Option<(u64, u64, u64, u64, u64)> {
    // SAFETY: zeroed POD struct with `cb` set to exact size.
    let mut ex2: PROCESS_MEMORY_COUNTERS_EX2 = unsafe { std::mem::zeroed() };
    ex2.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    let ok2 = unsafe { K32GetProcessMemoryInfo(handle, (&raw mut ex2).cast::<PROCESS_MEMORY_COUNTERS>(), ex2.cb) };
    if ok2 != 0 {
        return Some((
            (ex2.PrivateWorkingSetSize / 1024) as u64,
            (ex2.WorkingSetSize / 1024) as u64,
            (ex2.PrivateUsage / 1024) as u64,
            ex2.SharedCommitUsage / 1024,
            (ex2.PeakWorkingSetSize / 1024) as u64,
        ));
    }
    // Fallback for older Windows builds without EX2.
    let mut ex: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    ex.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe { K32GetProcessMemoryInfo(handle, (&raw mut ex).cast::<PROCESS_MEMORY_COUNTERS>(), ex.cb) };
    if ok != 0 {
        return Some((
            (ex.PrivateUsage / 1024) as u64,
            (ex.WorkingSetSize / 1024) as u64,
            (ex.PrivateUsage / 1024) as u64,
            0,
            (ex.PeakWorkingSetSize / 1024) as u64,
        ));
    }
    None
}

pub fn sample_tree(root: u32, job: Option<&JobHandle>, elapsed_ms: f64) -> Option<ResourceSample> {
    let pids = collect_tree_pids(root);
    if pids.is_empty() {
        return None;
    }
    let mut sample = ResourceSample { elapsed_ms, process_count: pids.len() as u32, total_processes_spawned: pids.len() as u32, ..Default::default() };
    let mut seen = 0u32;
    let mut per_pid_cpu = 0.0f64;
    let mut per_pid_read = 0u64;
    let mut per_pid_write = 0u64;

    for (pid, threads) in pids {
        sample.threads += threads;
        let Some(h) = open_proc(pid, false) else {
            continue;
        };
        if let Some((priv_ws, ws, commit, shared_commit, peak_ws)) = query_memory_kb(h.raw()) {
            sample.primary_mem_kb += priv_ws;
            sample.rss_kb += ws;
            sample.private_commit_kb += commit;
            sample.swap_kb += shared_commit;
            sample.peak_mem_kb += peak_ws;
            seen += 1;
        }
        let mut hcount = 0u32;
        if unsafe { GetProcessHandleCount(h.raw(), &mut hcount) } != 0 {
            sample.handles_or_fds += hcount;
        }
        sample.gdi_objects += unsafe { GetGuiResources(h.raw(), GR_GDIOBJECTS) };
        sample.user_objects += unsafe { GetGuiResources(h.raw(), GR_USEROBJECTS) };

        let (mut c, mut e, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) = unsafe { std::mem::zeroed() };
        if unsafe { GetProcessTimes(h.raw(), &mut c, &mut e, &mut k, &mut u) } != 0 {
            per_pid_cpu += filetime_to_secs(k) + filetime_to_secs(u);
        }
        let mut io: IO_COUNTERS = unsafe { std::mem::zeroed() };
        if unsafe { GetProcessIoCounters(h.raw(), &mut io) } != 0 {
            per_pid_read += io.ReadTransferCount;
            per_pid_write += io.WriteTransferCount;
        }
    }

    if let Some((job_cpu, job_r, job_w, total_procs, job_peak_kb)) = job.and_then(JobHandle::accounting) {
        sample.cpu_time_secs = job_cpu.max(per_pid_cpu);
        sample.io_read_bytes = job_r.max(per_pid_read);
        sample.io_write_bytes = job_w.max(per_pid_write);
        sample.total_processes_spawned = total_procs.max(sample.process_count);
        sample.peak_mem_kb = sample.peak_mem_kb.max(job_peak_kb);
    } else {
        sample.cpu_time_secs = per_pid_cpu;
        sample.io_read_bytes = per_pid_read;
        sample.io_write_bytes = per_pid_write;
    }

    (seen > 0).then_some(sample)
}

/// Keeps `pid` on the fastest kind of core, or gives it all of them back.
/// Where Windows puts a mostly idle thread is a coin toss on hybrid CPUs,
/// and the same work takes over twice the time on the slowest kind.
pub fn pin_to_fast_cores(pid: u32, pin: bool) {
    let mut len = 0u32;
    // SAFETY: asks for the size of the list only.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, std::ptr::null_mut(), 0) };
    let mut sets = vec![SYSTEM_CPU_SET_INFORMATION::default(); (len as usize).div_ceil(size_of::<SYSTEM_CPU_SET_INFORMATION>())];
    // SAFETY: `sets` holds at least `len` bytes; the entries are fixed-size.
    if unsafe { GetSystemCpuSetInformation(sets.as_mut_ptr(), len, &mut len, std::ptr::null_mut(), 0) } == 0 {
        return;
    }
    // SAFETY: the only entry type there is.
    let cores: Vec<_> = sets.iter().map(|s| unsafe { s.Anonymous.CpuSet }).filter(|c| c.Group == 0).collect();
    let class = |c: &SYSTEM_CPU_SET_INFORMATION_0_0| c.EfficiencyClass;
    let fastest = cores.iter().map(class).max();
    let mask = cores.iter().filter(|c| !pin || Some(class(c)) == fastest).fold(0usize, |m, c| m | 1 << c.LogicalProcessorIndex);
    // SAFETY: plain call; a null handle is checked by `OwnedHandle`.
    if let Some(h) = OwnedHandle::new(unsafe { OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }) {
        // SAFETY: `h` is a live process handle with set-information access.
        unsafe { SetProcessAffinityMask(h.raw(), mask) };
    }
}

/// Walks committed virtual memory regions across the process tree to attribute
/// memory to executable, heap, GPU/DXGI/D3D11, fonts/DLLs, and SQLite.
pub fn memory_breakdown(root: u32) -> Option<MemoryBreakdown> {
    let pids = collect_tree_pids(root);
    if pids.is_empty() {
        return None;
    }
    let mut b = MemoryBreakdown::default();
    let mut parsed_any = false;
    let mut name_buf = vec![0u16; 512];

    for (pid, _) in pids {
        let Some(h) = open_proc(pid, true) else {
            continue;
        };
        let mut addr: usize = 0;
        loop {
            let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            let ret = unsafe { VirtualQueryEx(h.raw(), addr as *const core::ffi::c_void, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) };
            if ret == 0 {
                break;
            }
            parsed_any = true;
            if mbi.State == MEM_COMMIT {
                let kb = (mbi.RegionSize / 1024) as u64;
                if mbi.Type == MEM_PRIVATE {
                    b.heap_anon_kb += kb;
                } else if mbi.Type == MEM_IMAGE || mbi.Type == MEM_MAPPED {
                    let len = unsafe { K32GetMappedFileNameW(h.raw(), mbi.BaseAddress, name_buf.as_mut_ptr(), name_buf.len() as u32) } as usize;
                    let lower = if len > 0 { String::from_utf16_lossy(&name_buf[..len.min(name_buf.len())]).to_ascii_lowercase() } else { String::new() };
                    if lower.contains("gh-rustop") {
                        b.binary_kb += kb;
                    } else if lower.contains("d3d")
                        || lower.contains("dxgi")
                        || lower.contains("dxcore")
                        || lower.contains("nvoglv")
                        || lower.contains("nvwgf")
                        || lower.contains("amd")
                        || lower.contains("igd")
                        || lower.contains("vulkan")
                    {
                        b.gpu_driver_kb += kb;
                    } else if lower.contains(".db") || lower.contains("sqlite") {
                        b.sqlite_kb += kb;
                    } else if lower.contains(".dll") || lower.contains(".ttf") || lower.contains(".otf") || lower.contains(".ttc") || lower.contains("fonts") {
                        b.fonts_and_libs_kb += kb;
                    } else {
                        b.other_kb += kb;
                    }
                } else {
                    b.other_kb += kb;
                }
            }
            let next = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
            if next <= addr {
                break;
            }
            addr = next;
        }
    }
    parsed_any.then_some(b)
}

pub fn collect_host_info(git_version: String) -> HostInfo {
    let cpu_model = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_default();
    let os_version = std::process::Command::new("cmd")
        .args(["/C", "ver"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "windows".into());

    HostInfo {
        os: "windows".into(),
        os_version,
        arch: std::env::consts::ARCH.into(),
        cpu_model,
        cpu_cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        total_ram_mb: 0,
        display_server: "win32".into(),
        gpu_mode: "hardware".into(),
        gpu_hint: "dx11".into(),
        git_version,
        load_avg_1m: None,
    }
}
