//! What Realtek's USB Wi-Fi chips have in common, for the drivers of the RTL8821AU, RTL8812AU,
//! RTL8188CU, RTL8192CU and RTL8192EU:
//! * every register access is a vendor control request (0x05, the address in wValue);
//! * the 8051 firmware is written through a 4 KiB window at 0x1000, one page at a time;
//! * the efuse holds the factory calibration as a log of 8-byte blocks;
//! * a frame goes out as one bulk transfer, behind a TX descriptor with a checksum; received
//!   frames arrive on the bulk IN endpoint, each behind a 24-byte status and the PHY status.

use super::xhci::UsbLink;
use crate::time::busy_wait_us;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

/// Vendor request for register access.
const REQ: u8 = 0x05;
/// Where the firmware window starts, and how much is written at once.
const FW_START: u16 = 0x1000;
const FW_BLOCK: usize = 196;
/// Status in front of each received frame.
const RX_STATUS: usize = 24;

/// After this many failed requests in a row the device counts as dead, and isn't asked any more
/// (each request it doesn't answer takes seconds).
const DEAD: u32 = 5;

const EFUSE_CTRL: u32 = 0x0030;
const MCUFW_CTRL: u32 = 0x0080;

/// A dongle's registers and bulk endpoints.
pub struct RealtekUsb {
    pub link: UsbLink,
    tag: &'static str,
    /// Register accesses that failed (only the first is logged).
    errors: Cell<u32>,
    /// How many of the last ones failed in a row.
    failing: Cell<u32>,
}

/// One received frame.
pub struct RxFrame<'a> {
    /// The status words in front of it.
    pub status: [u32; 6],
    /// The PHY status, if the chip added one.
    pub phy: &'a [u8],
    /// The frame, still with its FCS.
    pub data: &'a [u8],
}

impl RealtekUsb {
    pub fn new(link: UsbLink, tag: &'static str) -> RealtekUsb {
        RealtekUsb { link, tag, errors: Cell::new(0), failing: Cell::new(0) }
    }

    /// Register accesses that failed so far.
    pub fn errors(&self) -> u32 {
        self.errors.get()
    }

    /// Make a request, unless the device is dead.
    fn request<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Option<T> {
        if self.failing.get() >= DEAD {
            return None;
        }
        match f() {
            Ok(v) => {
                self.failing.set(0);
                Some(v)
            }
            Err(e) => {
                let n = self.errors.get();
                if n == 0 {
                    crate::klog!("{}: register access failed: {e}", self.tag);
                }
                self.errors.set(n.saturating_add(1));
                self.failing.set(self.failing.get() + 1);
                None
            }
        }
    }

    // ------------------------------------------------------------ registers
    /// Read `len` (1, 2 or 4) bytes; all ones if the request fails.
    fn rd(&self, a: u32, len: u16) -> u32 {
        match self.request(|| self.link.vendor_read(REQ, a as u16, 0, len)) {
            Some(b) => b.iter().take(len as usize).rev().fold(0, |v, &x| v << 8 | x as u32),
            None => u32::MAX,
        }
    }
    fn wr(&self, a: u32, data: &[u8]) {
        self.request(|| self.link.vendor_write(REQ, a as u16, 0, data));
    }
    pub fn r8(&self, a: u32) -> u8 {
        self.rd(a, 1) as u8
    }
    pub fn r16(&self, a: u32) -> u16 {
        self.rd(a, 2) as u16
    }
    pub fn r32(&self, a: u32) -> u32 {
        self.rd(a, 4)
    }
    pub fn w8(&self, a: u32, v: u8) {
        self.wr(a, &[v]);
    }
    pub fn w16(&self, a: u32, v: u16) {
        self.wr(a, &v.to_le_bytes());
    }
    pub fn w32(&self, a: u32, v: u32) {
        self.wr(a, &v.to_le_bytes());
    }
    pub fn set8(&self, a: u32, bits: u8) {
        self.w8(a, self.r8(a) | bits);
    }
    pub fn clr8(&self, a: u32, bits: u8) {
        self.w8(a, self.r8(a) & !bits);
    }
    pub fn set16(&self, a: u32, bits: u16) {
        self.w16(a, self.r16(a) | bits);
    }
    pub fn clr16(&self, a: u32, bits: u16) {
        self.w16(a, self.r16(a) & !bits);
    }
    pub fn set32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) | bits);
    }
    pub fn clr32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) & !bits);
    }
    /// Write `v` into the field `mask` of an 8-bit register.
    pub fn w8_mask(&self, a: u32, mask: u8, v: u8) {
        self.w8(a, (self.r8(a) & !mask) | ((v << mask.trailing_zeros()) & mask));
    }
    /// Write `v` into the field `mask` of a register.
    pub fn w32_mask(&self, a: u32, mask: u32, v: u32) {
        if mask == u32::MAX {
            return self.w32(a, v);
        }
        self.w32(a, (self.r32(a) & !mask) | ((v << mask.trailing_zeros()) & mask));
    }
    /// The field `mask` of a register.
    pub fn r32_mask(&self, a: u32, mask: u32) -> u32 {
        (self.r32(a) & mask) >> mask.trailing_zeros()
    }
    pub fn write_mac(&self, a: u32, mac: &[u8; 6]) {
        for (i, b) in mac.iter().enumerate() {
            self.w8(a + i as u32, *b);
        }
    }
    /// Read a register until `ok` accepts it, at most `n` times, `wait_us` apart.
    pub fn poll32(&self, a: u32, n: usize, wait_us: u64, ok: impl Fn(u32) -> bool) -> bool {
        (0..n).any(|i| {
            if i > 0 {
                busy_wait_us(wait_us);
            }
            ok(self.r32(a))
        })
    }

    // ------------------------------------------------------------ firmware window
    /// Write the 8051 firmware (without its header) into the chip, a 4 KiB page at a time.
    pub fn write_firmware(&self, body: &[u8]) {
        for (page, data) in body.chunks(0x1000).enumerate() {
            self.w32_mask(MCUFW_CTRL, 0x7_0000, page as u32);
            let mut off = 0;
            while off < data.len() {
                let n = match data.len() - off {
                    FW_BLOCK.. => FW_BLOCK,
                    8.. => 8,
                    _ => 1,
                };
                self.wr(FW_START as u32 + off as u32, &data[off..off + n]);
                off += n;
            }
        }
    }

    // ------------------------------------------------------------ efuse
    /// A byte of the efuse's raw contents.
    pub fn efuse_byte(&self, addr: u16) -> Result<u8, String> {
        let ctl = self.r32(EFUSE_CTRL) & !(0xFF | 0x3FF << 8 | 1 << 31);
        self.w32(EFUSE_CTRL, ctl | (addr as u32 & 0x3FF) << 8);
        for _ in 0..2000 {
            let v = self.r32(EFUSE_CTRL);
            if v & 1 << 31 != 0 {
                return Ok(v as u8);
            }
            busy_wait_us(10);
        }
        Err("efuse read timed out".into())
    }

    /// The efuse's contents as the map of `map_len` bytes drivers use. What the chip stores (in
    /// up to `size` bytes) is a log of blocks: a header with the block's number and which of its
    /// four words follow, then those words; later ones win. The header is one byte, or two where
    /// `extended` chips have blocks past the 15th. Bytes nobody programmed read 0xFF.
    pub fn efuse_map(&self, size: u16, map_len: usize, extended: bool) -> Result<Vec<u8>, String> {
        let mut map = vec![0xFFu8; map_len];
        let mut pos = 0;
        let mut next = || {
            pos += 1;
            if pos > size { Ok(0xFF) } else { self.efuse_byte(pos - 1) }
        };
        loop {
            let h1 = next()?;
            if h1 == 0xFF {
                return Ok(map);
            }
            let (block, skip) = if extended && h1 & 0x1F == 0x0F {
                let h2 = next()?;
                if h2 == 0xFF {
                    return Ok(map);
                }
                ((h2 as usize & 0xF0) >> 1 | h1 as usize >> 5, h2 & 0xF)
            } else {
                (h1 as usize >> 4, h1 & 0xF)
            };
            for word in (0..4).filter(|w| skip & 1 << w == 0) {
                let at = block * 8 + word * 2;
                let w = map.get_mut(at..at + 2).ok_or("the efuse's contents are corrupt")?;
                (w[0], w[1]) = (next()?, next()?);
            }
        }
    }

    // ------------------------------------------------------------ frames
    /// Send a frame behind its TX descriptor (8 or 10 words) on the `ep`th bulk OUT endpoint. The
    /// descriptor's checksum (the XOR of its first 16 half-words) goes into the low half of its
    /// word 7.
    pub fn send_frame(&self, ep: usize, desc: &[u32], frame: &[u8]) -> bool {
        let mut buf = Vec::with_capacity(desc.len() * 4 + frame.len());
        for w in desc {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        buf[28..30].fill(0);
        let sum = (0..16).fold(0u16, |s, i| s ^ u16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]));
        buf[28..30].copy_from_slice(&sum.to_le_bytes());
        buf.extend_from_slice(frame);
        self.link.send(ep, &buf)
    }

    /// Hand every frame of the finished bulk IN transfers to `f`; in a transfer, each starts at a
    /// multiple of `align` bytes. Damaged ones (bad FCS or ICV) are dropped here.
    pub fn receive(&self, align: usize, mut f: impl FnMut(RxFrame)) {
        for _ in 0..8 {
            let Some(buf) = self.link.recv() else { return };
            let mut pos = 0;
            while pos + RX_STATUS <= buf.len() {
                let d = &buf[pos..];
                let status: [u32; 6] = core::array::from_fn(|i| u32::from_le_bytes([d[i * 4], d[i * 4 + 1], d[i * 4 + 2], d[i * 4 + 3]]));
                let w0 = status[0];
                let len = (w0 & 0x3FFF) as usize;
                let info = ((w0 >> 16) & 0xF) as usize * 8;
                let shift = ((w0 >> 24) & 3) as usize;
                let start = RX_STATUS + info + shift;
                if len == 0 || start + len > d.len() {
                    break;
                }
                let damaged = w0 & (1 << 14 | 1 << 15) != 0;
                if !damaged {
                    let phy = if w0 & (1 << 26) != 0 { &d[RX_STATUS..RX_STATUS + info] } else { &[][..] };
                    f(RxFrame { status, phy, data: &d[start..start + len] });
                }
                pos += (start + len).next_multiple_of(align);
            }
        }
    }
}
