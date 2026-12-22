//! Cross-OS native resource sampling (Ubuntu `/proc` + Windows Win32/Job Objects).
//!
//! Emits the exact same `ResourceSample` and `MemoryBreakdown` types on both
//! operating systems with zero external subprocesses (no PowerShell/WMI/Python).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

use std::collections::BTreeMap;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Categorized memory attribution (in KB) to help minimize RAM usage.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryBreakdown {
    /// Executable image & read-only binary sections (`gh-rustop`, `.text`/`.rodata`).
    pub binary_kb: u64,
    /// Anonymous heap / private allocations.
    pub heap_anon_kb: u64,
    /// GPU / Vulkan / Mesa / DMA-buf / DXGI / D3D11 / driver mappings.
    pub gpu_driver_kb: u64,
    /// Shared libraries and font files (`.so`, `.dll`, `.ttf`, `.otf`, fontconfig).
    pub fonts_and_libs_kb: u64,
    /// SQLite database / WAL / SHM mappings.
    pub sqlite_kb: u64,
    /// Remaining mapped files / stacks / misc.
    pub other_kb: u64,
}

impl MemoryBreakdown {
    #[cfg(test)]
    pub fn total_kb(&self) -> u64 {
        self.binary_kb + self.heap_anon_kb + self.gpu_driver_kb + self.fonts_and_libs_kb + self.sqlite_kb + self.other_kb
    }

    pub fn to_mb_map(&self) -> BTreeMap<String, f64> {
        let mut m = BTreeMap::new();
        let mb = |kb: u64| kb as f64 / 1024.0;
        m.insert("binary_mb".into(), mb(self.binary_kb));
        m.insert("heap_anon_mb".into(), mb(self.heap_anon_kb));
        m.insert("gpu_driver_mb".into(), mb(self.gpu_driver_kb));
        m.insert("fonts_and_libs_mb".into(), mb(self.fonts_and_libs_kb));
        m.insert("sqlite_mb".into(), mb(self.sqlite_kb));
        m.insert("other_mb".into(), mb(self.other_kb));
        m
    }
}

/// One point-in-time snapshot across the entire process tree.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResourceSample {
    pub elapsed_ms: f64,
    /// Live processes in the tree at this sample instant.
    pub process_count: u32,
    /// Primary SPEC §3.2 memory metric: PSS (Linux) or Private Working Set (Windows), in KB.
    pub primary_mem_kb: u64,
    /// Secondary memory metric: RSS (Linux) or Working Set (Windows), in KB.
    pub rss_kb: u64,
    /// Private dirty (Linux) or Commit / PrivateUsage (Windows), in KB.
    pub private_commit_kb: u64,
    /// Swap usage (Linux) or shared commit (Windows), in KB.
    pub swap_kb: u64,
    /// Peak resident/working-set high-water mark, in KB.
    pub peak_mem_kb: u64,
    /// Cumulative CPU time (user + kernel) across the tree in seconds.
    pub cpu_time_secs: f64,
    /// Cumulative read bytes across the tree.
    pub io_read_bytes: u64,
    /// Cumulative write bytes across the tree.
    pub io_write_bytes: u64,
    /// Total live threads across the tree.
    pub threads: u32,
    /// Open file descriptors (Linux) or kernel handles (Windows).
    pub handles_or_fds: u32,
    /// Linux inotify watches (0 on Windows).
    pub inotify_watches: u32,
    /// Windows GDI + USER object count (0 on Linux).
    pub gdi_objects: u32,
    pub user_objects: u32,
    /// Cumulative context switches (Linux voluntary + nonvoluntary; 0 on Windows).
    pub context_switches: u64,
    /// Total processes spawned in the Job Object (Windows only; 0 on Linux).
    pub total_processes_spawned: u32,
}

/// Aggregated statistics over a continuous sampling window.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowResourceSummary {
    pub duration_secs: f64,
    pub sample_count: usize,
    pub primary_mem_median_mb: f64,
    pub primary_mem_peak_mb: f64,
    pub primary_mem_end_mb: f64,
    pub rss_median_mb: f64,
    pub rss_peak_mb: f64,
    pub private_commit_median_mb: f64,
    pub private_commit_peak_mb: f64,
    /// Average CPU usage as a percentage of one CPU core (`delta_cpu_s / delta_wall_s * 100`).
    pub cpu_pct: f64,
    /// Total CPU seconds consumed during the window.
    pub cpu_secs: f64,
    pub io_read_kb: f64,
    pub io_write_kb: f64,
    pub peak_threads: u32,
    pub peak_handles_or_fds: u32,
    pub peak_inotify_watches: u32,
    pub peak_gdi_objects: u32,
    pub peak_user_objects: u32,
    pub context_switches_per_sec: f64,
    pub total_processes_spawned: u32,
    pub breakdown: Option<MemoryBreakdown>,
}

/// Hardware, OS, and display environment metadata for apples-to-apples comparisons.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostInfo {
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub cpu_model: String,
    pub cpu_cores: usize,
    pub total_ram_mb: u64,
    pub display_server: String,
    pub gpu_mode: String,
    pub gpu_hint: String,
    pub git_version: String,
    pub load_avg_1m: Option<f64>,
}

/// Platform handle attached to a spawned child process (Win32 Job Object on Windows).
pub struct ProcessTracker {
    pub pid: u32,
    #[cfg(windows)]
    job: Option<windows::JobHandle>,
}

impl ProcessTracker {
    pub fn attach(child: &Child) -> Self {
        let pid = child.id();
        #[cfg(windows)]
        let job = windows::JobHandle::attach(child);
        Self {
            pid,
            #[cfg(windows)]
            job,
        }
    }

    pub fn sample(&self, started: Instant) -> Option<ResourceSample> {
        #[cfg(target_os = "linux")]
        {
            linux::sample_tree(self.pid, started.elapsed().as_secs_f64() * 1000.0)
        }
        #[cfg(windows)]
        {
            windows::sample_tree(self.pid, self.job.as_ref(), started.elapsed().as_secs_f64() * 1000.0)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = started;
            None
        }
    }

    /// Keeps the app on the fastest kind of core while CPU time is measured.
    pub fn pin_to_fast_cores(&self, pin: bool) {
        #[cfg(windows)]
        windows::pin_to_fast_cores(self.pid, pin);
        #[cfg(not(windows))]
        let _ = pin;
    }

    /// CPU time (ms) the whole process tree has used, exited children included.
    pub fn tree_cpu_ms(&self) -> Option<f64> {
        self.sample(Instant::now()).map(|s| s.cpu_time_secs * 1000.0)
    }

    pub fn memory_breakdown(&self) -> Option<MemoryBreakdown> {
        #[cfg(target_os = "linux")]
        {
            linux::memory_breakdown(self.pid)
        }
        #[cfg(windows)]
        {
            windows::memory_breakdown(self.pid)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            None
        }
    }

    /// Terminates the entire process tree cleanly (Job Object on Windows, tree kill on Linux).
    pub fn terminate_tree(&self) {
        #[cfg(target_os = "linux")]
        {
            linux::terminate_tree(self.pid);
        }
        #[cfg(windows)]
        {
            if let Some(job) = &self.job {
                job.terminate();
            }
        }
    }
}

/// Background 250 ms resource sampler that records a time-series over a workload window.
pub struct BackgroundSampler {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Vec<ResourceSample>>>,
    started: Instant,
}

impl BackgroundSampler {
    pub fn start(tracker: Arc<ProcessTracker>, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let started = Instant::now();
        let handle = std::thread::Builder::new()
            .name("bench-resource-sampler".into())
            .spawn(move || {
                let mut samples = Vec::new();
                if let Some(s) = tracker.sample(started) {
                    samples.push(s);
                }
                while !stop2.load(Ordering::Acquire) {
                    std::thread::sleep(interval);
                    if let Some(s) = tracker.sample(started) {
                        samples.push(s);
                    }
                }
                samples
            })
            .expect("spawn resource sampler");
        Self { stop, handle: Some(handle), started }
    }

    pub fn finish(mut self, breakdown: Option<MemoryBreakdown>) -> (WindowResourceSummary, Vec<ResourceSample>) {
        self.stop.store(true, Ordering::Release);
        let samples = self.handle.take().and_then(|h| h.join().ok()).unwrap_or_default();
        let duration_secs = self.started.elapsed().as_secs_f64().max(1e-6);
        let summary = summarize_samples(&samples, duration_secs, breakdown);
        (summary, samples)
    }
}

pub fn summarize_samples(samples: &[ResourceSample], duration_secs: f64, breakdown: Option<MemoryBreakdown>) -> WindowResourceSummary {
    if samples.is_empty() {
        return WindowResourceSummary { duration_secs, breakdown, ..Default::default() };
    }
    let kb_to_mb = |kb: u64| kb as f64 / 1024.0;
    let mut prim: Vec<f64> = samples.iter().map(|s| kb_to_mb(s.primary_mem_kb)).collect();
    let mut rss: Vec<f64> = samples.iter().map(|s| kb_to_mb(s.rss_kb)).collect();
    let mut priv_c: Vec<f64> = samples.iter().map(|s| kb_to_mb(s.private_commit_kb)).collect();
    prim.sort_by(f64::total_cmp);
    rss.sort_by(f64::total_cmp);
    priv_c.sort_by(f64::total_cmp);

    let first = samples.first().unwrap();
    let last = samples.last().unwrap();
    let wall = ((last.elapsed_ms - first.elapsed_ms) / 1000.0).max(duration_secs).max(1e-6);
    let cpu_secs = (last.cpu_time_secs - first.cpu_time_secs).max(0.0);
    let cpu_pct = (cpu_secs / wall) * 100.0;
    let io_read_kb = last.io_read_bytes.saturating_sub(first.io_read_bytes) as f64 / 1024.0;
    let io_write_kb = last.io_write_bytes.saturating_sub(first.io_write_bytes) as f64 / 1024.0;
    let ctx_delta = last.context_switches.saturating_sub(first.context_switches) as f64;

    let primary_mem_peak_mb = samples.iter().map(|s| kb_to_mb(s.primary_mem_kb)).fold(0.0f64, f64::max);
    let rss_peak_mb = samples.iter().map(|s| kb_to_mb(s.rss_kb.max(s.peak_mem_kb))).fold(0.0f64, f64::max);
    let private_commit_peak_mb = samples.iter().map(|s| kb_to_mb(s.private_commit_kb)).fold(0.0f64, f64::max);

    WindowResourceSummary {
        duration_secs: wall,
        sample_count: samples.len(),
        primary_mem_median_mb: prim[prim.len() / 2],
        primary_mem_peak_mb,
        primary_mem_end_mb: kb_to_mb(last.primary_mem_kb),
        rss_median_mb: rss[rss.len() / 2],
        rss_peak_mb,
        private_commit_median_mb: priv_c[priv_c.len() / 2],
        private_commit_peak_mb,
        cpu_pct,
        cpu_secs,
        io_read_kb,
        io_write_kb,
        peak_threads: samples.iter().map(|s| s.threads).max().unwrap_or(0),
        peak_handles_or_fds: samples.iter().map(|s| s.handles_or_fds).max().unwrap_or(0),
        peak_inotify_watches: samples.iter().map(|s| s.inotify_watches).max().unwrap_or(0),
        peak_gdi_objects: samples.iter().map(|s| s.gdi_objects).max().unwrap_or(0),
        peak_user_objects: samples.iter().map(|s| s.user_objects).max().unwrap_or(0),
        context_switches_per_sec: ctx_delta / wall,
        total_processes_spawned: samples.iter().map(|s| s.total_processes_spawned).max().unwrap_or(0),
        breakdown,
    }
}

/// Computes linear regression slope (`y_unit / index`) for leak-rate detection.
pub fn linear_slope(ys: &[f64]) -> f64 {
    let n = ys.len();
    if n < 2 {
        return 0.0;
    }
    let nf = n as f64;
    let mean_x = (nf - 1.0) / 2.0;
    let mean_y = ys.iter().sum::<f64>() / nf;
    let mut num = 0.0;
    let mut den = 0.0;
    for (i, &y) in ys.iter().enumerate() {
        let dx = i as f64 - mean_x;
        num += dx * (y - mean_y);
        den += dx * dx;
    }
    if den.abs() < 1e-12 { 0.0 } else { num / den }
}

pub fn collect_host_info(git_version: String) -> HostInfo {
    #[cfg(target_os = "linux")]
    {
        linux::collect_host_info(git_version)
    }
    #[cfg(windows)]
    {
        windows::collect_host_info(git_version)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        HostInfo {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            cpu_cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            git_version,
            ..Default::default()
        }
    }
}

/// Checks whether a live GUI window can likely be created on this host.
pub fn has_display() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) || std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(windows)]
    {
        true
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

/// Sample the current process (used in unit tests and self-checks).
#[cfg(test)]
pub fn sample_current_process() -> Option<ResourceSample> {
    let pid = std::process::id();
    #[cfg(target_os = "linux")]
    {
        linux::sample_tree(pid, 0.0)
    }
    #[cfg(windows)]
    {
        windows::sample_tree(pid, None, 0.0)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
pub fn breakdown_current_process() -> Option<MemoryBreakdown> {
    let pid = std::process::id();
    #[cfg(target_os = "linux")]
    {
        linux::memory_breakdown(pid)
    }
    #[cfg(windows)]
    {
        windows::memory_breakdown(pid)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_and_breakdown_self() {
        let s = sample_current_process().expect("sample current process");
        assert!(s.primary_mem_kb > 0);
        assert!(s.rss_kb >= s.primary_mem_kb || cfg!(windows));
        assert!(s.threads >= 1);
        let b = breakdown_current_process().expect("memory breakdown");
        assert!(b.total_kb() > 0);
    }

    #[test]
    fn linear_slope_detects_growth() {
        let flat = linear_slope(&[50.0, 50.0, 50.0, 50.0]);
        assert!(flat.abs() < 1e-9);
        let leak = linear_slope(&[50.0, 52.0, 54.0, 56.0]);
        assert!((leak - 2.0).abs() < 1e-9);
    }
}
