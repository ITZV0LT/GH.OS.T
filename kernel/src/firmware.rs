//! Calling the firmware after boot (UEFI runtime services: boot menu entries, restart).
//!
//! That runs the firmware's own code on GH.OS.T's CPU, and on some machines it faults: it
//! expects memory or handlers it had before GH.OS.T took over. A fault there used to stop
//! GH.OS.T with a kernel panic. Now the CPU exception handler sends the CPU back to the
//! caller, the call reports what happened, and the firmware isn't called again this boot.

use alloc::format;
use alloc::string::String;
use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Where a faulting call goes back to: the stack pointer saved by `guard_call` (0 = no guarded
/// call running).
static GUARD_RSP: AtomicU64 = AtomicU64::new(0);
/// The firmware faulted once: it isn't called again.
static BROKEN: AtomicBool = AtomicBool::new(false);
/// The fault: vector, rip, error code, cr2.
static FAULT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Call `f(ctx)` with the callee-saved registers and stack pointer recorded; 0 when it returns,
/// 1 when a CPU exception inside it came back through `guard_recover`. Microsoft x64 ABI
/// (`extern "C"` on the UEFI target): f in rcx, ctx in rdx.
#[unsafe(naked)]
unsafe extern "C" fn guard_call(f: extern "C" fn(*mut u8), ctx: *mut u8) -> u64 {
    naked_asm!(
        "push rbp", "push rbx", "push rdi", "push rsi", "push r12", "push r13", "push r14", "push r15",
        "mov qword ptr [rip + {slot}], rsp",
        "sub rsp, 40",
        "mov rax, rcx",
        "mov rcx, rdx",
        "call rax",
        "add rsp, 40",
        "mov qword ptr [rip + {slot}], 0",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rsi", "pop rdi", "pop rbx", "pop rbp",
        "xor eax, eax",
        "ret",
        slot = sym GUARD_RSP,
    )
}

/// The other way out of `guard_call`: back to its caller from inside an exception handler.
#[unsafe(naked)]
unsafe extern "C" fn guard_recover() -> ! {
    naked_asm!(
        "mov rsp, qword ptr [rip + {slot}]",
        "mov qword ptr [rip + {slot}], 0",
        "cld",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rsi", "pop rdi", "pop rbx", "pop rbp",
        "mov eax, 1",
        "ret",
        slot = sym GUARD_RSP,
    )
}

/// From the CPU exception handler: a fault inside a guarded firmware call goes back to its
/// caller (this doesn't return then). Anything else: false, and the handler panics as before.
pub fn catch(vector: u64, rip: u64, error: u64, cr2: u64) -> bool {
    // an NMI or machine check isn't the firmware's doing
    if GUARD_RSP.load(Ordering::Relaxed) == 0 || vector == 2 || vector == 18 {
        return false;
    }
    for (slot, v) in FAULT.iter().zip([vector, rip, error, cr2]) {
        slot.store(v, Ordering::Relaxed);
    }
    unsafe { guard_recover() }
}

/// Whether a firmware call faulted earlier this boot.
pub fn broken() -> bool {
    BROKEN.load(Ordering::Relaxed)
}

/// Run `f`, which calls the firmware, so that a crash inside the firmware becomes an error.
/// `what` names the job for the log.
pub fn call<R, F: FnOnce() -> R>(what: &str, f: F) -> Result<R, String> {
    if broken() {
        return Err("the firmware crashed earlier, so GH.OS.T doesn't call it again until restarted".into());
    }
    extern "C" fn run<R, F: FnOnce() -> R>(ctx: *mut u8) {
        let slot = unsafe { &mut *(ctx as *mut (Option<F>, Option<R>)) };
        if let Some(f) = slot.0.take() {
            slot.1 = Some(f());
        }
    }
    let mut slot: (Option<F>, Option<R>) = (Some(f), None);
    let flags: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) flags, options(preserves_flags)) };
    let faulted = unsafe { guard_call(run::<R, F>, &mut slot as *mut _ as *mut u8) };
    if faulted == 0 {
        return slot.1.ok_or_else(|| "the firmware call didn't finish".into());
    }
    // the exception came in through an interrupt gate, which turned interrupts off
    if flags & 0x200 != 0 {
        unsafe { asm!("sti", options(nomem, nostack)) };
    }
    BROKEN.store(true, Ordering::Relaxed);
    let [v, rip, err, cr2] = FAULT.each_ref().map(|a| a.load(Ordering::Relaxed));
    let name = crate::interrupts::NAMES.get(v as usize).unwrap_or(&"?");
    let at = if v == 14 { format!(", accessing {cr2:#x}") } else { String::new() };
    let msg = format!("the firmware crashed: CPU exception {v} ({name}) at {rip:#x}, error {err:#x}{at}");
    crate::klog!("firmware: {what}: {msg}; it won't be called again this boot");
    Err(msg)
}
