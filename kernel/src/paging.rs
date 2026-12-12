//! The screen as write-combining memory.
//!
//! The firmware's page tables leave the framebuffer with the memory type its MTRRs give it,
//! which on most PCs is uncached: every pixel written is its own bus transaction, so a big
//! redraw takes tens of milliseconds and anything that moves on screen lags behind. Windows and
//! Linux map the screen write-combining instead (the CPU gathers writes into whole lines). GH.OS.T
//! does the same: it copies the firmware's page tables unchanged except for the framebuffer's
//! pages, which point at a PAT entry set to write-combining, and switches to the copy. Virtual
//! machines don't care either way; real PCs draw many times faster.

use alloc::format;
use alloc::string::String;
use core::arch::asm;
use core::arch::x86_64::__cpuid;

const P: u64 = 1;
const PWT: u64 = 1 << 3;
const PCD: u64 = 1 << 4;
const PS: u64 = 1 << 7;
/// The PAT bit of a 4 KiB page; in a 2 MiB or 1 GiB page it is bit 12.
const PAT_4K: u64 = 1 << 7;
const PAT_BIG: u64 = 1 << 12;
const ADDR: u64 = 0x000F_FFFF_FFFF_F000;
const IA32_PAT: u32 = 0x277;
/// Tables copied at most (the firmware's are normally a few dozen).
const MAX_TABLES: u32 = 2048;

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    (hi as u64) << 32 | lo as u64
}

unsafe fn wrmsr(msr: u32, v: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") v as u32, in("edx") (v >> 32) as u32, options(nostack)) };
}

fn new_table() -> Option<*mut u64> {
    let layout = core::alloc::Layout::from_size_align(4096, 4096).ok()?;
    let p = unsafe { alloc::alloc::alloc_zeroed(layout) } as *mut u64;
    (!p.is_null()).then_some(p)
}

/// Whether entry `e` of a table at `level` (4 = PML4 .. 1 = PT) maps a page itself.
fn leaf(e: u64, level: u32) -> bool {
    level == 1 || (level <= 3 && e & PS != 0)
}

/// The PAT entry a page uses (0-7).
fn pat_index(e: u64, level: u32) -> u8 {
    let pat = if level == 1 { e & PAT_4K != 0 } else { e & PAT_BIG != 0 };
    (pat as u8) << 2 | ((e & PCD != 0) as u8) << 1 | (e & PWT != 0) as u8
}

fn with_index(e: u64, level: u32, idx: u8) -> u64 {
    let pat = if level == 1 { PAT_4K } else { PAT_BIG };
    let mut e = e & !(PWT | PCD | pat);
    if idx & 1 != 0 {
        e |= PWT;
    }
    if idx & 2 != 0 {
        e |= PCD;
    }
    if idx & 4 != 0 {
        e |= pat;
    }
    e
}

/// Copy a table and every table below it; also note which PAT entries its pages use.
unsafe fn clone(table: u64, level: u32, budget: &mut u32, used: &mut u8) -> Option<u64> {
    *budget = budget.checked_sub(1)?;
    let new = new_table()?;
    let old = table as *const u64;
    for i in 0..512 {
        let mut e = unsafe { old.add(i).read_volatile() };
        if e & P != 0 {
            if leaf(e, level) {
                *used |= 1 << pat_index(e, level);
            } else {
                e = (e & !ADDR) | unsafe { clone(e & ADDR, level - 1, budget, used)? };
            }
        }
        unsafe { new.add(i).write(e) };
    }
    Some(new as u64)
}

/// Give [start, end) PAT entry `idx`, splitting big pages where the range covers part of one.
unsafe fn mark(pml4: u64, start: u64, end: u64, idx: u8) -> Result<(), String> {
    let mut addr = start;
    'pages: while addr < end {
        let mut table = pml4 as *mut u64;
        let mut level = 4;
        loop {
            let shift = 12 + 9 * (level - 1);
            let slot = unsafe { table.add(((addr >> shift) & 511) as usize) };
            let e = unsafe { slot.read() };
            if e & P == 0 {
                return Err(format!("{addr:#x} isn't mapped"));
            }
            if !leaf(e, level) {
                table = (e & ADDR) as *mut u64;
                level -= 1;
                continue;
            }
            let size = 1u64 << shift;
            let base = addr & !(size - 1);
            if level == 1 || (base >= start && base + size <= end) {
                unsafe { slot.write(with_index(e, level, idx)) };
                addr = base + size;
                continue 'pages;
            }
            // a big page the range only partly covers: split it into the next size down
            let sub = new_table().ok_or("out of memory")?;
            let child = size >> 9;
            let pat = e & PAT_BIG != 0;
            for j in 0..512u64 {
                let flags = if level == 2 {
                    (e & !ADDR & !PS) | if pat { PAT_4K } else { 0 }
                } else {
                    (e & !ADDR) | if pat { PAT_BIG } else { 0 }
                };
                unsafe { sub.add(j as usize).write(flags | (base + j * child)) };
            }
            unsafe { slot.write((sub as u64) | (e & 0x7)) };
            table = sub;
            level -= 1;
        }
    }
    Ok(())
}

/// The MTRR memory type of a physical address (None without MTRRs).
fn mtrr_type(addr: u64, phys_bits: u32) -> Option<u8> {
    if __cpuid(1).edx & (1 << 12) == 0 {
        return None;
    }
    let vcnt = unsafe { rdmsr(0xFE) } & 0xFF;
    let def = unsafe { rdmsr(0x2FF) };
    if def & (1 << 11) == 0 {
        return Some(0); // MTRRs off: everything uncached
    }
    let phys = (1u64 << phys_bits) - 1;
    let mut found: Option<u8> = None;
    for n in 0..vcnt as u32 {
        let base = unsafe { rdmsr(0x200 + 2 * n) };
        let mask = unsafe { rdmsr(0x201 + 2 * n) };
        if mask & (1 << 11) == 0 {
            continue;
        }
        let m = mask & !0xFFF & phys;
        if addr & m == base & m & !0xFFF {
            let t = (base & 0xFF) as u8;
            // overlaps: uncached wins, then write-through over write-back
            found = Some(match (found, t) {
                (None, t) => t,
                (Some(0), _) | (_, 0) => 0,
                (Some(6), 4) | (Some(4), 6) => 4,
                (Some(f), _) => f,
            });
        }
    }
    Some(found.unwrap_or((def & 0xFF) as u8))
}

fn type_name(t: u8) -> &'static str {
    match t {
        0 => "uncached",
        1 => "write-combining",
        4 => "write-through",
        5 => "write-protected",
        6 => "write-back",
        _ => "unknown",
    }
}

/// Make the screen at physical `base` (`len` bytes) write-combining. What happened, for the log.
pub fn screen_write_combining(base: u64, len: u64) -> String {
    let id = __cpuid(1);
    if id.edx & (1 << 16) == 0 {
        return "no PAT on this CPU; screen memory left as the firmware set it".into();
    }
    let cr4: u64;
    unsafe { asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack)) };
    if cr4 & (1 << 12) != 0 {
        return "5-level paging: screen memory left as the firmware set it".into();
    }
    let phys_bits = if __cpuid(0x8000_0000).eax >= 0x8000_0008 { __cpuid(0x8000_0008).eax & 0xFF } else { 36 };
    let was = mtrr_type(base, phys_bits);
    if matches!(was, Some(1) | Some(6)) {
        return format!("screen memory is already {}", type_name(was.unwrap_or(0)));
    }
    let cr3: u64;
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
    let mut budget = MAX_TABLES;
    let mut used = 0u8;
    let Some(pml4) = (unsafe { clone(cr3 & ADDR, 4, &mut budget, &mut used) }) else {
        return "couldn't copy the firmware's page tables; screen memory left as it was".into();
    };
    // a PAT entry no page uses yet (normally entry 1, write-through by default)
    let Some(idx) = [1u8, 5, 2, 6, 3, 7].into_iter().find(|i| used & (1 << i) == 0) else {
        return "every PAT entry is in use; screen memory left as it was".into();
    };
    let start = base & !0xFFF;
    let end = (base + len + 0xFFF) & !0xFFF;
    if let Err(e) = unsafe { mark(pml4, start, end, idx) } {
        return format!("screen memory left as it was ({e})");
    }
    unsafe {
        let flags: u64;
        asm!("pushfq", "pop {}", "cli", out(reg) flags);
        asm!("wbinvd", options(nostack));
        let pat = rdmsr(IA32_PAT);
        let shift = idx as u32 * 8;
        wrmsr(IA32_PAT, (pat & !(0xFF << shift)) | (0x01 << shift));
        asm!("mov cr3, {}", in(reg) pml4 | (cr3 & 0xFFF), options(nostack));
        asm!("wbinvd", options(nostack));
        if flags & 0x200 != 0 {
            asm!("sti", options(nomem, nostack));
        }
    }
    let tables = MAX_TABLES - budget;
    format!("screen memory now write-combining (was {}; {} page tables copied)", was.map(type_name).unwrap_or("not described by MTRRs"), tables)
}
