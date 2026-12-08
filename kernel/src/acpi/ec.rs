//! The embedded controller (the laptop's housekeeping chip: battery, fans, keyboard lights).
//! ACPI code reads its registers through two I/O ports (ACPI spec, chapter 12).

use acpi::aml::AmlError;
use acpi::aml::op_region::{OpRegion, RegionHandler};
use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

static DATA: AtomicU16 = AtomicU16::new(0x62);
static CMD: AtomicU16 = AtomicU16::new(0x66);
/// Accesses that timed out (the EC never answered).
pub static TIMEOUTS: AtomicU32 = AtomicU32::new(0);

const OBF: u8 = 1 << 0;
const IBF: u8 = 1 << 1;
const RD_EC: u8 = 0x80;
const WR_EC: u8 = 0x81;

pub fn set_ports(data: u16, cmd: u16) {
    DATA.store(data, Ordering::Relaxed);
    CMD.store(cmd, Ordering::Relaxed);
}

pub fn ports() -> (u16, u16) {
    (DATA.load(Ordering::Relaxed), CMD.load(Ordering::Relaxed))
}

fn status() -> u8 {
    unsafe { crate::arch::inb(CMD.load(Ordering::Relaxed)) }
}

/// Wait (up to ~5 ms) for the condition on the status register.
fn wait(f: impl Fn(u8) -> bool) -> bool {
    for _ in 0..5000 {
        if f(status()) {
            return true;
        }
        crate::time::busy_wait_us(1);
    }
    TIMEOUTS.fetch_add(1, Ordering::Relaxed);
    false
}

pub fn read(addr: u8) -> Option<u8> {
    let (data, cmd) = ports();
    if !wait(|s| s & IBF == 0) {
        return None;
    }
    unsafe { crate::arch::outb(cmd, RD_EC) };
    if !wait(|s| s & IBF == 0) {
        return None;
    }
    unsafe { crate::arch::outb(data, addr) };
    if !wait(|s| s & OBF != 0) {
        return None;
    }
    Some(unsafe { crate::arch::inb(data) })
}

pub fn write(addr: u8, v: u8) -> bool {
    let (data, cmd) = ports();
    wait(|s| s & IBF == 0)
        && {
            unsafe { crate::arch::outb(cmd, WR_EC) };
            wait(|s| s & IBF == 0)
        }
        && {
            unsafe { crate::arch::outb(data, addr) };
            wait(|s| s & IBF == 0)
        }
        && {
            unsafe { crate::arch::outb(data, v) };
            wait(|s| s & IBF == 0)
        }
}

/// EmbeddedControl operation regions for the AML interpreter.
pub struct EcRegion;

impl EcRegion {
    fn rd(&self, r: &OpRegion, off: usize, n: usize) -> Result<u64, AmlError> {
        let mut v = 0u64;
        for i in 0..n {
            let b = read((r.base as usize + off + i) as u8).unwrap_or(0xFF);
            v |= (b as u64) << (8 * i);
        }
        Ok(v)
    }
    fn wr(&self, r: &OpRegion, off: usize, n: usize, v: u64) -> Result<(), AmlError> {
        for i in 0..n {
            write((r.base as usize + off + i) as u8, (v >> (8 * i)) as u8);
        }
        Ok(())
    }
}

impl RegionHandler for EcRegion {
    fn read_u8(&self, r: &OpRegion, off: usize) -> Result<u8, AmlError> {
        self.rd(r, off, 1).map(|v| v as u8)
    }
    fn read_u16(&self, r: &OpRegion, off: usize) -> Result<u16, AmlError> {
        self.rd(r, off, 2).map(|v| v as u16)
    }
    fn read_u32(&self, r: &OpRegion, off: usize) -> Result<u32, AmlError> {
        self.rd(r, off, 4).map(|v| v as u32)
    }
    fn read_u64(&self, r: &OpRegion, off: usize) -> Result<u64, AmlError> {
        self.rd(r, off, 8)
    }
    fn write_u8(&self, r: &OpRegion, off: usize, v: u8) -> Result<(), AmlError> {
        self.wr(r, off, 1, v as u64)
    }
    fn write_u16(&self, r: &OpRegion, off: usize, v: u16) -> Result<(), AmlError> {
        self.wr(r, off, 2, v as u64)
    }
    fn write_u32(&self, r: &OpRegion, off: usize, v: u32) -> Result<(), AmlError> {
        self.wr(r, off, 4, v as u64)
    }
    fn write_u64(&self, r: &OpRegion, off: usize, v: u64) -> Result<(), AmlError> {
        self.wr(r, off, 8, v)
    }
}

/// SCI_EVT: the controller has an event for the host.
const SCI_EVT: u8 = 0x20;
/// QR_EC: ask which event.
const QR_EC: u8 = 0x84;

/// The next pending event number (the firmware's _Qxx method to run), if any.
pub fn query() -> Option<u8> {
    let (data, cmd) = ports();
    if status() & SCI_EVT == 0 {
        return None;
    }
    if !wait(|s| s & IBF == 0) {
        return None;
    }
    unsafe { crate::arch::outb(cmd, QR_EC) };
    if !wait(|s| s & OBF != 0) {
        return None;
    }
    let q = unsafe { crate::arch::inb(data) };
    (q != 0).then_some(q)
}
