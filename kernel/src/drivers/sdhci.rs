//! SD Host Controller (SDHCI) card readers: the standard SD/MMC controller interface used by
//! built-in readers from O2 Micro, Ricoh, JMicron, BayHub and others, the eMMC controllers in
//! Intel Atom laptops and tablets, and QEMU's sdhci-pci. Written from the SD Host Controller
//! Simplified Specification 4.20; the card protocol lives in drivers/sd.rs.
//!
//! Commands are polled. Data moves by SDMA through a 64 KiB bounce buffer aligned to the 64 KiB
//! DMA boundary (so the transfer never pauses at a boundary), or by PIO through the buffer data
//! port on controllers without SDMA.

use super::pci::Device;
use super::sd::{self, Data, Resp};
use super::{Driver, Kind, Manifest};
use crate::time::{busy_wait_us, uptime_ms};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "sdhci",
    name: "SD card readers (SDHCI)",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "Standard SD host controllers: built-in SD card readers (O2 Micro, Ricoh, JMicron, BayHub) and eMMC storage. SD, SDHC and SDXC cards.",
    essential: false,
};

// registers
const SDMA_ADDR: usize = 0x00;
const BLOCK_SIZE: usize = 0x04;
const BLOCK_COUNT: usize = 0x06;
const ARGUMENT: usize = 0x08;
const TRANSFER_MODE: usize = 0x0C;
const COMMAND: usize = 0x0E;
const RESPONSE: usize = 0x10;
const BUFFER: usize = 0x20;
const PRESENT: usize = 0x24;
const HOST_CTRL: usize = 0x28;
const POWER: usize = 0x29;
const CLOCK: usize = 0x2C;
const TIMEOUT: usize = 0x2E;
const RESET: usize = 0x2F;
const INT_STATUS: usize = 0x30;
const ERR_STATUS: usize = 0x32;
const INT_ENABLE: usize = 0x34;
const ERR_ENABLE: usize = 0x36;
const INT_SIGNAL: usize = 0x38;
const ERR_SIGNAL: usize = 0x3A;
const CAPS: usize = 0x40;
const VERSION: usize = 0xFE;

const INT_CMD_DONE: u16 = 0x0001;
const INT_XFER_DONE: u16 = 0x0002;
const INT_DMA: u16 = 0x0008;
const INT_WRITE_READY: u16 = 0x0010;
const INT_READ_READY: u16 = 0x0020;
const INT_ERROR: u16 = 0x8000;
const RESET_ALL: u8 = 1;
const RESET_CMD: u8 = 2;
const RESET_DAT: u8 = 4;

const BOUNCE: usize = 65536;

struct Sdhci {
    base: usize,
    name: String,
    /// Controller spec version (0 = 1.0, 1 = 2.0, 2 = 3.0, ...).
    version: u8,
    caps: u32,
    /// Base clock in Hz.
    base_clock: u32,
    bounce: Option<usize>,
}

impl Sdhci {
    fn r8(&self, r: usize) -> u8 {
        unsafe { ((self.base + r) as *const u8).read_volatile() }
    }
    fn r16(&self, r: usize) -> u16 {
        unsafe { ((self.base + r) as *const u16).read_volatile() }
    }
    fn r32(&self, r: usize) -> u32 {
        unsafe { ((self.base + r) as *const u32).read_volatile() }
    }
    fn w8(&self, r: usize, v: u8) {
        unsafe { ((self.base + r) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, r: usize, v: u16) {
        unsafe { ((self.base + r) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, r: usize, v: u32) {
        unsafe { ((self.base + r) as *mut u32).write_volatile(v) }
    }

    fn reset(&self, mask: u8) {
        self.w8(RESET, mask);
        let end = uptime_ms() + 100;
        while self.r8(RESET) & mask != 0 && uptime_ms() < end {
            busy_wait_us(10);
        }
    }

    /// Wait for one of `want` (or an error) in the interrupt status; clears what it returns.
    fn wait_int(&self, want: u16, ms: u64) -> Result<u16, String> {
        let end = uptime_ms() + ms;
        loop {
            let s = self.r16(INT_STATUS);
            if s & INT_ERROR != 0 {
                let e = self.r16(ERR_STATUS);
                self.w16(ERR_STATUS, e);
                self.w16(INT_STATUS, s);
                return Err(format!("error {e:#06x}"));
            }
            if s & want != 0 {
                self.w16(INT_STATUS, s & want);
                return Ok(s & want);
            }
            if uptime_ms() > end {
                return Err("timed out".into());
            }
            busy_wait_us(5);
        }
    }
}

impl sd::Host for Sdhci {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn card_present(&mut self) -> bool {
        // acknowledge insertion / removal (QEMU holds a new card back until removal is seen)
        let s = self.r16(INT_STATUS) & 0x00C0;
        if s != 0 {
            self.w16(INT_STATUS, s);
        }
        self.r32(PRESENT) & (1 << 16) != 0
    }
    fn write_protected(&mut self) -> bool {
        // the pin reads 1 when writing is allowed
        self.r32(PRESENT) & (1 << 19) == 0
    }
    fn power(&mut self, on: bool) -> Result<(), String> {
        if !on {
            self.w16(CLOCK, 0);
            self.w8(POWER, 0);
            return Ok(());
        }
        self.reset(RESET_ALL);
        let volts: u8 = if self.caps & (1 << 24) != 0 {
            0b111 // 3.3 V
        } else if self.caps & (1 << 25) != 0 {
            0b110 // 3.0 V
        } else {
            0b101 // 1.8 V (eMMC)
        };
        self.w8(POWER, volts << 1);
        self.w8(POWER, volts << 1 | 1);
        busy_wait_us(10_000);
        if self.r8(POWER) & 1 == 0 {
            return Err("the slot didn't power up".into());
        }
        self.w8(TIMEOUT, 0x0E);
        self.w16(INT_ENABLE, 0x01FF);
        self.w16(ERR_ENABLE, 0x03FF);
        self.w16(INT_SIGNAL, 0);
        self.w16(ERR_SIGNAL, 0);
        self.w8(HOST_CTRL, 0);
        self.w16(INT_STATUS, 0xFFFF);
        self.w16(ERR_STATUS, 0xFFFF);
        self.set_clock(400_000);
        busy_wait_us(2000); // 74 clocks before the first command
        Ok(())
    }
    fn set_clock(&mut self, hz: u32) {
        self.w16(CLOCK, 0);
        if hz == 0 {
            return;
        }
        let base = self.base_clock;
        let div: u32 = if self.version >= 2 {
            // 10-bit divider N: SDCLK = base / 2N (N = 0: base)
            if base <= hz { 0 } else { base.div_ceil(2 * hz).min(1023) }
        } else {
            // power of two: SDCLK = base / 2N, N in 0, 1, 2, 4 .. 128
            let mut d = 1;
            while d < 256 && base / d > hz {
                d *= 2;
            }
            d / 2
        };
        let v = ((div & 0xFF) << 8 | ((div >> 8) & 3) << 6 | 1) as u16;
        self.w16(CLOCK, v);
        let end = uptime_ms() + 20;
        while self.r16(CLOCK) & 2 == 0 && uptime_ms() < end {
            busy_wait_us(10);
        }
        self.w16(CLOCK, v | 4);
    }
    fn set_width(&mut self, bits: u8) {
        let h = self.r8(HOST_CTRL) & !0x22;
        self.w8(HOST_CTRL, h | if bits == 4 { 0x02 } else { 0 });
    }
    fn max_blocks(&self) -> u32 {
        (BOUNCE / 512) as u32
    }
    fn command(&mut self, cmd: u8, arg: u32, resp: Resp, mut data: Option<Data>) -> Result<[u32; 4], String> {
        let busy = data.is_some() || resp == Resp::Busy;
        let inhibit = if busy { 3 } else { 1 };
        let end = uptime_ms() + 200;
        while self.r32(PRESENT) & inhibit != 0 {
            if uptime_ms() > end {
                self.reset(RESET_CMD | RESET_DAT);
                return Err("the controller stayed busy".into());
            }
            busy_wait_us(5);
        }
        self.w16(INT_STATUS, 0xFFFF);
        self.w16(ERR_STATUS, 0xFFFF);
        let mut flags: u16 = match resp {
            Resp::None => 0,
            Resp::Long => 1 | 0x08,
            Resp::Ocr => 2,
            Resp::Short => 2 | 0x08 | 0x10,
            Resp::Busy => 3 | 0x08 | 0x10,
        };
        if let Some(d) = data.as_mut() {
            let blocks = (d.buf.len() / 512) as u16;
            if blocks == 0 || d.buf.len() > BOUNCE {
                return Err("bad transfer size".into());
            }
            let mut mode: u16 = if d.write { 0 } else { 0x10 };
            if blocks > 1 {
                mode |= 0x02 | 0x20 | 0x04; // block count, multiple blocks, auto CMD12
            }
            if let Some(b) = self.bounce {
                if d.write {
                    unsafe { core::ptr::copy_nonoverlapping(d.buf.as_ptr(), b as *mut u8, d.buf.len()) };
                }
                self.w32(SDMA_ADDR, b as u32);
                mode |= 0x01;
            }
            self.w16(BLOCK_SIZE, 4 << 12 | 512); // 64 KiB DMA boundary
            self.w16(BLOCK_COUNT, blocks);
            self.w16(TRANSFER_MODE, mode);
            flags |= 0x20;
        }
        self.w32(ARGUMENT, arg);
        self.w16(COMMAND, (cmd as u16) << 8 | flags);
        if let Err(e) = self.wait_int(INT_CMD_DONE, 500) {
            self.reset(RESET_CMD | if busy { RESET_DAT } else { 0 });
            return Err(format!("CMD{cmd}: {e}"));
        }
        let r = [self.r32(RESPONSE), self.r32(RESPONSE + 4), self.r32(RESPONSE + 8), self.r32(RESPONSE + 12)];
        let out = if resp == Resp::Long {
            // the controller drops the CRC byte: shift back into specification bit positions
            [r[0] << 8, r[1] << 8 | r[0] >> 24, r[2] << 8 | r[1] >> 24, r[3] << 8 | r[2] >> 24]
        } else {
            [r[0], 0, 0, 0]
        };
        if let Some(d) = data {
            if self.bounce.is_none() {
                // PIO, one block at a time
                for blk in d.buf.chunks_mut(512) {
                    let want = if d.write { INT_WRITE_READY } else { INT_READ_READY };
                    if let Err(e) = self.wait_int(want, 1000) {
                        self.reset(RESET_CMD | RESET_DAT);
                        return Err(format!("CMD{cmd} data: {e}"));
                    }
                    for w in blk.chunks_mut(4) {
                        if d.write {
                            self.w32(BUFFER, u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
                        } else {
                            w.copy_from_slice(&self.r32(BUFFER).to_le_bytes());
                        }
                    }
                }
            }
            loop {
                match self.wait_int(INT_XFER_DONE | INT_DMA, 3000) {
                    Ok(s) if s & INT_XFER_DONE != 0 => break,
                    // a DMA boundary: restart from where the controller stopped
                    Ok(_) => self.w32(SDMA_ADDR, self.r32(SDMA_ADDR)),
                    Err(e) => {
                        self.reset(RESET_CMD | RESET_DAT);
                        return Err(format!("CMD{cmd} data: {e}"));
                    }
                }
            }
            if let (Some(b), false) = (self.bounce, d.write) {
                unsafe { core::ptr::copy_nonoverlapping(b as *const u8, d.buf.as_mut_ptr(), d.buf.len()) };
            }
        } else if resp == Resp::Busy {
            if let Err(e) = self.wait_int(INT_XFER_DONE, 1000) {
                self.reset(RESET_CMD | RESET_DAT);
                return Err(format!("CMD{cmd} busy: {e}"));
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
pub struct SdhciDriver {
    devices: Vec<Device>,
    slots: Vec<usize>,
    last_check: u64,
}

impl Driver for SdhciDriver {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        // class 08 05: SD host controller; interface 0 (no DMA) or 1 (standard DMA)
        self.devices = super::pci::find(|d| d.class == 0x08 && d.subclass == 0x05 && d.prog_if <= 1);
        !self.devices.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.class == 0x08 && d.subclass == 0x05 && d.prog_if <= 1
    }
    fn start(&mut self) -> Result<(), String> {
        for d in self.devices.clone() {
            // slot information: first BAR (bits 2..0) and slot count - 1 (bits 6..4)
            let first = (d.read(0x40) & 7) as u8;
            let Some(bar) = d.bar(first) else {
                crate::klog!("sdhci: {} has no register BAR", d.location());
                continue;
            };
            d.enable_dma();
            let mut h = Sdhci { base: bar as usize, name: String::new(), version: 0, caps: 0, base_clock: 0, bounce: None };
            h.version = (h.r16(VERSION) & 0xFF) as u8;
            h.caps = h.r32(CAPS);
            let mhz = (h.caps >> 8) & if h.version >= 2 { 0xFF } else { 0x3F };
            h.base_clock = if mhz == 0 { 50_000_000 } else { mhz * 1_000_000 };
            if h.caps & (1 << 22) != 0 {
                h.bounce = crate::dma::alloc(BOUNCE, BOUNCE).map(|p| p as usize);
            }
            h.name = format!("{} SD controller at {}", d.vendor_name(), d.location());
            crate::klog!(
                "sdhci: {} (SDHCI {}.0, {} MHz base clock, {})",
                h.name,
                h.version + 1,
                h.base_clock / 1_000_000,
                if h.bounce.is_some() { "SDMA" } else { "PIO" }
            );
            h.reset(RESET_ALL);
            let i = sd::add_slot(MANIFEST.id, Box::new(h));
            self.slots.push(i);
            sd::check(i);
        }
        if self.slots.is_empty() {
            return Err("no usable SD controller".into());
        }
        Ok(())
    }
    fn stop(&mut self) {
        for i in self.slots.drain(..) {
            sd::remove_slot(i);
        }
    }
    fn poll(&mut self, _out: &mut Vec<crate::input::InputEvent>) {
        let now = uptime_ms();
        if now - self.last_check >= 500 {
            self.last_check = now;
            for &i in &self.slots {
                sd::check(i);
            }
        }
    }
    fn details(&self) -> String {
        let v: Vec<String> = self.slots.iter().map(|&i| sd::describe(i)).collect();
        v.join(", ")
    }
}
