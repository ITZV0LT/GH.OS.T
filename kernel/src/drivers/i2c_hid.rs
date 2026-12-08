//! I2C precision touchpads (HID over I2C), the kind nearly every laptop since about 2015 uses.
//!
//! * ACPI says where the touchpad is: which I2C controller, its address, the register holding
//!   its HID descriptor and the GPIO pin it pulls low when it has a report (kernel/src/acpi).
//! * The controller is a Synopsys DesignWare I2C block (AMD's AMDI0010 and Intel's LPSS ones).
//! * The touchpad speaks HID over I2C (Microsoft's spec): read the HID descriptor, power on,
//!   reset, read the report descriptor, switch it from mouse emulation to touchpad reports
//!   (feature "Input Mode" = 3), then read input reports whenever it signals one.
//! * Finger positions go to the gesture engine in touchpad.rs: pointer motion, tap to click,
//!   two-finger scrolling, two-finger tap for right click.
//!
//! Everything is polled. With an AMD GPIO controller the interrupt pin's level tells when a
//! report is waiting; otherwise the touchpad is read every few milliseconds.

use super::hid::{self, Descriptor, MouseLayout, ReportKind, TouchpadLayout};
use super::touchpad::{Frame, Geometry, Gestures};
use super::{Driver, Kind, Manifest};
use crate::acpi::I2cHidDevice;
use crate::input::InputEvent;
use crate::time::busy_wait_us;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

static MANIFEST: Manifest = Manifest {
    id: "i2c-hid",
    name: "I2C touchpads",
    version: "0.1.0",
    kind: Kind::Input,
    description: "Precision touchpads on I2C (most laptops since 2015): tap to click, two-finger scrolling and right-click.",
    essential: false,
};

/// Uptime (ms) of the last touchpad report, so the PS/2 driver can drop the same movement
/// arriving through the firmware's PS/2 emulation.
pub static LAST_REPORT_MS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------- DesignWare I2C

const IC_CON: usize = 0x00;
const IC_TAR: usize = 0x04;
const IC_DATA_CMD: usize = 0x10;
const IC_SS_SCL_HCNT: usize = 0x14;
const IC_SS_SCL_LCNT: usize = 0x18;
const IC_FS_SCL_HCNT: usize = 0x1C;
const IC_FS_SCL_LCNT: usize = 0x20;
const IC_INTR_MASK: usize = 0x30;
const IC_RAW_INTR_STAT: usize = 0x34;
const IC_RX_TL: usize = 0x38;
const IC_TX_TL: usize = 0x3C;
const IC_CLR_INTR: usize = 0x40;
const IC_CLR_TX_ABRT: usize = 0x54;
const IC_CLR_STOP_DET: usize = 0x60;
const IC_ENABLE: usize = 0x6C;
const IC_STATUS: usize = 0x70;
const IC_TXFLR: usize = 0x74;
const IC_RXFLR: usize = 0x78;
const IC_SDA_HOLD: usize = 0x7C;
const IC_TX_ABRT_SOURCE: usize = 0x80;
const IC_ENABLE_STATUS: usize = 0x9C;
const IC_COMP_PARAM_1: usize = 0xF4;
const IC_COMP_TYPE: usize = 0xFC;
const DW_COMP_TYPE: u32 = 0x4457_0140;

const CMD_READ: u32 = 1 << 8;
const CMD_STOP: u32 = 1 << 9;
const CMD_RESTART: u32 = 1 << 10;
const INTR_TX_ABRT: u32 = 1 << 6;
const INTR_STOP_DET: u32 = 1 << 9;
const STATUS_MST_ACTIVITY: u32 = 1 << 5;

struct Bus {
    base: usize,
    tx_depth: u32,
    rx_depth: u32,
}

impl Bus {
    fn rd(&self, r: usize) -> u32 {
        unsafe { ((self.base + r) as *const u32).read_volatile() }
    }
    fn wr(&self, r: usize, v: u32) {
        unsafe { ((self.base + r) as *mut u32).write_volatile(v) }
    }

    fn enable(&self, on: bool) -> bool {
        self.wr(IC_ENABLE, on as u32);
        for _ in 0..500 {
            if self.rd(IC_ENABLE_STATUS) & 1 == on as u32 {
                return true;
            }
            busy_wait_us(25);
        }
        false
    }

    /// Set up as a 400 kHz master talking to `addr`. `clk_khz` is the controller's input clock.
    fn init(base: usize, addr: u16, clk_khz: u32, fmcn: Option<(u16, u16, u16)>, sscn: Option<(u16, u16, u16)>, fast: bool) -> Result<Bus, String> {
        let probe = Bus { base, tx_depth: 0, rx_depth: 0 };
        let ty = probe.rd(IC_COMP_TYPE);
        if ty != DW_COMP_TYPE {
            return Err(format!("not a DesignWare I2C controller (type {ty:#010x}); it may be powered off"));
        }
        let p1 = probe.rd(IC_COMP_PARAM_1);
        let bus = Bus { base, tx_depth: ((p1 >> 16) & 0xFF) + 1, rx_depth: ((p1 >> 8) & 0xFF) + 1 };
        bus.enable(false);
        // timing: the firmware's counts if it gives them, otherwise computed like Linux does
        // (fast mode: 600 ns high + 300 ns fall, 1300 ns low + 300 ns fall)
        let cyc = |ns: u32| (clk_khz as u64 * ns as u64 / 1_000_000) as u32;
        let (fh, fl, fhold) = fmcn.map(|(h, l, s)| (h as u32, l as u32, s as u32)).unwrap_or((cyc(900).saturating_sub(3), cyc(1600).saturating_sub(1), cyc(300) + 1));
        let (sh, sl, shold) = sscn.map(|(h, l, s)| (h as u32, l as u32, s as u32)).unwrap_or((cyc(4300).saturating_sub(3), cyc(5000).saturating_sub(1), cyc(300) + 1));
        bus.wr(IC_FS_SCL_HCNT, fh.max(6));
        bus.wr(IC_FS_SCL_LCNT, fl.max(8));
        bus.wr(IC_SS_SCL_HCNT, sh.max(6));
        bus.wr(IC_SS_SCL_LCNT, sl.max(8));
        bus.wr(IC_SDA_HOLD, if fast { fhold } else { shold });
        // master, restart allowed, slave off, fast (or standard) speed, 7-bit addresses
        bus.wr(IC_CON, 0x01 | 0x20 | 0x40 | if fast { 0x04 } else { 0x02 });
        bus.wr(IC_TAR, addr as u32 & 0x3FF);
        bus.wr(IC_INTR_MASK, 0);
        bus.wr(IC_RX_TL, 0);
        bus.wr(IC_TX_TL, 0);
        bus.rd(IC_CLR_INTR);
        if !bus.enable(true) {
            return Err("the I2C controller didn't enable".into());
        }
        Ok(bus)
    }

    /// Write `wr`, then (with a repeated start) read `rd.len()` bytes.
    fn xfer(&self, wr: &[u8], rd: &mut [u8]) -> Result<(), String> {
        self.rd(IC_CLR_INTR);
        let total = wr.len() + rd.len();
        if total == 0 {
            return Ok(());
        }
        let (mut issued, mut got, mut reads_issued) = (0usize, 0usize, 0usize);
        let deadline = crate::time::uptime_ms() + 50;
        while got < rd.len() || issued < total {
            // queue commands while the FIFOs have room
            while issued < total && self.rd(IC_TXFLR) < self.tx_depth && (reads_issued - got) < self.rx_depth as usize {
                let last = issued == total - 1;
                let cmd = if issued < wr.len() {
                    wr[issued] as u32
                } else {
                    reads_issued += 1;
                    CMD_READ | if issued == wr.len() && !wr.is_empty() { CMD_RESTART } else { 0 }
                };
                self.wr(IC_DATA_CMD, cmd | if last { CMD_STOP } else { 0 });
                issued += 1;
            }
            while got < rd.len() && self.rd(IC_RXFLR) > 0 {
                rd[got] = self.rd(IC_DATA_CMD) as u8;
                got += 1;
            }
            if self.rd(IC_RAW_INTR_STAT) & INTR_TX_ABRT != 0 {
                let src = self.rd(IC_TX_ABRT_SOURCE);
                self.rd(IC_CLR_TX_ABRT);
                return Err(format!("I2C transfer aborted (source {src:#x}{})", if src & 0x0F != 0 { ", no answer from the device" } else { "" }));
            }
            if crate::time::uptime_ms() > deadline {
                return Err("I2C transfer timed out".into());
            }
        }
        // wait for the stop condition
        for _ in 0..2000 {
            if self.rd(IC_RAW_INTR_STAT) & INTR_STOP_DET != 0 || self.rd(IC_STATUS) & STATUS_MST_ACTIVITY == 0 {
                break;
            }
            busy_wait_us(5);
        }
        self.rd(IC_CLR_STOP_DET);
        Ok(())
    }
}

// ---------------------------------------------------------------- HID over I2C

const OP_RESET: u8 = 1;
const OP_SET_REPORT: u8 = 3;
const OP_SET_POWER: u8 = 8;
const TYPE_FEATURE: u8 = 3;

struct HidDesc {
    report_desc_len: u16,
    report_desc_reg: u16,
    input_reg: u16,
    max_input: u16,
    command_reg: u16,
    data_reg: u16,
    vendor: u16,
    product: u16,
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

struct Device {
    bus: Bus,
    desc: HidDesc,
    rdesc: Descriptor,
    pad: Option<TouchpadLayout>,
    mouse: Option<MouseLayout>,
    gestures: Option<Gestures>,
    /// GPIO register for the interrupt pin (AMD): (address, active high).
    irq: Option<(usize, bool)>,
    last_poll: u64,
    /// Hybrid reporting: contacts still expected for the current frame, and the frame so far.
    pending: usize,
    frame: Vec<hid::Contact>,
    frame_buttons: u8,
    reports: u64,
    errors: u32,
}

impl Device {
    fn command(&self, opcode: u8, rtype: u8, rid: u8, data: Option<&[u8]>) -> Result<(), String> {
        let mut b = vec![self.desc.command_reg as u8, (self.desc.command_reg >> 8) as u8, (rtype << 4) | rid.min(0x0F), opcode];
        if rid >= 0x0F && opcode == OP_SET_REPORT {
            b.push(rid);
        }
        if let Some(d) = data {
            b.push(self.desc.data_reg as u8);
            b.push((self.desc.data_reg >> 8) as u8);
            b.extend_from_slice(d);
        }
        self.bus.xfer(&b, &mut [])
    }

    fn set_feature(&self, rid: u8, payload: &[u8]) -> Result<(), String> {
        let len = 2 + (rid != 0) as usize + payload.len();
        let mut d = vec![len as u8, (len >> 8) as u8];
        if rid != 0 {
            d.push(rid);
        }
        d.extend_from_slice(payload);
        self.command(OP_SET_REPORT, TYPE_FEATURE, rid, Some(&d))
    }

    /// Read one input report (length field included). None = nothing waiting.
    fn read_input(&self) -> Result<Option<Vec<u8>>, String> {
        let mut b = vec![0u8; self.desc.max_input.max(4) as usize];
        self.bus.xfer(&[], &mut b)?;
        let len = le16(&b, 0) as usize;
        if len <= 2 || len > b.len() {
            return Ok(None);
        }
        b.truncate(len);
        Ok(Some(b))
    }

    fn report_waiting(&mut self) -> bool {
        match self.irq {
            Some((reg, high)) => {
                let level = unsafe { (reg as *const u32).read_volatile() } >> 16 & 1 != 0;
                level == high
            }
            None => {
                // no interrupt line to watch: read every 8 ms
                let now = crate::time::uptime_ms();
                if now - self.last_poll >= 8 {
                    self.last_poll = now;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn handle(&mut self, report: &[u8], out: &mut Vec<InputEvent>) {
        let (rid, data) = if self.rdesc.uses_ids { (report[2], &report[3..]) } else { (0, &report[2..]) };
        let now = crate::time::uptime_ms();
        if let (Some(l), Some(g)) = (&self.pad, &mut self.gestures) {
            if rid == l.report_id {
                LAST_REPORT_MS.store(now, Ordering::Relaxed);
                let (contacts, count, buttons) = hid::decode_touchpad(l, data);
                // hybrid mode: the first report of a frame carries the contact count, the
                // rest of the frame's fingers follow in reports with a count of zero
                match count {
                    Some(n) if n > 0 => {
                        self.frame.clear();
                        self.pending = n as usize;
                        self.frame_buttons = buttons;
                    }
                    Some(_) if self.pending == 0 => {
                        self.frame.clear();
                        self.frame_buttons = buttons;
                    }
                    None => {
                        self.frame.clear();
                        self.pending = contacts.len();
                        self.frame_buttons = buttons;
                    }
                    _ => {}
                }
                let slots = l.fingers.len().max(1);
                self.frame.extend(contacts);
                self.pending = self.pending.saturating_sub(slots);
                if self.pending == 0 {
                    let mut f = Frame { buttons: self.frame_buttons, ..Frame::default() };
                    for c in self.frame.iter().take(5) {
                        f.pos[f.known] = (c.x, c.y);
                        f.known += 1;
                    }
                    f.count = self.frame.len().min(5) as u8;
                    g.frame(&f, now, out);
                    self.frame.clear();
                }
                self.reports += 1;
                return;
            }
        }
        if let Some(m) = &self.mouse {
            if rid == m.report_id {
                LAST_REPORT_MS.store(now, Ordering::Relaxed);
                let (dx, dy, wheel, buttons) = hid::decode_mouse(m, data);
                out.push(InputEvent::Mouse { dx, dy, wheel, buttons });
                self.reports += 1;
            }
        }
    }
}

/// The controller's input clock: AMD's are 150 MHz; Intel LPSS ones vary (firmware timing is
/// used when it's given).
fn clock_khz(hid: &str) -> u32 {
    match hid {
        "AMDI0010" | "AMDI0019" => 150_000,
        "AMD0010" => 133_000,
        "80860F41" | "808622C1" => 100_000,
        _ => 216_000,
    }
}

/// Make an Intel LPSS controller usable: PCI power state D0, memory decoding, out of reset.
fn wake_lpss(dev: u8, func: u8) -> Option<usize> {
    let d = super::pci::find(|p| p.bus == 0 && p.dev == dev && p.func == func).into_iter().next()?;
    // power management capability: state D0
    let mut cap = (d.read(0x34) & 0xFC) as u8;
    for _ in 0..48 {
        if cap < 0x40 {
            break;
        }
        let h = d.read(cap);
        if h & 0xFF == 0x01 {
            let pmcsr = d.read(cap + 4);
            if pmcsr & 3 != 0 {
                d.write(cap + 4, pmcsr & !3);
                busy_wait_us(10_000);
            }
            break;
        }
        cap = ((h >> 8) & 0xFC) as u8;
    }
    d.enable_dma();
    let base = d.bar(0)? as usize;
    // LPSS private registers: take the I2C function and its DMA out of reset
    unsafe { ((base + 0x204) as *mut u32).write_volatile(0x7) };
    busy_wait_us(1000);
    Some(base)
}

fn open(info: &I2cHidDevice) -> Result<Device, String> {
    let c = &info.controller;
    let base = match (c.mmio, c.pci) {
        (Some(m), _) => m as usize,
        (None, Some((dev, func))) => wake_lpss(dev, func).ok_or("the I2C controller isn't on PCI where ACPI says")?,
        (None, None) => return Err("ACPI gives no address for the I2C controller".into()),
    };
    let fast = info.speed >= 400_000 || info.speed == 0;
    let bus = Bus::init(base, info.address, clock_khz(&c.hid), c.fmcn, c.sscn, fast)?;
    // HID descriptor
    let mut d = [0u8; 30];
    bus.xfer(&[info.desc_reg as u8, (info.desc_reg >> 8) as u8], &mut d)?;
    if le16(&d, 0) != 30 || le16(&d, 2) != 0x0100 {
        return Err(format!("unexpected HID descriptor {:02x?}", &d[..4]));
    }
    let desc = HidDesc {
        report_desc_len: le16(&d, 4),
        report_desc_reg: le16(&d, 6),
        input_reg: le16(&d, 8),
        max_input: le16(&d, 10),
        command_reg: le16(&d, 16),
        data_reg: le16(&d, 18),
        vendor: le16(&d, 20),
        product: le16(&d, 22),
    };
    let irq = info.gpio.as_ref().and_then(|g| match (g.controller.as_str(), g.mmio) {
        ("AMDI0030" | "AMD0030" | "AMDI0031", Some(m)) => Some((m as usize + g.pin as usize * 4, g.active_high)),
        _ => None,
    });
    let mut dev = Device {
        bus,
        desc,
        rdesc: Descriptor::default(),
        pad: None,
        mouse: None,
        gestures: None,
        irq,
        last_poll: 0,
        pending: 0,
        frame: Vec::new(),
        frame_buttons: 0,
        reports: 0,
        errors: 0,
    };
    // power on and reset; the reset answer is an empty input report
    dev.command(OP_SET_POWER, 0, 0, None)?;
    busy_wait_us(1000);
    dev.command(OP_RESET, 0, 0, None)?;
    for _ in 0..100 {
        busy_wait_us(5000);
        if dev.irq.is_none() || dev.report_waiting() {
            break;
        }
    }
    let _ = dev.read_input();
    // report descriptor
    let mut rd = vec![0u8; dev.desc.report_desc_len as usize];
    dev.bus.xfer(&[dev.desc.report_desc_reg as u8, (dev.desc.report_desc_reg >> 8) as u8], &mut rd)?;
    dev.rdesc = hid::parse(&rd);
    dev.pad = hid::touchpad_layout(&dev.rdesc);
    dev.mouse = hid::mouse_layout(&dev.rdesc);
    // switch from mouse emulation to touchpad reports
    if let (Some(l), true) = (&dev.pad, crate::settings::on("touchpad")) {
        if let Some(f) = &l.input_mode {
            let mut p = vec![0u8; dev.rdesc.report_bytes(ReportKind::Feature, f.report_id)];
            hid::insert(&mut p, f, 3);
            dev.set_feature(f.report_id, &p)?;
        }
        // report both touches and button presses
        let switches: Vec<_> = [&l.surface_switch, &l.button_switch].into_iter().flatten().cloned().collect();
        if let Some(first) = switches.first() {
            let mut p = vec![0u8; dev.rdesc.report_bytes(ReportKind::Feature, first.report_id)];
            for f in switches.iter().filter(|f| f.report_id == first.report_id) {
                hid::insert(&mut p, f, 1);
            }
            let _ = dev.set_feature(first.report_id, &p);
        }
        let g = Geometry { x_min: l.x_min, x_max: l.x_max, y_min: l.y_min, y_max: l.y_max, res: l.res, clickpad: l.button.is_some(), multi_finger: true };
        dev.gestures = Some(Gestures::new(g));
    } else {
        dev.pad = None;
    }
    if dev.pad.is_none() && dev.mouse.is_none() {
        return Err("the device's reports aren't a touchpad or a mouse".into());
    }
    let _ = dev.desc.input_reg;
    Ok(dev)
}

#[derive(Default)]
pub struct I2cHid {
    devices: Vec<(I2cHidDevice, Device)>,
    tried: bool,
    summary: String,
}

impl Driver for I2cHid {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn start(&mut self) -> Result<(), String> {
        self.tried = false;
        self.summary = "Waiting for ACPI".into();
        Ok(())
    }
    fn stop(&mut self) {
        self.devices.clear();
    }
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        if !self.tried {
            // ACPI starts after the drivers (it needs the boot drive), so open the devices
            // the first time ACPI has something
            if !crate::acpi::ready() {
                return;
            }
            self.tried = true;
            let mut lines = Vec::new();
            for info in crate::acpi::i2c_hid_devices() {
                match open(&info) {
                    Ok(dev) => {
                        let what = match (&dev.pad, &dev.mouse) {
                            (Some(l), _) => format!("touchpad, {} fingers per report, {}x{} units, {} per mm", l.fingers.len(), l.x_max - l.x_min, l.y_max - l.y_min, l.res),
                            (None, Some(_)) => "mouse mode".into(),
                            _ => String::new(),
                        };
                        crate::klog!("i2c-hid: {} {} ({:04x}:{:04x}) ready: {what}{}", info.hid, info.path, dev.desc.vendor, dev.desc.product, if dev.irq.is_some() { ", interrupt pin" } else { ", polled" });
                        lines.push(format!("{} ({what})", info.hid));
                        self.devices.push((info, dev));
                    }
                    Err(e) => {
                        crate::klog!("i2c-hid: {} {}: {e}", info.hid, info.path);
                        lines.push(format!("{}: {e}", info.hid));
                    }
                }
            }
            self.summary = if lines.is_empty() { "No I2C touchpad in ACPI".into() } else { lines.join(", ") };
        }
        for (info, dev) in self.devices.iter_mut() {
            for _ in 0..8 {
                if !dev.report_waiting() {
                    break;
                }
                match dev.read_input() {
                    Ok(Some(r)) => dev.handle(&r, out),
                    Ok(None) => break,
                    Err(e) => {
                        dev.errors += 1;
                        if dev.errors <= 5 {
                            crate::klog!("i2c-hid: {}: {e}", info.hid);
                        }
                        break;
                    }
                }
            }
        }
    }
    fn details(&self) -> String {
        let n: u64 = self.devices.iter().map(|d| d.1.reports).sum();
        if self.devices.is_empty() { self.summary.clone() } else { format!("{} - {n} reports", self.summary) }
    }
}
