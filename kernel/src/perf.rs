//! Per-app resource accounting for Task Manager: CPU cycles, heap memory and disk traffic,
//! attributed to whichever window's code is running (slot 0 = the system itself).

use core::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const SLOTS: usize = 64;

static OWNER: [AtomicU32; SLOTS] = [const { AtomicU32::new(0) }; SLOTS];
static CYCLES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static MEMORY: [AtomicI64; SLOTS] = [const { AtomicI64::new(0) }; SLOTS];
static DISK: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static CURRENT: AtomicUsize = AtomicUsize::new(0);

fn slot_of(id: u32) -> usize {
    if id == 0 {
        return 0;
    }
    if let Some(s) = (1..SLOTS).find(|&s| OWNER[s].load(Ordering::Relaxed) == id) {
        return s;
    }
    // claim a free slot
    for s in 1..SLOTS {
        if OWNER[s].compare_exchange(0, id, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            CYCLES[s].store(0, Ordering::Relaxed);
            MEMORY[s].store(0, Ordering::Relaxed);
            DISK[s].store(0, Ordering::Relaxed);
            return s;
        }
    }
    0
}

/// While the guard lives, work is charged to window `id`.
pub struct Guard {
    prev: usize,
    slot: usize,
    start: u64,
}

pub fn enter(id: u32) -> Guard {
    let slot = slot_of(id);
    let prev = CURRENT.swap(slot, Ordering::Relaxed);
    Guard { prev, slot, start: crate::arch::rdtsc() }
}

impl Drop for Guard {
    fn drop(&mut self) {
        CYCLES[self.slot].fetch_add(crate::arch::rdtsc().saturating_sub(self.start), Ordering::Relaxed);
        CURRENT.store(self.prev, Ordering::Relaxed);
    }
}

/// Window closed: its slot becomes free again.
pub fn release(id: u32) {
    for s in 1..SLOTS {
        if OWNER[s].load(Ordering::Relaxed) == id {
            OWNER[s].store(0, Ordering::Relaxed);
        }
    }
}

pub fn on_alloc(bytes: usize) {
    MEMORY[CURRENT.load(Ordering::Relaxed)].fetch_add(bytes as i64, Ordering::Relaxed);
}

pub fn on_free(bytes: usize) {
    MEMORY[CURRENT.load(Ordering::Relaxed)].fetch_sub(bytes as i64, Ordering::Relaxed);
}

pub fn on_disk(bytes: usize) {
    DISK[CURRENT.load(Ordering::Relaxed)].fetch_add(bytes as u64, Ordering::Relaxed);
}

#[derive(Clone, Copy, Default)]
pub struct Sample {
    pub cycles: u64,
    pub memory: i64,
    pub disk: u64,
}

/// Counters for window `id` (0 = system).
pub fn sample(id: u32) -> Sample {
    let s = if id == 0 { 0 } else { match (1..SLOTS).find(|&s| OWNER[s].load(Ordering::Relaxed) == id) { Some(s) => s, None => return Sample::default() } };
    Sample { cycles: CYCLES[s].load(Ordering::Relaxed), memory: MEMORY[s].load(Ordering::Relaxed), disk: DISK[s].load(Ordering::Relaxed) }
}
