//! In-memory system log, shown in Task Manager and the Terminal (`log`).

use alloc::collections::VecDeque;
use alloc::string::String;
use spin::Mutex;

pub struct Entry {
    pub ms: u64,
    pub text: String,
}

static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
static TOTAL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const MAX: usize = 500;

pub fn push(text: String) {
    let mut log = LOG.lock();
    if log.len() >= MAX {
        log.pop_front();
    }
    log.push_back(Entry { ms: crate::time::uptime_ms(), text });
    TOTAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Number of lines ever logged (to notice changes).
pub fn total() -> u64 {
    TOTAL.load(core::sync::atomic::Ordering::Relaxed)
}

/// The whole log as text, one line per entry with a timestamp.
pub fn text() -> String {
    let log = LOG.lock();
    let mut s = String::with_capacity(log.len() * 64);
    for e in log.iter() {
        s.push_str(&alloc::format!("[{:>6}.{:03}] {}\n", e.ms / 1000, e.ms % 1000, e.text));
    }
    s
}

pub fn with<R>(f: impl FnOnce(&VecDeque<Entry>) -> R) -> R {
    f(&LOG.lock())
}
