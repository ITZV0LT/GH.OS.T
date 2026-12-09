//! ACPI: the firmware's description of the machine. Its tables hold bytecode (AML) that the
//! operating system runs to find devices that aren't on PCI (I2C touchpads, the battery, the
//! embedded controller) and to read their state. GH.OS.T runs it with the AML interpreter from
//! libs/acpi (rust-osdev's `acpi` crate) and keeps what it finds here for other drivers.
//!
//! A crash while running firmware code would stop GH.OS.T from starting, so ACPI start-up leaves
//! a marker file while it runs: if a start dies there, the next start skips ACPI and says so.

pub mod devices;
pub mod ec;

use acpi::aml::namespace::AmlName;
use acpi::aml::object::{Object, WrappedObject};
use acpi::aml::op_region::RegionSpace;
use acpi::{Handle, Handler, PciAddress, RawPhysicalMapping};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use devices::Interp;
use spin::Mutex;

static RSDP: AtomicUsize = AtomicUsize::new(0);
static MUTEXES: AtomicU32 = AtomicU32::new(1);

/// Remember where the firmware put the ACPI tables (called before ExitBootServices).
pub fn set_rsdp(addr: usize) {
    RSDP.store(addr, Ordering::Relaxed);
}

/// Hardware access for the interpreter. GH.OS.T is identity-mapped, so physical = virtual.
#[derive(Clone)]
pub struct KHandler;

fn pci_read32(a: &PciAddress, off: u16) -> u32 {
    crate::drivers::pci::read32(a.bus(), a.device(), a.function(), (off & 0xFC) as u8)
}

fn pci_write32(a: &PciAddress, off: u16, v: u32) {
    crate::drivers::pci::write32(a.bus(), a.device(), a.function(), (off & 0xFC) as u8, v)
}

impl Handler for KHandler {
    unsafe fn map_physical_region<T>(&self, physical_address: usize, size: usize) -> RawPhysicalMapping<T> {
        unsafe { RawPhysicalMapping::new(physical_address, NonNull::new(physical_address as *mut T).unwrap(), size, size) }
    }
    unsafe fn unmap_physical_region<T>(&self, _region: RawPhysicalMapping<T>) {}
    fn read_u8(&self, a: usize) -> u8 {
        unsafe { (a as *const u8).read_volatile() }
    }
    fn read_u16(&self, a: usize) -> u16 {
        unsafe { (a as *const u16).read_volatile() }
    }
    fn read_u32(&self, a: usize) -> u32 {
        unsafe { (a as *const u32).read_volatile() }
    }
    fn read_u64(&self, a: usize) -> u64 {
        unsafe { (a as *const u64).read_volatile() }
    }
    fn write_u8(&self, a: usize, v: u8) {
        unsafe { (a as *mut u8).write_volatile(v) }
    }
    fn write_u16(&self, a: usize, v: u16) {
        unsafe { (a as *mut u16).write_volatile(v) }
    }
    fn write_u32(&self, a: usize, v: u32) {
        unsafe { (a as *mut u32).write_volatile(v) }
    }
    fn write_u64(&self, a: usize, v: u64) {
        unsafe { (a as *mut u64).write_volatile(v) }
    }
    fn read_io_u8(&self, p: u16) -> u8 {
        unsafe { crate::arch::inb(p) }
    }
    fn read_io_u16(&self, p: u16) -> u16 {
        unsafe { crate::arch::inw(p) }
    }
    fn read_io_u32(&self, p: u16) -> u32 {
        unsafe { crate::arch::inl(p) }
    }
    fn write_io_u8(&self, p: u16, v: u8) {
        unsafe { crate::arch::outb(p, v) }
    }
    fn write_io_u16(&self, p: u16, v: u16) {
        unsafe { crate::arch::outw(p, v) }
    }
    fn write_io_u32(&self, p: u16, v: u32) {
        unsafe { crate::arch::outl(p, v) }
    }
    fn read_pci_u8(&self, a: PciAddress, off: u16) -> u8 {
        (pci_read32(&a, off) >> ((off & 3) * 8)) as u8
    }
    fn read_pci_u16(&self, a: PciAddress, off: u16) -> u16 {
        (pci_read32(&a, off) >> ((off & 2) * 8)) as u16
    }
    fn read_pci_u32(&self, a: PciAddress, off: u16) -> u32 {
        pci_read32(&a, off)
    }
    fn write_pci_u8(&self, a: PciAddress, off: u16, v: u8) {
        let s = (off & 3) * 8;
        let old = pci_read32(&a, off) & !(0xFF << s);
        pci_write32(&a, off, old | (v as u32) << s);
    }
    fn write_pci_u16(&self, a: PciAddress, off: u16, v: u16) {
        let s = (off & 2) * 8;
        let old = pci_read32(&a, off) & !(0xFFFF << s);
        pci_write32(&a, off, old | (v as u32) << s);
    }
    fn write_pci_u32(&self, a: PciAddress, off: u16, v: u32) {
        pci_write32(&a, off, v)
    }
    fn nanos_since_boot(&self) -> u64 {
        crate::time::ticks_to_us(crate::arch::rdtsc()) * 1000
    }
    fn stall(&self, us: u64) {
        crate::time::busy_wait_us(us);
    }
    fn sleep(&self, ms: u64) {
        crate::time::busy_wait_us(ms.min(2000) * 1000);
    }
    fn create_mutex(&self) -> Handle {
        Handle(MUTEXES.fetch_add(1, Ordering::Relaxed))
    }
    // one CPU and no threads: AML mutexes are always free
    fn acquire(&self, _m: Handle, _timeout: u16) -> Result<(), acpi::aml::AmlError> {
        Ok(())
    }
    fn release(&self, _m: Handle) {}
}

/// The interpreter's log messages go to the kernel log.
struct KLog;
impl log::Log for KLog {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            crate::klog!("acpi: {}", r.args());
        }
    }
    fn flush(&self) {}
}
static KLOG: KLog = KLog;

// ---------------------------------------------------------------- what other drivers use

#[derive(Clone, Debug)]
pub struct I2cController {
    pub path: String,
    pub hid: String,
    pub mmio: Option<u64>,
    /// PCI device and function on bus 0 (Intel LPSS controllers).
    pub pci: Option<(u8, u8)>,
    /// Firmware timing for fast mode (400 kHz) and standard mode: (hcnt, lcnt, sda hold).
    pub fmcn: Option<(u16, u16, u16)>,
    pub sscn: Option<(u16, u16, u16)>,
}

#[derive(Clone, Debug)]
pub struct GpioPin {
    pub pin: u16,
    pub controller: String,
    pub mmio: Option<u64>,
    pub active_high: bool,
}

/// An I2C HID device (touchpad or touchscreen).
#[derive(Clone, Debug)]
pub struct I2cHidDevice {
    pub path: String,
    pub hid: String,
    pub address: u16,
    pub speed: u32,
    pub desc_reg: u16,
    pub controller: I2cController,
    pub gpio: Option<GpioPin>,
}

struct State {
    it: Interp<KHandler>,
    battery: Option<(AmlName, Option<u64>)>,
    ac: Option<AmlName>,
    ec: Option<AmlName>,
    lid: Option<AmlName>,
    lid_open: Option<bool>,
    buttons: Vec<(AmlName, PowerEvent)>,
    backlight: Option<(AmlName, Vec<u64>)>,
    thermal: Vec<AmlName>,
    /// PM1a event block (I/O port): the power button's fixed status bit lives there.
    pm1a: u16,
}

/// Things the firmware reports that the desktop acts on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PowerEvent {
    PowerButton,
    SleepButton,
    LidClosed,
    LidOpened,
    BrightnessUp,
    BrightnessDown,
}

static EVENTS: Mutex<Vec<PowerEvent>> = Mutex::new(Vec::new());

/// Events since the last call.
pub fn take_events() -> Vec<PowerEvent> {
    core::mem::take(&mut *EVENTS.lock())
}

fn push_event(e: PowerEvent) {
    crate::klog!("acpi: {e:?}");
    let mut q = EVENTS.lock();
    if q.len() < 16 {
        q.push(e);
    }
}
/// The kernel runs on one CPU; the interpreter never crosses threads.
struct Shared(State);
unsafe impl Send for Shared {}

static STATE: Mutex<Option<Shared>> = Mutex::new(None);
static I2C_HID: Mutex<Vec<I2cHidDevice>> = Mutex::new(Vec::new());
static BATTERY: Mutex<Option<devices::Battery>> = Mutex::new(None);
static AC: Mutex<Option<bool>> = Mutex::new(None);
static REPORT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// I2C HID devices found in ACPI.
pub fn i2c_hid_devices() -> Vec<I2cHidDevice> {
    I2C_HID.lock().clone()
}

/// The battery's last reading (None = no battery, or ACPI isn't running).
pub fn battery() -> Option<devices::Battery> {
    *BATTERY.lock()
}

/// Is the charger plugged in?
pub fn ac_online() -> Option<bool> {
    *AC.lock()
}

pub fn ready() -> bool {
    STATE.lock().is_some()
}

/// What ACPI found, for the hardware report.
pub fn report() -> Vec<String> {
    REPORT.lock().clone()
}

// ---------------------------------------------------------------- tables

struct Tables {
    dsdt: usize,
    dsdt_rev: u8,
    ssdts: Vec<usize>,
    ec: Option<(u16, u16)>,
    pm1a: u16,
    pm1_evt_len: u8,
    pm1a_cnt: u16,
    smi_cmd: u16,
    acpi_enable: u8,
}

unsafe fn rd32(a: usize) -> u32 {
    unsafe { (a as *const u32).read_unaligned() }
}
unsafe fn rd64(a: usize) -> u64 {
    unsafe { (a as *const u64).read_unaligned() }
}
unsafe fn sig(a: usize) -> [u8; 4] {
    unsafe { (a as *const [u8; 4]).read_unaligned() }
}

fn find_tables(rsdp: usize) -> Result<Tables, String> {
    unsafe {
        if (rsdp as *const [u8; 8]).read_unaligned() != *b"RSD PTR " {
            return Err("RSDP signature is wrong".into());
        }
        let rev = *((rsdp + 15) as *const u8);
        let (root, entry) = if rev >= 2 && rd64(rsdp + 24) != 0 { (rd64(rsdp + 24) as usize, 8) } else { (rd32(rsdp + 16) as usize, 4) };
        let len = rd32(root + 4) as usize;
        let mut t = Tables { dsdt: 0, dsdt_rev: 2, ssdts: Vec::new(), ec: None, pm1a: 0, pm1_evt_len: 0, pm1a_cnt: 0, smi_cmd: 0, acpi_enable: 0 };
        let mut off = 36;
        while off + entry <= len {
            let a = if entry == 8 { rd64(root + off) as usize } else { rd32(root + off) as usize };
            off += entry;
            if a == 0 {
                continue;
            }
            match &sig(a) {
                b"FACP" => {
                    let flen = rd32(a + 4) as usize;
                    let x = if flen >= 148 { rd64(a + 140) as usize } else { 0 };
                    t.dsdt = if x != 0 { x } else { rd32(a + 40) as usize };
                    t.pm1a = rd32(a + 56) as u16;
                    t.smi_cmd = rd32(a + 48) as u16;
                    t.acpi_enable = *((a + 52) as *const u8);
                    t.pm1a_cnt = rd32(a + 64) as u16;
                    t.pm1_evt_len = *((a + 88) as *const u8);
                }
                b"SSDT" => t.ssdts.push(a),
                b"ECDT" => {
                    // EC_CONTROL and EC_DATA generic addresses (system I/O)
                    let (cs, ca) = (*((a + 36) as *const u8), rd64(a + 40));
                    let (ds, da) = (*((a + 48) as *const u8), rd64(a + 52));
                    if cs == 1 && ds == 1 && ca != 0 && da != 0 {
                        t.ec = Some((da as u16, ca as u16));
                    }
                }
                _ => {}
            }
        }
        if t.dsdt == 0 || sig(t.dsdt) != *b"DSDT" {
            return Err("no DSDT".into());
        }
        t.dsdt_rev = *((t.dsdt + 8) as *const u8);
        Ok(t)
    }
}

fn aml_stream(table: usize) -> &'static [u8] {
    let len = unsafe { rd32(table + 4) } as usize;
    unsafe { core::slice::from_raw_parts((table + 36) as *const u8, len.saturating_sub(36)) }
}

/// Run the firmware's ACPI code and collect devices. Takes up to a second on real hardware.
pub fn init() -> Result<(), String> {
    let rsdp = RSDP.load(Ordering::Relaxed);
    if rsdp == 0 {
        return Err("the firmware didn't provide ACPI tables".into());
    }
    let t = find_tables(rsdp)?;
    let _ = log::set_logger(&KLOG);
    log::set_max_level(log::LevelFilter::Warn);
    let start = crate::time::uptime_ms();
    let it: Interp<KHandler> = acpi::aml::BaseInterpreter::new(KHandler, t.dsdt_rev, None, None);
    if let Some((d, c)) = t.ec {
        ec::set_ports(d, c);
    }
    it.install_region_handler(RegionSpace::EmbeddedControl, Box::new(ec::EcRegion));
    let mut report = Vec::new();
    if let Err(e) = it.load_table(aml_stream(t.dsdt)) {
        report.push(format!("DSDT didn't load completely: {e:?}"));
    }
    for (i, &s) in t.ssdts.iter().enumerate() {
        if let Err(e) = it.load_table(aml_stream(s)) {
            report.push(format!("SSDT {i} didn't load: {e:?}"));
        }
    }
    it.initialize_namespace();
    let devs = devices::all_devices(&it);
    report.insert(0, format!("ACPI: DSDT revision {}, {} SSDTs, {} devices ({} ms)", t.dsdt_rev, t.ssdts.len(), devs.len(), crate::time::uptime_ms() - start));

    // embedded controller: use its ports and tell the firmware it can be used (_REG)
    let mut ec_path = None;
    if let Some((path, data, cmd)) = devices::ec_ports(&it, &devs) {
        ec_path = Some(path.clone());
        if t.ec.is_none() {
            ec::set_ports(data, cmd);
        }
        let (d, c) = ec::ports();
        let _ = devices::eval(&it, &path, "_REG", vec![Object::Integer(3).wrap(), Object::Integer(1).wrap()]);
        report.push(format!("Embedded controller {} (ports {d:#x}/{c:#x})", path.as_string()));
    }

    // I2C HID devices (touchpads, touchscreens) and their controllers
    let mut hid = Vec::new();
    for d in devices::i2c_hid_devices(&it, &devs) {
        let Some(cpath) = d.controller.clone() else { continue };
        let c = devices::i2c_controller(&it, &cpath);
        // power up the controller and the device if the firmware wants to be asked
        for p in [&cpath, &d.path] {
            let _ = devices::eval(&it, p, "_PS0", vec![]);
        }
        let gpio = d.gpio.as_ref().map(|(pin, gpath, high)| {
            let (controller, mmio) = match gpath {
                Some(g) => (devices::hid(&it, g).unwrap_or_default(), devices::mmio_base(&it, g)),
                None => (String::new(), None),
            };
            GpioPin { pin: *pin, controller, mmio, active_high: *high }
        });
        let dev = I2cHidDevice {
            path: d.path.as_string(),
            hid: d.hid.clone(),
            address: d.address,
            speed: d.speed,
            desc_reg: d.desc_reg.unwrap_or(1),
            controller: I2cController {
                path: cpath.as_string(),
                hid: c.hid.clone(),
                mmio: c.mmio,
                pci: c.adr.map(|a| ((a >> 16) as u8, (a & 0xFF) as u8)),
                fmcn: c.fmcn,
                sscn: c.sscn,
            },
            gpio,
        };
        report.push(format!(
            "I2C HID {} {} at {:#04x} ({} kHz) on {} {} {}, HID descriptor register {:#x}, interrupt {}",
            dev.path,
            dev.hid,
            dev.address,
            dev.speed / 1000,
            dev.controller.path,
            dev.controller.hid,
            dev.controller.mmio.map(|m| format!("MMIO {m:#x}")).or(dev.controller.pci.map(|(d, f)| format!("PCI 00:{d:02x}.{f}"))).unwrap_or_default(),
            dev.desc_reg,
            dev.gpio.as_ref().map(|g| format!("GPIO {} on {} {}", g.pin, g.controller, g.mmio.map(|m| format!("{m:#x}")).unwrap_or_default())).unwrap_or_else(|| "none".into()),
        ));
        hid.push(dev);
    }
    if hid.is_empty() {
        report.push("No I2C HID devices (touchpads that use I2C) in ACPI".into());
    }

    // battery and charger
    let battery = devices::find(&it, &devs, &["PNP0C0A"]).into_iter().map(|(p, _)| p).find(|p| devices::status(&it, p) & 0x10 != 0);
    let battery = battery.map(|p| {
        let full = devices::battery_full(&it, &p);
        report.push(format!("Battery {} (full capacity {full:?})", p.as_string()));
        (p, full)
    });
    if battery.is_none() {
        report.push("No battery".into());
    }
    let ac = devices::find(&it, &devs, &["ACPI0003"]).into_iter().map(|(p, _)| p).next();
    for l in &report {
        crate::klog!("acpi: {l}");
    }
    // ACPI mode (SCI_EN): buttons, the lid and hotkeys now report to us, not the firmware's SMI
    // handler. Then let the power button set its status bit (some chipsets need the enable).
    if t.pm1a_cnt != 0 && t.smi_cmd != 0 && t.acpi_enable != 0 && unsafe { crate::arch::inw(t.pm1a_cnt) } & 1 == 0 {
        unsafe { crate::arch::outb(t.smi_cmd, t.acpi_enable) };
        for _ in 0..300 {
            if unsafe { crate::arch::inw(t.pm1a_cnt) } & 1 != 0 {
                break;
            }
            crate::time::busy_wait_us(1000);
        }
        report.push(format!("ACPI mode {}", if unsafe { crate::arch::inw(t.pm1a_cnt) } & 1 != 0 { "on" } else { "didn't turn on" }));
    }
    if t.pm1a != 0 && t.pm1_evt_len >= 4 {
        let en = t.pm1a + t.pm1_evt_len as u16 / 2;
        unsafe { crate::arch::outw(en, crate::arch::inw(en) | 1 << 8) };
    }

    // lid, buttons, backlight, temperatures
    let lid = devices::find(&it, &devs, &["PNP0C0D"]).into_iter().map(|(p, _)| p).next();
    let mut buttons: Vec<(AmlName, PowerEvent)> = devices::find(&it, &devs, &["PNP0C0C"]).into_iter().map(|(p, _)| (p, PowerEvent::PowerButton)).collect();
    buttons.extend(devices::find(&it, &devs, &["PNP0C0E"]).into_iter().map(|(p, _)| (p, PowerEvent::SleepButton)));
    let backlight = devices::backlight(&it, &devs);
    let thermal = devices::thermal_zones(&it);
    let lid_open = lid.as_ref().and_then(|l| devices::eval_int(&it, l, "_LID")).map(|v| v != 0);
    report.push(format!(
        "Lid: {}; backlight: {}; thermal zones: {}; power button port {:#x}",
        match lid_open {
            Some(true) => "open",
            Some(false) => "closed",
            None => "none",
        },
        backlight.as_ref().map(|(p, l)| format!("{} ({} levels)", p.as_string(), l.len())).unwrap_or_else(|| "none".into()),
        thermal.len(),
        t.pm1a
    ));
    for l in report.iter().skip(report.len() - 1) {
        crate::klog!("acpi: {l}");
    }
    *I2C_HID.lock() = hid;
    *REPORT.lock() = report;
    *STATE.lock() = Some(Shared(State { it, battery, ac, ec: ec_path, lid, lid_open, buttons, backlight, thermal, pm1a: t.pm1a }));
    refresh_battery();
    Ok(())
}

/// Read the battery and charger again.
pub fn refresh_battery() {
    let g = STATE.lock();
    let Some(Shared(s)) = g.as_ref() else { return };
    let b = s.battery.as_ref().map(|(p, full)| devices::battery_status(&s.it, p, *full)).filter(|b| b.present);
    let ac = s.ac.as_ref().and_then(|p| devices::ac_online(&s.it, p));
    drop(g);
    *BATTERY.lock() = b;
    *AC.lock() = ac;
}

// ---------------------------------------------------------------- the driver

static MANIFEST: crate::drivers::Manifest = crate::drivers::Manifest {
    id: "acpi",
    name: "ACPI",
    version: "0.1.0",
    kind: crate::drivers::Kind::Power,
    description: "Runs the firmware's ACPI code to find I2C touchpads, the battery and the charger.",
    essential: false,
};

/// Marker left on disk while ACPI starts (see the module comment).
pub const MARKER: &str = "/system/config/acpi-starting";

#[derive(Default)]
pub struct AcpiDriver {
    last_battery: u64,
    last_events: u64,
    last_lid: u64,
    error: Option<String>,
}

impl crate::drivers::Driver for AcpiDriver {
    fn manifest(&self) -> &'static crate::drivers::Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        RSDP.load(Ordering::Relaxed) != 0
    }
    fn start(&mut self) -> Result<(), String> {
        // the real work happens in `boot`, once the boot drive (for the marker) is mounted
        Ok(())
    }
    fn poll(&mut self, _out: &mut Vec<crate::input::InputEvent>) {
        let now = crate::time::uptime_ms();
        if now - self.last_battery >= 15_000 {
            self.last_battery = now;
            refresh_battery();
        }
        if ready() && now - self.last_events >= 100 {
            self.last_events = now;
            let lid = now - self.last_lid >= 1000;
            if lid {
                self.last_lid = now;
            }
            poll_events(lid);
        }
    }
    fn details(&self) -> String {
        if let Some(e) = &self.error {
            return e.clone();
        }
        report().first().cloned().unwrap_or_else(|| "Waiting".to_string())
    }
}

/// Start ACPI (called once the boot drive is mounted). Returns a message if it was skipped.
pub fn boot(vfs: &mut crate::fs::Vfs) -> Option<String> {
    if vfs.exists(MARKER) {
        let _ = vfs.remove(MARKER);
        crate::klog!("acpi: the last start stopped while reading ACPI; skipping it this time");
        return Some("GH.OS.T stopped while reading the firmware's ACPI tables last time, so touchpad gestures and the battery are off for this start. Restart to try again.".into());
    }
    let _ = vfs.write(MARKER, b"1");
    let r = init();
    let _ = vfs.remove(MARKER);
    match r {
        Ok(()) => None,
        Err(e) => {
            crate::klog!("acpi: {e}");
            None
        }
    }
}

// ---------------------------------------------------------------- power events, lid, brightness

/// Poll the firmware for events (called from the ACPI driver about every 100 ms).
fn poll_events(lid_check: bool) {
    let mut battery = false;
    let mut g = STATE.lock();
    let Some(Shared(s)) = g.as_mut() else { return };
    // the power button's fixed event (PWRBTN_STS, write 1 to clear)
    if s.pm1a != 0 {
        let sts = unsafe { crate::arch::inw(s.pm1a) };
        if sts != 0xFFFF && sts & (1 << 8) != 0 {
            unsafe { crate::arch::outw(s.pm1a, 1 << 8) };
            push_event(PowerEvent::PowerButton);
        }
    }
    // embedded controller events: run the _Qxx method each one names
    if let Some(ecp) = s.ec.clone() {
        for _ in 0..4 {
            let Some(q) = ec::query() else { break };
            let name = format!("_Q{q:02X}");
            let _ = devices::eval(&s.it, &ecp, &name, vec![]);
        }
    }
    // what the firmware's methods notified
    let notes: Vec<(WrappedObject, u64)> = core::mem::take(&mut *s.it.notifications.lock());
    let same = |s: &State, path: &AmlName, o: &WrappedObject| s.it.namespace.lock().get(path.clone()).is_ok_and(|x| x.ptr_eq(o));
    for (obj, v) in notes {
        if let Some((bl, _)) = s.backlight.clone() {
            let parent = bl.parent().ok();
            let hit = same(s, &bl, &obj) || parent.as_ref().is_some_and(|p| same(s, p, &obj));
            if hit {
                match v {
                    0x86 => push_event(PowerEvent::BrightnessUp),
                    0x87 => push_event(PowerEvent::BrightnessDown),
                    _ => {}
                }
                continue;
            }
        }
        if let Some(l) = s.lid.clone() {
            if same(s, &l, &obj) {
                s.lid_open = None; // re-read below
                continue;
            }
        }
        let buttons = s.buttons.clone();
        if let Some((_, e)) = buttons.iter().find(|(p, _)| same(s, p, &obj)) {
            if v == 0x80 {
                push_event(*e);
            }
            continue;
        }
        if v == 0x80 || v == 0x81 {
            // most likely the battery or the charger
            battery = true;
        }
    }
    if lid_check || s.lid_open.is_none() {
        if let Some(l) = s.lid.clone() {
            if let Some(v) = devices::eval_int(&s.it, &l, "_LID") {
                let open = v != 0;
                if s.lid_open.is_some_and(|o| o != open) {
                    push_event(if open { PowerEvent::LidOpened } else { PowerEvent::LidClosed });
                }
                s.lid_open = Some(open);
            }
        }
    }
    drop(g);
    if battery {
        refresh_battery();
    }
}

/// Lid state, if the laptop has one.
pub fn lid_open() -> Option<bool> {
    STATE.lock().as_ref().and_then(|Shared(s)| s.lid_open)
}

/// Hottest thermal zone, in degrees Celsius.
pub fn temperature() -> Option<i32> {
    let g = STATE.lock();
    let Shared(s) = g.as_ref()?;
    s.thermal.iter().filter_map(|z| devices::zone_temp(&s.it, z)).max().map(|t| (t / 10) as i32)
}

/// Can GH.OS.T change the screen brightness on this computer?
pub fn brightness_control() -> bool {
    crate::drivers::backlight::available() || STATE.lock().as_ref().is_some_and(|Shared(s)| s.backlight.is_some())
}

/// Set the screen brightness (percent). Native graphics registers first, then the firmware's
/// method (which on newer laptops only works with a graphics driver listening).
pub fn set_brightness(percent: i32) {
    let p = percent.clamp(5, 100);
    if crate::drivers::backlight::set(p) {
        return;
    }
    let g = STATE.lock();
    let Some(Shared(s)) = g.as_ref() else { return };
    let Some((path, levels)) = &s.backlight else { return };
    let (lo, hi) = (levels[0] as i64, *levels.last().unwrap() as i64);
    let want = lo + (hi - lo) * p as i64 / 100;
    let level = levels.iter().min_by_key(|&&l| (l as i64 - want).abs()).copied().unwrap_or(hi as u64);
    let _ = devices::eval(&s.it, path, "_BCM", vec![Object::Integer(level).wrap()]);
}

// ---------------------------------------------------------------- Device Manager

/// One firmware (ACPI) device.
#[derive(Clone)]
pub struct AcpiDevice {
    pub path: String,
    pub hid: Option<String>,
    pub cids: Vec<String>,
    pub uid: Option<String>,
    pub status: u64,
}

static DEVICE_LIST: Mutex<Option<Vec<AcpiDevice>>> = Mutex::new(None);

/// Every present firmware device with a hardware ID (worked out once, then cached).
pub fn device_list() -> Vec<AcpiDevice> {
    if let Some(l) = DEVICE_LIST.lock().as_ref() {
        return l.clone();
    }
    let g = STATE.lock();
    let Some(Shared(s)) = g.as_ref() else { return Vec::new() };
    let mut out = Vec::new();
    for d in devices::all_devices(&s.it) {
        let hid = devices::hid(&s.it, &d);
        let cids = devices::cids(&s.it, &d);
        if hid.is_none() && cids.is_empty() {
            continue; // PCI functions and ports, known by address only
        }
        let status = devices::status(&s.it, &d);
        if status & 0x09 == 0 {
            continue; // not present
        }
        let uid = devices::eval(&s.it, &d, "_UID", vec![]).and_then(|o| match &*o {
            Object::Integer(v) => Some(format!("{v}")),
            Object::String(t) => Some(t.trim_end_matches('\0').to_string()),
            _ => None,
        });
        out.push(AcpiDevice { path: d.as_string(), hid, cids, uid, status });
    }
    drop(g);
    *DEVICE_LIST.lock() = Some(out.clone());
    out
}

/// The firmware's ACPI tables: (signature, OEM, OEM table ID, revision, length).
pub fn tables() -> Vec<(String, String, String, u8, u32)> {
    let rsdp = RSDP.load(Ordering::Relaxed);
    if rsdp == 0 {
        return Vec::new();
    }
    let text = |a: usize, n: usize| -> String {
        let b: Vec<u8> = (0..n).map(|i| unsafe { *((a + i) as *const u8) }).collect();
        String::from_utf8_lossy(&b).trim_end_matches(['\0', ' ']).to_string()
    };
    let mut out = Vec::new();
    unsafe {
        if (rsdp as *const [u8; 8]).read_unaligned() != *b"RSD PTR " {
            return out;
        }
        let rev = *((rsdp + 15) as *const u8);
        let (root, entry) = if rev >= 2 && rd64(rsdp + 24) != 0 { (rd64(rsdp + 24) as usize, 8) } else { (rd32(rsdp + 16) as usize, 4) };
        let len = rd32(root + 4) as usize;
        let mut add = |a: usize| out.push((text(a, 4), text(a + 10, 6), text(a + 16, 8), *((a + 8) as *const u8), rd32(a + 4)));
        add(root);
        let mut off = 36;
        let mut n = 0;
        while off + entry <= len && n < 64 {
            n += 1;
            let a = if entry == 8 { rd64(root + off) as usize } else { rd32(root + off) as usize };
            off += entry;
            if a == 0 {
                continue;
            }
            add(a);
            if &sig(a) == b"FACP" {
                let flen = rd32(a + 4) as usize;
                let x = if flen >= 148 { rd64(a + 140) as usize } else { 0 };
                let dsdt = if x != 0 { x } else { rd32(a + 40) as usize };
                if dsdt != 0 {
                    add(dsdt);
                }
            }
        }
    }
    out
}

/// Everything the battery reports about itself (_BIX or _BIF), as label / value pairs.
pub fn battery_details() -> Vec<(String, String)> {
    let g = STATE.lock();
    let Some(Shared(s)) = g.as_ref() else { return Vec::new() };
    let Some((path, _)) = &s.battery else { return Vec::new() };
    let (o, bix) = match devices::eval(&s.it, path, "_BIX", vec![]) {
        Some(o) => (o, true),
        None => match devices::eval(&s.it, path, "_BIF", vec![]) {
            Some(o) => (o, false),
            None => return Vec::new(),
        },
    };
    let Object::Package(p) = &*o else { return Vec::new() };
    let int = |i: usize| p.get(i).and_then(|e| e.as_integer().ok()).filter(|&v| v != 0 && v < 0xFFFF_FFFF);
    let txt = |i: usize| {
        p.get(i).and_then(|e| match &**e {
            Object::String(t) => Some(t.trim_end_matches('\0').trim().to_string()),
            Object::Buffer(b) => Some(String::from_utf8_lossy(b).trim_end_matches('\0').trim().to_string()),
            _ => None,
        })
        .filter(|t| !t.is_empty())
    };
    // _BIX has a revision first and a cycle count; everything else shifts by one or more
    let b = if bix { 1 } else { 0 };
    let unit = if int(b).is_none() { "mWh" } else { "mAh" };
    let mut out = Vec::new();
    let mut put = |k: &str, v: Option<String>| {
        if let Some(v) = v {
            out.push((k.to_string(), v));
        }
    };
    put("Design capacity", int(b + 1).map(|v| format!("{v} {unit}")));
    put("Full charge capacity", int(b + 2).map(|v| format!("{v} {unit}")));
    if let (Some(d), Some(f)) = (int(b + 1), int(b + 2)) {
        put("Health", Some(format!("{}% of design", f * 100 / d)));
    }
    put("Technology", int(b + 3).map(|v| if v == 1 { "Rechargeable" } else { "Primary" }.to_string()));
    put("Design voltage", int(b + 4).map(|v| format!("{v} mV")));
    if bix {
        put("Charge cycles", p.get(8).and_then(|e| e.as_integer().ok()).filter(|&v| v < 0xFFFF_FFFF).map(|v| format!("{v}")));
    }
    let s0 = if bix { 16 } else { 9 };
    put("Model", txt(s0));
    put("Serial number", txt(s0 + 1));
    put("Type", txt(s0 + 2));
    put("Maker", txt(s0 + 3));
    out
}
