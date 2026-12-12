//! Restart and power-off, trying hardware paths before the firmware so a misbehaving
//! UEFI runtime can't leave the machine hanging. Both return only if everything failed.

use crate::arch::{inb, outb};
use crate::time::busy_wait_us;

pub fn reboot() {
    crate::klog!("power: reset via 0xCF9");
    unsafe {
        // PCI reset control register: full reset.
        outb(0xCF9, 0x02);
        busy_wait_us(1);
        outb(0xCF9, 0x0E);
    }
    busy_wait_us(200_000);
    // 8042 keyboard controller: pulse the CPU reset line.
    for _ in 0..10_000 {
        if unsafe { inb(0x64) } & 2 == 0 {
            break;
        }
    }
    crate::klog!("power: reset via keyboard controller");
    unsafe { outb(0x64, 0xFE) };
    busy_wait_us(200_000);
    crate::klog!("power: reset via UEFI");
    let _ = crate::firmware::call("restart", || {
        uefi::runtime::reset(uefi::runtime::ResetType::COLD, uefi::Status::SUCCESS, None);
    });
}

pub fn shutdown() {
    // QEMU / Bochs ACPI power-off ports (q35 and piix4). Only inside a VM: on real PCs these
    // ports belong to other hardware; there we rely on the firmware (ACPI driver comes later).
    let hypervisor = core::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
    if hypervisor {
        unsafe {
        let outw = |port: u16, v: u16| core::arch::asm!("out dx, ax", in("dx") port, in("ax") v, options(nomem, nostack));
        outw(0x604, 0x2000);
        outw(0xB004, 0x2000);
        }
    }
    busy_wait_us(200_000);
    let _ = crate::firmware::call("power off", || {
        uefi::runtime::reset(uefi::runtime::ResetType::SHUTDOWN, uefi::Status::SUCCESS, None);
    });
}
