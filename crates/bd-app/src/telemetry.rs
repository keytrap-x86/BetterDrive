//! Lightweight, zero-allocation process RAM, CPU, and transfer throughput sampler
//! for the live sidebar sparkline.

use std::collections::VecDeque;
use std::time::Instant;

const HISTORY: usize = 36;

/// Rolling 36-sample (1 Hz) telemetry buffer for the current BetterDrive process.
pub struct TelemetrySampler {
    pub ram_mb: VecDeque<f32>,
    pub cpu_pct: VecDeque<f32>,
    pub net_kbps: VecDeque<f32>,
    logical_cpus: f64,
    last_at: Instant,
    last_cpu_secs: f64,
    last_transfer_bytes: u64,
    /// Watermark of the newest completed transfer seen in `bd_activity::Snapshot::recent`
    /// so cross-process transfers (e.g. macOS File Provider extension) also appear in NET.
    last_journal_watermark: Option<(u64, String, u64)>,
}

impl TelemetrySampler {
    pub fn new() -> Self {
        let initial_ram = sample_ram_mb().max(1.0);
        let initial_cpu = sample_cpu_secs();
        let initial_bytes = bd_activity::transfer_bytes();
        let logical_cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1) as f64;

        let mut ram_mb = VecDeque::with_capacity(HISTORY);
        let mut cpu_pct = VecDeque::with_capacity(HISTORY);
        let mut net_kbps = VecDeque::with_capacity(HISTORY);
        for _ in 0..HISTORY {
            ram_mb.push_back(initial_ram);
            cpu_pct.push_back(0.0);
            net_kbps.push_back(0.0);
        }

        Self {
            ram_mb,
            cpu_pct,
            net_kbps,
            logical_cpus,
            last_at: Instant::now(),
            last_cpu_secs: initial_cpu,
            last_transfer_bytes: initial_bytes,
            last_journal_watermark: None,
        }
    }

    /// Initializes the activity-journal watermark from existing history on startup
    /// without distorting the initial `dt` or pushing a zero-interval CPU spike.
    pub fn seed_watermark(&mut self, recent: &[bd_activity::Past]) {
        if let Some(newest) = recent
            .iter()
            .find(|p| matches!(p.kind, bd_activity::Kind::Download | bd_activity::Kind::Upload))
        {
            self.last_journal_watermark = Some((newest.time, newest.what.clone(), newest.amount));
        }
    }

    /// Samples current RAM (MB), CPU (%), and transfer throughput (KB/s).
    /// `recent` optionally passes the latest `bd_activity::Past` entries so
    /// out-of-process transfers (macOS File Provider) also register on the NET trace.
    pub fn sample(&mut self, recent: &[bd_activity::Past]) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_at).as_secs_f64().max(0.1);
        self.last_at = now;

        let ram = sample_ram_mb().max(0.0);

        let cpu_now = sample_cpu_secs();
        let cpu_delta = (cpu_now - self.last_cpu_secs).max(0.0);
        self.last_cpu_secs = cpu_now;
        let cpu = ((cpu_delta / (dt * self.logical_cpus)) * 100.0).clamp(0.0, 100.0) as f32;

        let bytes_now = bd_activity::transfer_bytes();
        let mut delta_bytes = bytes_now.saturating_sub(self.last_transfer_bytes);
        self.last_transfer_bytes = bytes_now;

        // Also count cross-process transfers recorded in the shared activity journal
        // when in-process counter did not move.
        let mut cross_bytes = 0u64;
        if let Some(newest) = recent
            .iter()
            .find(|p| matches!(p.kind, bd_activity::Kind::Download | bd_activity::Kind::Upload))
        {
            let newest_key = (newest.time, newest.what.clone(), newest.amount);
            if let Some(prev) = &self.last_journal_watermark {
                if *prev != newest_key {
                    for entry in recent {
                        if !matches!(entry.kind, bd_activity::Kind::Download | bd_activity::Kind::Upload) {
                            continue;
                        }
                        if entry.time == prev.0 && entry.what == prev.1 && entry.amount == prev.2 {
                            break;
                        }
                        cross_bytes = cross_bytes.saturating_add(entry.amount);
                    }
                }
            }
            self.last_journal_watermark = Some(newest_key);
        }
        if delta_bytes == 0 && cross_bytes > 0 {
            delta_bytes = cross_bytes;
        }

        let net_kbps = (delta_bytes as f64 / 1024.0 / dt) as f32;

        push_ring(&mut self.ram_mb, ram);
        push_ring(&mut self.cpu_pct, cpu);
        push_ring(&mut self.net_kbps, net_kbps.max(0.0));
    }

    pub fn last_ram(&self) -> f32 {
        self.ram_mb.back().copied().unwrap_or(0.0)
    }

    pub fn last_cpu(&self) -> f32 {
        self.cpu_pct.back().copied().unwrap_or(0.0)
    }

    pub fn last_net(&self) -> f32 {
        self.net_kbps.back().copied().unwrap_or(0.0)
    }
}

fn push_ring(ring: &mut VecDeque<f32>, value: f32) {
    if ring.len() >= HISTORY {
        ring.pop_front();
    }
    ring.push_back(value);
}

/// Formats throughput cleanly for the sidebar legend.
pub fn format_net_rate(kbps: f32) -> String {
    if kbps < 1.0 {
        "0 KB/s".into()
    } else if kbps >= 1024.0 {
        format!("{:.1} MB/s", kbps / 1024.0)
    } else {
        format!("{:.0} KB/s", kbps)
    }
}

/// Compact throughput label without a space before the unit (e.g. `12.4MB/s`)
/// so all three telemetry chips fit cleanly in the 212px compact sidebar.
pub fn format_net_rate_compact(kbps: f32) -> String {
    if kbps < 1.0 {
        "0KB/s".into()
    } else if kbps >= 1024.0 {
        format!("{:.1}MB/s", kbps / 1024.0)
    } else {
        format!("{:.0}KB/s", kbps)
    }
}

#[cfg(target_os = "macos")]
fn sample_ram_mb() -> f32 {
    // Use `proc_pid_rusage(..., RUSAGE_INFO_V2)` for `ri_phys_footprint` (exact Activity Monitor figure).
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `libc::getpid()` is the current process, `RUSAGE_INFO_V2` matches `rusage_info_v2`,
    // and `info` is a valid writable buffer of the exact required size.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            info.as_mut_ptr().cast::<libc::rusage_info_t>(),
        )
    };
    if rc == 0 {
        // SAFETY: `proc_pid_rusage` returned 0, so the kernel initialized `info`.
        let info = unsafe { info.assume_init() };
        let bytes = if info.ri_phys_footprint > 0 {
            info.ri_phys_footprint
        } else {
            info.ri_resident_size
        };
        return bytes as f32 / (1024.0 * 1024.0);
    }
    // Fallback to rusage maxrss (bytes on macOS).
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `ru` is a valid writable `libc::rusage` out-buffer for `RUSAGE_SELF`.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) } == 0 {
        // SAFETY: `getrusage` returned 0, so `ru` is initialized.
        let ru = unsafe { ru.assume_init() };
        return (ru.ru_maxrss as f32) / (1024.0 * 1024.0);
    }
    0.0
}

#[cfg(target_os = "linux")]
fn sample_ram_mb() -> f32 {
    if let Ok(statm) = std::fs::read_to_string("/proc/self/statm") {
        let mut parts = statm.split_whitespace();
        let _size = parts.next();
        if let Some(rss_pages) = parts.next().and_then(|s| s.parse::<u64>().ok()) {
            // SAFETY: `libc::sysconf(_SC_PAGESIZE)` is a thread-safe POSIX query with no pointer arguments.
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            return (rss_pages.saturating_mul(page_size)) as f32 / (1024.0 * 1024.0);
        }
    }
    0.0
}

#[cfg(windows)]
fn sample_ram_mb() -> f32 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX, PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle for the current process and has no preconditions.
    let process = unsafe { GetCurrentProcess() };
    // Prefer `PrivateWorkingSetSize` (matches Windows 10/11 Task Manager's "Memory" column)
    // rather than total `WorkingSetSize` (which double-counts shared OS DLLs).
    let mut ex2 = std::mem::MaybeUninit::<PROCESS_MEMORY_COUNTERS_EX2>::zeroed();
    let cb2 = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
    // SAFETY: `ex2` is a valid writable buffer of size `cb2`, matching `PROCESS_MEMORY_COUNTERS_EX2`.
    if unsafe { K32GetProcessMemoryInfo(process, ex2.as_mut_ptr().cast::<PROCESS_MEMORY_COUNTERS>(), cb2) } != 0 {
        // SAFETY: `K32GetProcessMemoryInfo` succeeded, so `ex2` is initialized.
        let counters = unsafe { ex2.assume_init() };
        let bytes = if counters.PrivateWorkingSetSize > 0 {
            counters.PrivateWorkingSetSize
        } else if counters.PrivateUsage > 0 {
            counters.PrivateUsage
        } else {
            counters.WorkingSetSize
        };
        return bytes as f32 / (1024.0 * 1024.0);
    }
    let mut ex = std::mem::MaybeUninit::<PROCESS_MEMORY_COUNTERS_EX>::zeroed();
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: `ex` is a valid writable buffer of size `cb`, matching `PROCESS_MEMORY_COUNTERS_EX`.
    if unsafe { K32GetProcessMemoryInfo(process, ex.as_mut_ptr().cast::<PROCESS_MEMORY_COUNTERS>(), cb) } != 0 {
        // SAFETY: `K32GetProcessMemoryInfo` succeeded, so `ex` is initialized.
        let counters = unsafe { ex.assume_init() };
        let bytes = if counters.PrivateUsage > 0 {
            counters.PrivateUsage
        } else {
            counters.WorkingSetSize
        };
        return bytes as f32 / (1024.0 * 1024.0);
    }
    0.0
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn sample_ram_mb() -> f32 {
    0.0
}

#[cfg(unix)]
fn sample_cpu_secs() -> f64 {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `ru` is a valid writable `libc::rusage` out-buffer for `RUSAGE_SELF`.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr()) } == 0 {
        // SAFETY: `getrusage` returned 0, so `ru` is initialized.
        let ru = unsafe { ru.assume_init() };
        let user = ru.ru_utime.tv_sec as f64 + ru.ru_utime.tv_usec as f64 / 1_000_000.0;
        let sys = ru.ru_stime.tv_sec as f64 + ru.ru_stime.tv_usec as f64 / 1_000_000.0;
        return user + sys;
    }
    0.0
}

#[cfg(windows)]
fn sample_cpu_secs() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let mut create = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = create;
    let mut kernel = create;
    let mut user = create;
    // SAFETY: All four `FILETIME` out-pointers are valid writable locals and `GetCurrentProcess()`
    // returns the current process pseudo-handle.
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut create, &mut exit, &mut kernel, &mut user) };
    if ok != 0 {
        let to_secs = |ft: FILETIME| -> f64 {
            let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
            ticks as f64 / 10_000_000.0
        };
        return to_secs(kernel) + to_secs(user);
    }
    0.0
}

#[cfg(not(any(unix, windows)))]
fn sample_cpu_secs() -> f64 {
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_produces_bounded_real_metrics() {
        let mut s = TelemetrySampler::new();
        assert_eq!(s.ram_mb.len(), HISTORY);
        assert!(s.last_ram() > 0.0, "process RAM should be positive");
        s.sample(&[]);
        assert_eq!(s.ram_mb.len(), HISTORY);
        assert!(s.last_cpu() >= 0.0);
        assert!(s.last_net() >= 0.0);
        assert_eq!(format_net_rate(0.0), "0 KB/s");
        assert_eq!(format_net_rate(512.0), "512 KB/s");
        assert_eq!(format_net_rate(2048.0), "2.0 MB/s");
    }

    #[test]
    fn format_net_rate_compact_fits_compact_sidebar_budget() {
        assert_eq!(format_net_rate_compact(0.0), "0KB/s");
        assert_eq!(format_net_rate_compact(0.9), "0KB/s");
        assert_eq!(format_net_rate_compact(512.0), "512KB/s");
        assert_eq!(format_net_rate_compact(1024.0), "1.0MB/s");
        assert_eq!(format_net_rate_compact(12.4 * 1024.0), "12.4MB/s");
        assert_eq!(format_net_rate_compact(999.9 * 1024.0), "999.9MB/s");

        // 212px compact sidebar - 1px border - 2 * 8px horizontal row padding = 195px budget.
        // Each compact chip has 8px horizontal padding (px_1), 2px border, 5.5px dot, and 2px gap (gap_0p5)
        // = 17.5px chrome, plus ~6.5px per 10.5px monospace character; two 2px gaps sit between 3 chips.
        const COMPACT_ROW_BUDGET_PX: f32 = 195.0;
        const CHIP_CHROME_PX: f32 = 17.5;
        const MONO_CHAR_PX: f32 = 6.5;
        const ROW_GAPS_PX: f32 = 4.0;

        let chip_w = |label: &str| (CHIP_CHROME_PX + label.chars().count() as f32 * MONO_CHAR_PX).max(24.0);

        for (ram, cpu, net_kbps) in [
            ("142M", "18.4%", 12.4 * 1024.0),
            ("512M", "48.2%", 512.0),
            ("999M", "99.9%", 999.9 * 1024.0),
        ] {
            let net = format_net_rate_compact(net_kbps);
            let total = chip_w(ram) + chip_w(cpu) + chip_w(&net) + ROW_GAPS_PX;
            assert!(
                total <= COMPACT_ROW_BUDGET_PX,
                "compact chips ({ram}, {cpu}, {net}) estimated at {total}px exceed {COMPACT_ROW_BUDGET_PX}px budget"
            );
        }
    }
}
