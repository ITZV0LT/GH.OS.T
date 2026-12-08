//! SD and MMC memory cards: SD, SDHC and SDXC cards in card readers, and eMMC chips soldered to
//! the board. Written from the SD Physical Layer Simplified Specification 9.00 and JEDEC eMMC 5.1.
//!
//! This is the card side only: identifying the card, reading its size, switching to a 4-bit bus
//! and moving blocks. The controllers that carry the commands (SDHCI, Realtek card readers)
//! implement `Host`, and `Slot` ties a controller to the storage layer: it notices cards going in
//! and out and registers each one as a disk.

use crate::storage::{self, BlockDevice, Bus, DiskInfo};
use crate::time::{busy_wait_us, uptime_ms};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Response a command expects.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resp {
    None,
    /// 48-bit with CRC and index (R1, R6, R7).
    Short,
    /// R1 plus busy signalling on DAT0 afterwards.
    Busy,
    /// 136-bit (CID, CSD).
    Long,
    /// 48-bit without CRC or index (R3: the OCR).
    Ocr,
}

/// Blocks a command moves (always 512 bytes each).
pub struct Data<'a> {
    pub buf: &'a mut [u8],
    pub write: bool,
}

/// A card controller.
pub trait Host: Send {
    fn name(&self) -> String;
    fn card_present(&mut self) -> bool;
    fn write_protected(&mut self) -> bool;
    /// Power the card up (3.3 V, 400 kHz clock, 1-bit bus) or off.
    fn power(&mut self, on: bool) -> Result<(), String>;
    fn set_clock(&mut self, hz: u32);
    fn set_width(&mut self, bits: u8);
    /// Most blocks one command can move.
    fn max_blocks(&self) -> u32;
    /// Send a command; with `data`, move its blocks (the host ends multi-block transfers with
    /// CMD12). Long responses come back with r[3] holding bits 127..96 and r[0] bits 31..0,
    /// numbered as in the specification; short ones in r[0].
    fn command(&mut self, cmd: u8, arg: u32, resp: Resp, data: Option<Data>) -> Result<[u32; 4], String>;
}

/// Bits `hi..=lo` of a 128-bit response.
fn bits(r: &[u32; 4], hi: u32, lo: u32) -> u64 {
    let mut v = 0u64;
    for b in (lo..=hi).rev() {
        v = v << 1 | ((r[(b / 32) as usize] >> (b % 32)) & 1) as u64;
    }
    v
}

#[derive(Clone, Debug)]
pub struct Card {
    pub mmc: bool,
    /// Block addressing (SDHC, SDXC, eMMC over 2 GB); byte addressing otherwise.
    pub block_addr: bool,
    pub rca: u16,
    pub blocks: u64,
    pub name: String,
}

fn sleep_ms(ms: u64) {
    busy_wait_us(ms * 1000);
}

/// Identify and set up the card in the slot.
pub fn init(h: &mut dyn Host) -> Result<Card, String> {
    h.power(true)?;
    h.command(0, 0, Resp::None, None)?;
    sleep_ms(2);
    // SD 2.0 cards echo the check pattern; older SD cards and MMC don't answer
    let v2 = matches!(h.command(8, 0x1AA, Resp::Short, None), Ok(r) if r[0] & 0xFFF == 0x1AA);
    let mut sd = false;
    let mut ocr = 0;
    let end = uptime_ms() + 1500;
    while uptime_ms() < end {
        if h.command(55, 0, Resp::Short, None).is_err() {
            break;
        }
        let Ok(r) = h.command(41, if v2 { 0x40FF_8000 } else { 0x00FF_8000 }, Resp::Ocr, None) else { break };
        sd = true;
        if r[0] & 0x8000_0000 != 0 {
            ocr = r[0];
            break;
        }
        sleep_ms(10);
    }
    if sd && ocr == 0 {
        return Err("the card didn't finish powering up".into());
    }
    if !sd {
        // MMC / eMMC
        h.command(0, 0, Resp::None, None)?;
        sleep_ms(2);
        let end = uptime_ms() + 1500;
        while uptime_ms() < end {
            let r = h.command(1, 0x40FF_8080, Resp::Ocr, None).map_err(|_| String::from("no card answered"))?;
            if r[0] & 0x8000_0000 != 0 {
                ocr = r[0];
                break;
            }
            sleep_ms(10);
        }
        if ocr == 0 {
            return Err("the MMC card didn't finish powering up".into());
        }
    }
    let block_addr = ocr & 0x4000_0000 != 0;
    let cid = h.command(2, 0, Resp::Long, None)?;
    let rca = if sd {
        (h.command(3, 0, Resp::Short, None)?[0] >> 16) as u16
    } else {
        h.command(3, 1 << 16, Resp::Short, None)?;
        1
    };
    let csd = h.command(9, (rca as u32) << 16, Resp::Long, None)?;
    h.command(7, (rca as u32) << 16, Resp::Busy, None)?;
    // capacity
    let v1 = |csd: &[u32; 4]| {
        let c_size = bits(csd, 73, 62);
        let mult = bits(csd, 49, 47);
        let bl_len = bits(csd, 83, 80);
        ((c_size + 1) << (mult + 2) << bl_len) / 512
    };
    let mut blocks = if sd {
        match bits(&csd, 127, 126) {
            0 => v1(&csd),
            1 => (bits(&csd, 69, 48) + 1) * 1024,
            _ => (bits(&csd, 75, 48) + 1) * 1024,
        }
    } else {
        v1(&csd)
    };
    if !block_addr {
        h.command(16, 512, Resp::Short, None)?;
    }
    if !sd && block_addr {
        // eMMC over 2 GB: the size is SEC_COUNT in the extended CSD
        let mut ext = alloc::vec![0u8; 512];
        h.command(8, 0, Resp::Short, Some(Data { buf: &mut ext, write: false }))?;
        let sec = u32::from_le_bytes([ext[212], ext[213], ext[214], ext[215]]) as u64;
        if sec > 0 {
            blocks = sec;
        }
    }
    // 4-bit bus, then full speed (25 MHz SD default speed, 26 MHz MMC)
    let wide = if sd {
        h.command(55, (rca as u32) << 16, Resp::Short, None).and_then(|_| h.command(6, 2, Resp::Short, None))
    } else {
        h.command(6, 3 << 24 | 183 << 16 | 1 << 8, Resp::Busy, None)
    };
    if wide.is_ok() {
        h.set_width(4);
    }
    h.set_clock(if sd { 25_000_000 } else { 26_000_000 });
    let name = if sd {
        let pnm: Vec<u8> = (0..5).map(|i| bits(&cid, 103 - i * 8, 96 - i * 8) as u8).collect();
        format!("SD card {}", String::from_utf8_lossy(&pnm).trim())
    } else {
        let pnm: Vec<u8> = (0..6).map(|i| bits(&cid, 103 - i * 8, 96 - i * 8) as u8).collect();
        format!("eMMC {}", String::from_utf8_lossy(&pnm).trim())
    };
    let name = name.replace(|c: char| !c.is_ascii_graphic() && c != ' ', "");
    Ok(Card { mmc: !sd, block_addr, rca, blocks, name })
}

/// Wait until the card has finished programming (after a write).
fn wait_ready(h: &mut dyn Host, rca: u16) -> Result<(), String> {
    let end = uptime_ms() + 2000;
    while uptime_ms() < end {
        let r = h.command(13, (rca as u32) << 16, Resp::Short, None)?;
        // READY_FOR_DATA, and the state is "transfer"
        if r[0] & 0x100 != 0 && (r[0] >> 9) & 0xF == 4 {
            return Ok(());
        }
    }
    Err("the card stayed busy".into())
}

fn transfer(h: &mut dyn Host, c: &Card, lba: u64, buf: &mut [u8], write: bool) -> Result<(), String> {
    let count = (buf.len() / 512) as u64;
    let addr = if c.block_addr { lba } else { lba * 512 };
    if addr > u32::MAX as u64 {
        return Err("block address out of range".into());
    }
    let cmd = match (write, count > 1) {
        (false, false) => 17,
        (false, true) => 18,
        (true, false) => 24,
        (true, true) => 25,
    };
    h.command(cmd, addr as u32, Resp::Short, Some(Data { buf, write }))?;
    if write {
        wait_ready(h, c.rca)?;
    }
    Ok(())
}

// ---------------------------------------------------------------- slots

static GEN: AtomicU64 = AtomicU64::new(1);

/// A controller's slot and the card in it.
pub struct Slot {
    pub host: Box<dyn Host>,
    /// The controller's driver (owner of the card's disk).
    driver: &'static str,
    card: Option<(Card, u64, Option<u32>)>,
    failed: bool,
}

impl Slot {

    /// One line for Settings > Drivers.
    pub fn describe(&self) -> String {
        match &self.card {
            Some((c, _, _)) => format!("{}: {} ({})", self.host.name(), c.name, crate::fs::human_size(c.blocks * 512)),
            None if self.failed => format!("{}: card not readable", self.host.name()),
            None => format!("{}: no card", self.host.name()),
        }
    }
}

/// Every slot GH.OS.T runs (cards reach theirs through this).
static SLOTS: spin::Mutex<Vec<Option<Slot>>> = spin::Mutex::new(Vec::new());

/// Hand a controller to the card layer; returns its slot number.
pub fn add_slot(driver: &'static str, host: Box<dyn Host>) -> usize {
    let mut s = SLOTS.lock();
    s.push(Some(Slot { host, driver, card: None, failed: false }));
    s.len() - 1
}

/// Remove a controller's slot (its driver stopped).
pub fn remove_slot(i: usize) {
    let slot = SLOTS.lock().get_mut(i).and_then(|s| s.take());
    if let Some(mut slot) = slot {
        if let Some((_, _, Some(id))) = slot.card.take() {
            storage::unregister(id);
        }
        let _ = slot.host.power(false);
    }
}

pub fn describe(i: usize) -> String {
    SLOTS.lock().get(i).and_then(|s| s.as_ref().map(|s| s.describe())).unwrap_or_default()
}

/// Notice cards going in and out (the drivers call this a couple of times a second).
pub fn check(i: usize) {
    let mut slots = SLOTS.lock();
    let Some(Some(slot)) = slots.get_mut(i) else { return };
    let present = slot.host.card_present();
    match (slot.card.is_some(), present) {
        (false, true) if !slot.failed => match init(&mut *slot.host) {
            Ok(c) => {
                let generation = GEN.fetch_add(1, Ordering::Relaxed);
                let wp = !c.mmc && slot.host.write_protected();
                crate::klog!("sd: {} in {}: {} blocks ({}){}", c.name, slot.host.name(), c.blocks, crate::fs::human_size(c.blocks * 512), if wp { ", write-protected" } else { "" });
                let disk = SdDisk { slot: i, generation, card: c.clone(), write_protected: wp, max: slot.host.max_blocks().max(1), driver: slot.driver };
                slot.card = Some((c, generation, None));
                drop(slots);
                // registering reads the partition table through the slot lock
                let id = storage::register(Box::new(disk));
                if let Some(Some(slot)) = SLOTS.lock().get_mut(i) {
                    if let Some(card) = slot.card.as_mut().filter(|c| c.1 == generation) {
                        card.2 = Some(id);
                    }
                }
            }
            Err(e) => {
                crate::klog!("sd: card in {}: {e}", slot.host.name());
                slot.failed = true;
                let _ = slot.host.power(false);
            }
        },
        (true, false) => {
            let (c, _, id) = slot.card.take().unwrap();
            let _ = slot.host.power(false);
            crate::klog!("sd: {} removed", c.name);
            drop(slots);
            if let Some(id) = id {
                storage::unregister(id);
            }
        }
        (false, false) => slot.failed = false,
        _ => {}
    }
}

struct SdDisk {
    slot: usize,
    generation: u64,
    card: Card,
    write_protected: bool,
    max: u32,
    driver: &'static str,
}

impl SdDisk {
    fn io(&mut self, lba: u64, buf: &mut [u8], write: bool) -> Result<(), String> {
        if write && self.write_protected {
            return Err("the card is write-protected (its lock switch is on)".into());
        }
        let mut slots = SLOTS.lock();
        let Some(Some(slot)) = slots.get_mut(self.slot) else { return Err("the card reader stopped".into()) };
        if slot.card.as_ref().is_none_or(|c| c.1 != self.generation) {
            return Err("the card was removed".into());
        }
        let per = self.max as usize * 512;
        for (k, chunk) in buf.chunks_mut(per).enumerate() {
            let at = lba + (k * per / 512) as u64;
            let mut r = transfer(&mut *slot.host, &self.card, at, chunk, write);
            if r.is_err() {
                r = transfer(&mut *slot.host, &self.card, at, chunk, write);
            }
            r.map_err(|e| format!("{} at block {at}: {e}", if write { "write" } else { "read" }))?;
        }
        Ok(())
    }
}

impl BlockDevice for SdDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo {
            model: self.card.name.clone(),
            serial: String::new(),
            sectors: self.card.blocks,
            sector_size: 512,
            bus: Bus::Sd,
            removable: !self.card.mmc,
            write_protected: self.write_protected,
            driver: self.driver,
        }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let n = count as usize * 512;
        self.io(lba, &mut buf[..n], false)
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let n = count as usize * 512;
        let mut tmp = buf[..n].to_vec();
        self.io(lba, &mut tmp, true)
    }
    fn max_sectors(&self) -> u32 {
        self.max
    }
}
