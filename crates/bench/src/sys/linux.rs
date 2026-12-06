//! Linux `/proc` process-tree sampler and memory-category attribution.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use super::{HostInfo, MemoryBreakdown, ResourceSample};

fn collect_tree_pids(root: u32) -> Vec<u32> {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if !Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        out.push(pid);
        if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
            for entry in tasks.flatten() {
                if let Ok(s) = fs::read_to_string(entry.path().join("children")) {
                    for tok in s.split_whitespace() {
                        if let Ok(cpid) = tok.parse::<u32>() {
                            stack.push(cpid);
                        }
                    }
                }
            }
        }
    }
    out
}

fn clk_tck() -> f64 {
    // SAFETY: sysconf(_SC_CLK_TCK) is thread-safe and has no preconditions.
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 { v as f64 } else { 100.0 }
}

fn parse_kb_field(text: &str, prefix: &str) -> u64 {
    text.lines().find(|l| l.starts_with(prefix)).and_then(|l| l.split_whitespace().nth(1)).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
}

fn parse_stat_cpu_ticks(pid: u32) -> f64 {
    let Ok(s) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return 0.0;
    };
    // Skip past the comm field `(name)` which may contain spaces or parentheses.
    let Some(rparen) = s.rfind(')') else {
        return 0.0;
    };
    let rest = s.get(rparen + 2..).unwrap_or("");
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After `comm`, index 0 is state (field 3), so:
    // utime = field 14 -> index 11
    // stime = field 15 -> index 12
    // cutime = field 16 -> index 13
    // cstime = field 17 -> index 14
    let get = |ix: usize| fields.get(ix).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let ticks = get(11) + get(12) + get(13) + get(14);
    ticks as f64 / clk_tck()
}

fn parse_status(pid: u32) -> (u64, u32, u64) {
    let Ok(s) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return (0, 0, 0);
    };
    let hwm_kb = parse_kb_field(&s, "VmHWM:");
    let threads = parse_kb_field(&s, "Threads:") as u32;
    let vol = parse_kb_field(&s, "voluntary_ctxt_switches:");
    let nonvol = parse_kb_field(&s, "nonvoluntary_ctxt_switches:");
    (hwm_kb, threads, vol + nonvol)
}

fn parse_io(pid: u32) -> (u64, u64) {
    let Ok(s) = fs::read_to_string(format!("/proc/{pid}/io")) else {
        return (0, 0);
    };
    let read_b = parse_kb_field(&s, "read_bytes:");
    let write_b = parse_kb_field(&s, "write_bytes:");
    (read_b, write_b)
}

fn count_fds_and_inotify(pid: u32) -> (u32, u32) {
    let Ok(rd) = fs::read_dir(format!("/proc/{pid}/fd")) else {
        return (0, 0);
    };
    let mut fds = 0u32;
    let mut watches = 0u32;
    for ent in rd.flatten() {
        fds += 1;
        if let Ok(target) = fs::read_link(ent.path()) {
            if target.to_string_lossy().contains("anon_inode:inotify") {
                if let Some(name) = ent.file_name().to_str() {
                    if let Ok(info) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{name}")) {
                        watches += info.lines().filter(|l| l.starts_with("inotify wd:")).count() as u32;
                    }
                }
            }
        }
    }
    (fds, watches)
}

pub fn sample_tree(root: u32, elapsed_ms: f64) -> Option<ResourceSample> {
    let pids = collect_tree_pids(root);
    if pids.is_empty() {
        return None;
    }
    // `total_processes_spawned` stays 0: /proc only shows live children, so
    // short-lived `git` runs are invisible here. The app's own git counters
    // (scenario `git_spawns`) cover both OSes.
    let mut sample = ResourceSample { elapsed_ms, process_count: pids.len() as u32, ..Default::default() };
    let mut seen = 0u32;
    for pid in pids {
        if let Ok(rollup) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
            let pss = parse_kb_field(&rollup, "Pss:");
            let rss = parse_kb_field(&rollup, "Rss:");
            let priv_dirty = parse_kb_field(&rollup, "Private_Dirty:");
            let swap = parse_kb_field(&rollup, "Swap:");
            sample.primary_mem_kb += pss;
            sample.rss_kb += rss;
            sample.private_commit_kb += priv_dirty;
            sample.swap_kb += swap;
            seen += 1;
        }
        let (hwm, threads, ctxt) = parse_status(pid);
        sample.peak_mem_kb += hwm;
        sample.threads += threads;
        sample.context_switches += ctxt;
        sample.cpu_time_secs += parse_stat_cpu_ticks(pid);
        let (rb, wb) = parse_io(pid);
        sample.io_read_bytes += rb;
        sample.io_write_bytes += wb;
        let (fds, watches) = count_fds_and_inotify(pid);
        sample.handles_or_fds += fds;
        sample.inotify_watches += watches;
    }
    (seen > 0).then_some(sample)
}

/// Categorizes PSS from `/proc/<pid>/smaps` across the process tree into
/// actionable buckets so optimization loops can see *what* uses RAM.
pub fn memory_breakdown(root: u32) -> Option<MemoryBreakdown> {
    let pids = collect_tree_pids(root);
    if pids.is_empty() {
        return None;
    }
    let mut b = MemoryBreakdown::default();
    let mut parsed_any = false;
    for pid in pids {
        let Ok(smaps) = fs::read_to_string(format!("/proc/{pid}/smaps")) else {
            continue;
        };
        parsed_any = true;
        let mut current_mapping = String::new();
        for line in smaps.lines() {
            // Header line starts with hex address range, e.g. "7f... r-xp ..."
            if line.as_bytes().first().is_some_and(|c| c.is_ascii_hexdigit()) && line.contains('-') {
                // Path is the 6th whitespace column onwards (if any).
                let mut parts = line.splitn(6, char::is_whitespace);
                for _ in 0..5 {
                    let _ = parts.next();
                }
                current_mapping = parts.next().unwrap_or("").trim().to_string();
                continue;
            }
            if let Some(rest) = line.strip_prefix("Pss:") {
                let kb = rest.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                if kb == 0 {
                    continue;
                }
                let lower = current_mapping.to_ascii_lowercase();
                if lower.contains("gh-rustop") {
                    b.binary_kb += kb;
                } else if lower.contains("dmabuf")
                    || lower.contains("/dev/dri")
                    || lower.contains("mesa")
                    || lower.contains("vulkan")
                    || lower.contains("nvidia")
                    || lower.contains("radeon")
                    || lower.contains("i915")
                    || lower.contains("amdgpu")
                    || lower.contains("llvmpipe")
                    || lower.contains("lavapipe")
                    || lower.contains("drm")
                    || lower.contains("memfd:")
                {
                    b.gpu_driver_kb += kb;
                } else if lower.contains(".db") || lower.contains("sqlite") {
                    b.sqlite_kb += kb;
                } else if lower.is_empty() || lower == "[heap]" || lower.starts_with("[anon") {
                    b.heap_anon_kb += kb;
                } else if lower.contains(".ttf") || lower.contains(".otf") || lower.contains(".ttc") || lower.contains("font") || lower.contains(".so") {
                    b.fonts_and_libs_kb += kb;
                } else {
                    b.other_kb += kb;
                }
            }
        }
    }
    parsed_any.then_some(b)
}

pub fn terminate_tree(root: u32) {
    let mut pids = collect_tree_pids(root);
    // Kill descendants first, then root.
    pids.reverse();
    for pid in pids {
        // SAFETY: sending SIGKILL to a child PID we spawned.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

pub fn collect_host_info(git_version: String) -> HostInfo {
    let os_version = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("PRETTY_NAME=")).map(|l| l.trim_start_matches("PRETTY_NAME=").trim_matches('"').to_string()))
        .unwrap_or_else(|| "linux".into());
    let cpu_model = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string()))
        .unwrap_or_default();
    let total_ram_mb = fs::read_to_string("/proc/meminfo").ok().map(|s| parse_kb_field(&s, "MemTotal:") / 1024).unwrap_or(0);
    let load_avg_1m = fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()));

    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let display_server = match (wayland, x11) {
        (true, _) => "wayland".into(),
        (false, true) => "x11".into(),
        (false, false) => "headless".into(),
    };

    let icd = std::env::var("VK_ICD_FILENAMES").unwrap_or_default().to_ascii_lowercase();
    let software = icd.contains("lvp") || icd.contains("lavapipe") || std::env::var("LIBGL_ALWAYS_SOFTWARE").as_deref() == Ok("1");
    let gpu_hint = detect_linux_gpu_hint();
    let gpu_mode = if !wayland && !x11 {
        "headless".into()
    } else if software || gpu_hint.to_ascii_lowercase().contains("llvmpipe") || gpu_hint.to_ascii_lowercase().contains("lavapipe") {
        "software".into()
    } else {
        "hardware".into()
    };

    HostInfo {
        os: "linux".into(),
        os_version,
        arch: std::env::consts::ARCH.into(),
        cpu_model,
        cpu_cores: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
        total_ram_mb,
        display_server,
        gpu_mode,
        gpu_hint,
        git_version,
        load_avg_1m,
    }
}

fn detect_linux_gpu_hint() -> String {
    let mut drivers = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/class/drm") {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            if let Ok(uevent) = fs::read_to_string(ent.path().join("device/uevent")) {
                if let Some(d) = uevent.lines().find(|l| l.starts_with("DRIVER=")).map(|l| l.trim_start_matches("DRIVER=")) {
                    if !drivers.iter().any(|x| x == d) {
                        drivers.push(d.to_string());
                    }
                }
            }
        }
    }
    if drivers.is_empty() { "unknown".into() } else { drivers.join(",") }
}
