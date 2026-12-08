//! HID report descriptors (USB HID 1.11, section 6.2.2) and the layouts GH.OS.T needs from them:
//! Windows precision touchpads (digitizer "Touch Pad" collections, up to five fingers) and plain
//! mice. Kept free of kernel dependencies so tools/padtest can check it on the host.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportKind {
    Input,
    Output,
    Feature,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // flags are kept for tools and future use
pub struct Field {
    pub kind: ReportKind,
    pub report_id: u8,
    /// Offset in bits from the start of the report data (after the report ID byte).
    pub bit_offset: u32,
    pub bit_size: u32,
    /// Usage page << 16 | usage ID.
    pub usage: u32,
    pub logical_min: i32,
    pub logical_max: i32,
    pub physical_min: i32,
    pub physical_max: i32,
    pub unit: u32,
    pub unit_exp: i32,
    /// Main item flags: bit 0 constant, bit 1 variable, bit 2 relative.
    pub flags: u32,
    /// Usage of the application collection the field belongs to.
    pub app: u32,
    /// Which finger collection inside the application (precision touchpads).
    pub finger: Option<u8>,
}

#[derive(Default, Debug)]
pub struct Descriptor {
    pub fields: Vec<Field>,
    pub uses_ids: bool,
}

pub const U_GD_X: u32 = 0x0001_0030;
pub const U_GD_Y: u32 = 0x0001_0031;
pub const U_GD_WHEEL: u32 = 0x0001_0038;
pub const U_GD_MOUSE: u32 = 0x0001_0002;
pub const U_BUTTON_1: u32 = 0x0009_0001;
pub const U_DIG_TOUCHPAD: u32 = 0x000D_0005;
pub const U_DIG_FINGER: u32 = 0x000D_0022;
pub const U_DIG_TIP: u32 = 0x000D_0042;
pub const U_DIG_CONFIDENCE: u32 = 0x000D_0047;
pub const U_DIG_CONTACT_ID: u32 = 0x000D_0051;
pub const U_DIG_INPUT_MODE: u32 = 0x000D_0052;
pub const U_DIG_CONTACT_COUNT: u32 = 0x000D_0054;
pub const U_DIG_SURFACE_SWITCH: u32 = 0x000D_0057;
pub const U_DIG_BUTTON_SWITCH: u32 = 0x000D_0058;

#[derive(Clone, Copy, Default)]
struct Globals {
    page: u32,
    lmin: (i32, u32),
    lmax: (i32, u32),
    pmin: (i32, u32),
    pmax: (i32, u32),
    unit: u32,
    unit_exp: i32,
    size: u32,
    id: u8,
    count: u32,
}

/// (signed, unsigned) readings of an item's data.
fn item_value(data: &[u8]) -> (i32, u32) {
    match data.len() {
        1 => (data[0] as i8 as i32, data[0] as u32),
        2 => {
            let v = u16::from_le_bytes([data[0], data[1]]);
            (v as i16 as i32, v as u32)
        }
        4 => {
            let v = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            (v as i32, v)
        }
        _ => (0, 0),
    }
}

/// A logical maximum is unsigned when the minimum isn't negative.
fn range(min: (i32, u32), max: (i32, u32)) -> (i32, i32) {
    if min.0 < 0 { (min.0, max.0) } else { (min.1 as i32, max.1.min(i32::MAX as u32) as i32) }
}

pub fn parse(d: &[u8]) -> Descriptor {
    let mut out = Descriptor::default();
    let mut g = Globals::default();
    let mut stack: Vec<Globals> = Vec::new();
    let mut usages: Vec<u32> = Vec::new();
    let mut umin: Option<u32> = None;
    let mut umax: Option<u32> = None;
    let mut collections: Vec<(u8, u32)> = Vec::new();
    let mut offsets: BTreeMap<(u8, u8), u32> = BTreeMap::new();
    let mut fingers: BTreeMap<u32, u8> = BTreeMap::new();
    let mut cur_finger: Option<u8> = None;
    let mut i = 0;
    while i < d.len() {
        let b = d[i];
        if b == 0xFE {
            // long item: skip it
            let len = *d.get(i + 1).unwrap_or(&0) as usize;
            i += 3 + len;
            continue;
        }
        let size = [0, 1, 2, 4][(b & 3) as usize];
        let data = &d[(i + 1).min(d.len())..(i + 1 + size).min(d.len())];
        i += 1 + size;
        let (sv, uv) = item_value(data);
        let tag = b >> 4;
        match (b >> 2) & 3 {
            // main items
            0 => {
                match tag {
                    0x8 | 0x9 | 0xB => {
                        let kind = match tag {
                            0x8 => ReportKind::Input,
                            0x9 => ReportKind::Output,
                            _ => ReportKind::Feature,
                        };
                        let key = (kind as u8, g.id);
                        let off = offsets.entry(key).or_insert(0);
                        let app = collections.iter().find(|c| c.0 == 1).map(|c| c.1).unwrap_or(0);
                        let (lmin, lmax) = range(g.lmin, g.lmax);
                        let (pmin, pmax) = range(g.pmin, g.pmax);
                        for k in 0..g.count {
                            let usage = if let Some(&u) = usages.get(k as usize).or(usages.last()) {
                                u
                            } else if let (Some(a), Some(z)) = (umin, umax) {
                                (a + k).min(z)
                            } else {
                                0
                            };
                            if uv & 1 == 0 && usage != 0 {
                                out.fields.push(Field {
                                    kind,
                                    report_id: g.id,
                                    bit_offset: *off,
                                    bit_size: g.size,
                                    usage,
                                    logical_min: lmin,
                                    logical_max: lmax,
                                    physical_min: pmin,
                                    physical_max: pmax,
                                    unit: g.unit,
                                    unit_exp: g.unit_exp,
                                    flags: uv,
                                    app,
                                    finger: cur_finger,
                                });
                            }
                            *off += g.size;
                        }
                    }
                    0xA => {
                        // collection
                        let usage = usages.first().copied().unwrap_or(0);
                        let ctype = uv as u8;
                        if ctype == 1 {
                            fingers.insert(usage, 0);
                        }
                        if usage == U_DIG_FINGER {
                            let app = collections.iter().find(|c| c.0 == 1).map(|c| c.1).unwrap_or(0);
                            let n = fingers.entry(app).or_insert(0);
                            cur_finger = Some(*n);
                            *n += 1;
                        }
                        collections.push((ctype, usage));
                    }
                    0xC => {
                        if let Some((_, u)) = collections.pop() {
                            if u == U_DIG_FINGER {
                                cur_finger = None;
                            }
                        }
                    }
                    _ => {}
                }
                usages.clear();
                umin = None;
                umax = None;
            }
            // global items
            1 => match tag {
                0x0 => g.page = uv,
                0x1 => g.lmin = (sv, uv),
                0x2 => g.lmax = (sv, uv),
                0x3 => g.pmin = (sv, uv),
                0x4 => g.pmax = (sv, uv),
                0x5 => g.unit_exp = if size == 1 && uv < 16 { if uv > 7 { uv as i32 - 16 } else { uv as i32 } } else { sv },
                0x6 => g.unit = uv,
                0x7 => g.size = uv,
                0x8 => {
                    g.id = uv as u8;
                    out.uses_ids = true;
                }
                0x9 => g.count = uv,
                0xA => stack.push(g),
                0xB => {
                    if let Some(p) = stack.pop() {
                        g = p;
                    }
                }
                _ => {}
            },
            // local items
            2 => {
                let full = |v: u32| if size == 4 { v } else { (g.page << 16) | v };
                match tag {
                    0x0 => usages.push(full(uv)),
                    0x1 => umin = Some(full(uv)),
                    0x2 => umax = Some(full(uv)),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    out
}

impl Descriptor {
    /// Report length in bytes (without the ID byte).
    pub fn report_bytes(&self, kind: ReportKind, id: u8) -> usize {
        let bits = self.fields.iter().filter(|f| f.kind == kind && f.report_id == id).map(|f| f.bit_offset + f.bit_size).max().unwrap_or(0);
        bits.div_ceil(8) as usize
    }

}

/// Read a field's value from report data (sign-extended when the field can be negative).
pub fn extract(data: &[u8], f: &Field) -> i32 {
    let mut v: u64 = 0;
    for b in 0..f.bit_size.min(32) {
        let bit = f.bit_offset + b;
        let byte = (bit / 8) as usize;
        if byte < data.len() && data[byte] >> (bit % 8) & 1 != 0 {
            v |= 1 << b;
        }
    }
    if f.logical_min < 0 && f.bit_size > 0 && f.bit_size < 32 && v >> (f.bit_size - 1) & 1 != 0 {
        (v | (!0u64 << f.bit_size)) as i64 as i32
    } else {
        v as u32 as i32
    }
}

/// Write a field's value into report data.
pub fn insert(data: &mut [u8], f: &Field, v: u32) {
    for b in 0..f.bit_size.min(32) {
        let bit = f.bit_offset + b;
        let byte = (bit / 8) as usize;
        if byte < data.len() {
            if v >> b & 1 != 0 {
                data[byte] |= 1 << (bit % 8);
            } else {
                data[byte] &= !(1 << (bit % 8));
            }
        }
    }
}

// ---------------------------------------------------------------- precision touchpads

#[derive(Clone, Debug)]
pub struct FingerFields {
    pub tip: Field,
    pub confidence: Option<Field>,
    pub id: Option<Field>,
    pub x: Field,
    pub y: Field,
}

#[derive(Clone, Debug)]
pub struct TouchpadLayout {
    pub report_id: u8,
    pub fingers: Vec<FingerFields>,
    pub contact_count: Option<Field>,
    pub button: Option<Field>,
    pub x_min: i32,
    pub x_max: i32,
    pub y_min: i32,
    pub y_max: i32,
    /// Device units per millimetre (horizontal).
    pub res: i32,
    /// Feature fields to switch the pad from mouse emulation to touchpad reports.
    pub input_mode: Option<Field>,
    pub surface_switch: Option<Field>,
    pub button_switch: Option<Field>,
}

/// Units per millimetre from a field's physical range and unit.
fn units_per_mm(f: &Field) -> Option<i32> {
    let logical = (f.logical_max - f.logical_min) as i64;
    let physical = (f.physical_max - f.physical_min) as i64;
    if logical <= 0 || physical <= 0 {
        return None;
    }
    // unit system nibble: 1 = SI (cm), 3 = English (inch); length exponent must be 1
    let um_per_unit: i64 = match (f.unit & 0xF, (f.unit >> 4) & 0xF) {
        (1, 1) => 10_000,
        (3, 1) => 25_400,
        _ => return None,
    };
    let mut size_um = physical * um_per_unit;
    let mut e = f.unit_exp;
    while e < 0 {
        size_um /= 10;
        e += 1;
    }
    while e > 0 {
        size_um *= 10;
        e -= 1;
    }
    if size_um < 10_000 || size_um > 400_000 {
        return None; // not a believable touchpad (1 cm .. 40 cm)
    }
    Some(((logical * 1000) / size_um).max(1) as i32)
}

pub fn touchpad_layout(d: &Descriptor) -> Option<TouchpadLayout> {
    let app = U_DIG_TOUCHPAD;
    let mut fingers = Vec::new();
    let mut report_id = 0;
    for n in 0..10u8 {
        let in_finger = |u: u32| d.fields.iter().find(|f| f.kind == ReportKind::Input && f.app == app && f.finger == Some(n) && f.usage == u).cloned();
        let (Some(tip), Some(x), Some(y)) = (in_finger(U_DIG_TIP), in_finger(U_GD_X), in_finger(U_GD_Y)) else { break };
        report_id = tip.report_id;
        fingers.push(FingerFields { tip, confidence: in_finger(U_DIG_CONFIDENCE), id: in_finger(U_DIG_CONTACT_ID), x, y });
    }
    let first = fingers.first()?;
    let (x_min, x_max, y_min, y_max) = (first.x.logical_min, first.x.logical_max, first.y.logical_min, first.y.logical_max);
    let res = units_per_mm(&first.x).unwrap_or(((x_max - x_min) / 100).max(1));
    let in_app = |u: u32| d.fields.iter().find(|f| f.kind == ReportKind::Input && f.app == app && f.report_id == report_id && f.usage == u).cloned();
    let feature = |u: u32| d.fields.iter().find(|f| f.kind == ReportKind::Feature && f.usage == u).cloned();
    Some(TouchpadLayout {
        report_id,
        contact_count: in_app(U_DIG_CONTACT_COUNT),
        button: in_app(U_BUTTON_1),
        x_min,
        x_max,
        y_min,
        y_max,
        res,
        input_mode: feature(U_DIG_INPUT_MODE),
        surface_switch: feature(U_DIG_SURFACE_SWITCH),
        button_switch: feature(U_DIG_BUTTON_SWITCH),
        fingers,
    })
}

#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // the contact ID isn't needed by the gesture engine yet
pub struct Contact {
    pub id: i32,
    pub x: i32,
    pub y: i32,
}

/// Decode a touchpad report: fingers touching (palms the pad flags as such are dropped), the
/// contact count field (None if the report has none) and the button state.
pub fn decode_touchpad(l: &TouchpadLayout, data: &[u8]) -> (Vec<Contact>, Option<i32>, u8) {
    let mut contacts = Vec::new();
    for f in &l.fingers {
        if extract(data, &f.tip) == 0 {
            continue;
        }
        if f.confidence.as_ref().is_some_and(|c| extract(data, c) == 0) {
            continue;
        }
        contacts.push(Contact { id: f.id.as_ref().map(|i| extract(data, i)).unwrap_or(contacts.len() as i32), x: extract(data, &f.x), y: extract(data, &f.y) });
    }
    let count = l.contact_count.as_ref().map(|c| extract(data, c));
    let buttons = l.button.as_ref().map(|b| extract(data, b) as u8 & 1).unwrap_or(0);
    (contacts, count, buttons)
}

// ---------------------------------------------------------------- mice

#[derive(Clone, Debug)]
pub struct MouseLayout {
    pub report_id: u8,
    pub buttons: Vec<Field>,
    pub x: Field,
    pub y: Field,
    pub wheel: Option<Field>,
}

pub fn mouse_layout(d: &Descriptor) -> Option<MouseLayout> {
    let f = |u: u32| d.fields.iter().find(|f| f.kind == ReportKind::Input && f.app == U_GD_MOUSE && f.usage == u).cloned();
    let x = f(U_GD_X)?;
    let y = f(U_GD_Y)?;
    let buttons = d.fields.iter().filter(|b| b.kind == ReportKind::Input && b.app == U_GD_MOUSE && b.report_id == x.report_id && b.usage >> 16 == 9 && b.usage & 0xFFFF <= 3).cloned().collect();
    Some(MouseLayout { report_id: x.report_id, buttons, wheel: f(U_GD_WHEEL), x, y })
}

/// (dx, dy, wheel, buttons) from a mouse report.
pub fn decode_mouse(l: &MouseLayout, data: &[u8]) -> (i32, i32, i32, u8) {
    let mut buttons = 0u8;
    for b in &l.buttons {
        if extract(data, b) != 0 {
            buttons |= 1 << ((b.usage & 0xFFFF) - 1);
        }
    }
    (extract(data, &l.x), extract(data, &l.y), l.wheel.as_ref().map(|w| extract(data, w)).unwrap_or(0), buttons)
}
