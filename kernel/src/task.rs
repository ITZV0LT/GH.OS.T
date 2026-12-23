//! Cooperative tasks: work that waits on the network (page loads, downloads, Tor circuits)
//! runs on a stack of its own and hands the CPU back to the desktop whenever it would wait, so
//! the screen, pointer and keyboard keep going while it works.
//!
//! GH.OS.T has one CPU and one main loop. A task is resumed from that loop ([`run`]) and runs
//! until it yields: [`yield_now`] at every network wait (net::wait_on), [`maybe_yield`] in long
//! computations (parsing, layout, decoding). Nothing preempts a task, so code between yields
//! needs no locking against other tasks; a lock a task holds across a yield must be taken with
//! [`lock`], which waits by running the others instead of spinning.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::{Mutex, MutexGuard};

/// Each task's stack. Layout and Tor recursion is deep; there is no guard page.
const STACK: usize = 1 << 20;
/// How long a task may compute before [`maybe_yield`] gives the CPU back (microseconds).
const SLICE_US: u64 = 4000;

struct Task {
    name: String,
    rsp: u64,
    _stack: Vec<u8>,
    entry: Option<Box<dyn FnOnce() + Send>>,
    done: bool,
    cancel: Arc<AtomicBool>,
}

/// All tasks; only touched by the main loop (never while a task runs).
static mut TASKS: Vec<Task> = Vec::new();
/// Index of the running task (usize::MAX: the main loop).
static mut CURRENT: usize = usize::MAX;
/// Where the main loop's registers are while a task runs.
static mut MAIN_RSP: u64 = 0;
/// When the running task was last resumed (TSC).
static mut RESUMED: u64 = 0;
/// Set while a task is between being resumed and yielding (guards against re-entry).
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Save the callee-saved registers on this stack, store its pointer in `*from`, switch to the
/// stack at `to` and restore its registers (Microsoft x64 ABI: from in rcx, to in rdx).
#[unsafe(naked)]
unsafe extern "C" fn switch(from: *mut u64, to: u64) {
    naked_asm!(
        "push rbp", "push rbx", "push rdi", "push rsi", "push r12", "push r13", "push r14", "push r15",
        "mov [rcx], rsp",
        "mov rsp, rdx",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rsi", "pop rdi", "pop rbx", "pop rbp",
        "ret",
    )
}

/// Where a new task starts: run its work, then go back to the main loop for good.
extern "C" fn entry() -> ! {
    let f = unsafe {
        let tasks = &mut *core::ptr::addr_of_mut!(TASKS);
        tasks[CURRENT].entry.take()
    };
    if let Some(f) = f {
        f();
    }
    unsafe {
        let tasks = &mut *core::ptr::addr_of_mut!(TASKS);
        let t = &mut tasks[CURRENT];
        t.done = true;
        let rsp = core::ptr::addr_of_mut!(t.rsp);
        switch(rsp, MAIN_RSP);
    }
    unreachable!("a finished task was resumed")
}

/// A handle to cancel a task (it notices at its next network wait).
#[derive(Clone)]
pub struct Handle {
    cancel: Arc<AtomicBool>,
}

impl Handle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Start `f` as a task. It first runs at the main loop's next [`run`].
pub fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Handle {
    let mut stack = alloc::vec![0u8; STACK];
    let top = (stack.as_mut_ptr() as u64 + STACK as u64) & !15;
    // entry() is entered like a called function (rsp = 8 mod 16) with 32 bytes of shadow
    // space above its return address; below that, the address switch() returns to and the
    // eight registers it pops
    let entry_rsp = top - 56;
    let rsp = entry_rsp - 8 - 64;
    unsafe {
        ((entry_rsp - 8) as *mut u64).write(entry as usize as u64);
        (entry_rsp as *mut u64).write(0);
        core::ptr::write_bytes(rsp as *mut u8, 0, 64);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    unsafe {
        (*core::ptr::addr_of_mut!(TASKS)).push(Task { name: name.into(), rsp, _stack: stack, entry: Some(Box::new(f)), done: false, cancel: cancel.clone() });
    }
    Handle { cancel }
}

/// Whether the code running now is a task (rather than the main loop).
pub fn in_task() -> bool {
    unsafe { CURRENT != usize::MAX }
}

/// Whether the running task was asked to stop.
pub fn cancelled() -> bool {
    if !in_task() {
        return false;
    }
    unsafe {
        let tasks = &*core::ptr::addr_of!(TASKS);
        tasks[CURRENT].cancel.load(Ordering::Relaxed)
    }
}

/// Give the CPU back to the main loop (no-op outside a task).
pub fn yield_now() {
    if !in_task() {
        return;
    }
    unsafe {
        let tasks = &mut *core::ptr::addr_of_mut!(TASKS);
        let rsp = core::ptr::addr_of_mut!(tasks[CURRENT].rsp);
        switch(rsp, MAIN_RSP);
    }
}

/// Yield if the running task has used up its time slice (call it in long loops).
pub fn maybe_yield() {
    if in_task() && crate::time::ticks_to_us(crate::arch::rdtsc().saturating_sub(unsafe { RESUMED })) >= SLICE_US {
        yield_now();
    }
}

/// A task with nothing to do but wait: keep looking for a moment (data comes in bursts), then
/// let the desktop run. The more tasks wait, the shorter each one's look.
pub fn idle() {
    if !in_task() {
        core::hint::spin_loop();
        return;
    }
    let n = unsafe { (*core::ptr::addr_of!(TASKS)).len() } as u64;
    if crate::time::ticks_to_us(crate::arch::rdtsc().saturating_sub(unsafe { RESUMED })) >= SLICE_US / n.max(1) {
        yield_now();
    }
}

/// Resume every task once (from the main loop). Each runs until it yields or finishes;
/// finished tasks are removed. True if any task exists.
pub fn run() -> bool {
    if in_task() || RUNNING.swap(true, Ordering::Acquire) {
        return false;
    }
    let n = unsafe { (*core::ptr::addr_of!(TASKS)).len() };
    for i in 0..n {
        unsafe {
            let tasks = &mut *core::ptr::addr_of_mut!(TASKS);
            if tasks[i].done {
                continue;
            }
            CURRENT = i;
            RESUMED = crate::arch::rdtsc();
            let to = tasks[i].rsp;
            switch(core::ptr::addr_of_mut!(MAIN_RSP), to);
            CURRENT = usize::MAX;
            // a task that kept the CPU this long froze the desktop: say which
            let us = crate::time::ticks_to_us(crate::arch::rdtsc() - RESUMED);
            if us > 50_000 {
                let tasks = &*core::ptr::addr_of!(TASKS);
                crate::klog!("task: {} ran {} ms without yielding", tasks[i].name, us / 1000);
            }
        }
    }
    let any = unsafe {
        let tasks = &mut *core::ptr::addr_of_mut!(TASKS);
        tasks.retain(|t| !t.done);
        !tasks.is_empty()
    };
    RUNNING.store(false, Ordering::Release);
    any
}

/// Take a lock that tasks may hold across a yield: a task waits by yielding; the main loop
/// waits by running the tasks (one of them holds it).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    loop {
        if let Some(g) = m.try_lock() {
            return g;
        }
        if in_task() {
            yield_now();
        } else {
            run();
        }
    }
}
