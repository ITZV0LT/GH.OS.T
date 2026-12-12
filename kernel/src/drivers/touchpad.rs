//! Touchpads: the gesture engine shared by every touchpad driver, and the Synaptics and ELAN
//! PS/2 protocols (absolute mode).
//!
//! In their power-on (relative) mode laptop touchpads act like a plain PS/2 mouse: no scrolling.
//! Switched to absolute mode they report finger positions and how many fingers are down; the
//! [`Gestures`] engine turns that into pointer motion, tap to click, two-finger scrolling,
//! two-finger tap (right click) and clickpad button areas, like Windows precision touchpads.
//!
//! Protocol details follow the Linux psmouse drivers (synaptics.c, elantech.c).

use crate::input::InputEvent;
use crate::settings;
use alloc::string::String;
use alloc::vec::Vec;

/// The pad's coordinate space.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub x_min: i32,
    pub x_max: i32,
    pub y_min: i32,
    pub y_max: i32,
    /// Device units per millimetre.
    pub res: i32,
    /// The whole pad is one button (no separate physical buttons).
    pub clickpad: bool,
    /// The pad can tell how many fingers are down (otherwise the right edge scrolls).
    pub multi_finger: bool,
}

/// One report from the pad.
#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    /// Finger positions (device units, y grows downward); `known` of them are valid.
    pub pos: [(i32, i32); 5],
    pub known: usize,
    /// Fingers touching (may exceed `known`: Synaptics only reports one position).
    pub count: u8,
    /// Physical buttons: bit0 left (or the clickpad click), bit1 right, bit2 middle.
    pub buttons: u8,
}

pub struct Gestures {
    g: Geometry,
    last_count: u8,
    anchor: (i32, i32),
    /// Sub-count remainders of pointer motion (1/256 counts).
    frac: (i32, i32),
    touch_ms: u64,
    travel: i32,
    max_count: u8,
    clicked: bool,
    scroll_acc: i32,
    scrolling: bool,
    /// Scrolling with one finger on the right edge (pads that can't count fingers).
    edge: bool,
    raw_prev: u8,
    /// Physical buttons as mapped when pressed (clickpad areas).
    phys: u8,
    last_tap_ms: u64,
    /// Tap, then touch again and move: drag with the left button held.
    drag: bool,
    drag_armed: bool,
    sent: u8,
}

impl Gestures {
    pub fn new(g: Geometry) -> Self {
        Gestures {
            g,
            last_count: 0,
            anchor: (0, 0),
            frac: (0, 0),
            touch_ms: 0,
            travel: 0,
            max_count: 0,
            clicked: false,
            scroll_acc: 0,
            scrolling: false,
            edge: false,
            raw_prev: 0,
            phys: 0,
            last_tap_ms: 0,
            drag: false,
            drag_armed: false,
            sent: 0,
        }
    }

    fn buttons(&self) -> u8 {
        self.phys | self.drag as u8
    }

    fn in_right_area(&self, p: (i32, i32)) -> bool {
        let w = (self.g.x_max - self.g.x_min).max(1);
        let h = (self.g.y_max - self.g.y_min).max(1);
        p.0 - self.g.x_min > w * 6 / 10 && p.1 - self.g.y_min > h * 8 / 10
    }

    fn on_right_edge(&self, p: (i32, i32)) -> bool {
        let w = (self.g.x_max - self.g.x_min).max(1);
        p.0 - self.g.x_min > w * 92 / 100
    }

    fn emit_buttons(&mut self, out: &mut Vec<InputEvent>) {
        let b = self.buttons();
        if b != self.sent {
            self.sent = b;
            out.push(InputEvent::Mouse { dx: 0, dy: 0, wheel: 0, buttons: b });
        }
    }

    fn click(&mut self, b: u8, out: &mut Vec<InputEvent>) {
        let held = self.buttons();
        out.push(InputEvent::Mouse { dx: 0, dy: 0, wheel: 0, buttons: held | b });
        out.push(InputEvent::Mouse { dx: 0, dy: 0, wheel: 0, buttons: held });
        self.sent = held;
    }

    /// Feed one report; pointer, button and scroll events go to `out`.
    pub fn frame(&mut self, f: &Frame, now: u64, out: &mut Vec<InputEvent>) {
        let res = self.g.res.max(1);
        let n = f.count;
        let p = match (n, f.known) {
            (_, 0) => self.anchor,
            (2.., 2..) => ((f.pos[0].0 + f.pos[1].0) / 2, (f.pos[0].1 + f.pos[1].1) / 2),
            _ => f.pos[0],
        };

        // physical buttons; a clickpad's click becomes a right click in the bottom-right
        // corner or with two fingers down
        let pressed = f.buttons & !self.raw_prev;
        let released = self.raw_prev & !f.buttons;
        self.raw_prev = f.buttons;
        if pressed != 0 {
            if self.g.clickpad && pressed & 1 != 0 {
                let right = n >= 2 || (n == 1 && f.known > 0 && self.in_right_area(p));
                self.phys |= if right { 2 } else { 1 };
            } else {
                self.phys |= pressed & 7;
            }
            self.clicked = true;
        }
        if released != 0 {
            if self.g.clickpad && released & 1 != 0 {
                self.phys &= !3;
            } else {
                self.phys &= !released;
            }
        }

        if n != self.last_count {
            if self.last_count == 0 {
                // a touch begins
                self.touch_ms = now;
                self.travel = 0;
                self.max_count = n;
                self.clicked = f.buttons != 0;
                self.scroll_acc = 0;
                self.scrolling = false;
                self.edge = !self.g.multi_finger && n == 1 && f.known > 0 && self.on_right_edge(p) && settings::on("touchpad_scroll");
                self.drag_armed = settings::on("touchpad_tap") && now.saturating_sub(self.last_tap_ms) < 300;
            }
            if n == 0 {
                // the touch ends
                let short = now.saturating_sub(self.touch_ms) < 220 && self.travel < res * 3;
                if self.drag {
                    self.drag = false;
                } else if short && !self.clicked && !self.scrolling && settings::on("touchpad_tap") {
                    let b = match self.max_count {
                        1 => 1,
                        2 if settings::on("touchpad_tap2") => 2,
                        3 => 4,
                        _ => 0,
                    };
                    if b != 0 {
                        self.click(b, out);
                        self.last_tap_ms = if b == 1 && !self.drag_armed { now } else { 0 };
                    }
                }
                self.drag_armed = false;
                self.edge = false;
            }
            self.max_count = self.max_count.max(n);
            self.anchor = p;
            self.last_count = n;
            self.emit_buttons(out);
            return;
        }
        if n == 0 || f.known == 0 {
            self.emit_buttons(out);
            return;
        }
        let (dx, dy) = (p.0 - self.anchor.0, p.1 - self.anchor.1);
        self.anchor = p;
        if dx.abs() + dy.abs() > res * 12 {
            return; // a jump (fingers changed places): not a movement
        }
        self.travel += dx.abs() + dy.abs();

        // two-finger (or edge) scrolling
        if ((n >= 2 && self.phys == 0) || self.edge) && settings::on("touchpad_scroll") {
            self.scroll_acc += dy;
            if !self.scrolling {
                if self.scroll_acc.abs() < res {
                    return; // a little dead zone so resting fingers don't scroll
                }
                self.scrolling = true;
                self.scroll_acc -= self.scroll_acc.signum() * res;
            }
            let unit = (res * 12 / 10).max(1) * 10 / settings::get("touchpad_scroll_speed").clamp(2, 30);
            let lines = self.scroll_acc / unit.max(1);
            self.scroll_acc -= lines * unit.max(1);
            if lines != 0 {
                // natural: the content follows the fingers (fingers down = view moves up)
                let lines = if settings::on("touchpad_natural") { lines } else { -lines };
                out.push(InputEvent::Scroll { lines });
            }
            return;
        }
        if n >= 3 && self.phys == 0 {
            return;
        }
        if n == 1 && self.max_count >= 2 && self.phys == 0 {
            return; // one finger left over from a two-finger gesture: don't move the pointer
        }
        if self.drag_armed && self.travel > res * 3 / 2 {
            self.drag = true;
            self.drag_armed = false;
        }
        // device units -> mouse counts (about 12 counts per mm at the default speed)
        let per_mm = 12 * settings::get("touchpad_speed").clamp(1, 20);
        self.frac.0 += dx * per_mm * 256 / (res * 10);
        self.frac.1 += dy * per_mm * 256 / (res * 10);
        let (mx, my) = (self.frac.0 / 256, self.frac.1 / 256);
        self.frac.0 -= mx * 256;
        self.frac.1 -= my * 256;
        let b = self.buttons();
        if mx != 0 || my != 0 || b != self.sent {
            self.sent = b;
            out.push(InputEvent::Mouse { dx: mx, dy: my, wheel: 0, buttons: b });
        }
    }
}

// ---------------------------------------------------------------- PS/2 protocols

/// The PS/2 port operations a touchpad protocol needs (implemented by the PS/2 driver).
pub trait Port {
    /// Send a byte to the device and wait for its ACK.
    fn cmd(&mut self, b: u8) -> bool;
    /// Read a response byte.
    fn read(&mut self) -> Option<u8>;
}

fn getinfo(p: &mut dyn Port) -> Option<[u8; 3]> {
    if !p.cmd(0xE9) {
        return None;
    }
    Some([p.read()?, p.read()?, p.read()?])
}

/// Synaptics "sliced" command: the command byte travels in four SETRES arguments.
fn sliced(p: &mut dyn Port, c: u8) -> bool {
    if !p.cmd(0xE6) {
        return false;
    }
    for i in (0..4).rev() {
        if !p.cmd(0xE8) || !p.cmd((c >> (i * 2)) & 3) {
            return false;
        }
    }
    true
}

fn syn_query(p: &mut dyn Port, c: u8) -> Option<[u8; 3]> {
    if !sliced(p, c) {
        return None;
    }
    getinfo(p)
}

fn elan_query(p: &mut dyn Port, c: u8, v3: bool) -> Option<[u8; 3]> {
    if v3 {
        if !p.cmd(0xF8) || !p.cmd(c) {
            return None;
        }
        getinfo(p)
    } else {
        syn_query(p, c)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Proto {
    Synaptics { multi: bool, clickpad: bool, middle: bool },
    /// ELAN hardware version 2, 3 or 4 (`crc`: version 2's pressure-reporting kind).
    Elan { v: u8, y_max: i32, crc: bool, ic: u8, samples1: u8 },
}

/// A touchpad in absolute mode, decoding 6-byte packets.
pub struct Pad {
    pub proto: Proto,
    pub name: String,
    pub g: Geometry,
    gest: Gestures,
    // ELAN finger state
    slots: [(i32, i32, bool); 5],
    v3_head: (i32, i32),
    pub good: u32,
    pub bad: u32,
}

impl Pad {
    /// Try Synaptics, then ELAN. On success the pad is in absolute mode (not yet enabled);
    /// otherwise, what each probe saw (for the log).
    pub fn detect(p: &mut dyn Port) -> Result<Pad, String> {
        let syn = match Self::synaptics(p) {
            Ok(pad) => return Ok(pad),
            Err(e) => e,
        };
        match Self::elan(p) {
            Ok(pad) => Ok(pad),
            Err(e) => Err(alloc::format!("Synaptics: {syn}; ELAN: {e}")),
        }
    }

    fn new(proto: Proto, name: String, g: Geometry) -> Pad {
        Pad { proto, name, g, gest: Gestures::new(g), slots: [(0, 0, false); 5], v3_head: (0, 0), good: 0, bad: 0 }
    }

    fn synaptics(p: &mut dyn Port) -> Result<Pad, String> {
        // identify: SETRES 0 x4, GETINFO -> middle byte 0x47
        for _ in 0..4 {
            if !p.cmd(0xE8) || !p.cmd(0) {
                return Err("no answer to SETRES".into());
            }
        }
        let id = getinfo(p).ok_or("no answer to GETINFO")?;
        if id[1] != 0x47 {
            return Err(alloc::format!("identify {:02x} {:02x} {:02x}", id[0], id[1], id[2]));
        }
        let major = id[2] & 0x0F;
        let cap = syn_query(p, 0x02).map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).unwrap_or(0);
        let extended = cap & (1 << 23) != 0;
        let requests = (cap >> 20) & 7;
        let ext0c = if extended && requests >= 4 { syn_query(p, 0x0C).map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).unwrap_or(0) } else { 0 };
        let mut g = Geometry { x_min: 1472, x_max: 5472, y_min: 1408, y_max: 4448, res: 0, clickpad: ext0c & (1 << 20) != 0 || ext0c & (1 << 8) != 0, multi_finger: cap & 2 != 0 };
        if major >= 4 {
            if let Some(r) = syn_query(p, 0x08) {
                if r[0] != 0 && r[1] & 0x80 != 0 && r[2] != 0 {
                    g.res = r[0] as i32;
                }
            }
        }
        if extended && requests >= 5 && ext0c & (1 << 17) != 0 {
            if let Some(r) = syn_query(p, 0x0D) {
                g.x_max = (r[0] as i32) << 5 | ((r[1] as i32 & 0x0F) << 1);
                g.y_max = (r[2] as i32) << 5 | ((r[1] as i32 & 0xF0) >> 3);
            }
        }
        if extended && requests >= 7 && ext0c & (1 << 13) != 0 {
            if let Some(r) = syn_query(p, 0x0F) {
                g.x_min = (r[0] as i32) << 5 | ((r[1] as i32 & 0x0F) << 1);
                g.y_min = (r[2] as i32) << 5 | ((r[1] as i32 & 0xF0) >> 3);
            }
        }
        if g.x_max <= g.x_min + 100 || g.y_max <= g.y_min + 100 {
            g = Geometry { x_min: 1472, x_max: 5472, y_min: 1408, y_max: 4448, ..g };
        }
        if g.res <= 0 {
            g.res = ((g.x_max - g.x_min) / 100).max(1); // assume a 10 cm wide pad
        }
        // absolute mode, 80 packets/s, W mode (finger count and width)
        let mode = 0x80 | 0x40 | if extended { 0x01 } else { 0 };
        if !sliced(p, mode) || !p.cmd(0xF3) || !p.cmd(0x14) {
            return Err(alloc::format!("v{major}.{} refused absolute mode", id[0]));
        }
        let name = alloc::format!("Synaptics TouchPad v{}.{}{}", major, id[0], if g.clickpad { " (ClickPad)" } else { "" });
        Ok(Pad::new(Proto::Synaptics { multi: g.multi_finger && extended, clickpad: g.clickpad, middle: cap & (1 << 18) != 0 }, name, g))
    }

    fn elan(p: &mut dyn Port) -> Result<Pad, String> {
        // magic knock: disable, SETSCALE11 x3, GETINFO -> 3c 03 (c8|00)
        if !p.cmd(0xF5) || !p.cmd(0xE6) || !p.cmd(0xE6) || !p.cmd(0xE6) {
            return Err("no answer to the knock".into());
        }
        let k = getinfo(p).ok_or("no answer to GETINFO")?;
        if k[0] != 0x3C || k[1] != 0x03 || (k[2] != 0xC8 && k[2] != 0x00) {
            return Err(alloc::format!("knock answer {:02x} {:02x} {:02x}", k[0], k[1], k[2]));
        }
        let fw = syn_query(p, 0x01).ok_or("no firmware version")?;
        if !elan_signature_ok(fw) {
            return Err(alloc::format!("firmware signature {:02x} {:02x} {:02x}", fw[0], fw[1], fw[2]));
        }
        let fw_version = (fw[0] as u32) << 16 | (fw[1] as u32) << 8 | fw[2] as u32;
        let ic = ((fw_version & 0x0F_0000) >> 16) as u8;
        let v: u8 = if fw_version < 0x020030 || fw_version == 0x020600 {
            1
        } else {
            match ic {
                2 | 4 => 2,
                5 => 3,
                6..=15 => 4,
                _ => return Err(alloc::format!("firmware {fw_version:06x}: unknown hardware")),
            }
        };
        if v == 1 {
            return Err(alloc::format!("firmware {fw_version:06x}: hardware v1 (2008 and before)"));
        }
        if v == 2 {
            return Self::elan_v2_setup(p, fw_version);
        }
        let crc = fw_version & 0x4000 != 0;
        let caps = elan_query(p, 0x02, true).ok_or("no capabilities")?;
        let samples = elan_query(p, 0x03, true).unwrap_or([0; 3]);
        let id = elan_query(p, 0x00, true).ok_or("no size")?;
        let x_max = (id[0] as i32 & 0x0F) << 8 | id[1] as i32;
        let y_max = (id[0] as i32 & 0xF0) << 4 | id[2] as i32;
        if x_max < 100 || y_max < 100 {
            return Err(alloc::format!("firmware {fw_version:06x}: size {x_max}x{y_max}"));
        }
        let mut res = 0;
        if v == 4 {
            if let Some(r) = elan_query(p, 0x04, true) {
                // (value * 10 + 790) dpi, as dots per mm
                res = ((r[1] as i32 & 0x0F) * 10 + 790) * 10 / 254;
            }
        }
        if res <= 0 {
            res = (x_max / 100).max(1);
        }
        let _ = caps;
        // absolute mode: v3 writes register 0x10, v4 register 0x07
        let ok = if v == 3 { elan_write_reg(p, 3, 0x10, 0x0B) } else { elan_write_reg(p, 4, 0x07, 0x01) };
        if !ok {
            return Err(alloc::format!("firmware {fw_version:06x}: absolute mode refused"));
        }
        let clickpad = fw_version & 0x001000 != 0;
        let g = Geometry { x_min: 0, x_max, y_min: 0, y_max, res, clickpad, multi_finger: true };
        let name = alloc::format!("ELAN touchpad (v{v}, firmware {fw_version:06x}){}", if clickpad { " (ClickPad)" } else { "" });
        Ok(Pad::new(Proto::Elan { v, y_max, crc, ic, samples1: samples[1] }, name, g))
    }

    /// ELAN hardware version 2 (about 2009 to 2014): its size, then absolute mode. Its queries
    /// are Synaptics-style sliced commands.
    fn elan_v2_setup(p: &mut dyn Port, fw: u32) -> Result<Pad, String> {
        let caps = syn_query(p, 0x02).ok_or("no capabilities")?;
        let (x_max, y_max) = if matches!(fw, 0x020800 | 0x020B00 | 0x020030) {
            (1152 - 8, 768 - 8)
        } else {
            let i = if fw > 0x020800 && fw < 0x020900 { 1 } else { 2 };
            let id = syn_query(p, 0x00).ok_or("no size")?;
            if fw >> 16 == 0x14 && id[1] & 0x10 != 0 {
                let s = syn_query(p, 0x03).ok_or("no sample size")?;
                ((caps[1] as i32 - i) * s[1] as i32 / 2, (caps[2] as i32 - i) * s[2] as i32 / 2)
            } else if fw == 0x040216 {
                (819, 405)
            } else if fw == 0x040219 || fw == 0x040215 {
                (900, 500)
            } else {
                ((caps[1] as i32 - i) * 64, (caps[2] as i32 - i) * 64)
            }
        };
        if x_max < 100 || y_max < 100 {
            return Err(alloc::format!("firmware {fw:06x}: size {x_max}x{y_max}"));
        }
        // absolute mode: the register values the Windows driver uses
        for (reg, val) in [(0x10u8, 0x54u8), (0x11, 0x88), (0x21, 0x60)] {
            if ![0xF8, 0x11, 0xF8, reg, 0xF8, val, 0xE6].iter().all(|&b| p.cmd(b)) {
                return Err(alloc::format!("firmware {fw:06x}: absolute mode refused"));
            }
        }
        let pressure = fw >= 0x020800;
        let g = Geometry { x_min: 0, x_max, y_min: 0, y_max, res: (x_max / 80).max(1), clickpad: false, multi_finger: true };
        let name = alloc::format!("ELAN touchpad (v2, firmware {fw:06x})");
        Ok(Pad::new(Proto::Elan { v: 2, y_max, crc: pressure, ic: 0, samples1: 0 }, name, g))
    }

    /// Is `b` a plausible first byte of a packet (used to re-synchronize the stream)?
    pub fn first_byte_ok(&self, b: u8) -> bool {
        match self.proto {
            Proto::Synaptics { .. } => b & 0xC0 == 0x80,
            Proto::Elan { v: 4, crc: false, .. } => b & 0x08 == 0,
            Proto::Elan { .. } => true,
        }
    }

    /// Decode one 6-byte packet. Returns false if it doesn't look like a packet.
    pub fn packet(&mut self, pk: &[u8; 6], now: u64, out: &mut Vec<InputEvent>) -> bool {
        let ok = match self.proto {
            Proto::Synaptics { multi, clickpad, middle } => self.syn_packet(pk, multi, clickpad, middle, now, out),
            Proto::Elan { v: 4, y_max, crc, ic, samples1, .. } => self.elan_v4(pk, y_max, crc, ic, samples1, now, out),
            Proto::Elan { v: 2, y_max, crc: pressure, .. } => self.elan_v2(pk, y_max, pressure, now, out),
            Proto::Elan { y_max, crc, .. } => self.elan_v3(pk, y_max, crc, now, out),
        };
        if ok {
            self.good += 1;
        } else {
            self.bad += 1;
        }
        ok
    }

    fn syn_packet(&mut self, b: &[u8; 6], multi: bool, clickpad: bool, middle: bool, now: u64, out: &mut Vec<InputEvent>) -> bool {
        if b[0] & 0xC0 != 0x80 || b[3] & 0xC0 != 0xC0 {
            return false;
        }
        if b[0] & 0xFC == 0x84 && b[3] & 0xCC == 0xC4 {
            return true; // pass-through packet from a pointing stick (not enabled)
        }
        let w = ((b[0] & 0x30) >> 2) | ((b[0] & 0x04) >> 1) | ((b[3] & 0x04) >> 2);
        if w == 2 {
            return true; // pen or extended packet: not used
        }
        let x = ((b[3] as i32 & 0x10) << 8) | ((b[1] as i32 & 0x0F) << 8) | b[4] as i32;
        let y = ((b[3] as i32 & 0x20) << 7) | ((b[1] as i32 & 0xF0) << 4) | b[5] as i32;
        let z = b[2];
        let mut buttons = b[0] & 3;
        if clickpad {
            buttons = (b[0] ^ b[3]) & 1;
        } else if middle && (b[0] ^ b[3]) & 1 != 0 {
            buttons |= 4;
        }
        let count = if z < 25 {
            0
        } else if multi && w == 0 {
            2
        } else if multi && w == 1 {
            3
        } else {
            1
        };
        let mut f = Frame { count, buttons, ..Frame::default() };
        if count > 0 && x > 1 {
            // Synaptics' y grows upward
            f.pos[0] = (x, self.g.y_max + self.g.y_min - y);
            f.known = 1;
        }
        self.gest.frame(&f, now, out);
        true
    }

    fn elan_frame(&mut self, buttons: u8, now: u64, out: &mut Vec<InputEvent>) {
        let mut f = Frame { buttons, ..Frame::default() };
        for s in self.slots.iter().filter(|s| s.2) {
            if f.known < 5 {
                f.pos[f.known] = (s.0, s.1);
                f.known += 1;
            }
        }
        f.count = f.known as u8;
        self.gest.frame(&f, now, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn elan_v4(&mut self, b: &[u8; 6], y_max: i32, crc: bool, ic: u8, samples1: u8, now: u64, out: &mut Vec<InputEvent>) -> bool {
        if b[3] & 0x0F == 0x06 {
            return true; // pointing stick
        }
        let sane = if crc {
            b[3] & 0x08 == 0
        } else if ic == 7 && samples1 == 0x2A {
            b[3] & 0x1C == 0x10
        } else {
            b[0] & 0x08 == 0 && b[3] & 0x1C == 0x10
        };
        if !sane {
            return false;
        }
        match b[3] & 0x03 {
            0 => {
                // status: which fingers are down
                let fingers = b[1] & 0x1F;
                for i in 0..5 {
                    if fingers & (1 << i) == 0 {
                        self.slots[i].2 = false;
                    }
                }
            }
            1 => {
                // head: one finger's position
                let id = ((b[3] & 0xE0) >> 5) as i32 - 1;
                if !(0..5).contains(&id) {
                    return true;
                }
                let x = (b[1] as i32 & 0x0F) << 8 | b[2] as i32;
                let y = y_max - ((b[4] as i32 & 0x0F) << 8 | b[5] as i32);
                self.slots[id as usize] = (x, y, true);
            }
            2 => {
                // motion: deltas for up to two fingers
                let weight = if b[0] & 0x10 != 0 { 5 } else { 1 };
                let id = ((b[0] & 0xE0) >> 5) as i32 - 1;
                let sid = ((b[3] & 0xE0) >> 5) as i32 - 1;
                if (0..5).contains(&id) {
                    let s = &mut self.slots[id as usize];
                    s.0 += b[1] as i8 as i32 * weight;
                    s.1 -= b[2] as i8 as i32 * weight;
                }
                if (0..5).contains(&sid) {
                    let s = &mut self.slots[sid as usize];
                    s.0 += b[4] as i8 as i32 * weight;
                    s.1 -= b[5] as i8 as i32 * weight;
                }
            }
            _ => return false,
        }
        let buttons = if self.g.clickpad { (b[0] & 3 != 0) as u8 } else { b[0] & 3 };
        self.elan_frame(buttons, now, out);
        true
    }

    /// Version 2: one packet per frame: one finger's position, or two fingers' at a quarter of
    /// the resolution. `pressure`: the newer kind, whose packets all share their constant bits.
    fn elan_v2(&mut self, b: &[u8; 6], y_max: i32, pressure: bool, now: u64, out: &mut Vec<InputEvent>) -> bool {
        let sane = if pressure {
            b[0] & 0x0C == 0x04 && b[3] & 0x0F == 0x02
        } else if b[0] & 0xC0 == 0x80 {
            b[0] & 0x0C == 0x0C && b[3] & 0x0E == 0x08
        } else {
            b[0] & 0x3C == 0x3C && b[1] & 0xF0 == 0 && b[3] & 0x3E == 0x38 && b[4] & 0xF0 == 0
        };
        if !sane {
            return false;
        }
        self.slots = [(0, 0, false); 5];
        match (b[0] & 0xC0) >> 6 {
            0 => {}
            2 => {
                let x1 = (((b[0] as i32 & 0x10) << 4) | b[1] as i32) << 2;
                let y1 = y_max - ((((b[0] as i32 & 0x20) << 3) | b[2] as i32) << 2);
                let x2 = (((b[3] as i32 & 0x10) << 4) | b[4] as i32) << 2;
                let y2 = y_max - ((((b[3] as i32 & 0x20) << 3) | b[5] as i32) << 2);
                self.slots[0] = (x1, y1, true);
                self.slots[1] = (x2, y2, true);
            }
            n => {
                let x = (b[1] as i32 & 0x0F) << 8 | b[2] as i32;
                let y = y_max - ((b[4] as i32 & 0x0F) << 8 | b[5] as i32);
                self.slots[0] = (x, y, true);
                if n == 3 {
                    // three fingers: one position is reported
                    self.slots[1] = (x, y, true);
                    self.slots[2] = (x, y, true);
                }
            }
        }
        self.elan_frame(b[0] & 3, now, out);
        true
    }

    fn elan_v3(&mut self, b: &[u8; 6], y_max: i32, crc: bool, now: u64, out: &mut Vec<InputEvent>) -> bool {
        if *b == [0xC4, 0xFF, 0xFF, 0x02, 0xFF, 0xFF] {
            return true; // debounce
        }
        let (head, tail) = if crc {
            (b[3] & 0x09 == 0x08, b[3] & 0x09 == 0x09)
        } else {
            (b[0] & 0x0C == 0x04 && b[3] & 0xCF == 0x02, b[0] & 0x0C == 0x0C && b[3] & 0xCE == 0x0C)
        };
        if !head && !tail {
            return b[3] & 0x0F == 0x06; // a pointing-stick packet is fine, anything else isn't
        }
        let fingers = (b[0] & 0xC0) >> 6;
        let x = (b[1] as i32 & 0x0F) << 8 | b[2] as i32;
        let y = y_max - ((b[4] as i32 & 0x0F) << 8 | b[5] as i32);
        self.slots = [(0, 0, false); 5];
        match fingers {
            0 => {}
            2 => {
                if head {
                    self.v3_head = (x, y);
                    return true; // the second finger follows in the tail packet
                }
                self.slots[0] = (self.v3_head.0, self.v3_head.1, true);
                self.slots[1] = (x, y, true);
            }
            _ => {
                self.slots[0] = (x, y, true);
                if fingers == 3 {
                    // three fingers: only one position is reported
                    self.slots[1] = (x, y, true);
                    self.slots[2] = (x, y, true);
                }
            }
        }
        let buttons = if self.g.clickpad { (b[0] & 3 != 0) as u8 } else { b[0] & 3 };
        self.elan_frame(buttons, now, out);
        true
    }
}

fn elan_signature_ok(p: [u8; 3]) -> bool {
    if p[0] == 0 {
        return false;
    }
    if p[1] == 0 {
        return true;
    }
    if p[0] & 0x0F >= 0x06 && p[1] & 0xAF == 0x0F && p[2] < 40 {
        return true;
    }
    // a sample rate in the third byte means a mouse answered the knock
    ![200u8, 100, 80, 60, 40, 20, 10].contains(&p[2])
}

fn elan_write_reg(p: &mut dyn Port, v: u8, reg: u8, val: u8) -> bool {
    let seq: &[u8] = if v == 4 { &[0xF8, 0x00, 0xF8, reg, 0xF8, 0x00, 0xF8, val, 0xE6] } else { &[0xF8, 0x00, 0xF8, reg, 0xF8, val, 0xE6] };
    seq.iter().all(|&b| p.cmd(b))
}
