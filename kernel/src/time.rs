//! Timekeeping: TSC calibrated at boot, wall clock seeded from the CMOS RTC.

use crate::arch::rdtsc;
use core::sync::atomic::{AtomicU64, Ordering};

static TSC_HZ: AtomicU64 = AtomicU64::new(1_000_000_000);
static TSC_BOOT: AtomicU64 = AtomicU64::new(0);

/// Must run before ExitBootServices: uses the firmware's stall() as a reference.
pub fn calibrate() {
    let start = rdtsc();
    uefi::boot::stall(core::time::Duration::from_millis(50));
    let end = rdtsc();
    let hz = (end - start) * 20;
    TSC_HZ.store(hz.max(1), Ordering::Relaxed);
    TSC_BOOT.store(start, Ordering::Relaxed);
}

pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

pub fn ticks_to_us(t: u64) -> u64 {
    (t as u128 * 1_000_000 / tsc_hz() as u128) as u64
}

pub fn uptime_ms() -> u64 {
    let boot = TSC_BOOT.load(Ordering::Relaxed);
    if boot == 0 {
        return 0;
    }
    (((rdtsc() - boot) as u128) * 1000 / tsc_hz() as u128) as u64
}

pub fn busy_wait_us(us: u64) {
    let target = rdtsc() + tsc_hz() / 1_000_000 * us;
    while rdtsc() < target {
        crate::arch::spin_hint();
    }
}
