//! USB through xHCI host controllers: flash drives, card readers and external disks (USB mass
//! storage, bulk-only transport with SCSI commands), keyboards and mice (HID), which stop
//! getting the firmware's help once GH.OS.T owns the controller, and wired networking over USB:
//! phone tethering and USB Ethernet adapters (CDC-ECM, CDC-NCM and Microsoft RNDIS). Wi-Fi
//! dongles are found here too, and handed to their chip's driver (drivers/usbwifi.rs knows
//! which) through a `UsbLink`.
//!
//! Written from the xHCI 1.2, USB 2.0/3.2, USB Mass Storage Bulk-Only 1.0, HID 1.11, USB CDC
//! ECM 1.2 / NCM 1.0 and Microsoft RNDIS 1.0 specifications. Everything is polled: one command ring, one event ring and one transfer ring
//! per endpoint, with commands and transfers waiting for their completion events. Devices can
//! sit on root ports or behind (chains of) USB 2 and USB 3 hubs. Plugging and unplugging is
//! noticed by checking root ports and hub ports a few times a second.

use super::pci::Device;
use super::ps2::Set1;
use super::{Driver, Kind, Manifest};
use crate::input::InputEvent;
use crate::storage::{self, BlockDevice, Bus, DiskInfo};
use crate::time::{busy_wait_us, uptime_ms};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering, fence};

static MANIFEST: Manifest = Manifest {
    id: "xhci",
    name: "USB (xHCI)",
    version: "0.1.0",
    kind: Kind::Storage,
    description: "USB 3 and USB 2 ports: flash drives, card readers and external disks, USB keyboards and mice, hubs, phone tethering, USB Ethernet and Realtek RTL8188EU Wi-Fi dongles.",
    essential: false,
};

// TRB types
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_SET_DEQ: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;
const EV_PORT: u32 = 34;
// completion codes
const CC_SUCCESS: u8 = 1;
const CC_STALL: u8 = 6;
const CC_SHORT: u8 = 13;
// PORTSC
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PP: u32 = 1 << 9;
const PORT_CSC: u32 = 1 << 17;
const PORT_PRC: u32 = 1 << 21;
/// Write-1-to-clear change bits (and PED, which a 1 would disable).
const PORT_RW1C: u32 = PORT_PED | (0x7F << 17);

const RING_TRBS: usize = 256;
/// Report transfers kept queued per keyboard or mouse, so keys pressed while the system is
/// busy drawing aren't lost; their 64-byte buffers sit at 3072 in the slot's small buffer.
const HID_QUEUE: usize = 8;
fn hid_buf(small: usize, k: usize) -> usize {
    small + 3072 + k * 64
}
/// Bounce buffer for disk transfers: one 64 KiB block never crosses a 64 KiB boundary, so one
/// TRB moves it.
const XFER: usize = 65536;
const SPEED_FS: u8 = 1;
const SPEED_LS: u8 = 2;
const SPEED_HS: u8 = 3;

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

fn r32(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}
fn w32(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}
fn w64(a: usize, v: u64) {
    w32(a, v as u32);
    w32(a + 4, (v >> 32) as u32);
}
fn put32(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}
fn zero(a: usize, len: usize) {
    unsafe { core::ptr::write_bytes(a as *mut u8, 0, len) }
}

/// A producer ring (command or transfer) of 16-byte TRBs, closed by a link TRB.
struct Ring {
    base: usize,
    idx: usize,
    cycle: u32,
}

impl Ring {
    fn new() -> Result<Ring, String> {
        let base = dma(RING_TRBS * 16, 64)?;
        Ok(Ring { base, idx: 0, cycle: 1 })
    }
    fn reset(&mut self) {
        zero(self.base, RING_TRBS * 16);
        self.idx = 0;
        self.cycle = 1;
    }
    /// Queue one TRB; returns its address (completion events point at it).
    fn push(&mut self, param: u64, status: u32, ctrl: u32) -> u64 {
        let a = self.base + self.idx * 16;
        put32(a, param as u32);
        put32(a + 4, (param >> 32) as u32);
        put32(a + 8, status);
        fence(Ordering::SeqCst);
        put32(a + 12, ctrl | self.cycle);
        self.idx += 1;
        if self.idx == RING_TRBS - 1 {
            let l = self.base + self.idx * 16;
            put32(l, self.base as u32);
            put32(l + 4, (self.base as u64 >> 32) as u32);
            put32(l + 8, 0);
            fence(Ordering::SeqCst);
            put32(l + 12, (TRB_LINK << 10) | (1 << 1) | self.cycle);
            self.cycle ^= 1;
            self.idx = 0;
        }
        a as u64
    }
    fn dequeue_ptr(&self) -> u64 {
        (self.base + self.idx * 16) as u64 | self.cycle as u64
    }
}

#[derive(Clone, Copy, Debug)]
struct Event {
    typ: u32,
    slot: u8,
    ep: u8,
    code: u8,
    residual: u32,
    ptr: u64,
}

/// DMA memory for one device slot, kept and reused when the slot number comes back.
struct SlotMem {
    input: usize,
    output: usize,
    ep0: Ring,
    rings: Vec<(u8, Ring)>,
    /// 4 KiB: control data at 0, CBW at 2048, CSW at 2112, HID reports from 3072.
    small: usize,
    buf: usize,
}

/// Where a drive lives: (controller, slot, generation) plus its bulk endpoints.
#[derive(Clone, Copy)]
struct Msd {
    slot: u8,
    bulk_in: u8,
    bulk_out: u8,
    ep_in: u8,
    ep_out: u8,
    lun: u8,
}

/// Where a device sits: its root port, the route string through hubs (4 bits per tier), how
/// many hubs are above it, its parent hub (slot 0 = root port) and the high-speed hub whose
/// transaction translator carries its low/full-speed traffic.
#[derive(Clone, Copy, Default)]
struct Loc {
    root: usize,
    route: u32,
    depth: u8,
    parent: u8,
    hub_port: u8,
    tt_slot: u8,
    tt_port: u8,
}

impl Loc {
    fn describe(&self) -> String {
        if self.parent == 0 { format!("port {}", self.root) } else { format!("hub port {}.{}", self.root, self.route_text()) }
    }
    fn route_text(&self) -> String {
        (0..self.depth).map(|t| format!("{}", (self.route >> (4 * t)) & 0xF)).collect::<Vec<_>>().join(".")
    }
}

enum DevKind {
    Storage { disk: Option<u32> },
    Hub { ports: u8, ss: bool, speed: u8 },
    Net,
    Wifi,
    /// `next`: the report buffer the next completed transfer filled (HID_QUEUE of them)
    Keyboard { dci: u8, last: [u8; 8], set1: Set1, repeat: Option<(u8, u64)>, next: usize },
    Mouse { dci: u8, len: u32, layout: Option<crate::drivers::hid::MouseLayout>, ids: bool, next: usize },
    Other,
}

struct UsbDev {
    loc: Loc,
    slot: u8,
    generation: u64,
    name: String,
    kind: DevKind,
    info: UsbInfo,
}

/// What Device Manager shows about a USB device.
#[derive(Clone, Default)]
pub struct UsbInfo {
    pub vid: u16,
    pub pid: u16,
    /// bcdUSB and bcdDevice.
    pub usb_version: u16,
    pub release: u16,
    /// Device class, subclass, protocol.
    pub class: (u8, u8, u8),
    pub speed: u8,
    pub location: String,
    pub manufacturer: String,
    pub product: String,
    pub serial: String,
    /// (number, class, subclass, protocol) of every interface.
    pub interfaces: Vec<(u8, u8, u8, u8)>,
    pub max_power_ma: u32,
    /// What GH.OS.T uses it as ("drive", "keyboard", ...); empty if nothing drives it.
    pub function: String,
    pub controller: String,
}

impl UsbInfo {
    pub fn speed_name(&self) -> &'static str {
        match self.speed {
            SPEED_LS => "Low speed (1.5 Mb/s)",
            SPEED_FS => "Full speed (12 Mb/s)",
            SPEED_HS => "High speed (480 Mb/s)",
            4 => "SuperSpeed (5 Gb/s)",
            5 => "SuperSpeed+ (10 Gb/s)",
            _ => "Unknown",
        }
    }
}

/// Every USB device plugged in, for Device Manager.
pub fn devices() -> Vec<UsbInfo> {
    let hcs = HCS.lock();
    hcs.iter().flat_map(|h| h.devs.iter().map(|d| d.info.clone())).collect()
}

/// USB class names (device or interface class).
pub fn class_name(c: u8) -> &'static str {
    match c {
        0x00 => "Defined by interfaces",
        0x01 => "Audio",
        0x02 => "Communications (CDC)",
        0x03 => "Human interface (HID)",
        0x05 => "Physical",
        0x06 => "Imaging (camera / scanner)",
        0x07 => "Printer",
        0x08 => "Mass storage",
        0x09 => "Hub",
        0x0A => "CDC data",
        0x0B => "Smart card",
        0x0D => "Content security",
        0x0E => "Video (webcam)",
        0x0F => "Personal healthcare",
        0x10 => "Audio/video",
        0x11 => "Billboard",
        0x12 => "USB-C bridge",
        0xDC => "Diagnostic",
        0xE0 => "Wireless (Bluetooth)",
        0xEF => "Miscellaneous",
        0xFE => "Application specific (firmware update)",
        0xFF => "Vendor specific",
        _ => "Other",
    }
}

static GEN: AtomicU64 = AtomicU64::new(1);
/// Set after the first enumeration at boot: from then on plugging and unplugging makes a sound.
static PLUG_SOUNDS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn plug_sound(inn: bool) {
    if PLUG_SOUNDS.load(Ordering::Relaxed) {
        crate::audio::sounds::play(if inn { crate::audio::sounds::Sys::PlugIn } else { crate::audio::sounds::Sys::PlugOut });
    }
}

struct Hc {
    pci: Device,
    op: usize,
    rt: usize,
    db: usize,
    ports: usize,
    ctx: usize,
    dcbaa: usize,
    cmd: Ring,
    ev_base: usize,
    ev_idx: usize,
    ev_cycle: u32,
    pending: VecDeque<Event>,
    slot_mem: Vec<Option<SlotMem>>,
    devs: Vec<UsbDev>,
    tag: u32,
    last_scan: u64,
}

/// Every controller GH.OS.T runs (disks reach theirs through this).
static HCS: spin::Mutex<Vec<Hc>> = spin::Mutex::new(Vec::new());

impl Hc {
    // ------------------------------------------------------------ bring-up
    fn new(pci: Device) -> Result<Hc, String> {
        let base = pci.bar(0).ok_or("no memory BAR")? as usize;
        pci.enable_dma();
        let caplen = r32(base) & 0xFF;
        let hcs1 = r32(base + 4);
        let hcs2 = r32(base + 8);
        let hcc1 = r32(base + 0x10);
        let op = base + caplen as usize;
        let slots = (hcs1 & 0xFF).min(32) as usize;
        let ports = ((hcs1 >> 24) & 0xFF) as usize;
        let ctx = if hcc1 & 4 != 0 { 64 } else { 32 };
        let db = base + (r32(base + 0x14) & !3) as usize;
        let rt = base + (r32(base + 0x18) & !0x1F) as usize;
        let scratch = (((hcs2 >> 21) & 0x1F) << 5 | ((hcs2 >> 27) & 0x1F)) as usize;
        super::usblegacy::xhci(base);
        // stop and reset
        w32(op, r32(op) & !1);
        for _ in 0..200 {
            if r32(op + 4) & 1 != 0 {
                break;
            }
            busy_wait_us(100);
        }
        w32(op, r32(op) | 2);
        let mut ok = false;
        for _ in 0..1000 {
            if r32(op) & 2 == 0 && r32(op + 4) & (1 << 11) == 0 {
                ok = true;
                break;
            }
            busy_wait_us(1000);
        }
        if !ok {
            return Err("controller reset timed out".into());
        }
        w32(op + 0x38, slots as u32);
        let dcbaa = dma((slots + 1) * 8, 64)?;
        if scratch > 0 {
            if scratch > 256 {
                return Err(format!("controller wants {scratch} scratchpad pages"));
            }
            let arr = dma(scratch * 8, 64)?;
            for i in 0..scratch {
                let page = dma(4096, 4096)?;
                unsafe { ((arr + i * 8) as *mut u64).write_volatile(page as u64) };
            }
            unsafe { (dcbaa as *mut u64).write_volatile(arr as u64) };
        }
        w64(op + 0x30, dcbaa as u64);
        let mut cmd = Ring::new()?;
        cmd.reset();
        w64(op + 0x18, cmd.base as u64 | 1);
        let ev_base = dma(RING_TRBS * 16, 64)?;
        let erst = dma(64, 64)?;
        unsafe {
            (erst as *mut u64).write_volatile(ev_base as u64);
            ((erst + 8) as *mut u32).write_volatile(RING_TRBS as u32);
        }
        let ir = rt + 0x20;
        w32(ir + 0x08, 1);
        w64(ir + 0x18, ev_base as u64);
        w64(ir + 0x10, erst as u64);
        w32(op, r32(op) | 1);
        for _ in 0..200 {
            if r32(op + 4) & 1 == 0 {
                break;
            }
            busy_wait_us(100);
        }
        let mut hc = Hc {
            pci,
            op,
            rt,
            db,
            ports,
            ctx,
            dcbaa,
            cmd,
            ev_base,
            ev_idx: 0,
            ev_cycle: 1,
            pending: VecDeque::new(),
            slot_mem: (0..=slots).map(|_| None).collect(),
            devs: Vec::new(),
            tag: 1,
            last_scan: 0,
        };
        if hcc1 & (1 << 3) != 0 {
            // port power control: switch every port on
            for p in 1..=ports {
                let sc = r32(hc.port(p));
                w32(hc.port(p), (sc & !PORT_RW1C) | PORT_PP);
            }
            busy_wait_us(20_000);
        }
        hc.last_scan = uptime_ms();
        Ok(hc)
    }

    fn port(&self, p: usize) -> usize {
        self.op + 0x400 + 0x10 * (p - 1)
    }

    // ------------------------------------------------------------ events and commands
    fn next_event(&mut self) -> Option<Event> {
        let a = self.ev_base + self.ev_idx * 16;
        let ctrl = r32(a + 12);
        if ctrl & 1 != self.ev_cycle {
            return None;
        }
        fence(Ordering::SeqCst);
        let (d0, d1, d2) = (r32(a), r32(a + 4), r32(a + 8));
        self.ev_idx += 1;
        if self.ev_idx == RING_TRBS {
            self.ev_idx = 0;
            self.ev_cycle ^= 1;
        }
        w64(self.rt + 0x20 + 0x18, (self.ev_base + self.ev_idx * 16) as u64 | (1 << 3));
        Some(Event {
            typ: (ctrl >> 10) & 0x3F,
            slot: (ctrl >> 24) as u8,
            ep: ((ctrl >> 16) & 0x1F) as u8,
            code: (d2 >> 24) as u8,
            residual: d2 & 0xFF_FFFF,
            ptr: d0 as u64 | (d1 as u64) << 32,
        })
    }

    /// Wait for an event matching `want`; others are kept for whoever waits for them.
    fn wait(&mut self, want: impl Fn(&Event) -> bool, ms: u64) -> Result<Event, String> {
        if let Some(i) = self.pending.iter().position(&want) {
            return Ok(self.pending.remove(i).unwrap());
        }
        let end = uptime_ms() + ms;
        loop {
            while let Some(e) = self.next_event() {
                if want(&e) {
                    return Ok(e);
                }
                if e.typ == EV_TRANSFER && self.pending.len() < 256 {
                    self.pending.push_back(e);
                }
            }
            if uptime_ms() > end {
                return Err("the USB device didn't answer".into());
            }
            crate::arch::spin_hint();
        }
    }

    fn command(&mut self, param: u64, ctrl: u32) -> Result<Event, String> {
        let ptr = self.cmd.push(param, 0, ctrl);
        w32(self.db, 0);
        let ev = self.wait(|e| e.typ == EV_COMMAND && e.ptr == ptr, 1500)?;
        if ev.code != CC_SUCCESS {
            return Err(format!("USB command {} failed (code {})", (ctrl >> 10) & 0x3F, ev.code));
        }
        Ok(ev)
    }

    fn mem(&mut self, slot: u8) -> &mut SlotMem {
        self.slot_mem[slot as usize].as_mut().expect("slot memory")
    }

    fn ring(&mut self, slot: u8, dci: u8) -> &mut Ring {
        let m = self.mem(slot);
        if dci == 1 {
            return &mut m.ep0;
        }
        let i = m.rings.iter().position(|r| r.0 == dci).expect("endpoint ring");
        &mut m.rings[i].1
    }

    fn doorbell(&self, slot: u8, dci: u8) {
        fence(Ordering::SeqCst);
        w32(self.db + slot as usize * 4, dci as u32);
    }

    // ------------------------------------------------------------ transfers
    /// A control transfer on endpoint 0. Returns the data stage (IN) contents.
    fn control(&mut self, slot: u8, rtype: u8, req: u8, value: u16, index: u16, len: u16, out: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let len = len.min(2048);
        let small = self.mem(slot).small;
        if let Some(d) = out {
            unsafe { core::ptr::copy_nonoverlapping(d.as_ptr(), small as *mut u8, d.len().min(len as usize)) };
        }
        let dir_in = rtype & 0x80 != 0;
        let trt = if len == 0 { 0 } else if dir_in { 3 } else { 2 };
        let setup = rtype as u64 | (req as u64) << 8 | (value as u64) << 16 | (index as u64) << 32 | (len as u64) << 48;
        let r = self.ring(slot, 1);
        r.push(setup, 8, (TRB_SETUP << 10) | (1 << 6) | (trt << 16));
        if len > 0 {
            r.push(small as u64, len as u32, (TRB_DATA << 10) | if dir_in { 1 << 16 } else { 0 });
        }
        r.push(0, 0, (TRB_STATUS << 10) | (1 << 5) | if len == 0 || !dir_in { 1 << 16 } else { 0 });
        self.doorbell(slot, 1);
        let ev = self.wait(|e| e.typ == EV_TRANSFER && e.slot == slot && e.ep == 1, 2000)?;
        if ev.code != CC_SUCCESS && ev.code != CC_SHORT {
            if ev.code == CC_STALL {
                self.recover(slot, 1, 0);
            }
            return Err(format!("USB request {req:#x} failed (code {})", ev.code));
        }
        let mut v = vec![0u8; if dir_in { len as usize } else { 0 }];
        unsafe { core::ptr::copy_nonoverlapping(small as *const u8, v.as_mut_ptr(), v.len()) };
        Ok(v)
    }

    /// A string descriptor as text ("" if the device has none or refuses).
    fn string(&mut self, slot: u8, idx: u8, lang: u16) -> String {
        if idx == 0 {
            return String::new();
        }
        let Ok(d) = self.control(slot, 0x80, 6, 0x0300 | idx as u16, lang, 255, None) else { return String::new() };
        let n = (d.first().copied().unwrap_or(0) as usize).min(d.len());
        let u: Vec<u16> = d.get(2..n).unwrap_or(&[]).chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&u).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string()
    }

    /// Restart a halted endpoint (and clear the halt on the device for bulk endpoints).
    fn recover(&mut self, slot: u8, dci: u8, ep_addr: u8) {
        let _ = self.command(0, (TRB_RESET_EP << 10) | (dci as u32) << 16 | (slot as u32) << 24);
        let deq = self.ring(slot, dci).dequeue_ptr();
        let _ = self.command(deq, (TRB_SET_DEQ << 10) | (dci as u32) << 16 | (slot as u32) << 24);
        if dci != 1 {
            let _ = self.control(slot, 0x02, 1, 0, ep_addr as u16, 0, None);
        }
    }

    /// One bulk (or interrupt) transfer; returns (completion code, bytes not transferred).
    fn bulk(&mut self, slot: u8, dci: u8, buf: usize, len: u32, ms: u64) -> Result<(u8, u32), String> {
        let ptr = self.ring(slot, dci).push(buf as u64, len & 0x1_FFFF, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2));
        self.doorbell(slot, dci);
        let ev = self.wait(|e| e.typ == EV_TRANSFER && e.slot == slot && e.ep == dci && e.ptr == ptr, ms)?;
        Ok((ev.code, ev.residual))
    }

    /// One SCSI command over bulk-only transport. Data moves through the slot's bounce buffer.
    fn bot(&mut self, m: &Msd, cdb: &[u8], len: u32, dir_in: bool) -> Result<u32, String> {
        let small = self.mem(m.slot).small;
        let buf = self.mem(m.slot).buf;
        let tag = self.tag;
        self.tag = self.tag.wrapping_add(1);
        let cbw = small + 2048;
        zero(cbw, 31);
        unsafe {
            let p = cbw as *mut u8;
            core::ptr::copy_nonoverlapping(b"USBC".as_ptr(), p, 4);
            core::ptr::copy_nonoverlapping(tag.to_le_bytes().as_ptr(), p.add(4), 4);
            core::ptr::copy_nonoverlapping(len.to_le_bytes().as_ptr(), p.add(8), 4);
            *p.add(12) = if dir_in { 0x80 } else { 0 };
            *p.add(13) = m.lun;
            *p.add(14) = cdb.len() as u8;
            core::ptr::copy_nonoverlapping(cdb.as_ptr(), p.add(15), cdb.len().min(16));
        }
        let (code, _) = self.bulk(m.slot, m.bulk_out, cbw, 31, 5000)?;
        if code == CC_STALL {
            self.recover(m.slot, m.bulk_out, m.ep_out);
            return Err("the drive refused the command".into());
        }
        let mut residue = 0;
        if len > 0 {
            let dci = if dir_in { m.bulk_in } else { m.bulk_out };
            let (code, left) = self.bulk(m.slot, dci, buf, len, 15_000)?;
            match code {
                CC_SUCCESS | CC_SHORT => residue = left,
                CC_STALL => self.recover(m.slot, dci, if dir_in { m.ep_in } else { m.ep_out }),
                c => return Err(format!("USB transfer failed (code {c})")),
            }
        }
        let csw = small + 2112;
        let mut code = self.bulk(m.slot, m.bulk_in, csw, 13, 5000)?.0;
        if code == CC_STALL {
            self.recover(m.slot, m.bulk_in, m.ep_in);
            code = self.bulk(m.slot, m.bulk_in, csw, 13, 5000)?.0;
        }
        if code != CC_SUCCESS && code != CC_SHORT {
            return Err(format!("no status from the drive (code {code})"));
        }
        let s = unsafe { core::slice::from_raw_parts(csw as *const u8, 13) };
        if &s[0..4] != b"USBS" || s[4..8] != tag.to_le_bytes() {
            return Err("the drive answered out of step".into());
        }
        match s[12] {
            0 => Ok(residue),
            1 => Err("check condition".into()),
            _ => Err("phase error".into()),
        }
    }

    fn scsi_in(&mut self, m: &Msd, cdb: &[u8], len: u32) -> Result<Vec<u8>, String> {
        let left = self.bot(m, cdb, len, true)?;
        let n = len.saturating_sub(left) as usize;
        let buf = self.mem(m.slot).buf;
        let mut v = vec![0u8; n];
        unsafe { core::ptr::copy_nonoverlapping(buf as *const u8, v.as_mut_ptr(), n) };
        Ok(v)
    }

    /// Sense key / ASC after a failed command.
    fn sense(&mut self, m: &Msd) -> (u8, u8) {
        match self.scsi_in(m, &[0x03, 0, 0, 0, 18, 0], 18) {
            Ok(s) if s.len() >= 13 => (s[2] & 0x0F, s[12]),
            _ => (0xFF, 0),
        }
    }

    // ------------------------------------------------------------ devices
    /// Bring up whatever is plugged into root port `p`.
    fn attach(&mut self, hc_index: usize, p: usize) -> Result<(), String> {
        let reg = self.port(p);
        let sc = r32(reg);
        if sc & PORT_CCS == 0 {
            return Ok(());
        }
        w32(reg, (sc & !PORT_RW1C) | (sc & (0x7F << 17)));
        if sc & PORT_PED == 0 {
            // USB 2 port: reset it to enable (USB 3 ports enable themselves)
            w32(reg, (sc & !PORT_RW1C) | PORT_PR);
            let mut done = false;
            for _ in 0..300 {
                if r32(reg) & PORT_PRC != 0 {
                    done = true;
                    break;
                }
                busy_wait_us(1000);
            }
            let sc = r32(reg);
            w32(reg, (sc & !PORT_RW1C) | PORT_PRC);
            if !done || r32(reg) & PORT_PED == 0 {
                return Err(format!("port {p} didn't enable"));
            }
            busy_wait_us(10_000);
        }
        let speed = ((r32(reg) >> 10) & 0xF) as u8;
        self.enumerate(hc_index, Loc { root: p, ..Loc::default() }, speed)
    }

    /// Address and configure a device at `loc` and start its driver.
    fn enumerate(&mut self, hc_index: usize, loc: Loc, speed: u8) -> Result<(), String> {
        let at = loc.describe();
        let slot = self.command(0, TRB_ENABLE_SLOT << 10)?.slot;
        if slot == 0 || slot as usize >= self.slot_mem.len() {
            return Err("no free USB slot".into());
        }
        if self.slot_mem[slot as usize].is_none() {
            let m = SlotMem { input: dma(33 * 64, 64)?, output: dma(32 * 64, 64)?, ep0: Ring::new()?, rings: Vec::new(), small: dma(4096, 4096)?, buf: dma(XFER, XFER)? };
            self.slot_mem[slot as usize] = Some(m);
        }
        let ctx = self.ctx;
        let (input, output) = {
            let m = self.mem(slot);
            m.ep0.reset();
            for r in m.rings.iter_mut() {
                r.1.reset();
            }
            zero(m.input, 33 * ctx);
            zero(m.output, 32 * ctx);
            (m.input, m.output)
        };
        unsafe { ((self.dcbaa + slot as usize * 8) as *mut u64).write_volatile(output as u64) };
        let mps0: u32 = match speed {
            SPEED_LS | SPEED_FS => 8,
            SPEED_HS => 64,
            _ => 512,
        };
        let ep0 = self.mem(slot).ep0.base as u64;
        put32(input + 4, 0b11);
        let slot_dw0 = loc.route | (speed as u32) << 20;
        let slot_dw2 = loc.tt_slot as u32 | (loc.tt_port as u32) << 8;
        put32(input + ctx, slot_dw0 | 1 << 27);
        put32(input + ctx + 4, (loc.root as u32) << 16);
        put32(input + ctx + 8, slot_dw2);
        put32(input + 2 * ctx + 4, 3 << 1 | 4 << 3 | mps0 << 16);
        put32(input + 2 * ctx + 8, ep0 as u32 | 1);
        put32(input + 2 * ctx + 12, (ep0 >> 32) as u32);
        put32(input + 2 * ctx + 16, 8);
        let generation = GEN.fetch_add(1, Ordering::Relaxed);
        let controller = format!("xHCI controller at {}", self.pci.location());
        self.devs.push(UsbDev { loc, slot, generation, name: format!("USB device on {at}"), kind: DevKind::Other, info: UsbInfo { location: at.clone(), speed, controller, ..UsbInfo::default() } });
        self.command(input as u64, (TRB_ADDRESS << 10) | (slot as u32) << 24)?;
        busy_wait_us(2000);
        let d8 = self.control(slot, 0x80, 6, 0x0100, 0, 8, None)?;
        if speed == SPEED_FS && d8[7] != 8 && matches!(d8[7], 16 | 32 | 64) {
            put32(input, 0);
            put32(input + 4, 0b10);
            put32(input + 2 * ctx + 4, 3 << 1 | 4 << 3 | (d8[7] as u32) << 16);
            self.command(input as u64, (TRB_EVAL_CTX << 10) | (slot as u32) << 24)?;
        }
        let dd = self.control(slot, 0x80, 6, 0x0100, 0, 18, None)?;
        let (vid, pid) = (u16::from_le_bytes([dd[8], dd[9]]), u16::from_le_bytes([dd[10], dd[11]]));
        let lang = self.control(slot, 0x80, 6, 0x0300, 0, 4, None).ok().filter(|d| d[0] >= 4).map(|d| u16::from_le_bytes([d[2], d[3]])).unwrap_or(0x0409);
        let strings = [dd[14], dd[15], dd[16]].map(|i| self.string(slot, i, lang));
        if let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot && d.generation == generation) {
            let i = &mut d.info;
            i.vid = vid;
            i.pid = pid;
            i.usb_version = u16::from_le_bytes([dd[2], dd[3]]);
            i.release = u16::from_le_bytes([dd[12], dd[13]]);
            i.class = (dd[4], dd[5], dd[6]);
            [i.manufacturer, i.product, i.serial] = strings;
        }
        // Wi-Fi dongles speak a vendor protocol: only known ones are claimed
        let wifi = super::usbwifi::claims(vid, pid);
        // look at every configuration: USB Ethernet adapters often offer the standard CDC
        // interface only in their second one
        let mut best: Option<(Iface, Vec<u8>)> = None;
        for index in 0..dd[17].clamp(1, 4) as u16 {
            let Ok(c9) = self.control(slot, 0x80, 6, 0x0200 | index, 0, 9, None) else { continue };
            let total = u16::from_le_bytes([c9[2], c9[3]]).clamp(9, 1024);
            let Ok(cfg) = self.control(slot, 0x80, 6, 0x0200 | index, 0, total, None) else { continue };
            if index == 0 {
                let ifs = interfaces(&cfg);
                let ma = cfg.get(8).copied().unwrap_or(0) as u32 * if speed >= 4 { 8 } else { 2 };
                if let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot && d.generation == generation) {
                    d.info.interfaces = ifs;
                    d.info.max_power_ma = ma;
                }
            }
            if let Some(f) = parse_config(&cfg, wifi).into_iter().next() {
                if best.as_ref().is_none_or(|b| f.class.rank() < b.0.class.rank()) {
                    best = Some((f, cfg));
                }
            }
        }
        let (chosen, cfg) = match best {
            Some(b) => (Some(b.0), b.1),
            None => (None, Vec::new()),
        };
        let Some(chosen) = chosen else {
            match super::usbwifi::lookup(vid, pid) {
                // a Wi-Fi dongle whose chip has no driver yet: say what it is
                Some((name, chip)) => crate::klog!("usb: Wi-Fi adapter {name} ({vid:04x}:{pid:04x}) on {at}: {} isn't supported yet", chip.label()),
                None => crate::klog!("usb: {vid:04x}:{pid:04x} on {at}: nothing GH.OS.T drives (class {:02x})", dd[4]),
            }
            if let Some(d) = self.devs.last_mut() {
                d.name = format!("USB device {vid:04x}:{pid:04x}");
            }
            return Ok(());
        };
        self.control(slot, 0x00, 9, cfg[5] as u16, 0, 0, None)?;
        // hubs: the slot context says how many ports they have and how fast their translator is
        let (mut hub_dw0, mut hub_dw1, mut hub_dw2, mut hub_ports) = (0u32, 0u32, 0u32, 0u8);
        if chosen.class == Class::Hub {
            let ss = speed >= 4;
            let hd = self.control(slot, 0xA0, 6, if ss { 0x2A00 } else { 0x2900 }, 0, 12, None)?;
            hub_ports = hd.get(2).copied().unwrap_or(0).min(15);
            let chars = u16::from_le_bytes([hd.get(3).copied().unwrap_or(0), hd.get(4).copied().unwrap_or(0)]);
            hub_dw0 = 1 << 26 | if dd[6] == 2 { 1 << 25 } else { 0 };
            hub_dw1 = (hub_ports as u32) << 24;
            hub_dw2 = if speed == SPEED_HS { ((chars >> 5) & 3) as u32 } else { 0 } << 16;
            if ss {
                let _ = self.control(slot, 0x20, 12, loc.depth as u16, 0, 0, None); // SET_HUB_DEPTH
            }
        }
        // configure the interface's endpoints
        let mut max_dci = 1u8;
        put32(input, 0);
        let mut add = 1u32;
        for ep in &chosen.eps {
            let dci = ep.dci();
            max_dci = max_dci.max(dci);
            add |= 1 << dci;
            let ring_base = {
                let m = self.mem(slot);
                if !m.rings.iter().any(|r| r.0 == dci) {
                    m.rings.push((dci, Ring::new()?));
                }
                let i = m.rings.iter().position(|r| r.0 == dci).unwrap();
                m.rings[i].1.reset();
                m.rings[i].1.base as u64
            };
            let e = input + (dci as usize + 1) * ctx;
            zero(e, ctx);
            let (typ, interval) = match (ep.attr & 3, ep.addr & 0x80 != 0) {
                (2, false) => (2u32, 0u32),
                (2, true) => (6, 0),
                (3, true) => (7, interval_exp(speed, ep.interval)),
                (3, false) => (3, interval_exp(speed, ep.interval)),
                _ => continue,
            };
            put32(e, interval << 16);
            put32(e + 4, 3 << 1 | typ << 3 | (ep.mps as u32 & 0x7FF) << 16);
            put32(e + 8, ring_base as u32 | 1);
            put32(e + 12, (ring_base >> 32) as u32);
            put32(e + 16, if typ == 7 || typ == 3 { 8 | (ep.mps as u32) << 16 } else { 3072 });
        }
        put32(input + 4, add);
        put32(input + ctx, slot_dw0 | hub_dw0 | (max_dci as u32) << 27);
        put32(input + ctx + 4, (loc.root as u32) << 16 | hub_dw1);
        put32(input + ctx + 8, slot_dw2 | hub_dw2);
        self.command(input as u64, (TRB_CONFIG_EP << 10) | (slot as u32) << 24)?;
        let iface = chosen.number as u16;
        let kind = match chosen.class {
            Class::Storage => {
                let i = chosen.eps.iter().find(|e| e.attr & 3 == 2 && e.addr & 0x80 != 0).ok_or("no bulk IN endpoint")?;
                let o = chosen.eps.iter().find(|e| e.attr & 3 == 2 && e.addr & 0x80 == 0).ok_or("no bulk OUT endpoint")?;
                let m = Msd { slot, bulk_in: i.dci(), bulk_out: o.dci(), ep_in: i.addr, ep_out: o.addr, lun: 0 };
                if super::usbwifi::is_driver_disc(vid, pid) {
                    crate::klog!("usb: {vid:04x}:{pid:04x} on {at} is a Wi-Fi dongle posing as a disc with drivers, ejecting that");
                    let _ = self.bot(&m, &[0x1E, 0, 0, 0, 0, 0], 0, false); // the disc may be removed
                    let _ = self.bot(&m, &[0x1B, 0, 0, 0, 2, 0], 0, false); // eject it
                    DevKind::Storage { disk: None }
                } else {
                    let disk = self.open_disk(hc_index, generation, &m, vid, pid);
                    if let Err(e) = &disk {
                        crate::klog!("usb: drive {vid:04x}:{pid:04x} on {at}: {e}");
                    }
                    DevKind::Storage { disk: disk.ok() }
                }
            }
            Class::Keyboard => {
                let _ = self.control(slot, 0x21, 0x0B, 0, iface, 0, None); // boot protocol
                let _ = self.control(slot, 0x21, 0x0A, 0, iface, 0, None); // report only on change
                let dci = chosen.eps.iter().find(|e| e.attr & 3 == 3 && e.addr & 0x80 != 0).ok_or("no interrupt endpoint")?.dci();
                let small = self.mem(slot).small;
                for k in 0..HID_QUEUE {
                    self.bulk_queue(slot, dci, hid_buf(small, k), 8);
                }
                crate::klog!("usb: keyboard {vid:04x}:{pid:04x} on {at}");
                DevKind::Keyboard { dci, last: [0; 8], set1: Set1::default(), repeat: None, next: 0 }
            }
            Class::Mouse => {
                let ep = chosen.eps.iter().find(|e| e.attr & 3 == 3 && e.addr & 0x80 != 0).ok_or("no interrupt endpoint")?;
                let (dci, len) = (ep.dci(), (ep.mps as u32).clamp(4, 64));
                let rd = self.control(slot, 0x81, 6, 0x2200, iface, chosen.report_len.clamp(16, 1024), None).unwrap_or_default();
                let desc = crate::drivers::hid::parse(&rd);
                let layout = crate::drivers::hid::mouse_layout(&desc);
                if layout.is_none() {
                    let _ = self.control(slot, 0x21, 0x0B, 0, iface, 0, None); // boot protocol: buttons, x, y
                }
                let _ = self.control(slot, 0x21, 0x0A, 0, iface, 0, None);
                let small = self.mem(slot).small;
                for k in 0..HID_QUEUE {
                    self.bulk_queue(slot, dci, hid_buf(small, k), len);
                }
                crate::klog!("usb: mouse {vid:04x}:{pid:04x} on {at}");
                DevKind::Mouse { dci, len, ids: desc.uses_ids && layout.is_some(), layout, next: 0 }
            }
            Class::Hub => {
                let ss = speed >= 4;
                for port in 1..=hub_ports as u16 {
                    let _ = self.control(slot, 0x23, 3, 8, port, 0, None); // PORT_POWER
                }
                busy_wait_us(150_000);
                crate::klog!("usb: {}hub {vid:04x}:{pid:04x} with {hub_ports} ports on {at}", if ss { "USB 3 " } else { "" });
                DevKind::Hub { ports: hub_ports, ss, speed }
            }
            Class::Wifi => {
                let pipes = |typ: u8, dir: u8| chosen.eps.iter().filter(move |e| e.attr & 3 == typ && e.addr & 0x80 == dir).map(|e| Pipe { dci: e.dci(), addr: e.addr, mps: e.mps.max(1) as usize });
                let bulk_outs = pipes(2, 0).count();
                if pipes(2, 0x80).count() == 0 || bulk_outs == 0 {
                    return Err("no bulk endpoints".into());
                }
                let link = UsbLink {
                    hc: hc_index,
                    slot,
                    generation,
                    ins: pipes(2, 0x80).chain(pipes(3, 0x80)).collect(),
                    outs: pipes(2, 0).chain(pipes(3, 0)).collect(),
                    bulk_outs,
                    vid,
                    pid,
                    speed,
                };
                crate::klog!("usb: Wi-Fi adapter {vid:04x}:{pid:04x} on {at}");
                NEW_WIFI.lock().push(link);
                DevKind::Wifi
            }
            Class::Ecm | Class::Ncm | Class::Rndis => {
                let i = chosen.eps.iter().find(|e| e.attr & 3 == 2 && e.addr & 0x80 != 0).ok_or("no bulk IN endpoint")?;
                let o = chosen.eps.iter().find(|e| e.attr & 3 == 2 && e.addr & 0x80 == 0).ok_or("no bulk OUT endpoint")?;
                let (bin, bout, mps) = (i.dci(), o.dci(), o.mps.max(64) as usize);
                let r = self.net_setup(slot, &chosen, bin);
                match r {
                    Ok(mac) => {
                        let what = match chosen.class {
                            Class::Rndis => "phone (RNDIS)",
                            Class::Ncm => "USB Ethernet (NCM)",
                            _ => "USB Ethernet (ECM)",
                        };
                        crate::klog!("usb: {what} {vid:04x}:{pid:04x} on {at}, {}", crate::net::fmt_mac(mac));
                        let nic = UsbNic { hc: hc_index, slot, generation, kind: chosen.class, bulk_in: bin, bulk_out: bout, mps, mac, queue: VecDeque::new(), seq: 0 };
                        crate::net::attach(NET_ID, alloc::format!("{what} {vid:04x}:{pid:04x}"), false, Box::new(nic));
                        DevKind::Net
                    }
                    Err(e) => {
                        crate::klog!("usb: network adapter {vid:04x}:{pid:04x} on {at}: {e}");
                        DevKind::Other
                    }
                }
            }
        };
        let is_hub = matches!(kind, DevKind::Hub { .. });
        if let Some(d) = self.devs.iter_mut().find(|d| d.slot == slot && d.generation == generation) {
            if !matches!(kind, DevKind::Other) {
                d.info.function = chosen.class.label().into();
            }
            d.kind = kind;
            d.name = format!("USB {} {vid:04x}:{pid:04x}", chosen.class.label());
        }
        if is_hub {
            self.scan_hub(hc_index, slot);
        }
        Ok(())
    }

    /// Get a USB network function talking; returns its MAC address. RX starts here.
    fn net_setup(&mut self, slot: u8, f: &Iface, bulk_in: u8) -> Result<[u8; 6], String> {
        let comm = f.number as u16;
        let mut mac = [0u8; 6];
        match f.class {
            Class::Ecm | Class::Ncm => {
                // the data interface's endpoints live in an alternate setting
                if f.data_alt != 0 {
                    self.control(slot, 0x01, 11, f.data_alt as u16, f.data_iface as u16, 0, None)?;
                }
                if f.mac_str != 0 {
                    let d = self.control(slot, 0x80, 6, 0x0300 | f.mac_str as u16, 0x0409, 64, None)?;
                    let hex: Vec<u8> = d.get(2..).unwrap_or(&[]).chunks(2).map(|c| c[0]).take(12).collect();
                    for (k, m) in mac.iter_mut().enumerate() {
                        let pair = core::str::from_utf8(hex.get(k * 2..k * 2 + 2).unwrap_or(b"00")).unwrap_or("00");
                        *m = u8::from_str_radix(pair, 16).unwrap_or(0);
                    }
                }
                if f.class == Class::Ncm {
                    // 16-bit NTBs of at most 16 KiB
                    let _ = self.control(slot, 0x21, 0x86, 0, comm, 4, Some(&16384u32.to_le_bytes()));
                }
                // directed, broadcast and all multicast frames
                let _ = self.control(slot, 0x21, 0x43, 0x0E, comm, 0, None);
            }
            Class::Rndis => {
                let init = rndis_msg(2, 1, &[1, 0, 0x4000], &[]);
                self.rndis(slot, comm, &init)?;
                // a query carries an (empty) 48-byte input buffer, as Linux sends it: some
                // devices refuse a query whose buffer offset points past the message
                let q = rndis_msg(4, 2, &[0x0101_0101, 48, 20, 0], &[0; 48]);
                let r = self.rndis(slot, comm, &q)?;
                let len = u32::from_le_bytes(r[16..20].try_into().unwrap()) as usize;
                let off = 8 + u32::from_le_bytes(r[20..24].try_into().unwrap()) as usize;
                if len >= 6 && off + 6 <= r.len() {
                    mac.copy_from_slice(&r[off..off + 6]);
                }
                let set = rndis_msg(5, 3, &[0x0001_010E, 4, 20, 0], &0x0000_000Fu32.to_le_bytes());
                self.rndis(slot, comm, &set)?;
            }
            _ => return Err("not a network function".into()),
        }
        if mac == [0; 6] {
            let r = crate::net::rng::u64().to_le_bytes();
            mac = [0x02, r[0], r[1], r[2], r[3], r[4]];
        }
        let buf = self.mem(slot).buf;
        self.bulk_queue(slot, bulk_in, buf, NET_RX as u32);
        Ok(mac)
    }

    /// One RNDIS control message and its reply.
    fn rndis(&mut self, slot: u8, iface: u16, msg: &[u8]) -> Result<Vec<u8>, String> {
        self.control(slot, 0x21, 0, 0, iface, msg.len() as u16, Some(msg))?;
        for _ in 0..50 {
            busy_wait_us(2000);
            if let Ok(r) = self.control(slot, 0xA1, 1, 0, iface, 1024, None) {
                if r.len() >= 16 && u32::from_le_bytes(r[0..4].try_into().unwrap()) & 0x8000_0000 != 0 {
                    let status = u32::from_le_bytes(r[12..16].try_into().unwrap());
                    if status != 0 {
                        return Err(format!("RNDIS request refused ({status:#x})"));
                    }
                    return Ok(r);
                }
            }
        }
        Err("no RNDIS reply".into())
    }

    /// Look at a hub's ports: bring up new devices, drop unplugged ones.
    fn scan_hub(&mut self, hc_index: usize, hub: u8) {
        let Some(h) = self.devs.iter().find(|d| d.slot == hub) else { return };
        let DevKind::Hub { ports, ss, speed } = h.kind else { return };
        let hl = h.loc;
        for port in 1..=ports {
            let Ok(st) = self.control(hub, 0xA3, 0, 0, port as u16, 4, None) else { continue };
            let status = u16::from_le_bytes([st[0], st[1]]);
            let change = u16::from_le_bytes([st[2], st[3]]);
            // acknowledge every change bit we saw (connection, enable, reset, link state...)
            for (bit, feature) in [(0, 16u16), (1, 17), (4, 20), (5, 29), (6, 25), (7, 26)] {
                if change & (1 << bit) != 0 {
                    let _ = self.control(hub, 0x23, 1, feature, port as u16, 0, None);
                }
            }
            let connected = status & 1 != 0;
            let present = self.devs.iter().any(|d| d.loc.parent == hub && d.loc.hub_port == port);
            if connected && !present {
                match self.hub_attach(hc_index, hub, hl, ss, speed, port) {
                    Ok(()) => plug_sound(true),
                    Err(e) => crate::klog!("usb: hub port {}.{port}: {e}", hl.root),
                }
            } else if !connected && present {
                self.detach_where(|d| d.loc.parent == hub && d.loc.hub_port == port);
                plug_sound(false);
            }
        }
    }

    fn hub_attach(&mut self, hc_index: usize, hub: u8, hl: Loc, ss: bool, hub_speed: u8, port: u8) -> Result<(), String> {
        let _ = self.control(hub, 0x23, 3, 4, port as u16, 0, None)?; // PORT_RESET
        let mut status = 0u16;
        let mut done = false;
        for _ in 0..50 {
            busy_wait_us(10_000);
            let st = self.control(hub, 0xA3, 0, 0, port as u16, 4, None)?;
            status = u16::from_le_bytes([st[0], st[1]]);
            let change = u16::from_le_bytes([st[2], st[3]]);
            if change & (1 << 4) != 0 || (status & (1 << 4) == 0 && status & 2 != 0) {
                done = true;
                break;
            }
        }
        let _ = self.control(hub, 0x23, 1, 20, port as u16, 0, None); // C_PORT_RESET
        if !done || status & 2 == 0 {
            return Err("port didn't enable after reset".into());
        }
        busy_wait_us(10_000);
        let speed = if ss {
            4
        } else if status & (1 << 9) != 0 {
            SPEED_LS
        } else if status & (1 << 10) != 0 {
            SPEED_HS
        } else {
            SPEED_FS
        };
        let mut loc = Loc {
            root: hl.root,
            route: hl.route | ((port.min(15) as u32) << (4 * hl.depth as u32)),
            depth: hl.depth + 1,
            parent: hub,
            hub_port: port,
            tt_slot: hl.tt_slot,
            tt_port: hl.tt_port,
        };
        if hub_speed == SPEED_HS && (speed == SPEED_LS || speed == SPEED_FS) {
            loc.tt_slot = hub;
            loc.tt_port = port;
        }
        if loc.depth > 5 {
            return Err("too many hubs in a row".into());
        }
        self.enumerate(hc_index, loc, speed)
    }

    /// Queue a transfer without waiting (HID reports).
    fn bulk_queue(&mut self, slot: u8, dci: u8, buf: usize, len: u32) {
        self.ring(slot, dci).push(buf as u64, len, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2));
        self.doorbell(slot, dci);
    }

    fn open_disk(&mut self, hc_index: usize, generation: u64, m: &Msd, vid: u16, pid: u16) -> Result<u32, String> {
        let inq = self.scsi_in(m, &[0x12, 0, 0, 0, 36, 0], 36)?;
        if inq.len() < 36 || inq[0] & 0x1F != 0 {
            return Err("not a disk (or no medium)".into());
        }
        let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
        let model = format!("{} {}", text(&inq[8..16]), text(&inq[16..32])).trim().to_string();
        // wait for the medium (card readers without a card answer "not present")
        let mut ready = false;
        for _ in 0..20 {
            if self.bot(m, &[0; 6], 0, false).is_ok() {
                ready = true;
                break;
            }
            let (key, asc) = self.sense(m);
            if key == 2 && asc == 0x3A {
                return Err(format!("{model}: no medium"));
            }
            busy_wait_us(100_000);
        }
        if !ready {
            return Err(format!("{model}: never became ready"));
        }
        let cap = self.scsi_in(m, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8)?;
        if cap.len() < 8 {
            return Err("no capacity".into());
        }
        let mut last = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]) as u64;
        let mut bsize = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
        if last == 0xFFFF_FFFF {
            let c16 = self.scsi_in(m, &[0x9E, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0], 32)?;
            if c16.len() >= 12 {
                last = u64::from_be_bytes(c16[0..8].try_into().unwrap());
                bsize = u32::from_be_bytes(c16[8..12].try_into().unwrap());
            }
        }
        if !(512..=4096).contains(&bsize) || !bsize.is_power_of_two() {
            return Err(format!("unsupported block size {bsize}"));
        }
        // MODE SENSE(6), all pages: the write-protect bit is in the header's device byte
        let write_protected = self.scsi_in(m, &[0x1A, 0, 0x3F, 0, 192, 0], 192).is_ok_and(|h| h.len() >= 4 && h[2] & 0x80 != 0);
        let disk = UsbDisk { hc: hc_index, generation, m: *m, blocks: last + 1, bsize, model: if model.is_empty() { format!("USB drive {vid:04x}:{pid:04x}") } else { model }, removable: inq[1] & 0x80 != 0, write_protected };
        let wp = if write_protected { " (write-protected)" } else { "" };
        crate::klog!("usb: drive {} on slot {}: {} x {} B{wp}", disk.model, m.slot, disk.blocks, bsize);
        Ok(storage::register(Box::new(disk)))
    }

    /// Remove matching devices and everything behind them (hubs take their children along).
    fn detach_where(&mut self, f: impl Fn(&UsbDev) -> bool) {
        let mut gone: Vec<u8> = self.devs.iter().filter(|d| f(d)).map(|d| d.slot).collect();
        loop {
            let more: Vec<u8> = self.devs.iter().filter(|d| gone.contains(&d.loc.parent) && !gone.contains(&d.slot)).map(|d| d.slot).collect();
            if more.is_empty() {
                break;
            }
            gone.extend(more);
        }
        while let Some(i) = self.devs.iter().position(|d| gone.contains(&d.slot)) {
            let d = self.devs.remove(i);
            match d.kind {
                DevKind::Storage { disk: Some(id) } => storage::unregister(id),
                DevKind::Net => crate::net::detach(NET_ID),
                DevKind::Wifi => GONE_WIFI.lock().push(d.generation),
                _ => {}
            }
            crate::klog!("usb: {} unplugged", d.name);
            let _ = self.command(0, (TRB_DISABLE_SLOT << 10) | (d.slot as u32) << 24);
            unsafe { ((self.dcbaa + d.slot as usize * 8) as *mut u64).write_volatile(0) };
            self.pending.retain(|e| e.slot != d.slot);
        }
    }

    /// Look for plugged / unplugged devices.
    fn scan_ports(&mut self, hc_index: usize) {
        for p in 1..=self.ports {
            let sc = r32(self.port(p));
            let present = self.devs.iter().any(|d| d.loc.parent == 0 && d.loc.root == p);
            if sc & PORT_CSC != 0 {
                w32(self.port(p), (sc & !PORT_RW1C) | PORT_CSC);
            }
            if sc & PORT_CCS != 0 && !present {
                match self.attach(hc_index, p) {
                    Ok(()) => plug_sound(true),
                    Err(e) => crate::klog!("usb: port {p}: {e}"),
                }
            } else if sc & PORT_CCS == 0 && present {
                self.detach_where(|d| d.loc.parent == 0 && d.loc.root == p);
                plug_sound(false);
            }
        }
        let hubs: Vec<u8> = self.devs.iter().filter(|d| matches!(d.kind, DevKind::Hub { .. })).map(|d| d.slot).collect();
        for h in hubs {
            if self.devs.iter().any(|d| d.slot == h) {
                self.scan_hub(hc_index, h);
            }
        }
    }

    /// HID: handle finished reports and queue the next ones; key repeat.
    fn poll_hid(&mut self, out: &mut Vec<InputEvent>) {
        while let Some(e) = self.next_event() {
            if e.typ == EV_TRANSFER && self.pending.len() < 256 {
                self.pending.push_back(e);
            }
        }
        let now = uptime_ms();
        for i in 0..self.devs.len() {
            let slot = self.devs[i].slot;
            let dci = match &self.devs[i].kind {
                DevKind::Keyboard { dci, .. } | DevKind::Mouse { dci, .. } => *dci,
                _ => continue,
            };
            let mut any = false;
            // every finished report, oldest first (completions come back in queue order)
            while let Some(pos) = self.pending.iter().position(|e| e.slot == slot && e.ep == dci) {
                any = true;
                let ev = self.pending.remove(pos).unwrap();
                let small = self.mem(slot).small;
                let k = match &self.devs[i].kind {
                    DevKind::Keyboard { next, .. } | DevKind::Mouse { next, .. } => *next,
                    _ => 0,
                };
                let buf = hid_buf(small, k);
                let data: Vec<u8> = unsafe { core::slice::from_raw_parts(buf as *const u8, 64) }.to_vec();
                let ok = ev.code == CC_SUCCESS || ev.code == CC_SHORT;
                let len = match &mut self.devs[i].kind {
                    DevKind::Keyboard { last, set1, repeat, next, .. } => {
                        *next = (*next + 1) % HID_QUEUE;
                        if ok && data[2] != 1 {
                            keyboard_report(last, set1, repeat, &data[..8], now, out);
                        }
                        8
                    }
                    DevKind::Mouse { len, layout, ids, next, .. } => {
                        *next = (*next + 1) % HID_QUEUE;
                        if ok {
                            let got = (*len).saturating_sub(ev.residual) as usize;
                            let rep = &data[..got.min(data.len())];
                            match layout {
                                Some(l) => {
                                    let (rid, body) = if *ids { (rep.first().copied().unwrap_or(0), rep.get(1..).unwrap_or(&[])) } else { (0, rep) };
                                    if rid == l.report_id {
                                        let (dx, dy, wheel, buttons) = crate::drivers::hid::decode_mouse(l, body);
                                        out.push(InputEvent::Mouse { dx, dy, wheel, buttons });
                                    }
                                }
                                None if rep.len() >= 3 => {
                                    let wheel = rep.get(3).map(|&w| w as i8 as i32).unwrap_or(0);
                                    out.push(InputEvent::Mouse { dx: rep[1] as i8 as i32, dy: rep[2] as i8 as i32, wheel, buttons: rep[0] & 7 });
                                }
                                None => {}
                            }
                        }
                        *len
                    }
                    _ => break,
                };
                if ev.code == CC_STALL {
                    self.recover(slot, dci, 0);
                }
                // the buffer just read goes back to the end of the queue
                self.bulk_queue(slot, dci, buf, len);
            }
            if !any {
                if let DevKind::Keyboard { repeat: Some((code, at)), set1, .. } = &mut self.devs[i].kind {
                    if now >= *at {
                        *at = now + 33;
                        feed_usage(set1, *code, true, out);
                    }
                }
            }
        }
    }
}

/// xHCI interval exponent (period = 2^n x 125 us) from an endpoint's bInterval.
fn interval_exp(speed: u8, b: u8) -> u32 {
    match speed {
        SPEED_LS | SPEED_FS => {
            let frames = (b.max(1) as u32) * 8;
            (31 - frames.leading_zeros()).clamp(3, 10)
        }
        _ => (b.clamp(1, 16) - 1) as u32,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Class {
    Wifi,
    Storage,
    Keyboard,
    Mouse,
    Hub,
    Ecm,
    Ncm,
    Rndis,
}

impl Class {
    /// Which interface wins when a device (or its configurations) offer several.
    fn rank(self) -> u8 {
        match self {
            Class::Wifi => 0,
            Class::Storage => 1,
            Class::Ncm => 2,
            Class::Ecm => 3,
            Class::Rndis => 4,
            Class::Keyboard => 5,
            Class::Mouse => 6,
            Class::Hub => 7,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Class::Storage => "drive",
            Class::Keyboard => "keyboard",
            Class::Mouse => "mouse",
            Class::Hub => "hub",
            Class::Wifi => "Wi-Fi adapter",
            Class::Ecm | Class::Ncm | Class::Rndis => "network adapter",
        }
    }
}

struct Ep {
    addr: u8,
    attr: u8,
    mps: u16,
    interval: u8,
}

impl Ep {
    fn dci(&self) -> u8 {
        (self.addr & 0x0F) * 2 + (self.addr >> 7)
    }
}

struct Iface {
    number: u8,
    class: Class,
    eps: Vec<Ep>,
    report_len: u16,
    /// CDC: the data interface and the alternate setting that has the bulk endpoints.
    data_iface: u8,
    data_alt: u8,
    /// CDC-ECM/NCM: string descriptor holding the MAC address.
    mac_str: u8,
}

/// (number, class, subclass, protocol) of every interface's first alternate setting.
fn interfaces(c: &[u8]) -> Vec<(u8, u8, u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 <= c.len() {
        let len = c[i] as usize;
        if len < 2 || i + len > c.len() {
            break;
        }
        if c[i + 1] == 4 && len >= 9 && c[i + 3] == 0 {
            out.push((c[i + 2], c[i + 5], c[i + 6], c[i + 7]));
        }
        i += len;
    }
    out
}

/// Interfaces GH.OS.T can drive, best first (a drive before a keyboard before a mouse).
/// `wifi`: the device is a known Wi-Fi dongle, whose vendor-specific interface is wanted.
fn parse_config(c: &[u8], wifi: bool) -> Vec<Iface> {
    let mut out: Vec<Iface> = Vec::new();
    let mut cur: Option<Iface> = None;
    // CDC data interface being read: (index in `out` of its network function, iface, alt)
    let mut data: Option<(usize, u8, u8)> = None;
    let mut i = 0;
    while i + 2 <= c.len() {
        let len = c[i] as usize;
        if len < 2 || i + len > c.len() {
            break;
        }
        let d = &c[i..i + len];
        match d[1] {
            4 if len >= 9 => {
                if let Some(f) = cur.take() {
                    out.push(f);
                }
                if d[5] == 0x0A {
                    // CDC data interface: belongs to the network function just before it
                    let net = out.iter().rposition(|f| matches!(f.class, Class::Ecm | Class::Ncm | Class::Rndis));
                    data = net.map(|n| (n, d[2], d[3]));
                    i += len;
                    continue;
                }
                data = None;
                let class = match (d[5], d[6], d[7]) {
                    (0xFF, _, _) if wifi => Some(Class::Wifi),
                    (8, 1..=6, 0x50) => Some(Class::Storage),
                    (3, 1, 1) => Some(Class::Keyboard),
                    (3, _, 2) => Some(Class::Mouse),
                    (9, _, _) => Some(Class::Hub),
                    (2, 6, _) => Some(Class::Ecm),
                    (2, 0x0D, _) => Some(Class::Ncm),
                    (2, 2, 0xFF) | (0xE0, 1, 3) | (0xEF, 4, 1) => Some(Class::Rndis),
                    _ => None,
                };
                cur = class.map(|class| Iface { number: d[2], class, eps: Vec::new(), report_len: 0, data_iface: d[2], data_alt: 0, mac_str: 0 });
            }
            0x21 if len >= 9 => {
                if let Some(f) = cur.as_mut() {
                    f.report_len = u16::from_le_bytes([d[7], d[8]]);
                }
            }
            0x24 if len >= 4 && d[2] == 0x0F => {
                // CDC Ethernet networking functional descriptor
                if let Some(f) = cur.as_mut() {
                    f.mac_str = d[3];
                }
            }
            5 if len >= 7 => {
                let ep = Ep { addr: d[2], attr: d[3], mps: u16::from_le_bytes([d[4], d[5]]) & 0x7FF, interval: d[6] };
                if let Some(f) = cur.as_mut() {
                    f.eps.push(ep);
                } else if let Some((n, iface, alt)) = data {
                    if ep.attr & 3 == 2 {
                        let f = &mut out[n];
                        if f.data_alt != alt || f.data_iface != iface {
                            f.eps.retain(|e| e.attr & 3 != 2);
                        }
                        f.data_iface = iface;
                        f.data_alt = alt;
                        f.eps.push(ep);
                    }
                }
            }
            _ => {}
        }
        i += len;
    }
    if let Some(f) = cur.take() {
        out.push(f);
    }
    // a network function is only usable with its bulk endpoints
    out.retain(|f| !matches!(f.class, Class::Ecm | Class::Ncm | Class::Rndis) || f.eps.iter().filter(|e| e.attr & 3 == 2).count() >= 2);
    out.sort_by_key(|f| f.class.rank());
    out
}

// ---------------------------------------------------------------- keyboards
/// HID usage -> scancode set 1 (0x100 = E0 prefix), for usages 0x00..0x65.
const USAGE_SET1: [u16; 0x66] = [
    0, 0, 0, 0, 0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, // 00-0F
    0x32, 0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, 0x02, 0x03, // 10-1F
    0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x1C, 0x01, 0x0E, 0x0F, 0x39, 0x0C, 0x0D, 0x1A, // 20-2F
    0x1B, 0x2B, 0x2B, 0x27, 0x28, 0x29, 0x33, 0x34, 0x35, 0x3A, 0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, // 30-3F
    0x41, 0x42, 0x43, 0x44, 0x57, 0x58, 0x137, 0x46, 0, 0x152, 0x147, 0x149, 0x153, 0x14F, 0x151, 0x14D, // 40-4F
    0x14B, 0x150, 0x148, 0x45, 0x135, 0x37, 0x4A, 0x4E, 0x11C, 0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, // 50-5F
    0x48, 0x49, 0x52, 0x53, 0x56, 0x15D, // 60-65
];
/// Modifier bits: left ctrl, shift, alt, GUI, right ctrl, shift, alt, GUI.
const MOD_SET1: [u16; 8] = [0x1D, 0x2A, 0x38, 0x15B, 0x11D, 0x36, 0x138, 0x15C];

fn feed_code(set1: &mut Set1, code: u16, press: bool, out: &mut Vec<InputEvent>) {
    if code == 0 {
        return;
    }
    if code & 0x100 != 0 {
        set1.feed(0xE0, out);
    }
    set1.feed((code & 0x7F) as u8 | if press { 0 } else { 0x80 }, out);
}

fn feed_usage(set1: &mut Set1, usage: u8, press: bool, out: &mut Vec<InputEvent>) {
    if let Some(&code) = USAGE_SET1.get(usage as usize) {
        feed_code(set1, code, press, out);
    }
}

/// Turn the difference between two boot keyboard reports into key presses and releases.
fn keyboard_report(last: &mut [u8; 8], set1: &mut Set1, repeat: &mut Option<(u8, u64)>, rep: &[u8], now: u64, out: &mut Vec<InputEvent>) {
    for (bit, &code) in MOD_SET1.iter().enumerate() {
        let (was, is) = (last[0] >> bit & 1 != 0, rep[0] >> bit & 1 != 0);
        if was != is {
            feed_code(set1, code, is, out);
        }
    }
    for &u in &last[2..8] {
        if u > 3 && !rep[2..8].contains(&u) {
            feed_usage(set1, u, false, out);
            if repeat.is_some_and(|r| r.0 == u) {
                *repeat = None;
            }
        }
    }
    for &u in &rep[2..8] {
        if u > 3 && !last[2..8].contains(&u) {
            feed_usage(set1, u, true, out);
            // Caps Lock and the like don't repeat
            *repeat = if u == 0x39 || u == 0x53 || u == 0x47 { None } else { Some((u, now + 500)) };
        }
    }
    last.copy_from_slice(&rep[..8]);
}

// ---------------------------------------------------------------- disks
struct UsbDisk {
    hc: usize,
    generation: u64,
    m: Msd,
    blocks: u64,
    bsize: u32,
    model: String,
    removable: bool,
    write_protected: bool,
}

impl UsbDisk {
    fn rw(&mut self, lba: u64, count: u32, buf: *mut u8, write: bool) -> Result<(), String> {
        if write && self.write_protected {
            return Err("the drive is write-protected".into());
        }
        let mut hcs = HCS.lock();
        let hc = hcs.get_mut(self.hc).ok_or("USB controller gone")?;
        if !hc.devs.iter().any(|d| d.slot == self.m.slot && d.generation == self.generation) {
            return Err("the USB drive was unplugged".into());
        }
        let per = (XFER as u32 / self.bsize).max(1);
        let mut done = 0u32;
        while done < count {
            let n = (count - done).min(per);
            let at = lba + done as u64;
            let bytes = n as usize * self.bsize as usize;
            let bounce = hc.mem(self.m.slot).buf;
            let src = unsafe { buf.add(done as usize * self.bsize as usize) };
            if write {
                unsafe { core::ptr::copy_nonoverlapping(src, bounce as *mut u8, bytes) };
            }
            let op = if write { 0x2A } else { 0x28 };
            let cdb: Vec<u8> = if at + n as u64 > 0xFFFF_FFFF {
                let mut c = vec![op + 0x60, 0];
                c.extend_from_slice(&at.to_be_bytes());
                c.extend_from_slice(&n.to_be_bytes());
                c.extend_from_slice(&[0, 0]);
                c
            } else {
                let l = (at as u32).to_be_bytes();
                vec![op, 0, l[0], l[1], l[2], l[3], 0, (n >> 8) as u8, n as u8, 0]
            };
            let mut tries = 0;
            loop {
                match hc.bot(&self.m, &cdb, bytes as u32, !write) {
                    Ok(_) => break,
                    Err(e) => {
                        let (key, _) = hc.sense(&self.m);
                        if write && key == 7 {
                            // DATA PROTECT: retrying won't help
                            self.write_protected = true;
                            return Err("the drive is write-protected".into());
                        }
                        if tries >= 2 {
                            return Err(e);
                        }
                        tries += 1;
                        crate::klog!("usb: {} {} at {at}: {e}, retrying", self.model, if write { "write" } else { "read" });
                    }
                }
            }
            if !write {
                unsafe { core::ptr::copy_nonoverlapping(bounce as *const u8, src, bytes) };
            }
            done += n;
        }
        Ok(())
    }
}

impl BlockDevice for UsbDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo { model: self.model.clone(), serial: String::new(), sectors: self.blocks, sector_size: self.bsize, bus: Bus::Usb, removable: true || self.removable, write_protected: self.write_protected, driver: MANIFEST.id }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        self.rw(lba, count, buf.as_mut_ptr(), false)
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        self.rw(lba, count, buf.as_ptr() as *mut u8, true)
    }
    fn flush(&mut self) -> Result<(), String> {
        let mut hcs = HCS.lock();
        let hc = hcs.get_mut(self.hc).ok_or("USB controller gone")?;
        // SYNCHRONIZE CACHE; drives without a cache may refuse it, which is fine
        let _ = hc.bot(&self.m, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0, false);
        Ok(())
    }
    fn max_sectors(&self) -> u32 {
        (XFER as u32 / self.bsize).max(1)
    }
}

// ---------------------------------------------------------------- networking
const NET_ID: &str = "usb-net";
/// Receive area at the start of the slot's bounce buffer; frames to send go in the second half.
const NET_RX: usize = 16384;
const NET_TX: usize = 32768;

/// An RNDIS message: type, total length, request id, 32-bit fields, then a payload.
fn rndis_msg(typ: u32, id: u32, fields: &[u32], payload: &[u8]) -> Vec<u8> {
    let len = 12 + fields.len() * 4 + payload.len();
    let mut m = Vec::with_capacity(len);
    m.extend_from_slice(&typ.to_le_bytes());
    m.extend_from_slice(&(len as u32).to_le_bytes());
    m.extend_from_slice(&id.to_le_bytes());
    for f in fields {
        m.extend_from_slice(&f.to_le_bytes());
    }
    m.extend_from_slice(payload);
    m
}

fn le16(b: &[u8], o: usize) -> usize {
    b.get(o..o + 2).map(|x| u16::from_le_bytes([x[0], x[1]]) as usize).unwrap_or(0)
}
fn le32(b: &[u8], o: usize) -> usize {
    b.get(o..o + 4).map(|x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]) as usize).unwrap_or(0)
}

struct UsbNic {
    hc: usize,
    slot: u8,
    generation: u64,
    kind: Class,
    bulk_in: u8,
    bulk_out: u8,
    mps: usize,
    mac: [u8; 6],
    queue: VecDeque<Vec<u8>>,
    seq: u16,
}

impl UsbNic {
    /// Split one received transfer into Ethernet frames.
    fn unpack(&mut self, b: &[u8]) {
        match self.kind {
            Class::Ecm => {
                if b.len() >= 14 {
                    self.queue.push_back(b.to_vec());
                }
            }
            Class::Rndis => {
                let mut o = 0;
                while o + 44 <= b.len() && le32(b, o) == 1 {
                    let msg_len = le32(b, o + 4);
                    let (off, len) = (o + 8 + le32(b, o + 8), le32(b, o + 12));
                    if off + len <= b.len() && len >= 14 {
                        self.queue.push_back(b[off..off + len].to_vec());
                    }
                    if msg_len == 0 {
                        break;
                    }
                    o += msg_len;
                }
            }
            _ => {
                // NCM: NTH16, then a chain of NDP16 tables listing (index, length) pairs
                if b.len() < 12 || &b[0..4] != b"NCMH" {
                    return;
                }
                let mut ndp = le16(b, 10);
                let mut guard = 0;
                while ndp != 0 && ndp + 8 <= b.len() && guard < 16 {
                    guard += 1;
                    let mut e = ndp + 8;
                    while e + 4 <= b.len() {
                        let (idx, len) = (le16(b, e), le16(b, e + 2));
                        if idx == 0 || len == 0 {
                            break;
                        }
                        if idx + len <= b.len() && len >= 14 {
                            self.queue.push_back(b[idx..idx + len].to_vec());
                        }
                        e += 4;
                    }
                    ndp = le16(b, ndp + 6);
                }
            }
        }
    }
}

impl crate::net::Nic for UsbNic {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        true
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        let Some(mut hcs) = HCS.try_lock() else { return false };
        let Some(hc) = hcs.get_mut(self.hc) else { return false };
        if !hc.devs.iter().any(|d| d.slot == self.slot && d.generation == self.generation) || frame.len() > 9000 {
            return false;
        }
        let mut pkt = Vec::with_capacity(frame.len() + 48);
        match self.kind {
            Class::Rndis => {
                // packet message: the data starts 36 bytes after the offset field (byte 44)
                pkt.extend_from_slice(&1u32.to_le_bytes());
                pkt.extend_from_slice(&0u32.to_le_bytes());
                pkt.extend_from_slice(&36u32.to_le_bytes());
                pkt.extend_from_slice(&(frame.len() as u32).to_le_bytes());
                pkt.extend_from_slice(&[0; 28]);
                pkt.extend_from_slice(frame);
            }
            Class::Ncm => {
                self.seq = self.seq.wrapping_add(1);
                let block = 32 + frame.len();
                pkt.extend_from_slice(b"NCMH");
                pkt.extend_from_slice(&12u16.to_le_bytes());
                pkt.extend_from_slice(&self.seq.to_le_bytes());
                pkt.extend_from_slice(&(block as u16).to_le_bytes());
                pkt.extend_from_slice(&12u16.to_le_bytes());
                pkt.extend_from_slice(b"NCM0");
                pkt.extend_from_slice(&16u16.to_le_bytes());
                pkt.extend_from_slice(&0u16.to_le_bytes());
                pkt.extend_from_slice(&32u16.to_le_bytes());
                pkt.extend_from_slice(&(frame.len() as u16).to_le_bytes());
                pkt.extend_from_slice(&[0; 4]);
                pkt.extend_from_slice(frame);
            }
            _ => pkt.extend_from_slice(frame),
        }
        // a transfer that's a whole number of packets would need a zero-length packet to end
        // it; one byte of padding does the same job. RNDIS and NCM count the padding in their
        // message length, so the device doesn't take it for the start of the next message.
        if pkt.len() % self.mps == 0 {
            pkt.push(0);
        }
        let total = pkt.len();
        match self.kind {
            Class::Rndis => pkt[4..8].copy_from_slice(&(total as u32).to_le_bytes()),
            Class::Ncm => pkt[8..10].copy_from_slice(&(total as u16).to_le_bytes()),
            _ => {}
        }
        let tx = hc.mem(self.slot).buf + NET_TX;
        unsafe { core::ptr::copy_nonoverlapping(pkt.as_ptr(), tx as *mut u8, pkt.len()) };
        matches!(hc.bulk(self.slot, self.bulk_out, tx, pkt.len() as u32, 1000), Ok((CC_SUCCESS | CC_SHORT, _)))
    }
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool {
        if self.queue.is_empty() {
            let Some(mut hcs) = HCS.try_lock() else { return false };
            let Some(hc) = hcs.get_mut(self.hc) else { return false };
            if !hc.devs.iter().any(|d| d.slot == self.slot && d.generation == self.generation) {
                return false;
            }
            while let Some(e) = hc.next_event() {
                if e.typ == EV_TRANSFER && hc.pending.len() < 256 {
                    hc.pending.push_back(e);
                }
            }
            let Some(pos) = hc.pending.iter().position(|e| e.slot == self.slot && e.ep == self.bulk_in) else { return false };
            let ev = hc.pending.remove(pos).unwrap();
            let buf = hc.mem(self.slot).buf;
            let got = if ev.code == CC_SUCCESS || ev.code == CC_SHORT { (NET_RX as u32).saturating_sub(ev.residual) as usize } else { 0 };
            let data = unsafe { core::slice::from_raw_parts(buf as *const u8, got) }.to_vec();
            if ev.code == CC_STALL {
                hc.recover(self.slot, self.bulk_in, 0);
            }
            hc.bulk_queue(self.slot, self.bulk_in, buf, NET_RX as u32);
            drop(hcs);
            self.unpack(&data);
        }
        match self.queue.pop_front() {
            Some(frame) => {
                f(&frame);
                true
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------- vendor functions (Wi-Fi dongles)
/// Receive areas at the start of the slot's bounce buffer, one for each of the first two IN
/// endpoints (what is sent goes at NET_TX).
const LINK_RX: usize = 16384;
const LINK_INS: usize = NET_TX / LINK_RX;

/// An endpoint of a [`UsbLink`].
#[derive(Clone, Copy)]
struct Pipe {
    /// xHCI's number for it.
    dci: u8,
    addr: u8,
    mps: usize,
}

/// A USB function with a vendor protocol, driven by a chip driver outside this module:
/// register access through control requests, frames through bulk endpoints. Every call checks
/// that the device is still plugged in, and takes the controller lock itself, so it must not be
/// used from code that already holds it.
pub struct UsbLink {
    hc: usize,
    slot: u8,
    generation: u64,
    /// IN endpoints: the bulk ones in the order the device lists them, then the interrupt ones.
    ins: Vec<Pipe>,
    /// OUT endpoints in the same order; the first `bulk_outs` are bulk endpoints.
    outs: Vec<Pipe>,
    bulk_outs: usize,
    pub vid: u16,
    pub pid: u16,
    /// xHCI port speed: 1 full, 2 low, 3 high (USB 2), 4 and up SuperSpeed (USB 3).
    pub speed: u8,
}

/// Dongles found while enumerating; their driver starts them once the controller lock is free.
static NEW_WIFI: spin::Mutex<Vec<UsbLink>> = spin::Mutex::new(Vec::new());
/// Generations of dongles that were unplugged since the last look.
static GONE_WIFI: spin::Mutex<Vec<u64>> = spin::Mutex::new(Vec::new());

/// Start new dongles and drop unplugged ones (without the controller lock held: their driver
/// makes USB requests of its own).
fn service_wifi() {
    let gone: Vec<u64> = core::mem::take(&mut *GONE_WIFI.lock());
    for g in &gone {
        super::usbwifi::gone(*g);
    }
    let new: Vec<UsbLink> = core::mem::take(&mut *NEW_WIFI.lock());
    for link in new {
        if gone.contains(&link.generation) {
            continue;
        }
        super::usbwifi::start(link);
    }
}

impl UsbLink {
    fn with<T>(&self, f: impl FnOnce(&mut Hc) -> Result<T, String>) -> Result<T, String> {
        let mut hcs = HCS.lock();
        let hc = hcs.get_mut(self.hc).ok_or("USB stopped")?;
        if !hc.devs.iter().any(|d| d.slot == self.slot && d.generation == self.generation) {
            return Err("the device was unplugged".into());
        }
        f(hc)
    }

    /// Identifies this plugging-in of the device.
    pub fn id(&self) -> u64 {
        self.generation
    }

    /// How many bulk OUT endpoints it has.
    pub fn out_endpoints(&self) -> usize {
        self.bulk_outs
    }

    /// How many IN endpoints it has (bulk and interrupt).
    pub fn in_endpoints(&self) -> usize {
        self.ins.len()
    }

    /// Where the OUT endpoint with this number is in the list `send` uses.
    pub fn out_at(&self, number: u8) -> Option<usize> {
        self.outs.iter().position(|p| p.addr & 0xF == number)
    }

    /// Where the IN endpoint with this number is in the list `recv_on` uses, if it can receive.
    pub fn in_at(&self, number: u8) -> Option<usize> {
        self.ins.iter().take(LINK_INS).position(|p| p.addr & 0xF == number)
    }

    /// The bus speed it runs at, for the log.
    pub fn speed_name(&self) -> &'static str {
        match self.speed {
            4.. => "USB 3",
            3 => "USB 2",
            _ => "USB 1",
        }
    }

    /// A vendor control request that reads `len` bytes.
    pub fn vendor_read(&self, req: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>, String> {
        self.control_read(0xC0, req, value, index, len)
    }

    /// A vendor control request that writes `data`.
    pub fn vendor_write(&self, req: u8, value: u16, index: u16, data: &[u8]) -> Result<(), String> {
        self.control_write(0x40, req, value, index, data)
    }

    /// The same as a class request.
    pub fn class_write(&self, req: u8, value: u16, index: u16, data: &[u8]) -> Result<(), String> {
        self.control_write(0x20, req, value, index, data)
    }

    /// A control request of any type (`kind`: USB's bmRequestType) that reads `len` bytes.
    pub fn control_read(&self, kind: u8, req: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>, String> {
        self.with(|hc| hc.control(self.slot, kind, req, value, index, len, None))
    }

    /// The same, writing `data`.
    pub fn control_write(&self, kind: u8, req: u8, value: u16, index: u16, data: &[u8]) -> Result<(), String> {
        self.with(|hc| hc.control(self.slot, kind, req, value, index, data.len() as u16, Some(data)).map(|_| ()))
    }

    /// Send `data` on the `n`th OUT endpoint (bulk ones first), waiting until the device took it.
    /// A transfer that's a whole number of packets is ended with a zero-length packet.
    pub fn send(&self, n: usize, data: &[u8]) -> bool {
        self.send_with(n, data, true)
    }

    /// `send`, but only with `end` is there a zero-length packet after a whole number of packets.
    pub fn send_with(&self, n: usize, data: &[u8], end: bool) -> bool {
        let Some(&Pipe { dci, addr, mps }) = self.outs.get(n) else { return false };
        if data.is_empty() || data.len() > XFER - NET_TX {
            return false;
        }
        self.with(|hc| {
            // completions of earlier sends that timed out would never be collected
            hc.pending.retain(|e| !(e.slot == self.slot && e.ep == dci));
            let tx = hc.mem(self.slot).buf + NET_TX;
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), tx as *mut u8, data.len()) };
            let (code, _) = hc.bulk(self.slot, dci, tx, data.len() as u32, 500)?;
            if code == CC_STALL {
                hc.recover(self.slot, dci, addr);
            }
            if code != CC_SUCCESS && code != CC_SHORT {
                return Err(format!("bulk transfer failed (code {code})"));
            }
            if end && data.len() % mps == 0 {
                hc.bulk(self.slot, dci, tx, 0, 500)?;
            }
            Ok(())
        })
        .is_ok()
    }

    /// Start receiving on the first bulk IN endpoint.
    pub fn rx_start(&self) {
        self.rx_start_on(0);
    }

    /// Start receiving on the `n`th IN endpoint (bulk ones first; the first two can be used).
    pub fn rx_start_on(&self, n: usize) {
        let Some(&Pipe { dci, .. }) = self.ins.get(n).filter(|_| n < LINK_INS) else { return };
        let _ = self.with(|hc| {
            let buf = hc.mem(self.slot).buf + n * LINK_RX;
            hc.bulk_queue(self.slot, dci, buf, LINK_RX as u32);
            Ok(())
        });
    }

    /// The next finished transfer of the first bulk IN endpoint, if any; the following one is
    /// queued at once.
    pub fn recv(&self) -> Option<Vec<u8>> {
        self.recv_on(0)
    }

    /// The same for the `n`th IN endpoint.
    pub fn recv_on(&self, n: usize) -> Option<Vec<u8>> {
        let &Pipe { dci, addr, .. } = self.ins.get(n).filter(|_| n < LINK_INS)?;
        self.with(|hc| {
            while let Some(e) = hc.next_event() {
                if e.typ == EV_TRANSFER && hc.pending.len() < 256 {
                    hc.pending.push_back(e);
                }
            }
            let Some(pos) = hc.pending.iter().position(|e| e.slot == self.slot && e.ep == dci) else { return Ok(None) };
            let ev = hc.pending.remove(pos).unwrap();
            let buf = hc.mem(self.slot).buf + n * LINK_RX;
            let got = if ev.code == CC_SUCCESS || ev.code == CC_SHORT { (LINK_RX as u32).saturating_sub(ev.residual) as usize } else { 0 };
            let data = unsafe { core::slice::from_raw_parts(buf as *const u8, got) }.to_vec();
            if ev.code == CC_STALL {
                hc.recover(self.slot, dci, addr);
            }
            hc.bulk_queue(self.slot, dci, buf, LINK_RX as u32);
            Ok(Some(data))
        })
        .ok()
        .flatten()
    }
}

// ---------------------------------------------------------------- driver
#[derive(Default)]
pub struct Xhci {
    found: usize,
    summary: String,
}

impl Driver for Xhci {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.found = super::pci::find(|d| d.class == 0x0C && d.subclass == 0x03 && d.prog_if == 0x30).len();
        self.found > 0
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.class == 0x0C && d.subclass == 0x03 && d.prog_if == 0x30
    }
    fn start(&mut self) -> Result<(), String> {
        let mut hcs = HCS.lock();
        hcs.clear();
        for d in super::pci::find(|d| d.class == 0x0C && d.subclass == 0x03 && d.prog_if == 0x30) {
            match Hc::new(d.clone()) {
                Ok(hc) => {
                    crate::klog!("usb: xHCI controller at {} with {} ports", d.location(), hc.ports);
                    hcs.push(hc);
                }
                Err(e) => crate::klog!("usb: controller at {}: {e}", d.location()),
            }
        }
        if hcs.is_empty() {
            return Err("no USB controller started".into());
        }
        // give devices a moment to connect, then enumerate (drives must exist before the
        // boot volume is looked for)
        busy_wait_us(100_000);
        for i in 0..hcs.len() {
            hcs[i].scan_ports(i);
        }
        let n: usize = hcs.iter().map(|h| h.devs.len()).sum();
        self.summary = format!("{} controller(s), {n} device(s)", hcs.len());
        PLUG_SOUNDS.store(true, Ordering::Relaxed);
        drop(hcs);
        service_wifi();
        Ok(())
    }
    fn stop(&mut self) {
        let mut hcs = HCS.lock();
        for hc in hcs.iter_mut() {
            for d in hc.devs.drain(..) {
                match d.kind {
                    DevKind::Storage { disk: Some(id) } => storage::unregister(id),
                    DevKind::Net => crate::net::detach(NET_ID),
                    DevKind::Wifi => GONE_WIFI.lock().push(d.generation),
                    _ => {}
                }
            }
            w32(hc.op, r32(hc.op) & !1);
            hc.pci.disable_dma();
        }
        hcs.clear();
        drop(hcs);
        service_wifi();
    }
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        let Some(mut hcs) = HCS.try_lock() else { return };
        let now = uptime_ms();
        let mut scanned = false;
        for i in 0..hcs.len() {
            hcs[i].poll_hid(out);
            if now - hcs[i].last_scan >= 300 {
                hcs[i].last_scan = now;
                hcs[i].scan_ports(i);
                scanned = true;
            }
        }
        // the summary only changes when ports are scanned (not on every pass: input runs here)
        if scanned || self.summary.is_empty() {
            let n: usize = hcs.iter().map(|h| h.devs.len()).sum();
            let names: Vec<String> = hcs.iter().flat_map(|h| h.devs.iter().map(|d| d.name.clone())).collect();
            self.summary = if names.is_empty() { format!("{} controller(s), no devices", hcs.len()) } else { format!("{n} device(s): {}", names.join(", ")) };
        }
        drop(hcs);
        service_wifi();
    }
    fn details(&self) -> String {
        self.summary.clone()
    }
}

#[allow(dead_code)]
const _UNUSED: u32 = EV_PORT;
