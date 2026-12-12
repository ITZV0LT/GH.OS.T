//! Taking the USB controllers from the firmware.
//!
//! With "USB legacy support" on (the default on nearly every PC, and always when a laptop's
//! firmware has CSM / "Legacy Support" enabled), the firmware keeps driving the USB controllers
//! from System Management Mode after GH.OS.T has started, so USB keyboards and mice keep working
//! in software that only knows PS/2: it traps the PS/2 controller's ports (0x60/0x64) and
//! answers for it. An operating system is expected to take every USB controller over before it
//! touches the PS/2 controller, controllers it has no driver for included. Otherwise that
//! emulation stays between it and the built-in keyboard and touchpad: keys go missing, and a
//! touchpad answers like a plain mouse and never moves the pointer.
//!
//! Each controller kind has its own handshake (an ownership flag the firmware lets go of);
//! after it the controller's SMIs are switched off and controllers GH.OS.T doesn't drive are
//! stopped.

use super::pci::{self, Device};
use crate::arch::outw;
use crate::time::busy_wait_us;
use alloc::format;
use alloc::string::String;

fn r32(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}
fn w32(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}

/// Wait up to `ms` milliseconds for `done`; how long it took, or None.
fn wait_ms(ms: u32, mut done: impl FnMut() -> bool) -> Option<u32> {
    for t in 0..=ms {
        if done() {
            return Some(t);
        }
        busy_wait_us(1000);
    }
    None
}

/// A controller's memory registers, with memory decoding switched on (not bus mastering).
fn mmio(d: &Device) -> Option<usize> {
    let base = d.bar(0)? as usize;
    let cmd = d.read(0x04);
    if cmd & 2 == 0 {
        d.write(0x04, (cmd & 0xFFFF) | 2);
    }
    Some(base)
}

/// Take every USB controller from the firmware. Call once the PCI bus is scanned, before the
/// PS/2 drivers start; logs one line per controller.
pub fn take_all() {
    for d in pci::find(|d| d.class == 0x0C && d.subclass == 0x03) {
        let (kind, what) = match d.prog_if {
            0x00 => ("UHCI", uhci(&d)),
            0x10 => ("OHCI", ohci(&d)),
            0x20 => ("EHCI", ehci(&d)),
            0x30 => ("xHCI", xhci_pci(&d)),
            _ => continue,
        };
        crate::klog!("usb: {kind} {}: {what}", d.location());
    }
}

/// How a firmware handshake went.
fn handed(owned: bool, took: Option<u32>) -> String {
    match (owned, took) {
        (false, _) => "the firmware wasn't using it".into(),
        (true, Some(ms)) => format!("the firmware handed it over ({ms} ms)"),
        (true, None) => "the firmware didn't let go in 1 s; taken anyway".into(),
    }
}

/// UHCI (Intel and VIA USB 1.1): the legacy support register in PCI config space holds the
/// port 60/64 traps and the SMI enable. One write clears them and their status bits (0x8F00,
/// the value the datasheets give); the controller is then stopped.
fn uhci(d: &Device) -> String {
    let v = d.read(0xC0);
    d.write(0xC0, (v & 0xFFFF_0000) | 0x8F00);
    let io = d.read(0x20);
    if io & 1 != 0 {
        let base = (io & 0xFFE0) as u16;
        unsafe {
            outw(base + 4, 0); // USBINTR: no interrupts
            outw(base, 0); // USBCMD: stop
        }
    }
    let traps = v & 0x10 != 0 || v & 0x0F != 0;
    if traps { format!("legacy emulation {:04x} switched off", v & 0xFFFF) } else { "the firmware wasn't using it".into() }
}

/// OHCI (USB 1.1 on AMD and many others): InterruptRouting set means SMM owns it; an
/// ownership change request asks for it back.
fn ohci(d: &Device) -> String {
    let Some(base) = mmio(d) else { return "no memory BAR".into() };
    let control = r32(base + 0x04);
    let owned = control & (1 << 8) != 0;
    let mut took = Some(0);
    if owned {
        w32(base + 0x10, 1 << 30); // OwnershipChange interrupt enable
        w32(base + 0x08, 1 << 3); // OwnershipChangeRequest
        took = wait_ms(1000, || r32(base + 0x04) & (1 << 8) == 0);
    }
    w32(base + 0x14, 0xFFFF_FFFF); // every interrupt off
    // USB reset state, keeping RemoteWakeupConnected
    w32(base + 0x04, r32(base + 0x04) & (1 << 9));
    handed(owned, took)
}

/// EHCI (USB 2): the legacy support capability is in PCI config space at HCCPARAMS.EECP.
fn ehci(d: &Device) -> String {
    let Some(base) = mmio(d) else { return "no memory BAR".into() };
    let op = base + (r32(base) & 0xFF) as usize;
    let hcc = r32(base + 0x08);
    let mut eecp = ((hcc >> 8) & 0xFF) as u8;
    let mut msg = String::from("no legacy support capability");
    let mut tried = false;
    for _ in 0..16 {
        if eecp < 0x40 {
            break;
        }
        let cap = d.read(eecp);
        if cap & 0xFF == 1 {
            let owned = cap & (1 << 16) != 0;
            // the OS-owned flag (byte 3); the firmware clears its own (byte 2) in answer
            d.write8(eecp + 3, 1);
            let mut took = Some(0);
            if owned {
                tried = true;
                took = wait_ms(1000, || d.read(eecp) & (1 << 16) == 0);
                if took.is_none() {
                    // a firmware that never answers: clear its flag ourselves
                    d.write8(eecp + 2, 0);
                }
            }
            // USBLEGCTLSTS: every SMI enable off; clear what's pending
            d.write(eecp + 4, 0xE000_0000);
            msg = handed(owned, took);
            break;
        }
        eecp = ((cap >> 8) & 0xFF) as u8;
    }
    // GH.OS.T has no EHCI driver: stop the controller and its interrupts
    if r32(op + 0x04) & (1 << 12) == 0 {
        w32(op, r32(op) & !1);
        wait_ms(20, || r32(op + 0x04) & (1 << 12) != 0);
    }
    w32(op + 0x08, 0);
    w32(op + 0x04, 0x3F);
    if tried {
        // ports go back to the companion controllers; any session the firmware had is gone
        w32(op + 0x40, 0);
    }
    format!("{msg}; stopped")
}

/// Intel 7, 8 and 9 series chipsets can give each USB port to their EHCI or their xHCI
/// controller; the firmware may have left some with EHCI, which GH.OS.T doesn't drive.
const INTEL_SWITCHABLE: [u16; 6] = [0x1E31, 0x8C31, 0x9C31, 0x9CB1, 0x8CB1, 0x8D31];

fn xhci_pci(d: &Device) -> String {
    let Some(base) = mmio(d) else { return "no memory BAR".into() };
    let mut msg = xhci(base);
    if d.vendor == 0x8086 && INTEL_SWITCHABLE.contains(&d.device) {
        // USB3PRM / USB2PRM: the ports the firmware lets the OS move
        let ss = d.read(0xDC);
        d.write(0xD8, ss);
        let old = d.read(0xD0);
        let hs = d.read(0xD4);
        d.write(0xD0, hs);
        if old != hs {
            msg += &format!("; USB 2 ports {old:x} -> {hs:x} moved to it from EHCI");
        }
    }
    msg
}

/// xHCI's USB legacy support capability (extended capability 1), given its registers. Also
/// used by the xHCI driver when it starts a controller.
pub fn xhci(base: usize) -> String {
    let hcc1 = r32(base + 0x10);
    let mut off = ((hcc1 >> 16) & 0xFFFF) as usize * 4;
    for _ in 0..64 {
        if off == 0 {
            break;
        }
        let p = base + off;
        let cap = r32(p);
        if cap & 0xFF == 1 {
            let owned = cap & (1 << 16) != 0;
            let mut took = Some(0);
            if owned {
                unsafe { ((p + 3) as *mut u8).write_volatile(1) };
                took = wait_ms(1000, || r32(p) & (1 << 16) == 0);
                if took.is_none() {
                    unsafe { ((p + 2) as *mut u8).write_volatile(0) };
                }
            }
            // no SMIs from the controller; clear any pending ones
            w32(p + 4, (r32(p + 4) & 0x000E_1FEE) | 0xE000_0000);
            return handed(owned, took);
        }
        let next = ((cap >> 8) & 0xFF) as usize;
        if next == 0 {
            break;
        }
        off += next * 4;
    }
    "no legacy support capability".into()
}
