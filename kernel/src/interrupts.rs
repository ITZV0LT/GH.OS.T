//! Interrupts: IDT, CPU exception reporting, and a 1 kHz local-APIC timer that lets the
//! main loop sleep with `hlt` instead of spinning.
//!
//! Handlers are naked functions. On the UEFI target `extern "C"` is the Microsoft x64 ABI,
//! so stubs save the volatile registers (RAX, RCX, RDX, R8-R11, XMM0-5) and reserve 32 bytes
//! of shadow space before calling into Rust.

use crate::arch::{inb, outb};
use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const TIMER_VECTOR: u8 = 0x40;
const SPURIOUS_VECTOR: u8 = 0xFF;

static TICKS: AtomicU64 = AtomicU64::new(0);
/// TSC cycles spent halted, for CPU usage.
static IDLE_TSC: AtomicU64 = AtomicU64::new(0);
static X2APIC: AtomicBool = AtomicBool::new(false);
static APIC_BASE: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    off_lo: u16,
    sel: u16,
    ist: u8,
    attr: u8,
    off_mid: u16,
    off_hi: u32,
    zero: u32,
}

const EMPTY: Entry = Entry { off_lo: 0, sel: 0, ist: 0, attr: 0, off_mid: 0, off_hi: 0, zero: 0 };
static mut IDT: [Entry; 256] = [EMPTY; 256];

#[repr(C, packed)]
struct IdtPtr {
    limit: u16,
    base: u64,
}

fn set(v: usize, handler: usize, cs: u16) {
    let e = Entry {
        off_lo: handler as u16,
        sel: cs,
        ist: 0,
        attr: 0x8E, // present, ring 0, 64-bit interrupt gate
        off_mid: (handler >> 16) as u16,
        off_hi: (handler >> 32) as u32,
        zero: 0,
    };
    unsafe { (*core::ptr::addr_of_mut!(IDT))[v] = e };
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

// ------------------------------------------------------------------ MSR / APIC

fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    (hi as u64) << 32 | lo as u64
}

fn wrmsr(msr: u32, v: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nomem, nostack)) };
}

fn apic_write(reg: u32, v: u32) {
    if X2APIC.load(Ordering::Relaxed) {
        wrmsr(0x800 + (reg >> 4), v as u64);
    } else {
        let p = (APIC_BASE.load(Ordering::Relaxed) + reg as u64) as *mut u32;
        unsafe { p.write_volatile(v) };
    }
}

fn apic_read(reg: u32) -> u32 {
    if X2APIC.load(Ordering::Relaxed) {
        rdmsr(0x800 + (reg >> 4)) as u32
    } else {
        let p = (APIC_BASE.load(Ordering::Relaxed) + reg as u64) as *const u32;
        unsafe { p.read_volatile() }
    }
}

#[inline]
fn eoi() {
    apic_write(0xB0, 0);
}

// ------------------------------------------------------------------ handlers

extern "C" fn timer_handler() {
    TICKS.fetch_add(1, Ordering::Relaxed);
    eoi();
}

#[unsafe(naked)]
extern "C" fn timer_stub() {
    naked_asm!(
        "push rax", "push rcx", "push rdx", "push rsi", "push rdi",
        "push r8", "push r9", "push r10", "push r11",
        "sub rsp, 128",
        "movdqu [rsp + 32], xmm0", "movdqu [rsp + 48], xmm1", "movdqu [rsp + 64], xmm2",
        "movdqu [rsp + 80], xmm3", "movdqu [rsp + 96], xmm4", "movdqu [rsp + 112], xmm5",
        "cld",
        "call {h}",
        "movdqu xmm0, [rsp + 32]", "movdqu xmm1, [rsp + 48]", "movdqu xmm2, [rsp + 64]",
        "movdqu xmm3, [rsp + 80]", "movdqu xmm4, [rsp + 96]", "movdqu xmm5, [rsp + 112]",
        "add rsp, 128",
        "pop r11", "pop r10", "pop r9", "pop r8",
        "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rax",
        "iretq",
        h = sym timer_handler,
    )
}

extern "C" fn kbd_irq() {
    unsafe { outb(0x20, 0x20) };
}

extern "C" fn mouse_irq() {
    unsafe {
        outb(0xA0, 0x20);
        outb(0x20, 0x20);
    }
}

/// Input interrupts only wake the CPU from `hlt`; the main loop then polls the devices.
macro_rules! irq_stub {
    ($name:ident, $h:ident) => {
        #[unsafe(naked)]
        extern "C" fn $name() {
            naked_asm!(
                "push rax", "push rcx", "push rdx", "push rsi", "push rdi",
                "push r8", "push r9", "push r10", "push r11",
                "sub rsp, 32",
                "cld",
                "call {h}",
                "add rsp, 32",
                "pop r11", "pop r10", "pop r9", "pop r8",
                "pop rdi", "pop rsi", "pop rdx", "pop rcx", "pop rax",
                "iretq",
                h = sym $h,
            )
        }
    };
}
irq_stub!(kbd_stub, kbd_irq);
irq_stub!(mouse_stub, mouse_irq);

/// Spurious APIC interrupts and masked legacy-PIC IRQs: no EOI, just return.
#[unsafe(naked)]
extern "C" fn ignore_stub() {
    naked_asm!("iretq")
}

pub const NAMES: [&str; 32] = [
    "divide error", "debug", "NMI", "breakpoint", "overflow", "bound range", "invalid opcode",
    "device not available", "double fault", "coprocessor overrun", "invalid TSS", "segment not present",
    "stack fault", "general protection fault", "page fault", "reserved", "x87 floating point",
    "alignment check", "machine check", "SIMD floating point", "virtualization", "control protection",
    "reserved", "reserved", "reserved", "reserved", "reserved", "reserved", "hypervisor injection",
    "VMM communication", "security", "reserved",
];

/// frame: [vector, error code, rip, cs, rflags, rsp, ss]
extern "C" fn exception_handler(frame: *const u64) -> ! {
    let f = unsafe { core::slice::from_raw_parts(frame, 7) };
    let v = f[0] as usize;
    let cr2: u64;
    unsafe { asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack)) };
    // inside a guarded firmware call: back to its caller instead of a panic
    crate::firmware::catch(f[0], f[2], f[1], cr2);
    let extra = if v == 14 { alloc::format!(" accessing {cr2:#x}") } else { alloc::string::String::new() };
    panic!("CPU exception {v} ({}) at rip {:#x}, error {:#x}{extra}", NAMES.get(v).unwrap_or(&"?"), f[2], f[1]);
}

macro_rules! exc_stub {
    ($name:ident, $vec:expr, noerr) => {
        #[unsafe(naked)]
        extern "C" fn $name() {
            naked_asm!("push 0", "push {v}", "mov rcx, rsp", "and rsp, -16", "sub rsp, 32", "call {h}", "ud2",
                v = const $vec, h = sym exception_handler)
        }
    };
    ($name:ident, $vec:expr, err) => {
        #[unsafe(naked)]
        extern "C" fn $name() {
            naked_asm!("push {v}", "mov rcx, rsp", "and rsp, -16", "sub rsp, 32", "call {h}", "ud2",
                v = const $vec, h = sym exception_handler)
        }
    };
}

exc_stub!(e0, 0, noerr);
exc_stub!(e1, 1, noerr);
exc_stub!(e2, 2, noerr);
exc_stub!(e3, 3, noerr);
exc_stub!(e4, 4, noerr);
exc_stub!(e5, 5, noerr);
exc_stub!(e6, 6, noerr);
exc_stub!(e7, 7, noerr);
exc_stub!(e8, 8, err);
exc_stub!(e9, 9, noerr);
exc_stub!(e10, 10, err);
exc_stub!(e11, 11, err);
exc_stub!(e12, 12, err);
exc_stub!(e13, 13, err);
exc_stub!(e14, 14, err);
exc_stub!(e16, 16, noerr);
exc_stub!(e17, 17, err);
exc_stub!(e18, 18, noerr);
exc_stub!(e19, 19, noerr);
exc_stub!(e20, 20, noerr);
exc_stub!(e21, 21, err);

// ------------------------------------------------------------------ setup

/// Install the IDT, silence the legacy PIC, and start the APIC timer at 1 kHz.
pub fn init() {
    let cs: u16;
    unsafe { asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack)) };
    let stubs: [(usize, extern "C" fn()); 21] = [
        (0, e0), (1, e1), (2, e2), (3, e3), (4, e4), (5, e5), (6, e6), (7, e7), (8, e8), (9, e9),
        (10, e10), (11, e11), (12, e12), (13, e13), (14, e14), (16, e16), (17, e17), (18, e18),
        (19, e19), (20, e20), (21, e21),
    ];
    for v in 0x20..256 {
        set(v, ignore_stub as *const () as usize, cs);
    }
    for (v, f) in stubs {
        set(v, f as *const () as usize, cs);
    }
    set(TIMER_VECTOR as usize, timer_stub as *const () as usize, cs);
    set(0x21, kbd_stub as *const () as usize, cs);
    set(0x2C, mouse_stub as *const () as usize, cs);

    let ptr = IdtPtr { limit: (256 * 16 - 1) as u16, base: core::ptr::addr_of!(IDT) as u64 };
    unsafe { asm!("lidt [{}]", in(reg) &ptr, options(readonly, nostack)) };

    // Remap the legacy PIC to 0x20-0x2F (so stray IRQs never look like exceptions), then mask it.
    unsafe {
        outb(0x20, 0x11);
        outb(0xA0, 0x11);
        outb(0x21, 0x20);
        outb(0xA1, 0x28);
        outb(0x21, 4);
        outb(0xA1, 2);
        outb(0x21, 1);
        outb(0xA1, 1);
        // Only the keyboard (IRQ1), cascade (IRQ2) and mouse (IRQ12) lines: they wake the CPU.
        outb(0x21, 0xF9);
        outb(0xA1, 0xEF);
        let _ = inb(0x21);
    }

    // Local APIC (xAPIC MMIO or x2APIC MSRs, whichever the firmware left enabled).
    let base = rdmsr(0x1B);
    X2APIC.store(base & (1 << 10) != 0, Ordering::Relaxed);
    APIC_BASE.store(base & 0xF_FFFF_F000, Ordering::Relaxed);
    wrmsr(0x1B, base | (1 << 11));
    apic_write(0xF0, 0x100 | SPURIOUS_VECTOR as u32); // enable + spurious vector
    apic_write(0x80, 0); // task priority: accept everything
    apic_write(0x350, 0x700); // LINT0: ExtINT, so legacy PIC interrupts reach this CPU

    // Calibrate the APIC timer against the TSC over 10 ms.
    apic_write(0x3E0, 0x3); // divide by 16
    apic_write(0x320, 1 << 16); // masked while calibrating
    apic_write(0x380, u32::MAX);
    crate::time::busy_wait_us(10_000);
    let elapsed = u32::MAX - apic_read(0x390);
    let per_ms = (elapsed / 10).max(1000);
    apic_write(0x320, (1 << 17) | TIMER_VECTOR as u32); // periodic
    apic_write(0x380, per_ms);

    unsafe { asm!("sti", options(nomem, nostack)) };
    crate::klog!(
        "interrupts: IDT loaded, {} timer at 1 kHz ({} ticks/ms)",
        if X2APIC.load(Ordering::Relaxed) { "x2APIC" } else { "xAPIC" },
        per_ms
    );
}

/// Sleep until the next interrupt (at most ~1 ms with the timer running).
#[inline]
pub fn idle() {
    let t0 = crate::arch::rdtsc();
    unsafe { asm!("sti; hlt", options(nomem, nostack)) };
    IDLE_TSC.fetch_add(crate::arch::rdtsc() - t0, Ordering::Relaxed);
}

pub fn idle_tsc() -> u64 {
    IDLE_TSC.load(Ordering::Relaxed)
}
