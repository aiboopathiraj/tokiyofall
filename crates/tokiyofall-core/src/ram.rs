use serde::{Deserialize, Serialize};

pub const TASK_WEIGHT_LIGHT_MB: u64 = 96;
pub const TASK_WEIGHT_HEAVY_MB: u64 = 384;

/// Live snapshot of physical and reclaimable host RAM used to size background
/// task concurrency dynamically without starving the OS or swapping.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct RamSnapshot {
    pub total_mb: u64,
    pub available_mb: u64,
    pub free_mb: u64,
    pub inactive_mb: u64,
    pub wired_mb: u64,
    pub compressed_mb: u64,
    pub reserve_mb: u64,
    pub usable_mb: u64,
    pub max_concurrent_tasks: usize,
    pub max_acp_workers: usize,
}

impl RamSnapshot {
    /// Computes task and worker concurrency limits from raw memory counters.
    pub fn from_counts(
        total_mb: u64,
        free_mb: u64,
        inactive_mb: u64,
        wired_mb: u64,
        compressed_mb: u64,
    ) -> Self {
        let total = total_mb.max(2048);
        let available_mb = free_mb.saturating_add(inactive_mb);
        // Reserve ~10% of physical RAM (clamped 1.0-2.5 GB) so macOS, audio,
        // and the user's active apps always keep smooth headroom.
        let reserve_mb = (total / 10).clamp(1024, 2560);
        let usable_mb = available_mb.saturating_sub(reserve_mb);
        let max_concurrent_tasks = (usable_mb / TASK_WEIGHT_HEAVY_MB).clamp(1, 16) as usize;
        let max_acp_workers = (usable_mb / 550).clamp(1, 6) as usize;

        Self {
            total_mb: total,
            available_mb,
            free_mb,
            inactive_mb,
            wired_mb,
            compressed_mb,
            reserve_mb,
            usable_mb,
            max_concurrent_tasks,
            max_acp_workers,
        }
    }

    /// Samples live OS RAM metrics (Mach `host_statistics64` on macOS,
    /// `/proc/meminfo` on Linux, `GlobalMemoryStatusEx` on Windows).
    pub fn sample() -> Self {
        #[cfg(target_os = "macos")]
        {
            if let Some(snap) = sample_macos_ram() {
                return snap;
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(snap) = sample_linux_ram() {
                return snap;
            }
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(snap) = sample_windows_ram() {
                return snap;
            }
        }
        Self::from_counts(8192, 2048, 1024, 1024, 0)
    }

    /// Effective total RAM budget (in MB) available for queued/active background tasks.
    /// Ensures at least one heavy task can always proceed even under pressure.
    pub fn task_budget_mb(&self) -> u64 {
        self.usable_mb.max(TASK_WEIGHT_HEAVY_MB)
    }
}

#[cfg(target_os = "macos")]
fn sample_macos_ram() -> Option<RamSnapshot> {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    const HOST_VM_INFO64: i32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    extern "C" {
        fn mach_host_self() -> u32;
        fn host_page_size(host: u32, out_page_size: *mut usize) -> i32;
        fn host_statistics64(
            host_priv: u32,
            flavor: i32,
            host_info_out: *mut i32,
            host_info_out_cnt: *mut u32,
        ) -> i32;
        fn sysctlbyname(
            name: *const i8,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *mut c_void,
            newlen: usize,
        ) -> i32;
    }

    const _: () = assert!(size_of::<VmStatistics64>() == 152);

    unsafe {
        let mut page_size: usize = 4096;
        let host = mach_host_self();
        if host_page_size(host, &mut page_size) != 0 || page_size == 0 {
            page_size = 4096;
        }

        let mut vm: VmStatistics64 = zeroed();
        let mut count: u32 = (size_of::<VmStatistics64>() / size_of::<u32>()) as u32;
        if host_statistics64(
            host,
            HOST_VM_INFO64,
            (&mut vm as *mut VmStatistics64).cast::<i32>(),
            &mut count,
        ) != 0
        {
            return None;
        }

        let mut total_bytes: u64 = 0;
        let mut sz = size_of::<u64>();
        let key = b"hw.memsize\0";
        if sysctlbyname(
            key.as_ptr().cast::<i8>(),
            (&mut total_bytes as *mut u64).cast::<c_void>(),
            &mut sz,
            null_mut(),
            0,
        ) != 0
        {
            total_bytes = 8 * 1024 * 1024 * 1024;
        }

        let mib = 1024 * 1024u64;
        let ps = page_size as u64;
        let total_mb = total_bytes / mib;
        let free_mb = (vm.free_count as u64).saturating_mul(ps) / mib;
        let inactive_mb = (vm.inactive_count as u64).saturating_mul(ps) / mib;
        let wired_mb = (vm.wire_count as u64).saturating_mul(ps) / mib;
        let compressed_mb = (vm.compressor_page_count as u64).saturating_mul(ps) / mib;
        Some(RamSnapshot::from_counts(
            total_mb,
            free_mb,
            inactive_mb,
            wired_mb,
            compressed_mb,
        ))
    }
}

#[cfg(target_os = "linux")]
fn sample_linux_ram() -> Option<RamSnapshot> {
    let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb = 0u64;
    let mut avail_kb = 0u64;
    let mut free_kb = 0u64;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let Some(k) = parts.next() else { continue };
        let Some(v_str) = parts.next() else { continue };
        let val: u64 = v_str.parse().unwrap_or(0);
        match k {
            "MemTotal:" => total_kb = val,
            "MemAvailable:" => avail_kb = val,
            "MemFree:" => free_kb = val,
            _ => {}
        }
    }
    let total_mb = total_kb / 1024;
    let free_mb = free_kb / 1024;
    let inactive_mb = avail_kb.saturating_sub(free_kb) / 1024;
    Some(RamSnapshot::from_counts(total_mb, free_mb, inactive_mb, 0, 0))
}

#[cfg(target_os = "windows")]
fn sample_windows_ram() -> Option<RamSnapshot> {
    use std::mem::size_of;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct MemoryStatusEx {
        dwLength: u32,
        dwMemoryLoad: u32,
        ullTotalPhys: u64,
        ullAvailPhys: u64,
        ullTotalPageFile: u64,
        ullAvailPageFile: u64,
        ullTotalVirtual: u64,
        ullAvailVirtual: u64,
        ullAvailExtendedVirtual: u64,
    }

    const _: () = assert!(size_of::<MemoryStatusEx>() == 64);

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
    }

    let mut ms = MemoryStatusEx {
        dwLength: size_of::<MemoryStatusEx>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut ms as *mut MemoryStatusEx) };
    if ok == 0 {
        return None;
    }
    let mib = 1024 * 1024u64;
    let total_mb = ms.ullTotalPhys / mib;
    let avail_mb = ms.ullAvailPhys / mib;
    Some(RamSnapshot::from_counts(total_mb, avail_mb, 0, 0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_snapshot_scales_parallelism_with_available_memory() {
        let low = RamSnapshot::from_counts(8192, 200, 900, 2200, 800);
        assert_eq!(low.reserve_mb, 1024);
        assert_eq!(low.usable_mb, 76);
        assert_eq!(low.max_concurrent_tasks, 1);
        assert_eq!(low.max_acp_workers, 1);

        let plenty = RamSnapshot::from_counts(16384, 500, 6200, 2400, 950);
        assert_eq!(plenty.reserve_mb, 1638);
        assert_eq!(plenty.usable_mb, 5062);
        assert_eq!(plenty.max_concurrent_tasks, 13);
        assert_eq!(plenty.max_acp_workers, 6);

        let live = RamSnapshot::sample();
        assert!(live.total_mb >= 2048);
        assert!(live.max_concurrent_tasks >= 1);
    }
}
