//! Absolute pointer for virtual machines (VMware "backdoor" protocol, also implemented by QEMU).
//!
//! A relative PS/2 mouse inside a VM needs the host window to capture the pointer and convert
//! its motion into deltas, which is laggy and jumpy. This driver asks the hypervisor for the
//! pointer's absolute position instead, so the cursor follows the host pointer exactly.

use super::{Driver, Kind, Manifest};
use crate::input::InputEvent;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

const MAGIC: u32 = 0x564D_5868;
const PORT: u16 = 0x5658;
const CMD_GETVERSION: u32 = 10;
const CMD_ABSPOINTER_DATA: u32 = 39;
const CMD_ABSPOINTER_STATUS: u32 = 40;
const CMD_ABSPOINTER_COMMAND: u32 = 41;
const ENABLE: u32 = 0x4541_4552;
const DISABLE: u32 = 0x0000_00F5;
const REQUEST_ABSOLUTE: u32 = 0x5342_4152;
const VERSION_ID: u32 = 0x3442_554A;

/// True while absolute positioning is active; the PS/2 driver then ignores its own packets
/// (the hypervisor sends empty "wake-up" packets that would otherwise release buttons).
pub static ACTIVE: AtomicBool = AtomicBool::new(false);

/// One backdoor call: returns (eax, ebx, ecx, edx).
fn backdoor(cmd: u32, arg: u32) -> (u32, u32, u32, u32) {
    let (a, c, d): (u32, u32, u32);
    let mut b: u64 = arg as u64;
    unsafe {
        asm!(
            "xchg rbx, {b}",
            "in eax, dx",
            "xchg rbx, {b}",
            b = inout(reg) b,
            inout("eax") MAGIC => a,
            inout("ecx") cmd => c,
            inout("edx") PORT as u32 => d,
            options(nostack),
        );
    }
    (a, b as u32, c, d)
}

static MANIFEST: Manifest = Manifest {
    id: "vmmouse",
    name: "VM absolute pointer",
    version: "0.1.0",
    kind: Kind::Input,
    description: "Exact, lag-free mouse inside QEMU and VMware (no pointer capture needed).",
    essential: false,
};

#[derive(Default)]
pub struct VmMouse {
    buttons: u8,
}

fn in_hypervisor() -> bool {
    core::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0
}

impl Driver for VmMouse {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        // Only touch the backdoor port inside a VM; on real hardware it is just an I/O port.
        in_hypervisor() && backdoor(CMD_GETVERSION, 0).1 == MAGIC
    }
    fn start(&mut self) -> Result<(), String> {
        self.enable()
    }
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        loop {
            let status = backdoor(CMD_ABSPOINTER_STATUS, 0).0;
            if status & 0xFFFF_0000 == 0xFFFF_0000 {
                // The device reset itself; re-enable.
                let _ = self.enable();
                return;
            }
            if status & 0xFFFF < 4 {
                return;
            }
            let (flags, x, y, z) = backdoor(CMD_ABSPOINTER_DATA, 4);
            let mut buttons = 0u8;
            if flags & 0x20 != 0 {
                buttons |= 1;
            }
            if flags & 0x10 != 0 {
                buttons |= 2;
            }
            if flags & 0x08 != 0 {
                buttons |= 4;
            }
            self.buttons = buttons;
            out.push(InputEvent::MouseAbs { x: (x & 0xFFFF) as u16, y: (y & 0xFFFF) as u16, wheel: -(z as u8 as i8 as i32), buttons });
        }
    }
    fn stop(&mut self) {
        backdoor(CMD_ABSPOINTER_COMMAND, DISABLE);
        ACTIVE.store(false, Ordering::Relaxed);
    }
    fn details(&self) -> String {
        if ACTIVE.load(Ordering::Relaxed) { "Absolute positioning active".into() } else { "Inactive".into() }
    }
}

impl VmMouse {
    fn enable(&mut self) -> Result<(), String> {
        backdoor(CMD_ABSPOINTER_COMMAND, ENABLE);
        let status = backdoor(CMD_ABSPOINTER_STATUS, 0).0;
        if status & 0xFFFF_0000 == 0xFFFF_0000 || status & 0xFFFF == 0 {
            return Err("hypervisor did not enable the absolute pointer".into());
        }
        if backdoor(CMD_ABSPOINTER_DATA, 1).0 != VERSION_ID {
            return Err("unexpected absolute pointer version".into());
        }
        backdoor(CMD_ABSPOINTER_COMMAND, REQUEST_ABSOLUTE);
        ACTIVE.store(true, Ordering::Relaxed);
        Ok(())
    }
}
