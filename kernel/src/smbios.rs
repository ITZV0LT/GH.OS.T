//! SMBIOS: the firmware's description of the computer (maker, model, serial numbers, BIOS
//! version, memory modules...). Written from the DMTF SMBIOS 3.6 specification.
//!
//! The table is copied out while UEFI boot services still run (some firmware keeps it in memory
//! the OS may reuse afterwards) and decoded on demand for Device Manager.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

struct Table {
    version: (u8, u8),
    data: Vec<u8>,
}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

/// Copy the SMBIOS table from the entry point at `entry` (SMBIOS 3 if `v3`). Call before
/// ExitBootServices.
pub fn capture(entry: usize, v3: bool) {
    let rd = |o: usize| unsafe { ((entry + o) as *const u8).read_volatile() };
    let (version, addr, len) = unsafe {
        if v3 {
            if (0..5).map(rd).ne(*b"_SM3_") {
                return;
            }
            let len = ((entry + 0x0C) as *const u32).read_unaligned() as usize;
            let addr = ((entry + 0x10) as *const u64).read_unaligned() as usize;
            ((rd(7), rd(8)), addr, len)
        } else {
            if (0..4).map(rd).ne(*b"_SM_") {
                return;
            }
            let len = ((entry + 0x16) as *const u16).read_unaligned() as usize;
            let addr = ((entry + 0x18) as *const u32).read_unaligned() as usize;
            ((rd(6), rd(7)), addr, len)
        }
    };
    if addr == 0 || len == 0 {
        return;
    }
    let len = len.min(256 * 1024);
    let data = unsafe { core::slice::from_raw_parts(addr as *const u8, len) }.to_vec();
    *TABLE.lock() = Some(Table { version, data });
}

/// One structure: its type, formatted area and strings.
pub struct Structure {
    pub typ: u8,
    pub data: Vec<u8>,
    strings: Vec<String>,
}

impl Structure {
    fn byte(&self, o: usize) -> Option<u8> {
        self.data.get(o).copied()
    }
    fn word(&self, o: usize) -> Option<u16> {
        Some(u16::from_le_bytes([self.byte(o)?, self.byte(o + 1)?]))
    }
    fn dword(&self, o: usize) -> Option<u32> {
        Some(u32::from_le_bytes([self.byte(o)?, self.byte(o + 1)?, self.byte(o + 2)?, self.byte(o + 3)?]))
    }
    /// The string a byte at `o` refers to (1-based; 0 = none).
    fn text(&self, o: usize) -> Option<String> {
        let i = self.byte(o)? as usize;
        let s = self.strings.get(i.checked_sub(1)?)?.trim();
        // placeholders firmware leaves in unused fields
        let junk = ["", "To Be Filled By O.E.M.", "To be filled by O.E.M.", "Default string", "Not Specified", "None", "N/A", "0123456789", "System Serial Number", "System Product Name", "System manufacturer"];
        (!junk.contains(&s)).then(|| s.to_string())
    }
}

pub fn version() -> Option<String> {
    TABLE.lock().as_ref().map(|t| format!("{}.{}", t.version.0, t.version.1))
}

pub fn structures() -> Vec<Structure> {
    let g = TABLE.lock();
    let Some(t) = g.as_ref() else { return Vec::new() };
    let d = &t.data;
    let mut out = Vec::new();
    let mut o = 0;
    while o + 4 <= d.len() {
        let typ = d[o];
        let len = d[o + 1] as usize;
        if len < 4 || o + len > d.len() {
            break;
        }
        let data = d[o..o + len].to_vec();
        // strings: NUL-terminated, the set ends with an empty one
        let mut p = o + len;
        let mut strings = Vec::new();
        loop {
            let start = p;
            while p < d.len() && d[p] != 0 {
                p += 1;
            }
            if p >= d.len() {
                break;
            }
            if p == start {
                p += 1;
                if strings.is_empty() && p < d.len() && d[p] == 0 {
                    p += 1; // no strings: the formatted area is followed by two NULs
                }
                break;
            }
            strings.push(String::from_utf8_lossy(&d[start..p]).into_owned());
            p += 1;
        }
        out.push(Structure { typ, data, strings });
        if typ == 127 {
            break;
        }
        o = p;
    }
    out
}

type Props = Vec<(String, String)>;

fn push(p: &mut Props, k: &str, v: Option<String>) {
    if let Some(v) = v.filter(|v| !v.is_empty()) {
        p.push((k.into(), v));
    }
}

fn uuid(s: &Structure) -> Option<String> {
    let b = s.data.get(8..24)?;
    if b.iter().all(|&x| x == 0) || b.iter().all(|&x| x == 0xFF) {
        return None;
    }
    // the first three fields are little-endian
    Some(format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

fn chassis(t: u8) -> &'static str {
    match t & 0x7F {
        3 => "Desktop",
        4 => "Low-profile desktop",
        6 => "Mini tower",
        7 => "Tower",
        8 => "Portable",
        9 => "Laptop",
        10 => "Notebook",
        11 => "Handheld",
        13 => "All-in-one",
        14 => "Sub-notebook",
        17 => "Server",
        30 => "Tablet",
        31 => "Convertible",
        32 => "Detachable",
        35 => "Mini PC",
        36 => "Stick PC",
        _ => "Other",
    }
}

fn mem_type(t: u8) -> &'static str {
    match t {
        0x12 => "DDR",
        0x13 => "DDR2",
        0x18 => "DDR3",
        0x1A => "DDR4",
        0x1B => "LPDDR",
        0x1C => "LPDDR2",
        0x1D => "LPDDR3",
        0x1E => "LPDDR4",
        0x22 => "DDR5",
        0x23 => "LPDDR5",
        _ => "",
    }
}

/// The computer: (system, BIOS, motherboard, chassis) facts.
pub fn computer() -> Props {
    let mut p = Props::new();
    for s in structures() {
        match s.typ {
            1 => {
                push(&mut p, "Manufacturer", s.text(4));
                push(&mut p, "Model", s.text(5));
                push(&mut p, "Version", s.text(6));
                push(&mut p, "Serial number", s.text(7));
                push(&mut p, "UUID", uuid(&s));
                push(&mut p, "SKU", s.text(0x19));
                push(&mut p, "Family", s.text(0x1A));
            }
            3 => {
                push(&mut p, "Type", s.byte(5).map(|t| chassis(t).to_string()));
                push(&mut p, "Chassis serial number", s.text(7));
            }
            2 => {
                push(&mut p, "Motherboard maker", s.text(4));
                push(&mut p, "Motherboard", s.text(5));
                push(&mut p, "Motherboard version", s.text(6));
                push(&mut p, "Motherboard serial number", s.text(7));
            }
            0 => {
                push(&mut p, "BIOS vendor", s.text(4));
                push(&mut p, "BIOS version", s.text(5));
                push(&mut p, "BIOS date", s.text(8));
                if let (Some(a), Some(b)) = (s.byte(0x14), s.byte(0x15)) {
                    if a != 0xFF {
                        p.push(("BIOS release".into(), format!("{a}.{b}")));
                    }
                }
                if let (Some(a), Some(b)) = (s.byte(0x16), s.byte(0x17)) {
                    if a != 0xFF {
                        p.push(("Embedded controller firmware".into(), format!("{a}.{b}")));
                    }
                }
            }
            _ => {}
        }
    }
    p
}

/// The processor socket(s) as SMBIOS describes them.
pub fn processors() -> Vec<Props> {
    let mut out = Vec::new();
    for s in structures().into_iter().filter(|s| s.typ == 4) {
        if s.byte(0x18).is_some_and(|st| st & 0x40 == 0) {
            continue; // empty socket
        }
        let mut p = Props::new();
        push(&mut p, "Socket", s.text(4));
        push(&mut p, "Maker (firmware)", s.text(7));
        push(&mut p, "Name (firmware)", s.text(0x10));
        push(&mut p, "Maximum speed", s.word(0x14).filter(|&v| v != 0).map(|v| format!("{v} MHz")));
        push(&mut p, "Speed at boot", s.word(0x16).filter(|&v| v != 0).map(|v| format!("{v} MHz")));
        push(&mut p, "Cores", s.byte(0x23).filter(|&v| v != 0).map(|v| if v == 0xFF { s.word(0x2A).unwrap_or(0).to_string() } else { v.to_string() }));
        push(&mut p, "Threads", s.byte(0x25).filter(|&v| v != 0).map(|v| if v == 0xFF { s.word(0x2E).unwrap_or(0).to_string() } else { v.to_string() }));
        push(&mut p, "Serial number", s.text(0x20));
        push(&mut p, "Part number", s.text(0x22));
        out.push(p);
    }
    out
}

/// Installed memory modules: (slot name, facts).
pub fn memory_modules() -> Vec<(String, Props)> {
    let mut out = Vec::new();
    for s in structures().into_iter().filter(|s| s.typ == 17) {
        let size = s.word(0x0C).unwrap_or(0);
        if size == 0 {
            continue; // empty slot
        }
        let mb: u64 = match size {
            0xFFFF => 0,
            0x7FFF => s.dword(0x1C).unwrap_or(0) as u64 & 0x7FFF_FFFF,
            v if v & 0x8000 != 0 => (v & 0x7FFF) as u64 / 1024,
            v => v as u64,
        };
        let slot = s.text(0x10).or_else(|| s.text(0x11)).unwrap_or_else(|| "Memory module".into());
        let mut p = Props::new();
        if mb > 0 {
            p.push(("Size".into(), if mb >= 1024 && mb % 1024 == 0 { format!("{} GB", mb / 1024) } else { format!("{mb} MB") }));
        }
        push(&mut p, "Type", s.byte(0x12).map(|t| mem_type(t).to_string()));
        push(&mut p, "Rated speed", s.word(0x15).filter(|&v| v != 0 && v != 0xFFFF).map(|v| format!("{v} MT/s")));
        push(&mut p, "Running at", s.word(0x20).filter(|&v| v != 0 && v != 0xFFFF).map(|v| format!("{v} MT/s")));
        push(&mut p, "Slot", s.text(0x10));
        push(&mut p, "Bank", s.text(0x11));
        push(&mut p, "Manufacturer", s.text(0x17));
        push(&mut p, "Part number", s.text(0x1A));
        push(&mut p, "Serial number", s.text(0x18));
        out.push((slot, p));
    }
    out
}

/// Batteries as SMBIOS describes them (type 22).
pub fn batteries() -> Vec<Props> {
    let mut out = Vec::new();
    for s in structures().into_iter().filter(|s| s.typ == 22) {
        let mut p = Props::new();
        push(&mut p, "Name", s.text(8));
        push(&mut p, "Manufacturer", s.text(5));
        push(&mut p, "Manufactured", s.text(6));
        push(&mut p, "Serial number", s.text(7));
        push(&mut p, "Chemistry", s.text(0x14).or_else(|| s.byte(9).map(|c| match c { 3 => "Lead acid", 4 => "Nickel cadmium", 5 => "Nickel metal hydride", 6 => "Lithium-ion", 7 => "Zinc air", 8 => "Lithium polymer", _ => "" }.to_string())));
        push(&mut p, "Design capacity", s.word(0x0A).filter(|&v| v != 0).map(|v| format!("{} mWh", v as u32 * s.byte(0x15).unwrap_or(1).max(1) as u32)));
        push(&mut p, "Design voltage", s.word(0x0C).filter(|&v| v != 0).map(|v| format!("{v} mV")));
        out.push(p);
    }
    out
}
