//! Memory the firmware left free: the conventional memory of the map GH.OS.T got when it left
//! boot services, which nothing else uses (the heap and DMA buffers were set aside before). It
//! is lent in one piece, to one job at a time, for work that needs more than the heap: Argon2
//! wants up to a gigabyte to unlock a LUKS2 volume. The firmware identity-maps all RAM, so a
//! region's physical address is also where it is in memory.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
use uefi::boot::MemoryType;
use uefi::mem::memory_map::MemoryMap;

/// Free regions: (start, length in bytes), the biggest first.
static REGIONS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
static LENT: AtomicBool = AtomicBool::new(false);

/// Remember the free regions of the final memory map (call once, right after leaving boot
/// services).
pub fn record(map: &impl MemoryMap) {
    let mut r: Vec<(u64, u64)> = map.entries().filter(|d| d.ty == MemoryType::CONVENTIONAL && d.page_count >= 16 * 256).map(|d| (d.phys_start, d.page_count * 4096)).collect();
    r.sort_by(|a, b| b.1.cmp(&a.1));
    r.truncate(8);
    *REGIONS.lock() = r;
}

/// The biggest free region that can be lent, in bytes.
pub fn largest() -> u64 {
    REGIONS.lock().first().map(|r| r.1).unwrap_or(0)
}

/// Borrow `bytes` (page aligned). None if they aren't free in one piece, or are lent already.
pub fn lend(bytes: usize) -> Option<*mut u8> {
    let start = REGIONS.lock().iter().find(|r| r.1 >= bytes as u64).map(|r| r.0.next_multiple_of(4096))?;
    if LENT.swap(true, Ordering::AcqRel) {
        return None;
    }
    Some(start as usize as *mut u8)
}

/// Give back what [`lend`] gave.
pub fn take_back(_ptr: *mut u8, _bytes: usize) {
    LENT.store(false, Ordering::Release);
}
