//! Realtek PCIe card readers (RTS5209, RTS5227, RTS5229, RTS522A, RTS5249, RTS525A, RTL8402,
//! RTL8411, RTL8411B): the SD slot in many HP, Dell and Lenovo laptops. The card protocol lives in
//! drivers/sd.rs; this is the controller.
//!
//! Written for GH.OS.T following OpenBSD's rtsx(4) driver, the reference for the chip set-up,
//! power and clock sequences and the command queue, used under its licence:
//!
//!   Copyright (c) 2006 Uwe Stuehler <uwe@openbsd.org>
//!   Copyright (c) 2012 Stefan Sperling <stsp@openbsd.org>
//!
//!   Permission to use, copy, modify, and distribute this software for any purpose with or
//!   without fee is hereby granted, provided that the above copyright notice and this permission
//!   notice appear in all copies.
//!
//!   THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS
//!   SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL
//!   THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY
//!   DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF
//!   CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE
//!   OR PERFORMANCE OF THIS SOFTWARE.
//!
//! How the chip works: its own registers (0xFxxx) sit behind a window register (HAIMR). An SD
//! command is a little program of register writes and checks placed in a DMA buffer: set the
//! command bytes, start the transfer, wait for it to end, read back the response registers. The
//! chip runs it and writes the values it read back into the same buffer. Data moves by DMA after
//! the command. Completion shows in the BIPR status register, which GH.OS.T polls.

use super::pci::Device;
use super::sd::{self, Data, Resp};
use super::{Driver, Kind, Manifest};
use crate::time::{busy_wait_us, uptime_ms};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

static MANIFEST: Manifest = Manifest {
    id: "rtsx",
    name: "Realtek card readers",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "Realtek PCIe SD card readers (RTS5209, RTS5227, RTS5229, RTS522A, RTS5249, RTS525A, RTL8402, RTL8411, RTL8411B), common in laptops.",
    essential: false,
};

/// (device ID, name)
const IDS: &[(u16, &str)] = &[
    (0x5209, "RTS5209"),
    (0x5227, "RTS5227"),
    (0x5229, "RTS5229"),
    (0x522A, "RTS522A"),
    (0x5249, "RTS5249"),
    (0x525A, "RTS525A"),
    (0x5286, "RTL8402"),
    (0x5287, "RTL8411B"),
    (0x5289, "RTL8411"),
];

const F_5209: u32 = 1;
const F_5229: u32 = 2;
const F_5229_TYPE_C: u32 = 4;
const F_525A: u32 = 8;

// host registers (memory BAR)
const HCBAR: usize = 0x00;
const HCBCTLR: usize = 0x04;
const HDBAR: usize = 0x08;
const HDBCTLR: usize = 0x0C;
const HAIMR: usize = 0x10;
const BIPR: usize = 0x14;
const BIER: usize = 0x18;
const START_CMD: u32 = 1 << 31;
const HW_AUTO_RSP: u32 = 1 << 30;
const STOP_CMD: u32 = 1 << 28;
const TRIG_DMA: u32 = 1 << 31;
const DMA_READ: u32 = 1 << 29;
const STOP_DMA: u32 = 1 << 28;
const HAIMR_BUSY: u32 = 0x8000_0000;
const HAIMR_WRITE: u32 = 0x4000_0000;
const TRANS_OK: u32 = 1 << 29;
const TRANS_FAIL: u32 = 1 << 28;
const SD_INT: u32 = 1 << 25;
const SD_WRITE_PROTECT: u32 = 1 << 19;
const SD_EXIST: u32 = 1 << 16;

// chip registers (through HAIMR)
const SD_CFG1: u16 = 0xFDA0;
const SD_CFG2: u16 = 0xFDA1;
const SD_BUS_STAT: u16 = 0xFDA5;
const SD_SAMPLE_POINT_CTL: u16 = 0xFDA7;
const SD_PUSH_POINT_CTL: u16 = 0xFDA8;
const SD_CMD0: u16 = 0xFDA9;
const SD_CMD5: u16 = 0xFDAE;
const SD_BYTE_CNT_L: u16 = 0xFDAF;
const SD_BYTE_CNT_H: u16 = 0xFDB0;
const SD_BLOCK_CNT_L: u16 = 0xFDB1;
const SD_BLOCK_CNT_H: u16 = 0xFDB2;
const SD_TRANSFER: u16 = 0xFDB3;
const CARD_PWR_CTL: u16 = 0xFD50;
const CARD_SHARE_MODE: u16 = 0xFD52;
const CARD_STOP: u16 = 0xFD54;
const CARD_OE: u16 = 0xFD55;
const CARD_GPIO_DIR: u16 = 0xFD57;
const CARD_GPIO: u16 = 0xFD58;
const CARD_DATA_SOURCE: u16 = 0xFD5B;
const CARD_SELECT: u16 = 0xFD5C;
const CARD_PULL_CTL1: u16 = 0xFD60;
const CARD_PULL_CTL2: u16 = 0xFD61;
const CARD_PULL_CTL3: u16 = 0xFD62;
const CARD_CLK_EN: u16 = 0xFD69;
const PPBUF_BASE2: u16 = 0xFA00;
const FPDCTL: u16 = 0xFC00;
const CLK_CTL: u16 = 0xFC02;
const CLK_DIV: u16 = 0xFC03;
const SSC_DIV_N_0: u16 = 0xFC0F;
const SSC_CTL1: u16 = 0xFC11;
const SSC_CTL2: u16 = 0xFC12;
const RCCTL: u16 = 0xFC14;
const OLT_LED_CTL: u16 = 0xFC1E;
const GPIO_CTL: u16 = 0xFC1F;
const CARD_CLK_SOURCE: u16 = 0xFC2E;
const IRQSTAT0: u16 = 0xFE21;
const DMATC0: u16 = 0xFE28;
const DMACTL: u16 = 0xFE2C;
const RBCTL: u16 = 0xFE34;
const PHY_RWCTL: u16 = 0xFE3C;
const PHY_DATA0: u16 = 0xFE3D;
const PHY_DATA1: u16 = 0xFE3E;
const PHY_ADDR: u16 = 0xFE3F;
const PETXCFG: u16 = 0xFE49;
const CHANGE_LINK_STATE: u16 = 0xFE5B;
const PERST_GLITCH_WIDTH: u16 = 0xFE5C;
const SD30_DRIVE_SEL: u16 = 0xFE5E;
const HOST_SLEEP_STATE: u16 = 0xFE60;
const NFTS_TX_CTRL: u16 = 0xFE72;
const PWR_GATE_CTRL: u16 = 0xFE75;
const LDO_PWR_SEL: u16 = 0xFE78;
const DUMMY_REG: u16 = 0xFE90;
const LDO_VCC_CFG1: u16 = 0xFF73;

// command queue opcodes
const READ_REG: u8 = 0;
const WRITE_REG: u8 = 1;
const CHECK_REG: u8 = 2;

const SD_TRANSFER_START: u8 = 0x80;
const SD_TRANSFER_END: u8 = 0x40;
const SD_STAT_IDLE: u8 = 0x20;
const CARD_CLK_EN_ALL: u8 = 0x1E;

const CMD_BUF: usize = 1024;
const DATA_BUF: usize = 65536;

struct Rtsx {
    base: usize,
    name: String,
    flags: u32,
    cmd: usize,
    data: usize,
}

impl Rtsx {
    fn rd4(&self, r: usize) -> u32 {
        unsafe { ((self.base + r) as *const u32).read_volatile() }
    }
    fn wr4(&self, r: usize, v: u32) {
        unsafe { ((self.base + r) as *mut u32).write_volatile(v) }
    }

    /// A chip register through the access window.
    fn read(&self, addr: u16) -> Result<u8, String> {
        self.wr4(HAIMR, HAIMR_BUSY | (addr as u32 & 0x3FFF) << 16);
        for _ in 0..1024 {
            let r = self.rd4(HAIMR);
            if r & HAIMR_BUSY == 0 {
                return Ok(r as u8);
            }
        }
        Err(format!("register {addr:#06x} didn't answer"))
    }
    fn write(&self, addr: u16, mask: u8, val: u8) -> Result<(), String> {
        self.wr4(HAIMR, HAIMR_BUSY | HAIMR_WRITE | (addr as u32 & 0x3FFF) << 16 | (mask as u32) << 8 | val as u32);
        for _ in 0..1024 {
            if self.rd4(HAIMR) & HAIMR_BUSY == 0 {
                return Ok(());
            }
        }
        Err(format!("register {addr:#06x} didn't take a write"))
    }
    fn set(&self, addr: u16, bits: u8) -> Result<(), String> {
        self.write(addr, bits, 0xFF)
    }
    fn clr(&self, addr: u16, bits: u8) -> Result<(), String> {
        self.write(addr, bits, 0)
    }
    fn put(&self, addr: u16, val: u8) -> Result<(), String> {
        self.write(addr, 0xFF, val)
    }

    fn write_phy(&self, addr: u8, val: u16) -> Result<(), String> {
        self.put(PHY_DATA0, val as u8)?;
        self.put(PHY_DATA1, (val >> 8) as u8)?;
        self.put(PHY_ADDR, addr)?;
        self.put(PHY_RWCTL, 0x81)?;
        for _ in 0..100_000 {
            if self.read(PHY_RWCTL)? & 0x80 == 0 {
                return Ok(());
            }
        }
        Err("PHY write timed out".into())
    }

    /// rtsx_init
    fn init(&mut self) -> Result<(), String> {
        if self.flags & F_5229 != 0 {
            match self.read(DUMMY_REG)? & 0x0F {
                0 | 1 | 3 => {}
                2 => self.flags |= F_5229_TYPE_C,
                v => return Err(format!("unknown chip revision {v}")),
            }
        }
        self.clr(NFTS_TX_CTRL, 0x02)?;
        let st = self.rd4(BIPR);
        self.wr4(BIPR, st);
        self.wr4(BIER, TRANS_OK | TRANS_FAIL | SD_INT);
        self.clr(FPDCTL, 0x01)?;
        busy_wait_us(200);
        self.write_phy(0x00, if self.flags & F_5209 != 0 { 0xB966 } else { 0xBA42 })?;
        self.set(CLK_DIV, 0x07)?;
        self.clr(HOST_SLEEP_STATE, 0x03)?;
        self.clr(CARD_CLK_EN, CARD_CLK_EN_ALL)?;
        self.clr(CHANGE_LINK_STATE, 0x02 | 0x08 | 0x04)?;
        self.put(SD30_DRIVE_SEL, 0x01)?;
        self.put(SSC_CTL1, 0x40 | 0x10)?;
        self.put(SSC_CTL2, 0x12)?;
        self.set(CHANGE_LINK_STATE, 0x10)?;
        self.set(IRQSTAT0, 0x20)?;
        self.put(PERST_GLITCH_WIDTH, 0x80)?;
        self.clr(RCCTL, 0x01)?;
        self.set(PETXCFG, 0x08)?;
        if self.flags & F_5209 != 0 {
            self.put(CARD_GPIO, 0x03)?;
            self.put(CARD_GPIO_DIR, 0x03)?;
        } else {
            self.set(GPIO_CTL, 0x02)?;
            self.clr(LDO_PWR_SEL, 0x03)?;
            self.set(LDO_PWR_SEL, 0x01)?;
            self.set(OLT_LED_CTL, 0x02)?;
        }
        Ok(())
    }

    fn soft_reset(&self) {
        self.wr4(HCBCTLR, STOP_CMD);
        let _ = self.write(CARD_STOP, 0x44, 0x44);
        self.wr4(HDBCTLR, STOP_DMA);
        let _ = self.write(DMACTL, 0x80, 0x80);
        let _ = self.write(RBCTL, 0x80, 0x80);
    }

    fn power_off(&self) -> Result<(), String> {
        self.clr(CARD_CLK_EN, CARD_CLK_EN_ALL)?;
        self.set(SD_BUS_STAT, 0x40)?;
        self.clr(CARD_OE, 0x02 | 0x04 | 0x08)?;
        let mut disable3 = 0xD5;
        if self.flags & F_5209 != 0 {
            self.set(PWR_GATE_CTRL, 0x06)?;
        } else {
            self.clr(PWR_GATE_CTRL, 0x02 | 0x04)?;
            if self.flags & F_5229_TYPE_C != 0 {
                disable3 = 0xE5;
            }
        }
        self.set(CARD_PWR_CTL, 0x03)?;
        self.clr(CARD_PWR_CTL, 0x10)?;
        self.put(CARD_PULL_CTL1, 0x55)?;
        self.put(CARD_PULL_CTL2, 0x55)?;
        self.put(CARD_PULL_CTL3, disable3)
    }

    fn power_on(&self) -> Result<(), String> {
        if self.flags & F_525A != 0 {
            self.write(LDO_VCC_CFG1, 0x07, 0x07)?;
        }
        self.put(CARD_SELECT, 0x02)?;
        self.put(CARD_SHARE_MODE, 0x04)?;
        self.set(CARD_CLK_EN, 0x04)?;
        self.put(CARD_PULL_CTL1, 0xAA)?;
        self.put(CARD_PULL_CTL2, 0xAA)?;
        self.put(CARD_PULL_CTL3, if self.flags & F_5229_TYPE_C != 0 { 0xD9 } else { 0xE9 })?;
        self.set(CARD_PWR_CTL, 0x01)?;
        if self.flags & F_5209 != 0 { self.set(PWR_GATE_CTRL, 0x04)? } else { self.set(PWR_GATE_CTRL, 0x02)? }
        busy_wait_us(200);
        self.clr(CARD_PWR_CTL, 0x03)?;
        if self.flags & F_5209 != 0 { self.clr(PWR_GATE_CTRL, 0x06)? } else { self.set(PWR_GATE_CTRL, 0x04)? }
        self.put(CARD_OE, 0x04)
    }

    fn switch_clock(&self, n: u8, div: u8, mcu: u8) -> Result<(), String> {
        self.clr(SD_CFG1, 0x0C)?;
        self.set(CLK_CTL, 0x01)?;
        self.put(CARD_CLK_SOURCE, 0x04 | 0x20)?;
        self.clr(SD_SAMPLE_POINT_CTL, 0x08)?;
        self.put(SD_PUSH_POINT_CTL, 0x00)?;
        self.put(CLK_DIV, div << 4 | mcu)?;
        self.clr(SSC_CTL1, 0x80)?;
        self.clr(SSC_CTL2, 0x07)?;
        self.put(SSC_DIV_N_0, n)?;
        self.set(SSC_CTL1, 0x80)?;
        busy_wait_us(100);
        self.clr(CLK_CTL, 0x01)
    }

    /// Run a command queue and wait for the chip to finish it (and its DMA, if `dma` is given).
    fn run(&self, cmds: &[u32], dma: Option<u32>, secs: u64) -> Result<(), String> {
        unsafe {
            core::ptr::write_bytes(self.cmd as *mut u8, 0, CMD_BUF);
            for (i, c) in cmds.iter().enumerate() {
                ((self.cmd + i * 4) as *mut u32).write_volatile(*c);
            }
        }
        fence(Ordering::SeqCst);
        let st = self.rd4(BIPR) & (TRANS_OK | TRANS_FAIL);
        if st != 0 {
            self.wr4(BIPR, st);
        }
        self.wr4(HCBAR, self.cmd as u32);
        self.wr4(HCBCTLR, (cmds.len() as u32 * 4) & 0x00FF_FFFF | START_CMD | HW_AUTO_RSP);
        if let Some(ctl) = dma {
            self.wr4(HDBAR, self.data as u32);
            self.wr4(HDBCTLR, ctl);
        }
        let end = uptime_ms() + secs * 1000;
        loop {
            let st = self.rd4(BIPR);
            if st == 0xFFFF_FFFF {
                return Err("the card reader went away".into());
            }
            if st & (TRANS_OK | TRANS_FAIL) != 0 {
                self.wr4(BIPR, st & (TRANS_OK | TRANS_FAIL));
                if st & TRANS_FAIL != 0 {
                    self.soft_reset();
                    return Err("the card didn't answer".into());
                }
                fence(Ordering::SeqCst);
                return Ok(());
            }
            if uptime_ms() > end {
                self.soft_reset();
                return Err("timed out".into());
            }
            busy_wait_us(5);
        }
    }

    fn reply(&self, i: usize) -> u8 {
        unsafe { ((self.cmd + i) as *const u8).read_volatile() }
    }
}

fn op(cmd: u8, reg: u16, mask: u8, data: u8) -> u32 {
    (cmd as u32 & 3) << 30 | (reg as u32 & 0x3FFF) << 16 | (mask as u32) << 8 | data as u32
}

impl sd::Host for Rtsx {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn card_present(&mut self) -> bool {
        let st = self.rd4(BIPR);
        if st == 0xFFFF_FFFF {
            return false;
        }
        if st & SD_INT != 0 {
            self.wr4(BIPR, SD_INT);
        }
        st & SD_EXIST != 0
    }
    fn write_protected(&mut self) -> bool {
        self.rd4(BIPR) & SD_WRITE_PROTECT != 0
    }
    fn power(&mut self, on: bool) -> Result<(), String> {
        self.power_off()?;
        busy_wait_us(200);
        if !on {
            self.soft_reset();
            return self.init();
        }
        self.power_on()?;
        self.set_width(1);
        self.set_clock(400_000);
        busy_wait_us(2000);
        Ok(())
    }
    fn set_clock(&mut self, hz: u32) {
        let r = if hz == 0 {
            self.clr(CARD_CLK_EN, CARD_CLK_EN_ALL).and_then(|_| self.set(SD_BUS_STAT, 0x40))
        } else if hz >= 25_000_000 {
            // 25 MHz (SD default speed, also used for 26 MHz MMC)
            self.clr(SD_CFG1, 0xC0).and_then(|_| self.switch_clock(100, 0x03, 7))
        } else {
            self.set(SD_CFG1, 0x80).and_then(|_| self.switch_clock(80, 0x04, 7))
        };
        if let Err(e) = r {
            crate::klog!("rtsx: clock: {e}");
        }
    }
    fn set_width(&mut self, bits: u8) {
        let _ = self.write(SD_CFG1, 0x03, if bits == 4 { 0x01 } else { 0x00 });
    }
    fn max_blocks(&self) -> u32 {
        (DATA_BUF / 512) as u32
    }
    fn command(&mut self, cmd: u8, arg: u32, resp: Resp, data: Option<Data>) -> Result<[u32; 4], String> {
        let rsp: u8 = match resp {
            Resp::None => 0x04,
            Resp::Short => 0x01,
            Resp::Busy => 0x09,
            Resp::Long => 0x02,
            Resp::Ocr => 0x05,
        };
        let mut q: Vec<u32> = Vec::with_capacity(32);
        q.push(op(WRITE_REG, SD_CMD0, 0xFF, 0x40 | cmd));
        for (i, b) in arg.to_be_bytes().iter().enumerate() {
            q.push(op(WRITE_REG, SD_CMD0 + 1 + i as u16, 0xFF, *b));
        }
        q.push(op(WRITE_REG, SD_CFG2, 0xFF, rsp));
        q.push(op(WRITE_REG, CARD_DATA_SOURCE, 0x01, 0x01)); // ping-pong buffer
        q.push(op(WRITE_REG, SD_TRANSFER, 0xFF, 0x08 | SD_TRANSFER_START)); // command + response
        q.push(op(CHECK_REG, SD_TRANSFER, SD_TRANSFER_END | SD_STAT_IDLE, SD_TRANSFER_END | SD_STAT_IDLE));
        match resp {
            Resp::Long => {
                for r in (PPBUF_BASE2 + 1..=PPBUF_BASE2 + 15).rev() {
                    q.push(op(READ_REG, r, 0, 0));
                }
                q.push(op(READ_REG, SD_CMD5, 0, 0));
            }
            Resp::None => {}
            _ => {
                for r in SD_CMD0..=SD_CMD0 + 4 {
                    q.push(op(READ_REG, r, 0, 0));
                }
            }
        }
        self.run(&q, None, 1).map_err(|e| format!("CMD{cmd}: {e}"))?;
        // the reply bytes follow the check's result byte
        let out = match resp {
            Resp::Long => {
                let w = |k: usize| u32::from_le_bytes([self.reply(1 + k * 4), self.reply(2 + k * 4), self.reply(3 + k * 4), self.reply(4 + k * 4)]);
                let r = [w(0), w(1), w(2), w(3)];
                [r[0] << 8, r[1] << 8 | r[0] >> 24, r[2] << 8 | r[1] >> 24, r[3] << 8 | r[2] >> 24]
            }
            Resp::None => [0; 4],
            _ => [u32::from_be_bytes([self.reply(2), self.reply(3), self.reply(4), self.reply(5)]), 0, 0, 0],
        };
        if let Some(d) = data {
            let len = d.buf.len();
            if len == 0 || len > DATA_BUF || len % 512 != 0 {
                return Err("bad transfer size".into());
            }
            let blocks = (len / 512) as u16;
            let (cfg2, tmode, dir) = if d.write { (0x20 | 0x80 | 0x04, 0x01, 0x00) } else { (0x20, 0x05, 0x02) };
            let mut q: Vec<u32> = Vec::with_capacity(16);
            q.push(op(WRITE_REG, SD_CFG2, 0xFF, cfg2));
            q.push(op(WRITE_REG, SD_BYTE_CNT_L, 0xFF, 0x00));
            q.push(op(WRITE_REG, SD_BYTE_CNT_H, 0xFF, 0x02));
            q.push(op(WRITE_REG, SD_BLOCK_CNT_L, 0xFF, blocks as u8));
            q.push(op(WRITE_REG, SD_BLOCK_CNT_H, 0xFF, (blocks >> 8) as u8));
            q.push(op(WRITE_REG, CARD_DATA_SOURCE, 0x01, 0x00)); // ring buffer
            q.push(op(WRITE_REG, IRQSTAT0, 0x80, 0x80));
            for (i, b) in (len as u32).to_le_bytes().iter().enumerate() {
                q.push(op(WRITE_REG, DMATC0 + i as u16, 0xFF, *b));
            }
            q.push(op(WRITE_REG, DMACTL, 0x03 | 0x30, dir | 0x01 | 0x20));
            q.push(op(WRITE_REG, SD_TRANSFER, 0xFF, tmode | SD_TRANSFER_START));
            q.push(op(CHECK_REG, SD_TRANSFER, SD_TRANSFER_END, SD_TRANSFER_END));
            if d.write {
                unsafe { core::ptr::copy_nonoverlapping(d.buf.as_ptr(), self.data as *mut u8, len) };
            }
            let ctl = TRIG_DMA | if d.write { 0 } else { DMA_READ } | (len as u32 & 0x00FF_FFFF);
            self.run(&q, Some(ctl), 10).map_err(|e| format!("CMD{cmd} data: {e}"))?;
            if !d.write {
                unsafe { core::ptr::copy_nonoverlapping(self.data as *const u8, d.buf.as_mut_ptr(), len) };
            }
            if blocks > 1 {
                // the chip doesn't stop multi-block transfers itself
                self.command(12, 0, Resp::Busy, None)?;
            }
        }
        Ok(out)
    }
}

#[derive(Default)]
pub struct RtsxDriver {
    devices: Vec<Device>,
    slots: Vec<usize>,
    last_check: u64,
}

impl Driver for RtsxDriver {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devices = super::pci::find(|d| d.vendor == 0x10EC && IDS.iter().any(|i| i.0 == d.device));
        !self.devices.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x10EC && IDS.iter().any(|i| i.0 == d.device)
    }
    fn start(&mut self) -> Result<(), String> {
        for d in self.devices.clone() {
            let model = IDS.iter().find(|i| i.0 == d.device).map(|i| i.1).unwrap_or("card reader");
            if d.read(0x1C) & 0x10 != 0 {
                crate::klog!("rtsx: Realtek {model} at {}: no ASIC", d.location());
                continue;
            }
            let flags = match d.device {
                0x5209 => F_5209,
                0x5229 | 0x5249 => F_5229,
                0x525A => F_525A,
                _ => 0,
            };
            let Some(bar) = d.bar(if flags & F_525A != 0 { 1 } else { 0 }) else {
                crate::klog!("rtsx: Realtek {model} at {}: no register BAR", d.location());
                continue;
            };
            d.enable_dma();
            d.write(0x04, d.read(0x04) | 1 << 10); // polled: keep its interrupt line quiet
            let (Some(cmd), Some(data)) = (crate::dma::alloc(CMD_BUF, 4096), crate::dma::alloc(DATA_BUF, 4096)) else {
                return Err("out of DMA memory".into());
            };
            let mut h = Rtsx { base: bar as usize, name: format!("Realtek {model} card reader at {}", d.location()), flags, cmd: cmd as usize, data: data as usize };
            if let Err(e) = h.init() {
                crate::klog!("rtsx: {}: {e}", h.name);
                continue;
            }
            crate::klog!("rtsx: {} ready", h.name);
            let i = sd::add_slot(MANIFEST.id, Box::new(h));
            self.slots.push(i);
            sd::check(i);
        }
        if self.slots.is_empty() {
            return Err("no card reader started".into());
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
