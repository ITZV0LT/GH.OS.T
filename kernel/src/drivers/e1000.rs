//! Intel PRO/1000 (e1000 / 8254x family) Ethernet. QEMU, VirtualBox and VMware emulate it, and
//! the same programming model covers many older Intel desktop NICs. Polled; no interrupts.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::net::Nic;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

static MANIFEST: Manifest = Manifest {
    id: "e1000",
    name: "Intel PRO/1000 Ethernet",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Intel 8254x gigabit Ethernet (also emulated by QEMU, VirtualBox and VMware).",
    essential: false,
};

const IDS: &[u16] = &[0x100E, 0x100F, 0x1004, 0x1008, 0x1009, 0x100C, 0x100D, 0x1010, 0x1011, 0x1015, 0x1016, 0x1017, 0x1019, 0x101A, 0x101D, 0x1026, 0x1027, 0x1028, 0x1075, 0x1076, 0x1077, 0x1078, 0x1079, 0x107A, 0x107B, 0x107C, 0x108A, 0x1099, 0x10B5];

const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const EERD: usize = 0x0014;
const IMC: usize = 0x00D8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const TIPG: usize = 0x0410;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const MTA: usize = 0x5200;
const RAL: usize = 0x5400;
const RAH: usize = 0x5404;

const RX_N: usize = 64;
const TX_N: usize = 32;
const BUF: usize = 2048;

#[repr(C)]
#[derive(Clone, Copy)]
struct RxDesc {
    addr: u64,
    len: u16,
    csum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TxDesc {
    addr: u64,
    len: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

struct Card {
    regs: usize,
    mac: [u8; 6],
    rx: *mut RxDesc,
    tx: *mut TxDesc,
    rx_bufs: usize,
    tx_bufs: usize,
    rx_cur: usize,
    tx_cur: usize,
}

// The card is only touched from the main loop.
unsafe impl Send for Card {}

impl Card {
    fn rd(&self, r: usize) -> u32 {
        unsafe { ((self.regs + r) as *const u32).read_volatile() }
    }
    fn wr(&self, r: usize, v: u32) {
        unsafe { ((self.regs + r) as *mut u32).write_volatile(v) }
    }

    fn init(d: &Device) -> Result<Card, String> {
        let regs = d.bar(0).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        let mut c = Card { regs, mac: [0; 6], rx: core::ptr::null_mut(), tx: core::ptr::null_mut(), rx_bufs: 0, tx_bufs: 0, rx_cur: 0, tx_cur: 0 };
        // reset
        c.wr(IMC, 0xFFFF_FFFF);
        c.wr(CTRL, c.rd(CTRL) | (1 << 26));
        crate::time::busy_wait_us(10_000);
        let t = crate::time::uptime_ms();
        while c.rd(CTRL) & (1 << 26) != 0 {
            if crate::time::uptime_ms() - t > 500 {
                return Err("reset timed out".into());
            }
        }
        c.wr(IMC, 0xFFFF_FFFF);
        // set link up, auto speed detection
        c.wr(CTRL, (c.rd(CTRL) | (1 << 6) | (1 << 5)) & !(1 << 3) & !(1 << 31));
        // MAC address: receive address register (set by firmware/EEPROM load) or EEPROM read
        let (lo, hi) = (c.rd(RAL), c.rd(RAH));
        if lo != 0 && lo != 0xFFFF_FFFF {
            c.mac = [lo as u8, (lo >> 8) as u8, (lo >> 16) as u8, (lo >> 24) as u8, hi as u8, (hi >> 8) as u8];
        } else {
            for i in 0..3 {
                let w = c.eeprom(i).ok_or("can't read MAC address")?;
                c.mac[i as usize * 2] = w as u8;
                c.mac[i as usize * 2 + 1] = (w >> 8) as u8;
            }
            let m = c.mac;
            c.wr(RAL, u32::from_le_bytes([m[0], m[1], m[2], m[3]]));
            c.wr(RAH, u16::from_le_bytes([m[4], m[5]]) as u32 | (1 << 31));
        }
        for i in 0..128 {
            c.wr(MTA + i * 4, 0);
        }
        // rings
        let rx = crate::dma::alloc(RX_N * 16, 128).ok_or("out of DMA memory")?;
        let tx = crate::dma::alloc(TX_N * 16, 128).ok_or("out of DMA memory")?;
        c.rx_bufs = crate::dma::alloc(RX_N * BUF, 4096).ok_or("out of DMA memory")? as usize;
        c.tx_bufs = crate::dma::alloc(TX_N * BUF, 4096).ok_or("out of DMA memory")? as usize;
        c.rx = rx as *mut RxDesc;
        c.tx = tx as *mut TxDesc;
        for i in 0..RX_N {
            unsafe { c.rx.add(i).write_volatile(RxDesc { addr: (c.rx_bufs + i * BUF) as u64, len: 0, csum: 0, status: 0, errors: 0, special: 0 }) };
        }
        for i in 0..TX_N {
            unsafe { c.tx.add(i).write_volatile(TxDesc { addr: (c.tx_bufs + i * BUF) as u64, len: 0, cso: 0, cmd: 0, status: 1, css: 0, special: 0 }) };
        }
        c.wr(RDBAL, rx as u64 as u32);
        c.wr(RDBAH, (rx as u64 >> 32) as u32);
        c.wr(RDLEN, (RX_N * 16) as u32);
        c.wr(RDH, 0);
        c.wr(RDT, (RX_N - 1) as u32);
        // enable, long packets (up to the 2 KiB buffer; the Wi-Fi simulator pipe needs them),
        // broadcast accept, strip CRC, 2 KiB buffers
        c.wr(RCTL, (1 << 1) | (1 << 5) | (1 << 15) | (1 << 26));
        c.wr(TDBAL, tx as u64 as u32);
        c.wr(TDBAH, (tx as u64 >> 32) as u32);
        c.wr(TDLEN, (TX_N * 16) as u32);
        c.wr(TDH, 0);
        c.wr(TDT, 0);
        // enable, pad short packets, collision threshold/distance
        c.wr(TCTL, (1 << 1) | (1 << 3) | (0x0F << 4) | (0x40 << 12));
        c.wr(TIPG, 0x0060_200A);
        Ok(c)
    }

    fn eeprom(&self, addr: u32) -> Option<u16> {
        self.wr(EERD, (addr << 8) | 1);
        for _ in 0..10_000 {
            let v = self.rd(EERD);
            if v & (1 << 4) != 0 {
                return Some((v >> 16) as u16);
            }
            crate::time::busy_wait_us(5);
        }
        None
    }
}

impl Nic for Card {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        self.rd(STATUS) & 2 != 0
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() > BUF {
            return false;
        }
        let i = self.tx_cur;
        let d = unsafe { self.tx.add(i).read_volatile() };
        if d.status & 1 == 0 {
            return false; // ring full
        }
        let buf = self.tx_bufs + i * BUF;
        unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), buf as *mut u8, frame.len()) };
        // end of packet, insert FCS, report status
        let nd = TxDesc { addr: buf as u64, len: frame.len() as u16, cso: 0, cmd: 1 | 2 | 8, status: 0, css: 0, special: 0 };
        unsafe { self.tx.add(i).write_volatile(nd) };
        self.tx_cur = (i + 1) % TX_N;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.wr(TDT, self.tx_cur as u32);
        true
    }
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool {
        let i = self.rx_cur;
        let d = unsafe { self.rx.add(i).read_volatile() };
        if d.status & 1 == 0 {
            return false;
        }
        if d.status & 2 != 0 && d.errors == 0 {
            let p = unsafe { core::slice::from_raw_parts((self.rx_bufs + i * BUF) as *const u8, d.len as usize) };
            f(p);
        }
        unsafe { self.rx.add(i).write_volatile(RxDesc { addr: (self.rx_bufs + i * BUF) as u64, len: 0, csum: 0, status: 0, errors: 0, special: 0 }) };
        self.rx_cur = (i + 1) % RX_N;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.wr(RDT, i as u32);
        true
    }
}

#[derive(Default)]
pub struct E1000 {
    devices: Vec<Device>,
    started: Option<Device>,
}

/// MAC prefix of the extra card the Wi-Fi simulator talks through (tools/wifisim); that card is
/// handed to the `wifisim` driver instead of becoming an Ethernet adapter.
pub const SIM_PIPE_PREFIX: [u8; 3] = [0x02, 0x57, 0x49];
static SIM_PIPE: spin::Mutex<Option<Box<dyn Nic>>> = spin::Mutex::new(None);

/// Take the simulator pipe card, if one was found.
pub fn take_sim_pipe() -> Option<Box<dyn Nic>> {
    SIM_PIPE.lock().take()
}

pub fn has_sim_pipe() -> bool {
    SIM_PIPE.lock().is_some()
}

impl Driver for E1000 {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devices = super::pci::find(|d| d.vendor == 0x8086 && IDS.contains(&d.device));
        !self.devices.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x8086 && IDS.contains(&d.device)
    }
    fn start(&mut self) -> Result<(), String> {
        let mut last_err = None;
        for d in self.devices.clone() {
            match Card::init(&d) {
                Ok(card) if card.mac[..3] == SIM_PIPE_PREFIX => {
                    crate::klog!("e1000: {} is the Wi-Fi simulator pipe", d.location());
                    *SIM_PIPE.lock() = Some(Box::new(card));
                }
                Ok(card) if self.started.is_none() => {
                    crate::net::attach(MANIFEST.id, format!("Intel PRO/1000 ({:04X})", d.device), false, Box::new(card));
                    self.started = Some(d);
                }
                Ok(_) => {}
                Err(e) => last_err = Some(e),
            }
        }
        match (self.started.is_some() || has_sim_pipe(), last_err) {
            (false, Some(e)) => Err(e),
            _ => Ok(()),
        }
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
