//! What MediaTek's USB Wi-Fi chips have in common with each other and with the Ralink chips they
//! descend from, for the drivers of the MT7601U, MT7612U and the RT2800 family (the MT7921AU's uses only a little of
//! it):
//! * registers are read and written with vendor control requests, the address in wIndex;
//! * the factory calibration sits in an efuse that is read 16 bytes at a time;
//! * a frame goes out as one bulk transfer: a word with its length and flags, the "TXWI" that says
//!   how to send it, the frame, and a word of zeros;
//! * received frames arrive several per transfer, each behind a length word and an "RXWI", with a
//!   status word after it;
//! * MediaTek's chips take commands for their microcontroller on the first bulk OUT endpoint and
//!   answer them on the second bulk IN one; their firmware is written into it by DMA.
//!
//! Written for GH.OS.T following OpenBSD's run(4) and mtw(4) drivers (ISC licence: Copyright (c)
//! 2008-2010 Damien Bergamini, 2013-2014 Kevin Lo, 2021 James Hastings) and the BSD-licensed parts
//! of Linux's mt76 driver (BSD-3-Clause-Clear: Copyright (C) 2016 Felix Fietkau, 2018 Lorenzo
//! Bianconi). The licences' texts are in THIRD-PARTY.md.

use super::xhci::UsbLink;
use crate::time::{busy_wait_us, uptime_ms};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

// vendor requests
const REQ_MODE: u8 = 0x01;
const REQ_WRITE_2: u8 = 0x02;
const REQ_WRITE: u8 = 0x06;
const REQ_READ: u8 = 0x07;
const REQ_EEPROM: u8 = 0x09;
const REQ_WRITE_DMA: u8 = 0x42;
const REQ_WRITE_CFG: u8 = 0x46;
const REQ_READ_CFG: u8 = 0x47;

/// After this many failed requests in a row the device counts as dead, and isn't asked any more
/// (each request it doesn't answer takes seconds).
const DEAD: u32 = 5;

// flags of the word in front of a frame or command
pub const INFO_80211: u32 = 1 << 19;
/// The TXWI is complete: the chip doesn't fill in anything (such as an encryption counter).
pub const INFO_WIV: u32 = 1 << 24;
/// Send by the rules of 802.11e's channel access.
pub const INFO_EDCA: u32 = 2 << 25;
const INFO_MCU: u32 = 2 << 27;
const INFO_COMMAND: u32 = 1 << 30;

const BBP_CSR: u32 = 0x101C;
const BBP_KICK: u32 = 1 << 17;
const BBP_READ: u32 = 1 << 16;

/// Where firmware goes (in the "CFG" registers), and the counter of its pieces.
const DMA_ADDR: u16 = 0x0230;
const DMA_LEN: u16 = 0x0234;
const FW_INDEX: u32 = 0x09A8;

const EFUSE_KICK: u32 = 1 << 30;

/// A dongle's registers and bulk endpoints.
pub struct MediatekUsb {
    pub link: UsbLink,
    tag: &'static str,
    /// An MT76x2: registers are written with one request each, not two of 16 bits, and a bulk
    /// transfer that is a whole number of packets isn't ended with an empty one.
    whole: bool,
    /// Register accesses that failed (only the first is logged), and how many of the last ones.
    errors: Cell<u32>,
    failing: Cell<u32>,
    /// Number of the last command that was to be answered.
    seq: Cell<u32>,
    /// The microcontroller answers commands (assumed until it doesn't).
    answers: Cell<bool>,
}

fn le32(d: &[u8]) -> u32 {
    u32::from_le_bytes([d[0], d[1], d[2], d[3]])
}

impl MediatekUsb {
    pub fn new(link: UsbLink, tag: &'static str, whole: bool) -> MediatekUsb {
        MediatekUsb { link, tag, whole, errors: Cell::new(0), failing: Cell::new(0), seq: Cell::new(0), answers: Cell::new(true) }
    }

    /// Register accesses that failed so far.
    pub fn errors(&self) -> u32 {
        self.errors.get()
    }

    /// The dongle stopped answering.
    pub fn dead(&self) -> bool {
        self.failing.get() >= DEAD
    }

    /// Make a request, up to three times if it fails.
    pub fn request<T>(&self, f: impl Fn() -> Result<T, String>) -> Option<T> {
        if self.dead() {
            return None;
        }
        let mut last = String::new();
        for i in 0..3 {
            if i > 0 {
                busy_wait_us(5000);
            }
            match f() {
                Ok(v) => {
                    self.failing.set(0);
                    return Some(v);
                }
                Err(e) => last = e,
            }
            self.failing.set(self.failing.get() + 1);
        }
        let n = self.errors.get();
        if n == 0 {
            crate::klog!("{}: register access failed: {last}", self.tag);
        }
        self.errors.set(n.saturating_add(1));
        None
    }

    // ------------------------------------------------------------ registers
    fn read(&self, req: u8, a: u32) -> u32 {
        self.request(|| self.link.vendor_read(req, (a >> 16) as u16, a as u16, 4)).map_or(u32::MAX, |b| le32(&b))
    }
    /// A register; all ones if it can't be read.
    pub fn r32(&self, a: u32) -> u32 {
        self.read(REQ_READ, a)
    }
    pub fn w32(&self, a: u32, v: u32) {
        if self.whole {
            self.write_block(a, &v.to_le_bytes());
        } else {
            self.request(|| self.link.vendor_write(REQ_WRITE_2, v as u16, a as u16, &[]));
            self.request(|| self.link.vendor_write(REQ_WRITE_2, (v >> 16) as u16, a as u16 + 2, &[]));
        }
    }
    /// Write consecutive registers with one request.
    pub fn write_block(&self, a: u32, data: &[u8]) {
        self.request(|| self.link.vendor_write(REQ_WRITE, (a >> 16) as u16, a as u16, data));
    }
    /// One of the "CFG" registers, a small address space of its own.
    pub fn cfg_read(&self, a: u16) -> u32 {
        self.read(REQ_READ_CFG, a as u32)
    }
    pub fn cfg_write(&self, a: u16, v: u32) {
        self.request(|| self.link.vendor_write(REQ_WRITE_CFG, 0, a, &v.to_le_bytes()));
    }
    /// The request that resets the chip, starts its firmware, and the like.
    pub fn mode(&self, value: u16, data: &[u8]) -> bool {
        self.request(|| self.link.vendor_write(REQ_MODE, value, 0, data)).is_some()
    }
    /// The same as a class request, for the Bluetooth half of an MT76x2 (which the patch for the
    /// chip's ROM belongs to).
    pub fn class_mode(&self, value: u16, data: &[u8]) -> bool {
        self.request(|| self.link.class_write(REQ_MODE, value, 0, data)).is_some()
    }
    pub fn cfg_set(&self, a: u16, bits: u32) {
        self.cfg_write(a, self.cfg_read(a) | bits);
    }
    pub fn cfg_clr(&self, a: u16, bits: u32) {
        self.cfg_write(a, self.cfg_read(a) & !bits);
    }
    pub fn set32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) | bits);
    }
    pub fn clr32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) & !bits);
    }
    /// Replace the bits of `mask` by those of `v`.
    pub fn rmw(&self, a: u32, mask: u32, v: u32) {
        self.w32(a, self.r32(a) & !mask | v);
    }
    /// Write the same value to `n` consecutive registers.
    pub fn fill(&self, a: u32, v: u32, n: u32) {
        for i in 0..n {
            self.w32(a + 4 * i, v);
        }
    }
    /// A MAC address in two registers; `high` goes into the upper half of the second.
    pub fn write_mac(&self, a: u32, mac: &[u8; 6], high: u32) {
        self.w32(a, le32(mac));
        self.w32(a + 4, mac[4] as u32 | (mac[5] as u32) << 8 | high << 16);
    }
    /// Read a register until `ok` accepts it, at most `n` times, `wait_us` apart.
    pub fn poll32(&self, a: u32, n: usize, wait_us: u64, ok: impl Fn(u32) -> bool) -> bool {
        (0..n).any(|i| {
            if i > 0 {
                busy_wait_us(wait_us);
            }
            !self.dead() && ok(self.r32(a))
        })
    }

    // ------------------------------------------------------------ baseband (not on the MT76x2)
    pub fn bbp_read(&self, reg: u8) -> u8 {
        self.poll32(BBP_CSR, 10, 10, |v| v & BBP_KICK == 0);
        self.w32(BBP_CSR, BBP_READ | BBP_KICK | (reg as u32) << 8);
        let value = Cell::new(0);
        self.poll32(BBP_CSR, 10, 10, |v| {
            value.set(v as u8);
            v & BBP_KICK == 0
        });
        value.get()
    }
    pub fn bbp_write(&self, reg: u8, v: u8) {
        self.poll32(BBP_CSR, 10, 10, |v| v & BBP_KICK == 0);
        self.w32(BBP_CSR, BBP_KICK | (reg as u32) << 8 | v as u32);
    }
    pub fn bbp_table(&self, table: &[(u8, u8)]) {
        for &(reg, v) in table {
            self.bbp_write(reg, v);
        }
    }

    // ------------------------------------------------------------ efuse
    /// The 16 bytes at `addr` of the efuse, through its control register `ctrl` and its four data
    /// registers (the one with the lowest addresses first). What nobody programmed reads 0xFF.
    pub fn efuse_block(&self, ctrl: u32, data: [u32; 4], addr: u16) -> Result<[u8; 16], String> {
        let v = self.r32(ctrl) & !(0x3FF << 16 | 0xC0);
        self.w32(ctrl, v | (addr as u32 & 0x3F0) << 16 | EFUSE_KICK);
        let value = Cell::new(0);
        let done = self.poll32(ctrl, 1000, 20, |v| {
            value.set(v);
            v & EFUSE_KICK == 0
        });
        if !done {
            return Err("efuse read timed out".into());
        }
        let mut b = [0xFF; 16];
        if value.get() & 0x3F != 0x3F {
            for (part, a) in b.chunks_exact_mut(4).zip(data) {
                part.copy_from_slice(&self.r32(a).to_le_bytes());
            }
        }
        Ok(b)
    }
    /// Four bytes of an MT76x2's efuse, which the chip reads by itself.
    pub fn eeprom32(&self, addr: u16) -> [u8; 4] {
        self.read(REQ_EEPROM, addr as u32).to_le_bytes()
    }
    /// Two bytes of the EEPROM chip that earlier dongles have instead.
    pub fn eeprom_word(&self, addr: u16) -> [u8; 2] {
        self.request(|| self.link.vendor_read(REQ_EEPROM, 0, addr, 2)).map_or([0xFF; 2], |b| [b[0], b[1]])
    }

    // ------------------------------------------------------------ microcontroller
    /// Give the microcontroller a command. With `wait`, returns when it says it is done.
    pub fn command(&self, cmd: u8, words: &[u32], wait: bool) -> Result<(), String> {
        let answer = wait && self.answers.get();
        let seq = if answer { self.seq.get() % 15 + 1 } else { 0 };
        let mut b = Vec::with_capacity(words.len() * 4 + 8);
        b.extend_from_slice(&(words.len() as u32 * 4 | seq << 16 | (cmd as u32 & 0x7F) << 20 | INFO_MCU | INFO_COMMAND).to_le_bytes());
        for w in words {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b.extend_from_slice(&[0; 4]);
        if answer {
            self.seq.set(seq);
            while self.link.recv_on(1).is_some() {} // late answers to earlier commands
        }
        if !self.link.send_with(0, &b, !self.whole) {
            return Err(alloc::format!("command {cmd} wasn't accepted"));
        }
        if !answer {
            if wait {
                busy_wait_us(100_000);
            }
            return Ok(());
        }
        let end = uptime_ms() + 1500;
        while uptime_ms() < end {
            match self.link.recv_on(1) {
                Some(r) if r.len() >= 4 && le32(&r) >> 16 & 0xFF == seq => return Ok(()), // "done", our number
                Some(_) => {}
                None => busy_wait_us(100),
            }
        }
        crate::klog!("{}: the microcontroller didn't answer command {cmd} (from now on just waiting a moment)", self.tag);
        self.answers.set(false);
        Ok(())
    }

    fn dma_write(&self, a: u16, v: u32) {
        if self.whole {
            self.request(|| self.link.vendor_write(REQ_WRITE_DMA, v as u16, a, &[]));
            self.request(|| self.link.vendor_write(REQ_WRITE_DMA, (v >> 16) as u16, a + 2, &[]));
        } else {
            self.cfg_write(a, v);
        }
    }

    /// Write firmware into the microcontroller's memory at `addr`, `piece` bytes at a time.
    pub fn write_firmware(&self, addr: u32, data: &[u8], piece: usize) -> Result<(), String> {
        for (i, part) in data.chunks(piece).enumerate() {
            let len = part.len().next_multiple_of(4);
            let mut b = Vec::with_capacity(len + 8);
            b.extend_from_slice(&(part.len() as u32 | INFO_MCU | if self.whole { INFO_COMMAND } else { 0 }).to_le_bytes());
            b.extend_from_slice(part);
            b.resize(len + 8, 0);
            self.dma_write(DMA_ADDR, addr + (i * piece) as u32);
            self.dma_write(DMA_LEN, (len as u32) << 16);
            if !self.link.send_with(0, &b, !self.whole) {
                return Err(alloc::format!("firmware piece {i} wasn't accepted"));
            }
            self.w32(FW_INDEX, self.r32(FW_INDEX).wrapping_add(1));
            busy_wait_us(5000);
        }
        Ok(())
    }

    // ------------------------------------------------------------ frames
    /// Send a frame behind its TXWI on the `ep`th bulk OUT endpoint, with the flags `info`. The
    /// chip wants the frame's body at a multiple of 4 bytes. `ack_us`: how long the answer to it
    /// takes, for the frame's duration field (which these chips leave to the driver).
    pub fn send_frame(&self, ep: usize, info: u32, txwi: &[u8], frame: &[u8], ack_us: u16) -> bool {
        let header = header_len(frame).min(frame.len());
        let pad = header % 4 != 0;
        let len = (txwi.len() + frame.len() + if pad { 2 } else { 0 }).next_multiple_of(4);
        let mut b = Vec::with_capacity(len + 8);
        b.extend_from_slice(&(len as u32 | info).to_le_bytes());
        b.extend_from_slice(txwi);
        let at = b.len();
        b.extend_from_slice(&frame[..header]);
        if frame[4] & 1 == 0 {
            b[at + 2..at + 4].copy_from_slice(&ack_us.to_le_bytes());
        }
        if pad {
            b.extend_from_slice(&[0; 2]);
        }
        b.extend_from_slice(&frame[header..]);
        b.resize(len + 8, 0);
        self.link.send_with(ep, &b, !self.whole)
    }

    /// Hand what was received to `f`: each frame with its RXWI in front, and the status word that
    /// came after it.
    pub fn receive(&self, mut f: impl FnMut(&[u8], u32)) {
        for _ in 0..8 {
            let Some(buf) = self.link.recv() else { return };
            let mut d = &buf[..];
            while d.len() > 8 {
                let len = (le32(d) & 0x3FFF) as usize;
                if len == 0 || len % 4 != 0 || len + 8 > d.len() {
                    break;
                }
                f(&d[4..4 + len], le32(&d[4 + len..]));
                d = &d[len + 8..];
            }
        }
    }
}

/// Length of a frame's MAC header.
pub fn header_len(f: &[u8]) -> usize {
    if f.len() < 24 {
        return f.len();
    }
    let extra = f[1] & 0x80 != 0; // HT control field
    match (f[0] >> 2 & 3, f[0] & 0x80 != 0) {
        (2, qos) => 24 + if f[1] & 3 == 3 { 6 } else { 0 } + if qos { 2 } else { 0 } + if qos && extra { 4 } else { 0 },
        _ => 24,
    }
}

/// The frame of `len` bytes at the start of `d`. `padded`: the chip put two bytes between its
/// header and its body, so that the body starts at a multiple of 4 bytes.
pub fn take_frame(d: &[u8], len: usize, padded: bool) -> Option<Vec<u8>> {
    if len < 10 {
        return None;
    }
    if !padded {
        return Some(d.get(..len)?.to_vec());
    }
    let header = header_len(d.get(..len + 2)?);
    let mut v = d.get(..header)?.to_vec();
    v.extend_from_slice(d.get(header + 2..len + 2)?);
    Some(v)
}

/// A usable station address: the efuse's, or a random one if it holds none.
pub fn check_mac(mac: &mut [u8; 6], tag: &str) {
    if mac.iter().all(|&b| b == 0xFF) || mac.iter().all(|&b| b == 0) || mac[0] & 1 != 0 {
        crate::net::rng::fill(mac);
        mac[0] = mac[0] & 0xFE | 0x02;
        crate::klog!("{tag}: efuse has no MAC address, using a random one");
    }
}
