//! Everything GH.OS.T knows about the computer's hardware, gathered into one list for Device
//! Manager: PCI devices (with the driver that runs each), USB devices, disks, the processor and
//! memory, firmware (SMBIOS, ACPI) devices, input devices, the battery and network connections.
//!
//! Drivers can attach extra facts to a device with `note` (the sound driver adds the codec, for
//! example), keyed by "pci:<location>".

use crate::apps::Sys;
use crate::drivers::pci::{self, Device};
use crate::gfx::icons::Icon;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Cat {
    Unsupported,
    Computer,
    Processor,
    Memory,
    Display,
    Sound,
    Network,
    Storage,
    Disks,
    Usb,
    Input,
    Power,
    System,
    Firmware,
}

pub const CATS: &[Cat] = &[
    Cat::Unsupported,
    Cat::Computer,
    Cat::Processor,
    Cat::Memory,
    Cat::Display,
    Cat::Sound,
    Cat::Network,
    Cat::Storage,
    Cat::Disks,
    Cat::Usb,
    Cat::Input,
    Cat::Power,
    Cat::System,
    Cat::Firmware,
];

impl Cat {
    pub fn name(self) -> &'static str {
        match self {
            Cat::Unsupported => "Unknown or unsupported",
            Cat::Computer => "Computer",
            Cat::Processor => "Processor",
            Cat::Memory => "Memory",
            Cat::Display => "Display",
            Cat::Sound => "Sound",
            Cat::Network => "Network",
            Cat::Storage => "Storage controllers",
            Cat::Disks => "Disks and cards",
            Cat::Usb => "USB",
            Cat::Input => "Keyboards, mice and touchpads",
            Cat::Power => "Battery and power",
            Cat::System => "System devices",
            Cat::Firmware => "Firmware (ACPI)",
        }
    }
    pub fn icon(self) -> Icon {
        match self {
            Cat::Unsupported => Icon::Warning,
            Cat::Computer => Icon::Monitor,
            Cat::Processor | Cat::Memory | Cat::System | Cat::Firmware => Icon::Chip,
            Cat::Display => Icon::Monitor,
            Cat::Sound => Icon::Speaker,
            Cat::Network => Icon::Network,
            Cat::Storage | Cat::Disks => Icon::Disk,
            Cat::Usb => Icon::Usb,
            Cat::Input => Icon::Mouse,
            Cat::Power => Icon::Battery,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum State {
    /// A GH.OS.T driver runs it.
    Working,
    /// Runs on a generic driver with basic features (the screen on the UEFI framebuffer).
    Basic,
    /// Needs a driver GH.OS.T doesn't have.
    NoDriver,
    /// Its driver isn't running (stopped, disabled or failed).
    NotRunning(String),
    /// Nothing to drive (bridges, firmware objects, facts).
    Info,
}

#[derive(Clone)]
pub struct Dev {
    pub cat: Cat,
    pub name: String,
    /// Short ID line under the name ("PCI 10EC:8179", "USB 0BDA:8179").
    pub ids: String,
    pub state: State,
    pub props: Vec<(String, String)>,
}

static NOTES: Mutex<BTreeMap<String, Vec<(String, String)>>> = Mutex::new(BTreeMap::new());

/// Attach a fact to a device ("pci:00:1b.0"), replacing an earlier one with the same label.
pub fn note(key: &str, label: &str, value: String) {
    let mut n = NOTES.lock();
    let v = n.entry(key.to_string()).or_default();
    match v.iter_mut().find(|p| p.0 == label) {
        Some(p) => p.1 = value,
        None => v.push((label.to_string(), value)),
    }
}

fn notes(key: &str) -> Vec<(String, String)> {
    NOTES.lock().get(key).cloned().unwrap_or_default()
}

fn kv(k: &str, v: impl Into<String>) -> (String, String) {
    (k.to_string(), v.into())
}

// ---------------------------------------------------------------- gathering

/// Every device, in category order.
pub fn gather(sys: &Sys) -> Vec<Dev> {
    let mut out = Vec::new();
    computer(&mut out);
    processor(&mut out);
    memory(&mut out);
    pci_devices(sys, &mut out);
    screen(&mut out);
    usb_devices(&mut out);
    disks(&mut out);
    network(&mut out);
    input(sys, &mut out);
    power(&mut out);
    firmware(&mut out);
    out.sort_by(|a, b| a.cat.cmp(&b.cat));
    out
}

/// How many devices need a driver GH.OS.T doesn't have (for Settings > System).
pub fn unsupported_count(sys: &Sys) -> usize {
    let mut v = Vec::new();
    pci_devices(sys, &mut v);
    usb_devices(&mut v);
    v.iter().filter(|d| d.cat == Cat::Unsupported).count()
}

fn computer(out: &mut Vec<Dev>) {
    let info = crate::boot_info();
    let mut props = crate::smbios::computer();
    let maker = props.iter().find(|p| p.0 == "Manufacturer").map(|p| p.1.clone());
    let model = props.iter().find(|p| p.0 == "Model").map(|p| p.1.clone());
    props.push(kv("UEFI firmware", format!("{} (UEFI {})", info.firmware, info.uefi_rev)));
    if let Some(v) = crate::smbios::version() {
        props.push(kv("SMBIOS version", v));
    }
    if let Some(h) = hypervisor() {
        props.push(kv("Virtual machine", h));
    }
    props.push(kv("GH.OS.T version", env!("CARGO_PKG_VERSION")));
    let name = match (maker, model) {
        (Some(a), Some(b)) if b.starts_with(&a) => b,
        (Some(a), Some(b)) => format!("{a} {b}"),
        (None, Some(b)) => b,
        (Some(a), None) => a,
        _ => "This computer".into(),
    };
    out.push(Dev { cat: Cat::Computer, name, ids: String::new(), state: State::Info, props });
}

fn hypervisor() -> Option<String> {
    use core::arch::x86_64::__cpuid;
    if __cpuid(1).ecx & (1 << 31) == 0 {
        return None;
    }
    let r = __cpuid(0x4000_0000);
    let mut b = [0u8; 12];
    b[0..4].copy_from_slice(&r.ebx.to_le_bytes());
    b[4..8].copy_from_slice(&r.ecx.to_le_bytes());
    b[8..12].copy_from_slice(&r.edx.to_le_bytes());
    let id = String::from_utf8_lossy(&b).trim_end_matches('\0').to_string();
    Some(match id.as_str() {
        "KVMKVMKVM" => "KVM / QEMU".into(),
        "TCGTCGTCGTCG" => "QEMU".into(),
        "Microsoft Hv" => "Hyper-V".into(),
        "VMwareVMware" => "VMware".into(),
        "VBoxVBoxVBox" => "VirtualBox".into(),
        _ => id,
    })
}

fn processor(out: &mut Vec<Dev>) {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let l1 = __cpuid(1);
    let base_family = (l1.eax >> 8) & 0xF;
    let family = if base_family == 0xF { base_family + ((l1.eax >> 20) & 0xFF) } else { base_family };
    let model = if base_family == 0x6 || base_family == 0xF { ((l1.eax >> 4) & 0xF) | ((l1.eax >> 12) & 0xF0) } else { (l1.eax >> 4) & 0xF };
    let max = __cpuid(0).eax;
    let mut feats: Vec<&str> = Vec::new();
    let bit = |r: u32, b: u32| r & (1 << b) != 0;
    if bit(l1.edx, 26) {
        feats.push("SSE2");
    }
    if bit(l1.ecx, 0) {
        feats.push("SSE3");
    }
    if bit(l1.ecx, 9) {
        feats.push("SSSE3");
    }
    if bit(l1.ecx, 20) {
        feats.push("SSE4.2");
    }
    if bit(l1.ecx, 25) {
        feats.push("AES-NI");
    }
    if bit(l1.ecx, 28) {
        feats.push("AVX");
    }
    if bit(l1.ecx, 30) {
        feats.push("RDRAND");
    }
    if bit(l1.ecx, 5) {
        feats.push("VT-x");
    }
    if max >= 7 {
        let l7 = __cpuid_count(7, 0);
        if bit(l7.ebx, 5) {
            feats.push("AVX2");
        }
        if bit(l7.ebx, 16) {
            feats.push("AVX-512");
        }
        if bit(l7.ebx, 29) {
            feats.push("SHA");
        }
    }
    if __cpuid(0x8000_0000).eax >= 0x8000_0001 && bit(__cpuid(0x8000_0001).ecx, 2) {
        feats.push("AMD-V");
    }
    let mut props = Vec::new();
    props.push(kv("Name", crate::arch::cpu_brand()));
    props.push(kv("Vendor", crate::arch::cpu_vendor()));
    props.push(kv("Family / model / stepping", format!("{family} / {model} / {} (0x{family:X} / 0x{model:X})", l1.eax & 0xF)));
    props.push(kv("CPUID signature", format!("{:08X}", l1.eax)));
    let logical = if l1.edx & (1 << 28) != 0 { ((l1.ebx >> 16) & 0xFF).max(1) } else { 1 };
    props.push(kv("Logical processors per package", format!("{logical}")));
    props.push(kv("Features", feats.join(", ")));
    if let Some(t) = crate::hwmon::cpu_temp() {
        props.push(kv("Temperature", format!("{t} °C")));
    }
    for p in crate::smbios::processors().into_iter().take(1) {
        props.extend(p);
    }
    out.push(Dev { cat: Cat::Processor, name: crate::arch::cpu_brand(), ids: format!("CPUID {:08X}", l1.eax), state: State::Working, props });
}

fn memory(out: &mut Vec<Dev>) {
    let info = crate::boot_info();
    let mods = crate::smbios::memory_modules();
    let mut props = alloc::vec![kv("Usable memory", crate::fs::human_size(info.total_ram))];
    props.push(kv("Modules", format!("{}", mods.len())));
    out.push(Dev { cat: Cat::Memory, name: "System memory".into(), ids: crate::fs::human_size(info.total_ram), state: State::Info, props });
    for (slot, p) in mods {
        let size = p.iter().find(|x| x.0 == "Size").map(|x| x.1.clone()).unwrap_or_default();
        let typ = p.iter().find(|x| x.0 == "Type").map(|x| x.1.clone()).unwrap_or_default();
        let part = p.iter().find(|x| x.0 == "Part number").map(|x| x.1.clone()).unwrap_or_default();
        out.push(Dev { cat: Cat::Memory, name: format!("{size} {typ} ({slot})").trim().to_string(), ids: part, state: State::Info, props: p });
    }
}

/// Does a device of this class need a driver to be useful? Bridges and other plumbing don't.
fn needs_driver(d: &Device) -> bool {
    match d.class {
        0x01 | 0x02 | 0x03 | 0x04 | 0x09 | 0x0D | 0x0F | 0x10 => true,
        0x0C => matches!(d.subclass, 0x00 | 0x03 | 0x07 | 0x80) && !(d.subclass == 0x03 && d.prog_if == 0xFE),
        0x08 => d.subclass == 0x05,
        0xFF => true,
        _ => false,
    }
}

fn pci_category(d: &Device) -> Cat {
    match (d.class, d.subclass) {
        (0x01, _) | (0x08, 0x05) => Cat::Storage,
        (0x02, _) | (0x0D, _) => Cat::Network,
        (0x03, _) => Cat::Display,
        (0x04, _) => Cat::Sound,
        (0x0C, 0x03) => Cat::Usb,
        (0x09, _) => Cat::Input,
        (0xFF, _) if d.vendor == 0x10EC && (0x5200..=0x52FF).contains(&d.device) => Cat::Storage,
        _ => Cat::System,
    }
}

fn pci_link_speed(s: u32) -> &'static str {
    match s {
        1 => "2.5 GT/s (PCIe 1)",
        2 => "5 GT/s (PCIe 2)",
        3 => "8 GT/s (PCIe 3)",
        4 => "16 GT/s (PCIe 4)",
        5 => "32 GT/s (PCIe 5)",
        _ => "unknown",
    }
}

fn pci_devices(sys: &Sys, out: &mut Vec<Dev>) {
    let devices = pci::DEVICES.lock().clone();
    for d in devices {
        let loc = d.location();
        let rev = d.read(0x08) & 0xFF;
        let header = (d.read(0x0C) >> 16) & 0x7F;
        let sub = if header == 0 { d.read(0x2C) } else { 0 };
        let (sv, sd) = ((sub & 0xFFFF) as u16, (sub >> 16) as u16);
        let driver = sys.drivers.entries.iter().find(|e| e.driver.handles(&d));
        let mut props = Vec::new();
        props.push(kv("Name", d.friendly()));
        props.push(kv("Vendor", format!("{} ({:04X})", d.vendor_name(), d.vendor)));
        props.push(kv("Device ID", format!("{:04X}", d.device)));
        if sv != 0 && sv != 0xFFFF {
            props.push(kv("Subsystem", format!("{} {:04X}:{:04X}", pci::vendor_name(sv), sv, sd)));
        }
        props.push(kv("Revision", format!("{rev:02X}")));
        props.push(kv("Hardware ID", format!("PCI\\VEN_{:04X}&DEV_{:04X}&SUBSYS_{:04X}{:04X}&REV_{rev:02X}", d.vendor, d.device, sd, sv)));
        props.push(kv("Class", format!("{} ({:02X}{:02X}{:02X})", d.class_name(), d.class, d.subclass, d.prog_if)));
        props.push(kv("Location", format!("PCI bus {}, device {}, function {} ({loc})", d.bus, d.dev, d.func)));
        let state = match driver {
            Some(e) => {
                let m = e.driver.manifest();
                props.push(kv("Driver", format!("{} ({})", m.name, m.id)));
                props.push(kv("Driver status", e.state.label()));
                let det = e.driver.details();
                if !det.is_empty() {
                    props.push(kv("Driver details", det));
                }
                if e.state == crate::drivers::State::Running { State::Working } else { State::NotRunning(e.state.label()) }
            }
            None if d.class == 0x03 => {
                props.push(kv("Driver", "UEFI framebuffer (basic display: no acceleration, fixed resolution)"));
                State::Basic
            }
            None if needs_driver(&d) => {
                props.push(kv("Driver", "None: GH.OS.T has no driver for this device yet"));
                State::NoDriver
            }
            None => {
                props.push(kv("Driver", "None needed"));
                State::Info
            }
        };
        if header == 0 {
            let irq = d.read(0x3C);
            let pin = (irq >> 8) & 0xFF;
            if pin != 0 {
                props.push(kv("Interrupt", format!("line {}, pin INT{}", irq & 0xFF, (b'A' + (pin as u8).saturating_sub(1).min(3)) as char)));
            }
            let mut i = 0u8;
            while i < 6 {
                let lo = d.read(0x10 + i * 4);
                if lo != 0 {
                    if lo & 1 != 0 {
                        props.push(kv(&format!("BAR {i}"), format!("I/O ports at {:#x}", lo & 0xFFFC)));
                    } else if (lo >> 1) & 3 == 2 && i < 5 {
                        let hi = d.read(0x14 + i * 4) as u64;
                        props.push(kv(&format!("BAR {i}"), format!("64-bit memory at {:#x}{}", (hi << 32) | (lo & 0xFFFF_FFF0) as u64, if lo & 8 != 0 { ", prefetchable" } else { "" })));
                        i += 1;
                    } else {
                        props.push(kv(&format!("BAR {i}"), format!("32-bit memory at {:#x}{}", lo & 0xFFFF_FFF0, if lo & 8 != 0 { ", prefetchable" } else { "" })));
                    }
                }
                i += 1;
            }
        }
        // capabilities
        let mut caps = Vec::new();
        if d.read(0x04) & (1 << 20) != 0 {
            let mut ptr = (d.read(0x34) & 0xFC) as u8;
            for _ in 0..48 {
                if ptr < 0x40 {
                    break;
                }
                let h = d.read(ptr);
                match h & 0xFF {
                    0x01 => caps.push("Power management"),
                    0x05 => caps.push("MSI"),
                    0x11 => caps.push("MSI-X"),
                    0x10 => {
                        caps.push("PCI Express");
                        let lcap = d.read(ptr + 0x0C);
                        let lsta = d.read(ptr + 0x10) >> 16;
                        if lcap & 0xF != 0 {
                            props.push(kv(
                                "PCIe link",
                                format!("x{} at {} (maximum x{} at {})", (lsta >> 4) & 0x3F, pci_link_speed(lsta & 0xF), (lcap >> 4) & 0x3F, pci_link_speed(lcap & 0xF)),
                            ));
                        }
                    }
                    0x09 => caps.push("Vendor specific"),
                    0x12 => caps.push("SATA"),
                    _ => {}
                }
                ptr = ((h >> 8) & 0xFC) as u8;
            }
        }
        if !caps.is_empty() {
            props.push(kv("Capabilities", caps.join(", ")));
        }
        props.extend(notes(&format!("pci:{loc}")));
        let cat = if state == State::NoDriver { Cat::Unsupported } else { pci_category(&d) };
        out.push(Dev { cat, name: d.friendly(), ids: format!("PCI {:04X}:{:04X}", d.vendor, d.device), state, props });
    }
}

fn screen(out: &mut Vec<Dev>) {
    let fb = &crate::boot_info().fb;
    let props = alloc::vec![
        kv("Resolution", format!("{} x {}", fb.width, fb.height)),
        kv("Pixels per line", format!("{}", fb.stride)),
        kv("Driver", "UEFI framebuffer (GOP), set by the firmware at boot"),
        kv("Brightness control", if crate::acpi::brightness_control() { "Yes" } else { "No" }),
    ];
    out.push(Dev { cat: Cat::Display, name: format!("Screen ({} x {})", fb.width, fb.height), ids: String::new(), state: State::Basic, props });
}

pub fn usb_vendor(v: u16) -> &'static str {
    match v {
        0x03F0 => "HP",
        0x0403 => "FTDI",
        0x0409 => "NEC",
        0x041E => "Creative",
        0x045E => "Microsoft",
        0x046A => "Cherry",
        0x046D => "Logitech",
        0x0489 => "Foxconn",
        0x04CA => "Lite-On",
        0x04E8 => "Samsung",
        0x04F2 => "Chicony",
        0x04F3 => "Elan",
        0x0502 => "Acer",
        0x054C => "Sony",
        0x056E => "Elecom",
        0x058F => "Alcor Micro",
        0x05AC => "Apple",
        0x05C6 => "Qualcomm",
        0x05E3 => "Genesys Logic",
        0x0627 | 0x46F4 => "QEMU",
        0x06CB => "Synaptics",
        0x0781 => "SanDisk",
        0x07B8 => "AboCom",
        0x08BB => "Texas Instruments",
        0x090C => "Silicon Motion",
        0x0951 => "Kingston",
        0x0A12 => "Cambridge Silicon Radio",
        0x0B05 => "ASUS",
        0x0BC2 => "Seagate",
        0x0BDA => "Realtek",
        0x0C45 => "Microdia",
        0x0CF3 => "Qualcomm Atheros",
        0x0E8D => "MediaTek",
        0x1038 => "SteelSeries",
        0x1058 => "Western Digital",
        0x10C4 => "Silicon Labs",
        0x12D1 => "Huawei",
        0x138A => "Validity",
        0x13D3 => "IMC Networks",
        0x148F => "Ralink",
        0x152D => "JMicron",
        0x1532 => "Razer",
        0x174C => "ASMedia",
        0x17EF => "Lenovo",
        0x18D1 => "Google",
        0x1A86 => "QinHeng",
        0x1BCF => "Sunplus",
        0x1D6B => "Linux Foundation",
        0x2001 => "D-Link",
        0x2109 => "VIA Labs",
        0x22B8 => "Motorola",
        0x2357 => "TP-Link",
        0x27C6 => "Goodix",
        0x2C4E => "Mercusys",
        0x2C7C => "Quectel",
        0x413C => "Dell",
        0x5986 => "Bison (webcam)",
        0x7392 => "Edimax",
        0x8087 => "Intel",
        _ => "",
    }
}

fn usb_devices(out: &mut Vec<Dev>) {
    for u in crate::drivers::xhci::devices() {
        let vendor = usb_vendor(u.vid);
        let class = if u.class.0 != 0 { u.class.0 } else { u.interfaces.first().map(|i| i.1).unwrap_or(0) };
        let name = if !u.product.is_empty() {
            if !u.manufacturer.is_empty() && !u.product.contains(&u.manufacturer) { format!("{} {}", u.manufacturer, u.product) } else { u.product.clone() }
        } else if !vendor.is_empty() {
            format!("{vendor} {}", crate::drivers::xhci::class_name(class).to_lowercase())
        } else {
            format!("USB {}", crate::drivers::xhci::class_name(class).to_lowercase())
        };
        let mut props = Vec::new();
        props.push(kv("Name", name.clone()));
        if !u.manufacturer.is_empty() {
            props.push(kv("Manufacturer", u.manufacturer.clone()));
        }
        if !u.product.is_empty() {
            props.push(kv("Product", u.product.clone()));
        }
        if !u.serial.is_empty() {
            props.push(kv("Serial number", u.serial.clone()));
        }
        props.push(kv("Vendor ID", if vendor.is_empty() { format!("{:04X}", u.vid) } else { format!("{:04X} ({vendor})", u.vid) }));
        props.push(kv("Product ID", format!("{:04X}", u.pid)));
        props.push(kv("Hardware ID", format!("USB\\VID_{:04X}&PID_{:04X}&REV_{:04X}", u.vid, u.pid, u.release)));
        props.push(kv("USB version", format!("{:X}.{:02X}", u.usb_version >> 8, u.usb_version & 0xFF)));
        props.push(kv("Device release", format!("{:X}.{:02X}", u.release >> 8, u.release & 0xFF)));
        props.push(kv("Speed", u.speed_name()));
        props.push(kv("Plugged into", format!("{} ({})", u.location, u.controller)));
        props.push(kv("Device class", format!("{} ({:02X}/{:02X}/{:02X})", crate::drivers::xhci::class_name(u.class.0), u.class.0, u.class.1, u.class.2)));
        for (n, c, s, p) in &u.interfaces {
            props.push(kv(&format!("Interface {n}"), format!("{} ({c:02X}/{s:02X}/{p:02X})", crate::drivers::xhci::class_name(*c))));
        }
        if u.max_power_ma > 0 {
            props.push(kv("Maximum power", format!("{} mA", u.max_power_ma)));
        }
        let state = if u.function.is_empty() {
            props.push(kv("Driver", "None: GH.OS.T has no driver for this device yet"));
            State::NoDriver
        } else {
            props.push(kv("Driver", format!("USB (xHCI): used as a {}", u.function)));
            State::Working
        };
        let cat = if state == State::NoDriver { Cat::Unsupported } else { Cat::Usb };
        out.push(Dev { cat, name, ids: format!("USB {:04X}:{:04X}", u.vid, u.pid), state, props });
    }
}

fn disks(out: &mut Vec<Dev>) {
    let vols = crate::storage::volumes::volumes();
    for (id, disk) in crate::storage::disks() {
        let info = disk.lock().info.clone();
        let mut props = alloc::vec![
            kv("Model", info.model.clone()),
            kv("Serial number", if info.serial.is_empty() { "-".to_string() } else { info.serial.clone() }),
            kv("Connection", info.bus.name()),
            kv("Capacity", format!("{} ({} sectors of {} bytes)", crate::fs::human_size(info.bytes()), info.sectors, info.sector_size)),
            kv("Removable", if info.removable { "Yes" } else { "No" }),
            kv("Write-protected", if info.write_protected { "Yes" } else { "No" }),
            kv("Driver", info.driver),
            kv("Disk number", format!("disk{id}")),
        ];
        for v in vols.iter().filter(|v| v.disk_id == id) {
            let fs = v.fs_type.or(v.part.fs).unwrap_or("unknown");
            let mount = v.mount.clone().map(|m| format!(", mounted at {m}")).unwrap_or_default();
            props.push(kv(&format!("Partition {}", v.part.index), format!("{} ({fs}, {}){mount}", v.display_name(), crate::fs::human_size(v.part.byte_len()))));
        }
        out.push(Dev { cat: Cat::Disks, name: info.model.trim().to_string(), ids: format!("{} {}", info.bus.name(), crate::fs::human_size(info.bytes())), state: State::Working, props });
    }
}

fn network(out: &mut Vec<Dev>) {
    for a in crate::net::adapters() {
        let name = a.adapter.clone().unwrap_or_else(|| "Network adapter".into());
        let mut props = alloc::vec![
            kv("Adapter", name.clone()),
            kv("Type", if a.wireless { "Wi-Fi" } else { "Wired" }),
            kv("MAC address", a.mac.clone()),
            kv("Link", if a.link { "Connected" } else { "Not connected" }),
        ];
        if let Some(ip) = &a.ip {
            props.push(kv("IPv4 address", ip.clone()));
        }
        if let Some(g) = &a.gateway {
            props.push(kv("Gateway", g.clone()));
        }
        out.push(Dev { cat: Cat::Network, name: format!("Connection: {name}"), ids: a.mac.clone(), state: State::Info, props });
    }
    if let Some(d) = crate::drivers::rtl8188e::usb_dongle() {
        let props = alloc::vec![
            kv("Adapter", format!("{} (USB)", d.name)),
            kv("USB ID", format!("{:04X}:{:04X}", d.vid, d.pid)),
            kv("Driver", crate::drivers::rtl8188e::USB_ID),
            kv("Status", d.error.clone().map(|e| format!("Didn't start: {e}")).or_else(|| crate::drivers::wifi::running_status(crate::drivers::rtl8188e::USB_ID)).unwrap_or_else(|| "Starting".into())),
        ];
        let state = if d.error.is_some() { State::NotRunning("didn't start".into()) } else { State::Working };
        out.push(Dev { cat: Cat::Network, name: format!("{} Wi-Fi (USB)", d.name), ids: format!("USB {:04X}:{:04X}", d.vid, d.pid), state, props });
    }
}

fn input(sys: &Sys, out: &mut Vec<Dev>) {
    // drivers for devices that aren't on PCI or USB
    for (id, name) in [("ps2-kbd", "PS/2 keyboard"), ("ps2-mouse", "PS/2 mouse or touchpad"), ("vmmouse", "Virtual machine pointer"), ("i2c-hid", "I2C touchpad / touchscreen")] {
        let Some(e) = sys.drivers.entries.iter().find(|e| e.driver.manifest().id == id) else { continue };
        if e.state == crate::drivers::State::NoDevice || (id == "i2c-hid" && crate::acpi::i2c_hid_devices().is_empty()) {
            continue;
        }
        let m = e.driver.manifest();
        let det = e.driver.details();
        let mut props = alloc::vec![kv("Driver", format!("{} ({})", m.name, m.id)), kv("Driver status", e.state.label())];
        if !det.is_empty() {
            props.push(kv("Details", det));
        }
        let state = if e.state == crate::drivers::State::Running { State::Working } else { State::NotRunning(e.state.label()) };
        out.push(Dev { cat: Cat::Input, name: name.into(), ids: String::new(), state, props });
    }
    for h in crate::acpi::i2c_hid_devices() {
        let props = alloc::vec![
            kv("Hardware ID", h.hid.clone()),
            kv("Firmware path", h.path.clone()),
            kv("I2C address", format!("{:#04x}", h.address)),
            kv("Bus speed", format!("{} kHz", h.speed / 1000)),
            kv("HID descriptor register", format!("{:#06x}", h.desc_reg)),
            kv("I2C controller", format!("{} ({})", h.controller.hid, h.controller.path)),
            kv("Interrupt", if h.gpio.is_some() { "GPIO pin" } else { "Interrupt line or polled" }),
        ];
        out.push(Dev { cat: Cat::Input, name: format!("I2C HID device {}", h.hid), ids: format!("ACPI {}", h.hid), state: State::Info, props });
    }
}

fn power(out: &mut Vec<Dev>) {
    if let Some(b) = crate::acpi::battery() {
        let mut props = alloc::vec![kv("Present", if b.present { "Yes" } else { "No" })];
        if b.present {
            props.push(kv("Charge", format!("{}%{}", b.percent, if b.charging { ", charging" } else if b.discharging { ", on battery" } else { "" })));
            if let Some(m) = b.minutes {
                props.push(kv("Time left", format!("{} h {:02} min", m / 60, m % 60)));
            }
        }
        props.extend(crate::acpi::battery_details());
        for p in crate::smbios::batteries() {
            props.extend(p.into_iter().map(|(k, v)| (format!("{k} (firmware)"), v)));
        }
        out.push(Dev { cat: Cat::Power, name: "Battery".into(), ids: String::new(), state: State::Working, props });
    }
    if let Some(ac) = crate::acpi::ac_online() {
        out.push(Dev { cat: Cat::Power, name: "AC adapter".into(), ids: String::new(), state: State::Working, props: alloc::vec![kv("Plugged in", if ac { "Yes" } else { "No" })] });
    }
    if let Some(open) = crate::acpi::lid_open() {
        out.push(Dev { cat: Cat::Power, name: "Lid".into(), ids: String::new(), state: State::Working, props: alloc::vec![kv("State", if open { "Open" } else { "Closed" })] });
    }
    let mut t = Vec::new();
    if let Some(c) = crate::hwmon::cpu_temp() {
        t.push(kv("Processor", format!("{c} °C")));
    }
    if let Some(z) = crate::acpi::temperature() {
        t.push(kv("Hottest thermal zone (firmware)", format!("{z} °C")));
    }
    if !t.is_empty() {
        out.push(Dev { cat: Cat::Power, name: "Temperature sensors".into(), ids: String::new(), state: State::Working, props: t });
    }
    for l in crate::acpi::report() {
        if l.starts_with("Lid") || l.starts_with("ACPI mode") {
            out.push(Dev { cat: Cat::Power, name: "Firmware power features".into(), ids: String::new(), state: State::Info, props: alloc::vec![kv("Found", l)] });
        }
    }
}

/// What a firmware hardware ID usually is.
fn pnp_name(id: &str) -> Option<&'static str> {
    Some(match id {
        "PNP0A03" | "PNP0A08" => "PCI root bridge",
        "PNP0C0A" => "Battery",
        "ACPI0003" => "AC adapter",
        "PNP0C0D" => "Lid switch",
        "PNP0C0C" => "Power button",
        "PNP0C0E" => "Sleep button",
        "PNP0C09" => "Embedded controller",
        "PNP0C50" => "HID over I2C (touchpad, touchscreen)",
        "PNP0C14" => "WMI (vendor management)",
        "PNP0103" => "High precision event timer",
        "PNP0B00" | "PNP0B01" | "PNP0B02" => "Real-time clock",
        "PNP0100" => "System timer",
        "PNP0200" => "DMA controller",
        "PNP0000" | "PNP0001" => "Interrupt controller",
        "PNP0303" | "PNP030B" => "PS/2 keyboard",
        "PNP0F13" | "PNP0F03" => "PS/2 mouse",
        "PNP0C04" => "Math coprocessor",
        "PNP0800" => "PC speaker",
        "PNP0C01" | "PNP0C02" => "Motherboard resources",
        "PNP0501" => "Serial port",
        "PNP0400" | "PNP0401" => "Parallel port",
        "PNP0C0F" => "PCI interrupt link",
        "PNP0C80" => "Memory device",
        "PNP0A05" | "PNP0A06" => "Container",
        "ACPI0007" => "Processor",
        "ACPI0010" => "Processor container",
        "ACPI000E" => "Time and alarm device",
        "ACPI0008" => "Ambient light sensor",
        "PNP0C33" => "Error device",
        "PNP0C40" => "Windows button array",
        "PNP0D10" => "USB xHCI controller",
        "PNP0D80" => "System power management",
        "INT33A1" => "Intel power engine",
        "INT3400" | "INT3403" | "INTC1040" | "INTC1043" => "Intel thermal framework",
        "INT33C2" | "INT33C3" | "INT3432" | "INT3433" | "INTC1050" => "Intel I2C controller",
        "AMDI0010" | "AMDI0019" => "AMD I2C controller",
        "AMDI0030" | "INT33C7" | "INT3437" => "GPIO controller",
        "INT0E0C" => "Intel GPIO",
        "MSFT0001" => "PS/2 keyboard (Microsoft ID)",
        "MSFT0101" => "TPM 2.0 security chip",
        "NTC0702" | "PNP0C31" => "TPM security chip",
        "BCM2E7C" | "BCM2E3A" => "Broadcom Bluetooth",
        "QEMU0002" => "QEMU firmware configuration",
        _ => return None,
    })
}

fn firmware(out: &mut Vec<Dev>) {
    for a in crate::acpi::device_list() {
        let id = a.hid.clone().or_else(|| a.cids.first().cloned()).unwrap_or_default();
        let known = a.hid.as_deref().and_then(pnp_name).or_else(|| a.cids.iter().find_map(|c| pnp_name(c)));
        let name = match known {
            Some(k) => format!("{k} ({id})"),
            None => id.clone(),
        };
        let mut props = alloc::vec![kv("Hardware ID", a.hid.clone().unwrap_or_else(|| "-".into()))];
        if !a.cids.is_empty() {
            props.push(kv("Compatible IDs", a.cids.join(", ")));
        }
        if let Some(u) = &a.uid {
            props.push(kv("Unique ID", u.clone()));
        }
        props.push(kv("Firmware path", a.path.clone()));
        let st = a.status;
        props.push(kv("Status", format!("{}{}{} ({st:#x})", if st & 1 != 0 { "present" } else { "not present" }, if st & 2 != 0 { ", enabled" } else { "" }, if st & 8 != 0 { ", working" } else { "" })));
        if let Some(k) = known {
            props.push(kv("Usually", k));
        }
        out.push(Dev { cat: Cat::Firmware, name, ids: a.path.clone(), state: State::Info, props });
    }
    let tables = crate::acpi::tables();
    if !tables.is_empty() {
        let props = tables.iter().map(|(s, oem, tid, rev, len)| kv(s, format!("{oem} {tid}, revision {rev}, {len} bytes"))).collect();
        out.push(Dev { cat: Cat::Firmware, name: "ACPI tables".into(), ids: format!("{} tables", tables.len()), state: State::Info, props });
    }
}
