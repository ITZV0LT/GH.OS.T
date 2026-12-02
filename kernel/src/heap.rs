//! Kernel heap: a large block of pages claimed from the firmware before ExitBootServices.
//! Allocations are counted per app for Task Manager (see `perf`).

use core::alloc::{GlobalAlloc, Layout};
use linked_list_allocator::LockedHeap;

pub struct Counting(LockedHeap);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { self.0.alloc(l) };
        if !p.is_null() {
            crate::perf::on_alloc(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        crate::perf::on_free(l.size());
        unsafe { self.0.dealloc(p, l) }
    }
}

#[global_allocator]
pub static ALLOCATOR: Counting = Counting(LockedHeap::empty());

static mut HEAP_SIZE: usize = 0;

pub fn init() -> usize {
    use uefi::boot::{AllocateType, MemoryType, allocate_pages};
    for mib in [256usize, 128, 64, 32] {
        let pages = mib * 1024 * 1024 / 4096;
        if let Ok(ptr) = allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
            unsafe {
                ALLOCATOR.0.lock().init(ptr.as_ptr(), pages * 4096);
                HEAP_SIZE = pages * 4096;
            }
            return pages * 4096;
        }
    }
    panic!("GH.OS.T: could not reserve a heap");
}

pub fn stats() -> (usize, usize) {
    let h = ALLOCATOR.0.lock();
    (h.used(), unsafe { HEAP_SIZE })
}
