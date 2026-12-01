//! **What the operating system says the server process is holding** — the number next to the report's own estimate.
//!
//! `MemoryReport` accounts for the tables the analysis owns; it cannot see allocator headers, spare capacity, code,
//! thread stacks or a library's static data. On Windows the number a reader compares against is Task Manager's
//! **private working set**, so the page shows it beside the tracked total rather than pretending the two are the same.
//!
//! The Windows path uses `GetProcessMemoryInfo` directly: `psapi` is already linked by the platform, and the three
//! counters (working set, private bytes, private working set) are the ones Task Manager exposes. Linux reads
//! `/proc/self/statm` for the resident set. Other platforms answer `None`, and the page omits the card.

use serde::{Deserialize, Serialize};

/// The process counters the operating system can give us. Every field is optional because no API is guaranteed to
/// answer on every platform the server builds for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessMemory {
    /// Total resident bytes (`WorkingSetSize` on Windows, resident pages × page size on Linux).
    pub working_set_bytes: Option<u64>,
    /// Private committed bytes (`PrivateUsage` on Windows). Not the same as resident.
    pub private_bytes: Option<u64>,
    /// **The number Task Manager labels "Memory"** on Windows: the private working set, which excludes pages shared
    /// with other processes. `None` where the platform does not expose it.
    pub private_working_set_bytes: Option<u64>,
}

/// The current process's counters, or all-`None` when this platform has no implementation.
pub fn current() -> ProcessMemory {
    platform::current()
}

#[cfg(windows)]
mod platform {
    use super::ProcessMemory;
    use std::ffi::c_void;

    /// `PROCESS_MEMORY_COUNTERS_EX2`, the widest form `GetProcessMemoryInfo` accepts. The first three `SIZE_T`
    /// fields after the two `DWORD`s are the ones the page reads; the rest are the platform's own bookkeeping.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
        private_working_set_size: usize,
        shared_commit_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
    }

    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, cb: u32) -> i32;
    }

    pub(super) fn current() -> ProcessMemory {
        let mut counters = Counters {
            cb: size_of::<Counters>() as u32,
            ..Counters::default()
        };
        // SAFETY: `counters` is a live, correctly sized `PROCESS_MEMORY_COUNTERS_EX2`, and the handle is the
        // pseudo-handle for this process — the call only writes into the struct it was given.
        let answered =
            unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        if answered == 0 {
            return ProcessMemory::default();
        }
        ProcessMemory {
            working_set_bytes: Some(counters.working_set_size as u64),
            private_bytes: Some(counters.private_usage as u64),
            private_working_set_bytes: Some(counters.private_working_set_size as u64),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::ProcessMemory;

    pub(super) fn current() -> ProcessMemory {
        // `/proc/self/statm` is `size resident shared text lib data dt` in pages. Only the resident field is used;
        // the page size is the ordinary 4 KiB on every Linux target this server ships for, and a wrong page size
        // would be a smaller error than no number at all.
        let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
            return ProcessMemory::default();
        };
        let resident = statm
            .split_whitespace()
            .nth(1)
            .and_then(|pages| pages.parse::<u64>().ok())
            .map(|pages| pages.saturating_mul(4096));
        ProcessMemory {
            working_set_bytes: resident,
            ..ProcessMemory::default()
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use super::ProcessMemory;

    pub(super) fn current() -> ProcessMemory {
        ProcessMemory::default()
    }
}
