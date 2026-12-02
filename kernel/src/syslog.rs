//! In-memory system log, shown in Task Manager and the Terminal (`log`).

use alloc::collections::VecDeque;
use alloc::string::String;
use spin::Mutex;

pub struct Entry {
    pub ms: u64,
    pub text: String,
}

static LOG: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());
const MAX: usize = 500;

pub fn push(text: String) {
    let mut log = LOG.lock();
    if log.len() >= MAX {
        log.pop_front();
    }
    log.push_back(Entry { ms: crate::time::uptime_ms(), text });
}

pub fn with<R>(f: impl FnOnce(&VecDeque<Entry>) -> R) -> R {
    f(&LOG.lock())
}
