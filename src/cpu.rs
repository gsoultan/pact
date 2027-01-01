//! Which CPU features the fast paths may use, and what the language has no
//! function for.

/// Whether the CPU has the x86-64-v3 features the fast paths are built with.
pub(crate) fn fast_x86() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2")
            && is_x86_feature_detected!("bmi1")
            && is_x86_feature_detected!("bmi2")
            && is_x86_feature_detected!("lzcnt")
            && is_x86_feature_detected!("popcnt")
    }
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// How far ahead of its output a decoder asks for the lines it will write.
pub(crate) const WRITE_AHEAD: usize = 4096;

/// Asks for the cache line at `p` in order to write it. CPUs see a run of
/// stores coming later than a run of loads, so this pays wherever much is
/// written in order. Any address is fine.
#[inline(always)]
pub(crate) fn will_write(p: *const u8) {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    // SAFETY: a prefetch is a hint that changes nothing and never faults. Every
    // 64-bit CPU takes this one, if only to ignore it.
    unsafe {
        std::arch::asm!("prefetchw [{}]", in(reg) p, options(nostack, preserves_flags, readonly));
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    let _ = p;
}

/// How far ahead a decoder asks for the input it will read, if it reads several
/// parts of it side by side.
pub(crate) const READ_AHEAD: usize = 1024;

/// Asks for the cache line at `p` in order to read it. Any address is fine.
#[inline(always)]
pub(crate) fn will_read(p: *const u8) {
    #[cfg(all(target_arch = "x86_64", not(miri)))]
    // SAFETY: a prefetch is a hint that changes nothing and never faults.
    unsafe {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        _mm_prefetch::<_MM_HINT_T0>(p.cast());
    }
    #[cfg(not(all(target_arch = "x86_64", not(miri))))]
    let _ = p;
}
