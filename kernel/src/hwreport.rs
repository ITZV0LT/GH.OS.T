//! A plain-text report of the computer's hardware, saved to the boot drive as
//! \GHOST\config\hardware.txt so it can be read (and sent along) from another computer. It lists
//! every PCI device with its vendor:device ID, which is what's needed to add a missing driver.

use crate::apps::Sys;
use alloc::format;
use alloc::string::String;
use core::fmt::Write;

pub const PATH: &str = "/system/config/hardware.txt";

pub fn text(sys: &Sys) -> String {
    let info = crate::boot_info();
    let mut s = String::new();
    let _ = writeln!(s, "GH.OS.T {} hardware report", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(s, "Processor: {}", info.cpu);
    let _ = writeln!(s, "Memory: {}", crate::fs::human_size(info.total_ram));
    let _ = writeln!(s, "Display: {} x {}", info.fb.width, info.fb.height);
    let _ = writeln!(s, "Firmware: {} (UEFI {})", info.firmware, info.uefi_rev);
    let _ = writeln!(s);
    let _ = writeln!(s, "Wi-Fi:");
    let wifi = crate::drivers::wifi::adapters();
    if wifi.is_empty() {
        let _ = writeln!(s, "  no wireless adapter found");
    }
    for a in wifi {
        let _ = writeln!(s, "  {} - PCI ID {:04X}:{:04X} at {} - {}", a.name, a.dev.vendor, a.dev.device, a.dev.location(), a.status());
    }
    let _ = writeln!(s);
    let _ = writeln!(s, "Touchpad and battery (ACPI):");
    let acpi = crate::acpi::report();
    if acpi.is_empty() {
        let _ = writeln!(s, "  ACPI didn't run");
    }
    for l in acpi {
        let _ = writeln!(s, "  {l}");
    }
    let _ = writeln!(s);
    let _ = writeln!(s, "Drivers:");
    for e in &sys.drivers.entries {
        let m = e.driver.manifest();
        let d = e.driver.details();
        let _ = writeln!(s, "  {:<12} {:<10} {}", m.id, e.state.label(), d);
    }
    let _ = writeln!(s);
    let _ = writeln!(s, "PCI devices (bus:device.function  vendor:device  class  name):");
    for d in crate::drivers::pci::DEVICES.lock().iter() {
        let _ = writeln!(s, "  {}  {:04X}:{:04X}  {:02X}{:02X}  {}", d.location(), d.vendor, d.device, d.class, d.subclass, format!("{} - {}", d.friendly(), d.class_name()));
    }
    s
}

pub fn save(sys: &mut Sys) {
    let t = text(sys);
    let _ = sys.vfs.write(PATH, t.as_bytes());
}
