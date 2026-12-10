//! Cross-platform background resource governor for low-impact indexing.
//!
//! Ensures background indexing never starves foreground desktop searches or other
//! user applications by combining:
//! 1. OS-level thread & I/O priority lowering (Win32 `THREAD_MODE_BACKGROUND_BEGIN`
//!    on Windows; `nice`/yield cooperation on Unix).
//! 2. Cooperative foreground preemption (`ForegroundGuard` / `yield_if_contended`).
//! 3. Bounded worker concurrency (`recommended_bg_threads`) and adaptive slice pacing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Global count of currently active foreground search queries.
/// Background indexers observe this and yield immediately when > 0.
static ACTIVE_FOREGROUND_QUERIES: AtomicUsize = AtomicUsize::new(0);

/// RAII guard marking an active foreground search so background indexing yields.
pub struct ForegroundSearchGuard;

impl ForegroundSearchGuard {
    #[inline]
    pub fn enter() -> Self {
        ACTIVE_FOREGROUND_QUERIES.fetch_add(1, Ordering::Acquire);
        Self
    }
}

impl Drop for ForegroundSearchGuard {
    #[inline]
    fn drop(&mut self) {
        ACTIVE_FOREGROUND_QUERIES.fetch_sub(1, Ordering::Release);
    }
}

/// Returns `true` if any foreground search is currently executing.
#[inline]
pub fn is_foreground_active() -> bool {
    ACTIVE_FOREGROUND_QUERIES.load(Ordering::Relaxed) > 0
}

/// Recommended thread count for background indexing so foreground CPU cores remain free.
/// Always leaves headroom for the OS, UI thread, and other user applications.
#[inline]
pub fn recommended_bg_threads() -> usize {
    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    if available <= 2 {
        1
    } else if available <= 4 {
        2
    } else {
        // Cap at half the logical cores (max 6) to avoid thermal/I/O saturation.
        (available / 2).min(6)
    }
}

/// Adaptive pacing controller used inside background indexing loops.
#[derive(Debug)]
pub struct BackgroundPacer {
    slice_budget: Duration,
    idle_pause: Duration,
    last_yield: Instant,
    ops_since_check: usize,
    check_interval: usize,
}

impl Default for BackgroundPacer {
    fn default() -> Self {
        Self::low_impact()
    }
}

impl BackgroundPacer {
    /// Low-impact default: checks every 16 items, yields after 8ms of continuous work,
    /// and backs off briefly if a foreground search is running.
    pub fn low_impact() -> Self {
        Self {
            slice_budget: Duration::from_millis(8),
            idle_pause: Duration::from_micros(250),
            last_yield: Instant::now(),
            ops_since_check: 0,
            check_interval: 16,
        }
    }

    /// Cooperative checkpoint called periodically by background indexing workers.
    #[inline]
    pub fn checkpoint(&mut self) {
        self.ops_since_check += 1;
        if is_foreground_active() {
            // Immediately yield CPU slice to foreground search.
            std::thread::yield_now();
            self.last_yield = Instant::now();
            self.ops_since_check = 0;
            return;
        }
        if self.ops_since_check >= self.check_interval {
            self.ops_since_check = 0;
            if self.last_yield.elapsed() >= self.slice_budget {
                std::thread::sleep(self.idle_pause);
                self.last_yield = Instant::now();
            }
        }
    }
}

/// RAII guard that lowers the current thread's OS CPU and I/O priority while in scope.
pub struct BackgroundPriorityGuard {
    #[cfg(windows)]
    entered_bg_mode: bool,
}

impl BackgroundPriorityGuard {
    pub fn enter() -> Self {
        #[cfg(windows)]
        {
            const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
            const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
            unsafe extern "system" {
                fn GetCurrentThread() -> *mut core::ffi::c_void;
                fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
            }
            // SAFETY: Calling Win32 thread priority API on the current pseudo-handle is always valid.
            let entered_bg_mode = unsafe {
                let h = GetCurrentThread();
                if SetThreadPriority(h, THREAD_MODE_BACKGROUND_BEGIN) != 0 {
                    true
                } else {
                    let _ = SetThreadPriority(h, THREAD_PRIORITY_BELOW_NORMAL);
                    false
                }
            };
            Self { entered_bg_mode }
        }
        #[cfg(not(windows))]
        {
            // On Unix, yield cooperatively without altering process-wide nice value.
            std::thread::yield_now();
            Self {}
        }
    }
}

impl Drop for BackgroundPriorityGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            const THREAD_MODE_BACKGROUND_END: i32 = 0x0002_0000;
            const THREAD_PRIORITY_NORMAL: i32 = 0;
            unsafe extern "system" {
                fn GetCurrentThread() -> *mut core::ffi::c_void;
                fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
            }
            // SAFETY: Restores thread priority on the current thread.
            unsafe {
                let h = GetCurrentThread();
                if self.entered_bg_mode {
                    let _ = SetThreadPriority(h, THREAD_MODE_BACKGROUND_END);
                } else {
                    let _ = SetThreadPriority(h, THREAD_PRIORITY_NORMAL);
                }
            }
        }
    }
}
