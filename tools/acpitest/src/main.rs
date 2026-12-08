//! acpitest: load a DSDT dump into GH.OS.T's ACPI interpreter and find the touchpad, I2C
//! controllers, embedded controller and battery, the way the kernel does.
//!   cargo run --release -- <dsdt.bin> [ssdt.bin ...] [--mem=ADDR=VALUE ...] [--debug]
//! --mem seeds a byte of the fake physical memory (firmware NVS fields such as the touchpad type),
//! --debug prints extra probes of the touchpad and I2C controller objects.
//! (On Windows the DSDT is in the registry: HKLM\HARDWARE\ACPI\DSDT.)

extern crate alloc;

#[path = "../../../kernel/src/acpi/devices.rs"]
mod devices;

use acpi::aml::object::Object;
use acpi::aml::op_region::{OpRegion, RegionHandler, RegionSpace};
use acpi::aml::{AmlError, BaseInterpreter};
use acpi::{Handle, Handler, PciAddress, PhysicalMapping, RawPhysicalMapping};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

static MUTEXES: AtomicU32 = AtomicU32::new(1);
/// Byte values for the fake memory (from --mem ADDR=VALUE).
static MEM: std::sync::Mutex<Vec<(usize, u8)>> = std::sync::Mutex::new(Vec::new());

fn mem8(a: usize) -> u8 {
    MEM.lock().unwrap().iter().find(|m| m.0 == a).map(|m| m.1).unwrap_or(0)
}

/// Hardware stand-in: memory and I/O read as zero / all-ones, writes are logged.
#[derive(Clone)]
struct Host;

impl Handler for Host {
    unsafe fn map_physical_region<T>(&self, physical_address: usize, size: usize) -> RawPhysicalMapping<T> {
        // only used for tables we don't load here
        let buf = vec![0u8; size.max(4096)].leak();
        unsafe { RawPhysicalMapping::new(physical_address, NonNull::new(buf.as_mut_ptr() as *mut T).unwrap(), size, size) }
    }
    unsafe fn unmap_physical_region<T>(&self, _region: RawPhysicalMapping<T>) {}
    fn read_u8(&self, a: usize) -> u8 {
        mem8(a)
    }
    fn read_u16(&self, a: usize) -> u16 {
        mem8(a) as u16 | (mem8(a + 1) as u16) << 8
    }
    fn read_u32(&self, a: usize) -> u32 {
        self.read_u16(a) as u32 | (self.read_u16(a + 2) as u32) << 16
    }
    fn read_u64(&self, a: usize) -> u64 {
        self.read_u32(a) as u64 | (self.read_u32(a + 4) as u64) << 32
    }
    fn write_u8(&self, a: usize, v: u8) {
        let mut m = MEM.lock().unwrap();
        m.retain(|e| e.0 != a);
        m.push((a, v));
    }
    fn write_u16(&self, a: usize, v: u16) {
        self.write_u8(a, v as u8);
        self.write_u8(a + 1, (v >> 8) as u8);
    }
    fn write_u32(&self, a: usize, v: u32) {
        self.write_u16(a, v as u16);
        self.write_u16(a + 2, (v >> 16) as u16);
    }
    fn write_u64(&self, a: usize, v: u64) {
        self.write_u32(a, v as u32);
        self.write_u32(a + 4, (v >> 32) as u32);
    }
    fn read_io_u8(&self, _p: u16) -> u8 {
        0xFF
    }
    fn read_io_u16(&self, _p: u16) -> u16 {
        0xFFFF
    }
    fn read_io_u32(&self, _p: u16) -> u32 {
        0xFFFF_FFFF
    }
    fn write_io_u8(&self, _p: u16, _v: u8) {}
    fn write_io_u16(&self, _p: u16, _v: u16) {}
    fn write_io_u32(&self, _p: u16, _v: u32) {}
    fn read_pci_u8(&self, _a: PciAddress, _o: u16) -> u8 {
        0xFF
    }
    fn read_pci_u16(&self, _a: PciAddress, _o: u16) -> u16 {
        0xFFFF
    }
    fn read_pci_u32(&self, _a: PciAddress, _o: u16) -> u32 {
        0xFFFF_FFFF
    }
    fn write_pci_u8(&self, _a: PciAddress, _o: u16, _v: u8) {}
    fn write_pci_u16(&self, _a: PciAddress, _o: u16, _v: u16) {}
    fn write_pci_u32(&self, _a: PciAddress, _o: u16, _v: u32) {}
    fn nanos_since_boot(&self) -> u64 {
        std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64
    }
    fn stall(&self, _us: u64) {}
    fn sleep(&self, _ms: u64) {}
    fn create_mutex(&self) -> Handle {
        Handle(MUTEXES.fetch_add(1, Ordering::Relaxed))
    }
    fn acquire(&self, _m: Handle, _t: u16) -> Result<(), AmlError> {
        Ok(())
    }
    fn release(&self, _m: Handle) {}
}

/// A fake embedded controller: 256 bytes of RAM, with a plausible battery in it is not
/// possible (layouts differ per laptop), so this only checks that EC accesses work.
struct FakeEc(std::sync::Mutex<RefCell<[u8; 256]>>);

impl RegionHandler for FakeEc {
    fn read_u8(&self, r: &OpRegion, off: usize) -> Result<u8, AmlError> {
        Ok(self.0.lock().unwrap().borrow()[(r.base as usize + off) & 0xFF])
    }
    fn read_u16(&self, r: &OpRegion, off: usize) -> Result<u16, AmlError> {
        Ok(self.read_u8(r, off)? as u16 | (self.read_u8(r, off + 1)? as u16) << 8)
    }
    fn read_u32(&self, r: &OpRegion, off: usize) -> Result<u32, AmlError> {
        Ok(self.read_u16(r, off)? as u32 | (self.read_u16(r, off + 2)? as u32) << 16)
    }
    fn read_u64(&self, r: &OpRegion, off: usize) -> Result<u64, AmlError> {
        Ok(self.read_u32(r, off)? as u64 | (self.read_u32(r, off + 4)? as u64) << 32)
    }
    fn write_u8(&self, r: &OpRegion, off: usize, v: u8) -> Result<(), AmlError> {
        self.0.lock().unwrap().borrow_mut()[(r.base as usize + off) & 0xFF] = v;
        Ok(())
    }
    fn write_u16(&self, r: &OpRegion, off: usize, v: u16) -> Result<(), AmlError> {
        self.write_u8(r, off, v as u8)?;
        self.write_u8(r, off + 1, (v >> 8) as u8)
    }
    fn write_u32(&self, r: &OpRegion, off: usize, v: u32) -> Result<(), AmlError> {
        self.write_u16(r, off, v as u16)?;
        self.write_u16(r, off + 2, (v >> 16) as u16)
    }
    fn write_u64(&self, r: &OpRegion, off: usize, v: u64) -> Result<(), AmlError> {
        self.write_u32(r, off, v as u32)?;
        self.write_u32(r, off + 4, (v >> 32) as u32)
    }
}
unsafe impl Send for FakeEc {}
unsafe impl Sync for FakeEc {}

struct Log;
impl log::Log for Log {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Warn
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            println!("  [{}] {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    log::set_logger(&Log).unwrap();
    log::set_max_level(log::LevelFilter::Warn);
    let mut files: Vec<String> = Vec::new();
    let mut debug = false;
    for a in std::env::args().skip(1) {
        if a == "--debug" {
            debug = true;
        } else if let Some(kv) = a.strip_prefix("--mem=") {
            let (k, v) = kv.split_once('=').expect("--mem=ADDR=VALUE");
            let k = usize::from_str_radix(k.trim_start_matches("0x"), 16).unwrap();
            let v = u8::from_str_radix(v.trim_start_matches("0x"), 16).unwrap();
            MEM.lock().unwrap().push((k, v));
        } else {
            files.push(a);
        }
    }
    assert!(!files.is_empty(), "usage: acpitest <dsdt.bin> [ssdt.bin ...] [--mem=ADDR=VALUE ...] [--debug]");
    let first = std::fs::read(&files[0]).unwrap();
    let it: devices::Interp<Host> = BaseInterpreter::new(Host, first[8], None, None::<PhysicalMapping<Host, _>>);
    it.install_region_handler(RegionSpace::EmbeddedControl, Box::new(FakeEc(std::sync::Mutex::new(RefCell::new([0; 256])))));
    for f in &files {
        let t = std::fs::read(f).unwrap();
        let len = u32::from_le_bytes([t[4], t[5], t[6], t[7]]) as usize;
        match it.load_table(&t[36..len.min(t.len())]) {
            Ok(()) => println!("loaded {f} ({} bytes)", t.len()),
            Err(e) => println!("FAILED to load {f}: {e:?}"),
        }
    }
    it.initialize_namespace();
    let devs = devices::all_devices(&it);
    println!("{} devices in the namespace", devs.len());

    println!("\nI2C HID devices (touchpads, touchscreens):");
    for d in devices::i2c_hid_devices(&it, &devs) {
        println!("  {} {}: address {:#04x}, {} kHz, controller {:?}, HID descriptor register {:?}, interrupt {:?}", d.path.as_string(), d.hid, d.address, d.speed / 1000, d.controller.as_ref().map(|c| c.as_string()), d.desc_reg, d.gpio.as_ref().map(|g| (g.0, g.1.as_ref().map(|n| n.as_string()), g.2)));
        if let Some(c) = &d.controller {
            let c = devices::i2c_controller(&it, c);
            println!("    controller {} {}: MMIO {:x?}, _ADR {:x?}, FMCN {:?}, SSCN {:?}", c.path.as_string(), c.hid, c.mmio, c.adr, c.fmcn, c.sscn);
        }
    }
    println!("\nAll candidate touchpad devices regardless of _STA:");
    for (p, h) in devices::find(&it, &devs, &["PNP0C50", "ACPI0C50"]) {
        println!("  {} {} _STA={:#x} CIDs={:?}", p.as_string(), h, devices::status(&it, &p), devices::cids(&it, &p));
    }
    // Acer Aspire probes, kept for diagnosing touchpad discovery on other firmware
    if debug {
        for d in devs.iter().filter(|d| {
            let s = d.as_string();
            s.contains("TPAD") || s.contains("PS2M") || s.ends_with("I2CD")
        }) {
            for seg in ["_HID", "_CID", "_STA"] {
                let r = it.evaluate_if_present(devices::child(d, seg).unwrap(), vec![]);
                println!("  debug {}.{seg} -> {:?}", d.as_string(), r.map(|o| o.map(|o| format!("{}", *o))));
            }
        }
        for n in [r"\TPDF", r"\TPDD", r"\_SB_.IC3E", r"\_SB_.FRTB", r"\TSOS", r"\OSYS"] {
            if let Ok(name) = <acpi::aml::namespace::AmlName as std::str::FromStr>::from_str(n) {
                let o = it.namespace.lock().get(name);
                if let Ok(o) = &o {
                    if let Object::FieldUnit(f) = &**o {
                        if let acpi::aml::object::FieldUnitKind::Normal { region } = &f.kind {
                            if let Object::OpRegion(r) = &**region {
                                println!("  debug {n}: {:?} region at {:#x}, bit {} (byte {:#x}), {} bits", r.space, r.base, f.bit_index, r.base as usize + f.bit_index / 8, f.bit_length);
                            }
                        }
                    }
                }
                println!("  debug {n} = {:?}", o.map(|o| format!("{}", *o)));
            }
        }
        for d in devs.iter().filter(|d| d.as_string().ends_with("TPAD")) {
            println!("  debug {} _HID {:?} _CID {:?}", d.as_string(), devices::hid(&it, d), devices::cids(&it, d));
            for r in devices::resources(&it, d) {
                println!("  debug   resource {r:?}");
            }
            let args = vec![
                Object::Buffer(vec![0xF7, 0xF6, 0xDF, 0x3C, 0x67, 0x42, 0x55, 0x45, 0xAD, 0x05, 0xB3, 0x0A, 0x3D, 0x89, 0x38, 0xDE]).wrap(),
                Object::Integer(1).wrap(),
                Object::Integer(1).wrap(),
                Object::Package(vec![]).wrap(),
            ];
            if let Some(o) = devices::eval(&it, d, "_CRS", vec![]) {
                if let Ok(b) = o.as_buffer() {
                    println!("  debug   _CRS bytes {:02x?}", b);
                }
            }
            println!("  debug   _DSM(HID) -> {:?}", it.evaluate_if_present(devices::child(d, "_DSM").unwrap(), args).map(|o| o.map(|o| format!("{}", *o))));
        }
        for (p, _) in devices::find(&it, &devs, &["AMDI0010", "PNP0C50"]) {
            let segs: Vec<&str> = ["_PS0", "_PS3", "_PSC", "_INI", "_PR0", "_DEP", "_RST", "_DSD"]
                .into_iter()
                .filter(|s| devices::child(&p, s).is_some_and(|n| it.namespace.lock().get(n).is_ok()))
                .collect();
            println!("  methods {}: {:?}", p.as_string(), segs);
        }
    }
    println!("\nI2C / GPIO controllers:");
    for (p, h) in devices::find(&it, &devs, &["AMDI0010", "AMDI0019", "AMD0010", "AMDI0030", "INT33C2", "INT33C3", "INT3432", "INT3433", "INT3442", "INT3443", "INT3444", "INT3445", "INT3446", "INT3447", "80860F41", "808622C1"]) {
        println!("  {} {} _STA={:#x} MMIO {:x?}", p.as_string(), h, devices::status(&it, &p), devices::mmio_base(&it, &p));
    }
    println!("\nEmbedded controller: {:?}", devices::ec_ports(&it, &devs).map(|(p, d, c)| (p.as_string(), d, c)));
    if let Some((p, _, _)) = devices::ec_ports(&it, &devs) {
        let r = devices::eval(&it, &p, "_REG", vec![Object::Integer(3).wrap(), Object::Integer(1).wrap()]);
        println!("  _REG(EC, connect) -> {}", if r.is_some() { "ran" } else { "not present / failed" });
    }
    println!("\nBatteries:");
    for (p, h) in devices::find(&it, &devs, &["PNP0C0A"]) {
        let full = devices::battery_full(&it, &p);
        println!("  {} {} _STA={:#x} full capacity {:?} status {:?}", p.as_string(), h, devices::status(&it, &p), full, devices::battery_status(&it, &p, full));
    }
    println!("\nAC adapters:");
    for (p, h) in devices::find(&it, &devs, &["ACPI0003"]) {
        println!("  {} {} online {:?}", p.as_string(), h, devices::ac_online(&it, &p));
    }
}
