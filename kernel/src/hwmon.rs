//! Temperatures: the processor's own sensor (Intel digital thermal sensor, AMD Tctl), else the
//! hottest ACPI thermal zone. Under a hypervisor the CPU registers may not exist (reading a
//! missing MSR would fault), so only ACPI is asked there.

use core::arch::x86_64::__cpuid;

fn hypervisor() -> bool {
    __cpuid(1).ecx & (1 << 31) != 0
}

unsafe fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack)) };
    (hi as u64) << 32 | lo as u64
}

fn family() -> u32 {
    let eax = __cpuid(1).eax;
    let base = (eax >> 8) & 0xF;
    if base == 0xF { base + ((eax >> 20) & 0xFF) } else { base }
}

/// Intel: TjMax minus the distance below it reported by IA32_THERM_STATUS.
fn intel() -> Option<i32> {
    if __cpuid(0).eax < 6 || __cpuid(6).eax & 1 == 0 {
        return None;
    }
    let target = ((unsafe { rdmsr(0x1A2) } >> 16) & 0xFF) as i32;
    let tjmax = if (70..=120).contains(&target) { target } else { 100 };
    let st = unsafe { rdmsr(0x19C) };
    (st & (1 << 31) != 0).then(|| tjmax - ((st >> 16) & 0x7F) as i32)
}

/// AMD family 17h and newer: Tctl from the SMU, read through the root complex's SMN window.
fn amd() -> Option<i32> {
    if family() < 0x17 {
        return None;
    }
    use crate::drivers::pci::{read32, write32};
    if read32(0, 0, 0, 0) & 0xFFFF != 0x1022 {
        return None;
    }
    write32(0, 0, 0, 0x60, 0x0005_9800);
    let v = read32(0, 0, 0, 0x64);
    let mut t = (((v >> 21) & 0x7FF) as i32) * 125 / 1000;
    if v & (1 << 19) != 0 {
        t -= 49;
    }
    (1..=120).contains(&t).then_some(t)
}

/// Processor temperature in °C.
pub fn cpu_temp() -> Option<i32> {
    if !hypervisor() {
        let vendor = crate::arch::cpu_vendor();
        let t = match vendor.as_str() {
            "GenuineIntel" => intel(),
            "AuthenticAMD" | "HygonGenuine" => amd(),
            _ => None,
        };
        if t.is_some() {
            return t;
        }
    }
    crate::acpi::temperature()
}
