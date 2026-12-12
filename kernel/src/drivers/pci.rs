//! PCI bus enumeration through legacy configuration ports 0xCF8/0xCFC.

use super::{Driver, Kind, Manifest};
use crate::arch::{inl, outb, outl};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

#[derive(Clone, Debug)]
pub struct Device {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
}

impl Device {
    pub fn location(&self) -> String {
        format!("{:02x}:{:02x}.{}", self.bus, self.dev, self.func)
    }
    pub fn vendor_name(&self) -> &'static str {
        vendor_name(self.vendor)
    }
    pub fn class_name(&self) -> &'static str {
        class_name(self.class, self.subclass, self.prog_if)
    }
    /// Best-effort friendly name for well-known devices.
    pub fn friendly(&self) -> String {
        if let Some(n) = known_device(self.vendor, self.device) {
            return String::from(n);
        }
        format!("{} {}", self.vendor_name(), self.class_name())
    }
}

pub static DEVICES: Mutex<Vec<Device>> = Mutex::new(Vec::new());

pub fn read32(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let addr = 0x8000_0000u32 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC);
    unsafe {
        outl(0xCF8, addr);
        inl(0xCFC)
    }
}

pub fn write32(bus: u8, dev: u8, func: u8, off: u8, val: u32) {
    let addr = 0x8000_0000u32 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC);
    unsafe {
        outl(0xCF8, addr);
        outl(0xCFC, val);
    }
}

/// Write one byte of configuration space (registers whose other bytes mustn't be rewritten).
pub fn write8(bus: u8, dev: u8, func: u8, off: u8, val: u8) {
    let addr = 0x8000_0000u32 | (bus as u32) << 16 | (dev as u32) << 11 | (func as u32) << 8 | (off as u32 & 0xFC);
    unsafe {
        outl(0xCF8, addr);
        outb(0xCFC + (off & 3) as u16, val);
    }
}

impl Device {
    pub fn write8(&self, off: u8, v: u8) {
        write8(self.bus, self.dev, self.func, off, v)
    }
    pub fn read(&self, off: u8) -> u32 {
        read32(self.bus, self.dev, self.func, off)
    }
    pub fn write(&self, off: u8, v: u32) {
        write32(self.bus, self.dev, self.func, off, v)
    }
    /// Memory BAR `i` as a physical address (64-bit BARs combine with the next register).
    pub fn bar(&self, i: u8) -> Option<u64> {
        let lo = self.read(0x10 + i * 4);
        if lo & 1 != 0 {
            return None; // I/O space
        }
        let mut addr = (lo & 0xFFFF_FFF0) as u64;
        if (lo >> 1) & 3 == 2 {
            addr |= (self.read(0x14 + i * 4) as u64) << 32;
        }
        (addr != 0).then_some(addr)
    }
    /// Enable memory decoding and bus mastering (DMA); disable legacy INTx.
    pub fn enable_dma(&self) {
        let cmd = self.read(0x04);
        self.write(0x04, (cmd & 0xFFFF_0000) | (cmd & 0xFFFF) | 0x0006 | 0x0400);
    }
    pub fn disable_dma(&self) {
        let cmd = self.read(0x04);
        self.write(0x04, cmd & !0x0004);
    }
}

pub fn find(f: impl Fn(&Device) -> bool) -> Vec<Device> {
    DEVICES.lock().iter().filter(|d| f(d)).cloned().collect()
}

pub fn scan() -> Vec<Device> {
    let mut out = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            let id = read32(bus, dev, 0, 0);
            if id & 0xFFFF == 0xFFFF {
                continue;
            }
            let header = (read32(bus, dev, 0, 0x0C) >> 16) & 0xFF;
            let funcs = if header & 0x80 != 0 { 8 } else { 1 };
            for func in 0..funcs {
                let id = read32(bus, dev, func, 0);
                if id & 0xFFFF == 0xFFFF {
                    continue;
                }
                let cls = read32(bus, dev, func, 0x08);
                out.push(Device {
                    bus,
                    dev,
                    func,
                    vendor: (id & 0xFFFF) as u16,
                    device: (id >> 16) as u16,
                    class: (cls >> 24) as u8,
                    subclass: (cls >> 16) as u8,
                    prog_if: (cls >> 8) as u8,
                });
            }
        }
    }
    out
}

pub fn vendor_name(v: u16) -> &'static str {
    match v {
        0x8086 => "Intel",
        0x1022 => "AMD",
        0x1002 => "AMD/ATI",
        0x10DE => "NVIDIA",
        0x10EC => "Realtek",
        0x14E4 => "Broadcom",
        0x168C => "Qualcomm Atheros",
        0x17CB => "Qualcomm",
        0x144D => "Samsung",
        0x15B7 => "Western Digital",
        0x1B4B => "Marvell",
        0x1AF4 => "Red Hat (virtio)",
        0x1234 => "QEMU",
        0x1B36 => "Red Hat (QEMU)",
        0x80EE => "VirtualBox",
        0x15AD => "VMware",
        0x1969 => "Qualcomm Atheros (Killer)",
        0x1D6A => "Aquantia",
        0x1912 => "Renesas",
        0x1B21 => "ASMedia",
        0x2646 => "Kingston",
        0x1C5C => "SK hynix",
        0x126F => "Silicon Motion",
        0x1987 => "Phison",
        0x1033 => "NEC",
        0x1039 => "SiS",
        0x103C => "HP",
        0x104C => "Texas Instruments",
        0x1028 => "Dell",
        0x1043 => "ASUS",
        0x1095 => "Silicon Image",
        0x1102 => "Creative Labs",
        0x1106 => "VIA",
        0x1180 => "Ricoh",
        0x1179 => "Toshiba",
        0x1217 => "O2 Micro",
        0x1274 => "Ensoniq",
        0x1344 => "Micron",
        0x13F6 => "C-Media",
        0x1414 => "Microsoft",
        0x14C3 => "MediaTek",
        0x1462 => "MSI",
        0x1458 => "Gigabyte",
        0x17AA => "Lenovo",
        0x1814 => "Ralink",
        0x1849 => "ASRock",
        0x197B => "JMicron",
        0x1B6F => "Etron",
        0x1B73 => "Fresco Logic",
        0x1BB1 => "Seagate",
        0x1CC1 => "ADATA",
        0x1D97 => "Shenzhen Longsys",
        0x1E0F => "Kioxia",
        0x1E4B => "Maxio",
        0x1F40 => "Netac",
        0x1025 => "Acer",
        0x8087 => "Intel",
        _ => "Unknown vendor",
    }
}

pub fn class_name(c: u8, s: u8, p: u8) -> &'static str {
    match (c, s, p) {
        (0x08, 0x05, _) => "SD host controller",
        (0x01, 0x01, _) => "IDE controller",
        (0x01, 0x06, 0x01) => "SATA controller (AHCI)",
        (0x01, 0x06, _) => "SATA controller",
        (0x01, 0x08, 0x02) => "NVMe controller",
        (0x01, 0x08, _) => "Non-volatile memory controller",
        (0x01, 0x00, _) => "SCSI controller",
        (0x01, _, _) => "Storage controller",
        (0x02, 0x00, _) => "Ethernet controller",
        (0x02, 0x80, _) => "Wireless/Network controller",
        (0x02, _, _) => "Network controller",
        (0x03, 0x00, _) => "VGA display controller",
        (0x03, _, _) => "Display controller",
        (0x04, 0x01, _) => "Audio device",
        (0x04, 0x03, _) => "HD Audio controller",
        (0x04, _, _) => "Multimedia controller",
        (0x05, _, _) => "Memory controller",
        (0x06, 0x00, _) => "Host bridge",
        (0x06, 0x01, _) => "ISA bridge",
        (0x06, 0x04, _) => "PCI bridge",
        (0x06, _, _) => "Bridge",
        (0x07, _, _) => "Communication controller",
        (0x08, _, _) => "System peripheral",
        (0x0C, 0x03, 0x30) => "USB 3 controller (xHCI)",
        (0x0C, 0x03, 0x20) => "USB 2 controller (EHCI)",
        (0x0C, 0x03, 0x10) => "USB 1 controller (OHCI)",
        (0x0C, 0x03, 0x00) => "USB 1 controller (UHCI)",
        (0x0C, 0x03, _) => "USB controller",
        (0x0C, 0x05, _) => "SMBus controller",
        (0x0C, _, _) => "Serial bus controller",
        (0x0D, _, _) => "Wireless controller",
        (0x10, _, _) => "Encryption controller",
        (0x11, _, _) => "Signal processing controller",
        (0x13, _, _) => "Non-essential instrumentation",
        _ => "Device",
    }
}

fn known_device(v: u16, d: u16) -> Option<&'static str> {
    Some(match (v, d) {
        (0x8086, 0x2723) => "Intel Wi-Fi 6 AX200",
        (0x8086, 0x2725) => "Intel Wi-Fi 6E AX210",
        (0x8086, 0x100E) => "Intel PRO/1000 (e1000)",
        (0x8086, 0x10D3) => "Intel 82574L Gigabit (e1000e)",
        (0x8086, 0x2922) => "Intel ICH9 AHCI controller",
        (0x8086, 0x29C0) => "Intel Q35 host bridge",
        (0x8086, 0x2918) => "Intel ICH9 LPC bridge",
        (0x8086, 0x2930) => "Intel ICH9 SMBus",
        (0x8086, 0x1237) => "Intel 440FX host bridge",
        (0x8086, 0x7000) => "Intel PIIX3 ISA bridge",
        (0x8086, 0x7010) => "Intel PIIX3 IDE",
        (0x8086, 0x7113) => "Intel PIIX4 ACPI",
        (0x10EC, 0x8168) => "Realtek RTL8111/8168 Gigabit",
        (0x10EC, 0x2600) => "Killer E2600 Gigabit (Realtek)",
        (0x10EC, 0x8139) => "Realtek RTL8139",
        (0x1234, 0x1111) => "QEMU standard VGA",
        (0x1B36, 0x000D) => "QEMU xHCI USB controller",
        (0x1AF4, 0x1000) => "virtio network",
        (0x1AF4, 0x1001) => "virtio block",
        (0x10DE, 0x1F99) | (0x10DE, 0x1F91) | (0x10DE, 0x1F9D) => "NVIDIA GeForce GTX 1650 Mobile",
        (0x144D, 0xA809) => "Samsung 980 NVMe SSD",
        (0x15B7, 0x5008) | (0x15B7, 0x5009) => "WD PC SN530 NVMe SSD",
        _ => return None,
    })
}

static MANIFEST: Manifest = Manifest {
    id: "pci",
    name: "PCI bus",
    version: "0.1.0",
    kind: Kind::Bus,
    description: "Enumerates PCI/PCIe devices so other drivers can find their hardware.",
    essential: true,
};

#[derive(Default)]
pub struct PciBus {
    count: usize,
}

impl Driver for PciBus {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn start(&mut self) -> Result<(), String> {
        let devs = scan();
        self.count = devs.len();
        for d in &devs {
            crate::klog!("pci {} {:04x}:{:04x} {}", d.location(), d.vendor, d.device, d.friendly());
        }
        *DEVICES.lock() = devs;
        // before the PS/2 drivers start: the firmware's USB keyboard emulation sits on the PS/2 ports
        super::usblegacy::take_all();
        Ok(())
    }
    fn stop(&mut self) {
        DEVICES.lock().clear();
    }
    fn details(&self) -> String {
        format!("{} devices found", self.count)
    }
}
