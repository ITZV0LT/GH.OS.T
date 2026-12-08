//! Finding devices in the ACPI namespace and reading their resources. Kept free of kernel
//! dependencies so tools/acpitest can run it against real DSDTs on the host.

use acpi::Handler;
use acpi::aml::namespace::{AmlName, NamespaceLevelKind};
use acpi::aml::object::{Object, WrappedObject};
use acpi::aml::op_region::RegionHandler;
use acpi::aml::resource::{GPIOConnection, GPIOInterruptPolarity, MemoryRangeDescriptor, Resource, SerialBus, resource_descriptor_list};
use acpi::aml::BaseInterpreter;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::str::FromStr;

pub type Interp<H> = BaseInterpreter<H, dyn RegionHandler + Send + Sync>;

/// Decode a compressed EISA ID ("PNP0C50" etc.).
pub fn eisa_id(v: u64) -> String {
    let v = (v as u32).swap_bytes();
    let c = |s: u32| (((v >> s) & 0x1F) as u8 + b'@') as char;
    format!("{}{}{}{:04X}", c(26), c(21), c(16), v & 0xFFFF)
}

fn id_of(o: &WrappedObject) -> Option<String> {
    match &**o {
        Object::Integer(v) => Some(eisa_id(*v)),
        Object::String(s) => Some(s.trim_end_matches('\0').to_string()),
        _ => None,
    }
}

pub fn child(path: &AmlName, seg: &str) -> Option<AmlName> {
    AmlName::from_str(&format!("{}.{}", path.as_string(), seg)).ok()
}

/// Evaluate `path.seg` if it exists.
pub fn eval<H: Handler>(it: &Interp<H>, path: &AmlName, seg: &str, args: Vec<WrappedObject>) -> Option<WrappedObject> {
    it.evaluate_if_present(child(path, seg)?, args).ok().flatten()
}

pub fn eval_int<H: Handler>(it: &Interp<H>, path: &AmlName, seg: &str) -> Option<u64> {
    eval(it, path, seg, vec![]).and_then(|o| o.as_integer().ok())
}

/// _STA (present = bit 0); devices without _STA are present.
pub fn status<H: Handler>(it: &Interp<H>, path: &AmlName) -> u64 {
    eval_int(it, path, "_STA").unwrap_or(0xF)
}

pub fn hid<H: Handler>(it: &Interp<H>, path: &AmlName) -> Option<String> {
    eval(it, path, "_HID", vec![]).and_then(|o| id_of(&o))
}

pub fn cids<H: Handler>(it: &Interp<H>, path: &AmlName) -> Vec<String> {
    match eval(it, path, "_CID", vec![]) {
        Some(o) => match &*o {
            Object::Package(p) => p.iter().filter_map(id_of).collect(),
            _ => id_of(&o).into_iter().collect(),
        },
        None => Vec::new(),
    }
}

/// Every Device in the namespace.
pub fn all_devices<H: Handler>(it: &Interp<H>) -> Vec<AmlName> {
    let mut out = Vec::new();
    let _ = it.namespace.lock().traverse(|name, level| {
        if level.kind == NamespaceLevelKind::Device {
            out.push(name.clone());
        }
        Ok(true)
    });
    out
}

/// Devices whose _HID or _CID is one of `ids`, with their _HID.
pub fn find<H: Handler>(it: &Interp<H>, devices: &[AmlName], ids: &[&str]) -> Vec<(AmlName, String)> {
    let mut out = Vec::new();
    for d in devices {
        let h = hid(it, d);
        let hit = h.as_deref().is_some_and(|h| ids.contains(&h)) || cids(it, d).iter().any(|c| ids.contains(&c.as_str()));
        if hit {
            out.push((d.clone(), h.unwrap_or_default()));
        }
    }
    out
}

pub fn resources<H: Handler>(it: &Interp<H>, path: &AmlName) -> Vec<Resource> {
    eval(it, path, "_CRS", vec![]).and_then(|o| resource_descriptor_list(o).ok()).unwrap_or_default()
}

/// Resolve a resource-source string (e.g. "\\_SB.I2CD") to an absolute name.
fn resolve_source(source: &str, from: &AmlName) -> Option<AmlName> {
    let n = AmlName::from_str(source.trim_end_matches('\0')).ok()?;
    if n.is_absolute() { Some(n) } else { n.resolve(from).ok() }
}

// ---------------------------------------------------------------- I2C HID devices

#[derive(Debug, Clone)]
pub struct I2cHid {
    pub path: AmlName,
    pub hid: String,
    pub address: u16,
    pub speed: u32,
    pub controller: Option<AmlName>,
    /// GPIO interrupt: (pin, GPIO controller, active high)
    pub gpio: Option<(u16, Option<AmlName>, bool)>,
    /// The register holding the HID descriptor (from _DSM).
    pub desc_reg: Option<u16>,
}

/// HID over I2C _DSM GUID 3CDFF6F7-4267-4555-AD05-B30A3D8938DE in ACPI byte order.
const HID_I2C_DSM: [u8; 16] = [0xF7, 0xF6, 0xDF, 0x3C, 0x67, 0x42, 0x55, 0x45, 0xAD, 0x05, 0xB3, 0x0A, 0x3D, 0x89, 0x38, 0xDE];

pub fn i2c_hid_devices<H: Handler>(it: &Interp<H>, devices: &[AmlName]) -> Vec<I2cHid> {
    let mut out = Vec::new();
    for (path, hid_name) in find(it, devices, &["PNP0C50", "ACPI0C50"]) {
        if status(it, &path) & 1 == 0 {
            continue;
        }
        let mut dev = I2cHid { path: path.clone(), hid: hid_name, address: 0, speed: 0, controller: None, gpio: None, desc_reg: None };
        for r in resources(it, &path) {
            match r {
                Resource::SerialBus(sb) => {
                    let SerialBus::I2C { address, speed, .. } = sb.bus;
                    if dev.address == 0 {
                        dev.address = address;
                        dev.speed = speed;
                        dev.controller = resolve_source(&sb.source, &path);
                    }
                }
                Resource::GPIO(g) => {
                    if let (GPIOConnection::Interrupt { polarity, .. }, Some(&pin)) = (&g.connection, g.pins.first()) {
                        if dev.gpio.is_none() {
                            let high = *polarity == GPIOInterruptPolarity::ActiveHigh;
                            dev.gpio = Some((pin, resolve_source(&g.source, &path), high));
                        }
                    }
                }
                _ => {}
            }
        }
        let args = vec![Object::Buffer(HID_I2C_DSM.to_vec()).wrap(), Object::Integer(1).wrap(), Object::Integer(1).wrap(), Object::Package(vec![]).wrap()];
        dev.desc_reg = eval(it, &path, "_DSM", args).and_then(|o| o.as_integer().ok()).map(|v| v as u16);
        if dev.address != 0 {
            out.push(dev);
        }
    }
    out
}

// ---------------------------------------------------------------- I2C controllers

#[derive(Debug, Clone)]
#[allow(dead_code)] // path is printed by tools/acpitest
pub struct I2cController {
    pub path: AmlName,
    pub hid: String,
    pub mmio: Option<u64>,
    /// PCI device/function for controllers that are PCI devices (Intel LPSS).
    pub adr: Option<u64>,
    /// Fast-mode timing from the firmware: (hcnt, lcnt, sda hold).
    pub fmcn: Option<(u16, u16, u16)>,
    pub sscn: Option<(u16, u16, u16)>,
}

pub fn i2c_controller<H: Handler>(it: &Interp<H>, path: &AmlName) -> I2cController {
    let mut c = I2cController { path: path.clone(), hid: hid(it, path).unwrap_or_default(), mmio: None, adr: eval_int(it, path, "_ADR"), fmcn: None, sscn: None };
    for r in resources(it, path) {
        if let Resource::MemoryRange(MemoryRangeDescriptor::FixedLocation { base_address, .. }) = r {
            c.mmio.get_or_insert(base_address as u64);
        }
    }
    let timing = |seg: &str| -> Option<(u16, u16, u16)> {
        let o = eval(it, path, seg, vec![])?;
        if let Object::Package(p) = &*o {
            let v: Vec<u16> = p.iter().filter_map(|e| e.as_integer().ok()).map(|v| v as u16).collect();
            if v.len() >= 3 {
                return Some((v[0], v[1], v[2]));
            }
        }
        None
    };
    c.fmcn = timing("FMCN");
    c.sscn = timing("SSCN");
    c
}

/// The memory base of a device's first fixed memory range (GPIO controllers etc.).
pub fn mmio_base<H: Handler>(it: &Interp<H>, path: &AmlName) -> Option<u64> {
    resources(it, path).into_iter().find_map(|r| match r {
        Resource::MemoryRange(MemoryRangeDescriptor::FixedLocation { base_address, .. }) => Some(base_address as u64),
        _ => None,
    })
}

// ---------------------------------------------------------------- embedded controller

/// (data port, command port) of the embedded controller.
pub fn ec_ports<H: Handler>(it: &Interp<H>, devices: &[AmlName]) -> Option<(AmlName, u16, u16)> {
    let (path, _) = find(it, devices, &["PNP0C09"]).into_iter().next()?;
    let ports: Vec<u16> = resources(it, &path)
        .into_iter()
        .filter_map(|r| match r {
            Resource::IOPort(p) => Some(p.memory_range.0),
            _ => None,
        })
        .collect();
    if ports.len() >= 2 { Some((path, ports[0], ports[1])) } else { Some((path, 0x62, 0x66)) }
}

// ---------------------------------------------------------------- battery

#[derive(Debug, Clone, Copy, Default)]
pub struct Battery {
    pub present: bool,
    pub charging: bool,
    pub discharging: bool,
    /// 0..=100
    pub percent: u8,
    /// Minutes to empty (discharging) or full (charging), if known.
    pub minutes: Option<u32>,
}

fn ints(o: &WrappedObject) -> Vec<u64> {
    match &**o {
        Object::Package(p) => p.iter().map(|e| e.as_integer().unwrap_or(u64::MAX)).collect(),
        _ => Vec::new(),
    }
}

/// Last full capacity from _BIX (field 3) or _BIF (field 2); u64::MAX = unknown.
pub fn battery_full<H: Handler>(it: &Interp<H>, path: &AmlName) -> Option<u64> {
    if let Some(o) = eval(it, path, "_BIX", vec![]) {
        let v = ints(&o);
        if v.len() > 3 && v[3] != 0 && v[3] < 0xFFFF_FFFF {
            return Some(v[3]);
        }
    }
    let v = ints(&eval(it, path, "_BIF", vec![])?);
    let full = if v.len() > 2 && v[2] != 0 && v[2] < 0xFFFF_FFFF { v[2] } else { *v.get(1)? };
    (full != 0 && full < 0xFFFF_FFFF).then_some(full)
}

pub fn battery_status<H: Handler>(it: &Interp<H>, path: &AmlName, full: Option<u64>) -> Battery {
    let mut b = Battery { present: status(it, path) & 0x10 != 0, ..Battery::default() };
    if !b.present {
        return b;
    }
    let Some(o) = eval(it, path, "_BST", vec![]) else { return b };
    let v = ints(&o);
    if v.len() < 4 {
        return b;
    }
    let (state, rate, remaining) = (v[0], v[1], v[2]);
    b.discharging = state & 1 != 0;
    b.charging = state & 2 != 0;
    let full = full.unwrap_or(0);
    if full > 0 && remaining < 0xFFFF_FFFF {
        b.percent = (remaining * 100 / full).min(100) as u8;
        if rate > 0 && rate < 0xFFFF_FFFF {
            let left = if b.charging { full.saturating_sub(remaining) } else { remaining };
            b.minutes = Some((left * 60 / rate) as u32);
        }
    }
    b
}

/// AC adapter plugged in (_PSR).
pub fn ac_online<H: Handler>(it: &Interp<H>, path: &AmlName) -> Option<bool> {
    eval_int(it, path, "_PSR").map(|v| v != 0)
}

/// Does `path` have a child object named `seg` (a method, usually)?
pub fn has<H: Handler>(it: &Interp<H>, path: &AmlName, seg: &str) -> bool {
    child(path, seg).is_some_and(|n| it.namespace.lock().get(n).is_ok())
}

/// Every thermal zone in the namespace.
pub fn thermal_zones<H: Handler>(it: &Interp<H>) -> Vec<AmlName> {
    let mut out = Vec::new();
    let _ = it.namespace.lock().traverse(|name, level| {
        if level.kind == NamespaceLevelKind::ThermalZone {
            out.push(name.clone());
        }
        Ok(true)
    });
    out
}

/// A thermal zone's temperature in tenths of a degree Celsius (_TMP is in tenths of a kelvin).
pub fn zone_temp<H: Handler>(it: &Interp<H>, path: &AmlName) -> Option<i64> {
    let k = eval_int(it, path, "_TMP")? as i64;
    (k > 2000 && k < 4500).then_some(k - 2732)
}

/// The display output whose backlight the firmware controls (_BCL/_BCM), with its levels
/// (the list after the AC and battery defaults, sorted).
pub fn backlight<H: Handler>(it: &Interp<H>, devices: &[AmlName]) -> Option<(AmlName, Vec<u64>)> {
    for d in devices {
        if !has(it, d, "_BCM") {
            continue;
        }
        let Some(o) = eval(it, d, "_BCL", vec![]) else { continue };
        let all = ints(&o);
        let mut levels: Vec<u64> = all.iter().skip(2).copied().filter(|&v| v <= 100).collect();
        levels.sort_unstable();
        levels.dedup();
        if levels.len() >= 2 {
            return Some((d.clone(), levels));
        }
    }
    None
}
