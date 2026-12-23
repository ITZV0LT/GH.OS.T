//! Kernel heap: a large block of pages claimed from the firmware before ExitBootServices.
//! Allocations are counted per app for Task Manager (see `perf`).
//!
//! Small blocks come from per-size free lists, so taking or returning one is a few instructions
//! however full the heap is; the big ones (and the pages the small ones are cut from) come from
//! a linked list of free ranges, which has to be searched.

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use linked_list_allocator::LockedHeap;
use spin::Mutex;

/// Block sizes with a free list of their own.
const SIZES: [usize; 14] = [16, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048];
const LARGEST: usize = SIZES[SIZES.len() - 1];
/// Bytes taken from the big heap at a time for one size.
const SLAB: usize = 32 * 1024;

/// Size in 16-byte units -> index in SIZES.
const CLASS: [u8; LARGEST / 16 + 1] = {
    let mut t = [0u8; LARGEST / 16 + 1];
    let mut i = 0;
    while i < t.len() {
        let mut c = 0;
        while SIZES[c] < i * 16 {
            c += 1;
        }
        t[i] = c as u8;
        i += 1;
    }
    t
};

fn class(l: &Layout) -> Option<usize> {
    (l.size() <= LARGEST && l.align() <= 16).then(|| CLASS[l.size().div_ceil(16)] as usize)
}

struct Small {
    /// Free blocks of each size; each one's first word points to the next.
    free: [*mut u8; SIZES.len()],
    /// Bytes in those lists.
    spare: usize,
}
unsafe impl Send for Small {}

pub struct Counting {
    big: LockedHeap,
    small: Mutex<Small>,
}

impl Counting {
    unsafe fn take(&self, l: Layout) -> *mut u8 {
        let Some(c) = class(&l) else { return unsafe { self.big.alloc(l) } };
        let mut s = self.small.lock();
        if s.free[c].is_null() {
            let size = SIZES[c];
            let slab = unsafe { self.big.alloc(Layout::from_size_align_unchecked(SLAB, 16)) };
            if slab.is_null() {
                return null_mut();
            }
            let n = SLAB / size;
            for i in (0..n).rev() {
                unsafe {
                    let b = slab.add(i * size);
                    (b as *mut *mut u8).write(s.free[c]);
                    s.free[c] = b;
                }
            }
            s.spare += n * size;
        }
        let b = s.free[c];
        s.free[c] = unsafe { (b as *mut *mut u8).read() };
        s.spare -= SIZES[c];
        b
    }

    unsafe fn give(&self, p: *mut u8, l: Layout) {
        let Some(c) = class(&l) else { return unsafe { self.big.dealloc(p, l) } };
        let mut s = self.small.lock();
        unsafe { (p as *mut *mut u8).write(s.free[c]) };
        s.free[c] = p;
        s.spare += SIZES[c];
    }
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { self.take(l) };
        if !p.is_null() {
            crate::perf::on_alloc(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        crate::perf::on_free(l.size());
        unsafe { self.give(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        let new = unsafe { Layout::from_size_align_unchecked(size, l.align()) };
        // still fits its block
        if let (Some(a), Some(b)) = (class(&l), class(&new)) {
            if a == b {
                crate::perf::on_free(l.size());
                crate::perf::on_alloc(size);
                return p;
            }
        }
        let q = unsafe { self.alloc(new) };
        if !q.is_null() {
            unsafe {
                core::ptr::copy_nonoverlapping(p, q, l.size().min(size));
                self.dealloc(p, l);
            }
        }
        q
    }
}

#[global_allocator]
pub static ALLOCATOR: Counting = Counting { big: LockedHeap::empty(), small: Mutex::new(Small { free: [null_mut(); SIZES.len()], spare: 0 }) };

static mut HEAP_SIZE: usize = 0;

pub fn init() -> usize {
    use uefi::boot::{AllocateType, MemoryType, allocate_pages};
    for mib in [256usize, 128, 64, 32] {
        let pages = mib * 1024 * 1024 / 4096;
        if let Ok(ptr) = allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
            unsafe {
                ALLOCATOR.big.lock().init(ptr.as_ptr(), pages * 4096);
                HEAP_SIZE = pages * 4096;
            }
            return pages * 4096;
        }
    }
    panic!("GH.OS.T: could not reserve a heap");
}

pub fn stats() -> (usize, usize) {
    let spare = ALLOCATOR.small.lock().spare;
    (ALLOCATOR.big.lock().used().saturating_sub(spare), unsafe { HEAP_SIZE })
}
