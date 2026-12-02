//! DMA memory: a pool of physical pages below 4 GiB, reserved from the firmware at boot.
//!
//! Device drivers place command structures and bounce buffers here so every controller
//! (including ones limited to 32-bit addressing) can reach them. GH.OS.T runs identity-mapped,
//! so the returned pointer is also the physical address.

use core::sync::atomic::{AtomicUsize, Ordering};

static BASE: AtomicUsize = AtomicUsize::new(0);
static END: AtomicUsize = AtomicUsize::new(0);
static NEXT: AtomicUsize = AtomicUsize::new(0);

const POOL_MIB: usize = 16;

/// Reserve the pool. Must run before ExitBootServices.
pub fn init() {
    use uefi::boot::{AllocateType, MemoryType, allocate_pages};
    let pages = POOL_MIB * 1024 * 1024 / 4096;
    if let Ok(p) = allocate_pages(AllocateType::MaxAddress(0xFFFF_F000), MemoryType::LOADER_DATA, pages) {
        let base = p.as_ptr() as usize;
        BASE.store(base, Ordering::Relaxed);
        NEXT.store(base, Ordering::Relaxed);
        END.store(base + pages * 4096, Ordering::Relaxed);
    }
}

/// Allocate zeroed, aligned DMA memory. Allocations live for the lifetime of the system,
/// so drivers allocate their buffers once and reuse them across restarts.
pub fn alloc(size: usize, align: usize) -> Option<*mut u8> {
    let align = align.max(16);
    loop {
        let cur = NEXT.load(Ordering::Relaxed);
        if cur == 0 {
            return None;
        }
        let start = (cur + align - 1) & !(align - 1);
        let end = start + size;
        if end > END.load(Ordering::Relaxed) {
            return None;
        }
        if NEXT.compare_exchange(cur, end, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            unsafe { core::ptr::write_bytes(start as *mut u8, 0, size) };
            return Some(start as *mut u8);
        }
    }
}

pub fn stats() -> (usize, usize) {
    let base = BASE.load(Ordering::Relaxed);
    (NEXT.load(Ordering::Relaxed) - base, END.load(Ordering::Relaxed) - base)
}
