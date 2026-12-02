//! Realtek RTL8111/8168/8169 and RTL8125 Ethernet, also sold as Killer E2500/E2600/E3000.
//! Polled; no interrupts. Relies on the firmware having brought up the PHY (UEFI network
//! drivers do), which covers laptops and desktops that can PXE boot.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::net::Nic;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "rtl8168",
    name: "Realtek / Killer Ethernet",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Realtek RTL8111/8168/8169/8125 gigabit and 2.5G Ethernet, including Killer E2500/E2600/E3000.",
    essential: false,
};

const IDS: &[(u16, u16)] = &[
    (0x10EC, 0x8161),
    (0x10EC, 0x8167),
    (0x10EC, 0x8168),
    (0x10EC, 0x8169),
    (0x10EC, 0x8125),
    (0x10EC, 0x3000),
    (0x10EC, 0x2502),
    (0x10EC, 0x2600),
    (0x1186, 0x4300),
    (0x1186, 0x4302),
    (0x1259, 0xC107),
    (0x16EC, 0x0116),
    (0x1737, 0x1032),
];

const MAC0: usize = 0x00;
const MAR0: usize = 0x08;
const TX_DESC_LO: usize = 0x20;
const TX_DESC_HI: usize = 0x24;
const CMD: usize = 0x37;
const TX_POLL_8168: usize = 0x38;
const IMR_8168: usize = 0x3C;
const IMR_8125: usize = 0x38;
const TX_CONFIG: usize = 0x40;
const RX_CONFIG: usize = 0x44;
const CFG9346: usize = 0x50;
const PHY_STATUS: usize = 0x6C;
const TX_POLL_8125: usize = 0x90;
const RX_MAX_SIZE: usize = 0xDA;
const CPLUS_CMD: usize = 0xE0;
const RX_DESC_LO: usize = 0xE4;
const RX_DESC_HI: usize = 0xE8;
const MAX_TX_SIZE: usize = 0xEC;

const OWN: u32 = 1 << 31;
const EOR: u32 = 1 << 30;
const FS: u32 = 1 << 29;
const LS: u32 = 1 << 28;

const RX_N: usize = 64;
const TX_N: usize = 32;
const BUF: usize = 2048;

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    opts1: u32,
    opts2: u32,
    addr: u64,
}

struct Card {
    regs: usize,
    is_8125: bool,
    mac: [u8; 6],
    rx: *mut Desc,
    tx: *mut Desc,
    rx_bufs: usize,
    tx_bufs: usize,
    rx_cur: usize,
    tx_cur: usize,
}

unsafe impl Send for Card {}

impl Card {
    fn r8(&self, r: usize) -> u8 {
        unsafe { ((self.regs + r) as *const u8).read_volatile() }
    }
    fn w8(&self, r: usize, v: u8) {
        unsafe { ((self.regs + r) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, r: usize, v: u16) {
        unsafe { ((self.regs + r) as *mut u16).write_volatile(v) }
    }
    fn r16(&self, r: usize) -> u16 {
        unsafe { ((self.regs + r) as *const u16).read_volatile() }
    }
    fn r32(&self, r: usize) -> u32 {
        unsafe { ((self.regs + r) as *const u32).read_volatile() }
    }
    fn w32(&self, r: usize, v: u32) {
        unsafe { ((self.regs + r) as *mut u32).write_volatile(v) }
    }

    fn rx_desc(&self, i: usize) -> Desc {
        let eor = if i == RX_N - 1 { EOR } else { 0 };
        Desc { opts1: OWN | eor | BUF as u32, opts2: 0, addr: (self.rx_bufs + i * BUF) as u64 }
    }

    fn init(d: &Device) -> Result<Card, String> {
        // MMIO is BAR2 on PCIe parts (BAR0 is I/O ports); some older cards use BAR1.
        let regs = d.bar(2).or_else(|| d.bar(1)).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        let mut c = Card { regs, is_8125: false, mac: [0; 6], rx: core::ptr::null_mut(), tx: core::ptr::null_mut(), rx_bufs: 0, tx_bufs: 0, rx_cur: 0, tx_cur: 0 };
        // chip family from the TxConfig hardware revision bits
        let xid = (c.r32(TX_CONFIG) >> 20) & 0x7CF;
        c.is_8125 = matches!(d.device, 0x8125 | 0x3000) || matches!(xid, 0x608 | 0x609 | 0x640 | 0x641 | 0x688 | 0x689);
        crate::klog!("rtl8168: chip xid {xid:03X}{}", if c.is_8125 { " (8125 family)" } else { "" });
        // mask interrupts, reset
        if c.is_8125 { c.w32(IMR_8125, 0) } else { c.w16(IMR_8168, 0) }
        c.w8(CMD, 0x10);
        let t = crate::time::uptime_ms();
        while c.r8(CMD) & 0x10 != 0 {
            if crate::time::uptime_ms() - t > 500 {
                return Err("reset timed out".into());
            }
        }
        for i in 0..6 {
            c.mac[i] = c.r8(MAC0 + i);
        }
        if c.mac == [0; 6] || c.mac == [0xFF; 6] {
            return Err("no MAC address".into());
        }
        let rx = crate::dma::alloc(RX_N * 16, 256).ok_or("out of DMA memory")?;
        let tx = crate::dma::alloc(TX_N * 16, 256).ok_or("out of DMA memory")?;
        c.rx_bufs = crate::dma::alloc(RX_N * BUF, 4096).ok_or("out of DMA memory")? as usize;
        c.tx_bufs = crate::dma::alloc(TX_N * BUF, 4096).ok_or("out of DMA memory")? as usize;
        c.rx = rx as *mut Desc;
        c.tx = tx as *mut Desc;
        for i in 0..RX_N {
            unsafe { c.rx.add(i).write_volatile(c.rx_desc(i)) };
        }
        for i in 0..TX_N {
            let eor = if i == TX_N - 1 { EOR } else { 0 };
            unsafe { c.tx.add(i).write_volatile(Desc { opts1: eor, opts2: 0, addr: (c.tx_bufs + i * BUF) as u64 }) };
        }
        c.w8(CFG9346, 0xC0); // unlock config registers
        c.w16(CPLUS_CMD, c.r16(CPLUS_CMD) | 0x0020); // RX checksum offload off-path; keep C+ mode
        c.w16(RX_MAX_SIZE, BUF as u16);
        c.w8(MAX_TX_SIZE, 0x3B);
        c.w32(TX_DESC_LO, tx as u64 as u32);
        c.w32(TX_DESC_HI, (tx as u64 >> 32) as u32);
        c.w32(RX_DESC_LO, rx as u64 as u32);
        c.w32(RX_DESC_HI, (rx as u64 >> 32) as u32);
        c.w8(CMD, 0x0C); // RX + TX enable
        // unlimited DMA burst; accept broadcast, multicast and our own address
        let rx_cfg = if c.is_8125 { (8 << 27) | (7 << 8) | 0x0E } else { (7 << 13) | (7 << 8) | 0x0E };
        c.w32(RX_CONFIG, rx_cfg);
        c.w32(TX_CONFIG, (3 << 24) | (7 << 8));
        c.w32(MAR0, 0xFFFF_FFFF);
        c.w32(MAR0 + 4, 0xFFFF_FFFF);
        c.w8(CFG9346, 0x00);
        Ok(c)
    }
}

impl Nic for Card {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        self.r8(PHY_STATUS) & 0x02 != 0
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() > BUF {
            return false;
        }
        let i = self.tx_cur;
        let d = unsafe { self.tx.add(i).read_volatile() };
        if d.opts1 & OWN != 0 {
            return false;
        }
        let buf = self.tx_bufs + i * BUF;
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), buf as *mut u8, frame.len()) };
        let len = frame.len().max(60) as u32;
        let eor = if i == TX_N - 1 { EOR } else { 0 };
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        unsafe { self.tx.add(i).write_volatile(Desc { opts1: OWN | eor | FS | LS | len, opts2: 0, addr: buf as u64 }) };
        self.tx_cur = (i + 1) % TX_N;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if self.is_8125 { self.w16(TX_POLL_8125, 0x01) } else { self.w8(TX_POLL_8168, 0x40) }
        true
    }
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool {
        let i = self.rx_cur;
        let d = unsafe { self.rx.add(i).read_volatile() };
        if d.opts1 & OWN != 0 {
            return false;
        }
        // whole frame in one buffer, no error summary bit
        if d.opts1 & (FS | LS) == (FS | LS) && d.opts1 & (1 << 21) == 0 {
            let len = ((d.opts1 & 0x3FFF) as usize).saturating_sub(4); // minus CRC
            let p = unsafe { core::slice::from_raw_parts((self.rx_bufs + i * BUF) as *const u8, len.min(BUF)) };
            f(p);
        }
        unsafe { self.rx.add(i).write_volatile(self.rx_desc(i)) };
        self.rx_cur = (i + 1) % RX_N;
        true
    }
}

#[derive(Default)]
pub struct Rtl8168 {
    devices: Vec<Device>,
    started: Option<Device>,
}

impl Driver for Rtl8168 {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devices = super::pci::find(|d| IDS.contains(&(d.vendor, d.device)));
        !self.devices.is_empty()
    }
    fn start(&mut self) -> Result<(), String> {
        if crate::net::status().adapter.is_some() {
            return Err("another adapter is already in use".into());
        }
        let d = self.devices[0].clone();
        let card = Card::init(&d)?;
        let name = if d.device == 0x2600 || d.device == 0x3000 || d.device == 0x2502 { "Killer Ethernet" } else { "Realtek Ethernet" };
        crate::net::attach(MANIFEST.id, format!("{name} ({:04X}:{:04X})", d.vendor, d.device), Box::new(card));
        self.started = Some(d);
        Ok(())
    }
    fn stop(&mut self) {
        crate::net::detach(MANIFEST.id);
        if let Some(d) = self.started.take() {
            d.disable_dma();
        }
    }
    fn details(&self) -> String {
        match &self.started {
            Some(d) => format!("{} at {}", crate::net::status().mac, d.location()),
            None => format!("{} adapter(s)", self.devices.len()),
        }
    }
}
