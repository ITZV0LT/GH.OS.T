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
    let dongle = crate::drivers::usbwifi::dongle();
    if wifi.is_empty() && dongle.is_none() {
        let _ = writeln!(s, "  no wireless adapter found");
    }
    for a in wifi {
        let _ = writeln!(s, "  {} - PCI ID {:04X}:{:04X} at {} - {}", a.name, a.dev.vendor, a.dev.device, a.dev.location(), a.status());
    }
    if let Some(d) = dongle {
        let id = d.driver();
        let st = d.error.map(|e| format!("didn't start: {e}")).or_else(|| crate::drivers::wifi::running_status(id)).unwrap_or_else(|| "starting".into());
        let _ = writeln!(s, "  {} ({}) - USB ID {:04X}:{:04X} - {st}", d.name, d.chip.label(), d.vid, d.pid);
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
    installer_logs(sys, "hardware.txt", t.as_bytes());
}

/// Where the installation USB stick GH.OS.T booted from is mounted, once found.
static STICK: spin::Mutex<Option<String>> = spin::Mutex::new(None);

/// The disk holding the installation stick GH.OS.T is running from, once found.
pub fn installer_stick_disk() -> Option<u32> {
    let m = STICK.lock().clone()?;
    crate::storage::volumes::volumes().into_iter().find(|v| v.mount.as_deref() == Some(m.as_str())).map(|v| v.disk_id)
}

/// Installation media keeps nothing else, but when it's a USB stick its \GHOST\logs folder
/// gets the boot log and hardware report, so a test on another PC can be read afterwards.
pub fn installer_logs(sys: &mut Sys, name: &str, data: &[u8]) {
    use crate::storage::{Bus, volumes};
    if crate::bootmedia::media() != crate::bootmedia::Media::Installer {
        return;
    }
    let mut stick = STICK.lock();
    if stick.is_none() {
        for v in volumes::volumes().into_iter().filter(|v| matches!(v.bus, Bus::Usb | Bus::Sd) && v.can_write && v.fs_type.is_some_and(|f| f.starts_with("FAT"))) {
            let was_mounted = v.mount.is_some();
            let Ok(m) = volumes::mount(&mut sys.vfs, &v.id, true) else { continue };
            if sys.vfs.read(&format!("{m}/GHOST/media.cfg")).is_ok() {
                crate::klog!("logs: saving to the installation stick ({m}/GHOST/logs)");
                *stick = Some(m);
                break;
            }
            if !was_mounted {
                let _ = volumes::unmount(&mut sys.vfs, &v.id);
            }
        }
    }
    if let Some(m) = stick.as_ref() {
        let _ = sys.vfs.mkdir_all(&format!("{m}/GHOST/logs"));
        if sys.vfs.write(&format!("{m}/GHOST/logs/{name}"), data).is_err() {
            *stick = None;
        }
    }
}
