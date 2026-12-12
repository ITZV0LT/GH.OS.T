//! padtest: run the kernel's touchpad code (kernel/src/drivers/touchpad.rs) against simulated
//! Synaptics and ELAN touchpads: detection, absolute mode setup, packet decoding and gestures.
//!   cargo run
extern crate alloc;

#[path = "../../../kernel/src/drivers/touchpad.rs"]
mod touchpad;
#[path = "../../../kernel/src/drivers/hid.rs"]
mod hid;

/// Stand-ins for the kernel modules the driver uses.
mod input {
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum InputEvent {
        Mouse { dx: i32, dy: i32, wheel: i32, buttons: u8 },
        Scroll { lines: i32 },
    }
}
mod settings {
    pub fn on(_key: &str) -> bool {
        true
    }
    pub fn get(key: &str) -> i32 {
        match key {
            "touchpad_speed" | "touchpad_scroll_speed" => 10,
            _ => 1,
        }
    }
}

use input::InputEvent;
use std::collections::VecDeque;
use touchpad::{Pad, Port};

/// A simulated pad: answers the PS/2 commands like the real firmware does.
struct Sim {
    elan: bool,
    /// The ELAN firmware version it reports (v4 by default; a v2 pad's otherwise).
    fw: [u8; 3],
    args: Vec<u8>,
    want_arg: Option<u8>,
    e6_run: u32,
    f8: bool,
    f8_cmd: Option<u8>,
    out: VecDeque<u8>,
    log: Vec<u8>,
}

impl Sim {
    fn new(elan: bool) -> Sim {
        Sim { elan, fw: [0x38, 0x1F, 0x17], args: Vec::new(), want_arg: None, e6_run: 0, f8: false, f8_cmd: None, out: VecDeque::new(), log: Vec::new() }
    }
    fn sliced(&self) -> Option<u8> {
        (self.args.len() == 4).then(|| self.args[0] << 6 | self.args[1] << 4 | self.args[2] << 2 | self.args[3])
    }
    fn answer(&mut self) -> [u8; 3] {
        if self.elan {
            if let Some(c) = self.f8_cmd.take() {
                return match c {
                    0x02 => [0x10, 0x14, 0x0E],
                    0x03 => [0x00, 0x00, 0x00],
                    0x00 => [0x7C, 0x80, 0xD0], // x_max 3200, y_max 2000
                    0x04 => [0x00, 0x22, 0x00],
                    _ => [0; 3],
                };
            }
            if self.e6_run >= 3 {
                return [0x3C, 0x03, 0xC8];
            }
            return match self.sliced() {
                Some(0x01) => self.fw,           // fw 0x381f17: ic 8 -> v4, clickpad
                Some(0x02) => [0x00, 0x14, 0x0E], // v2 capabilities: 20 x 14 traces
                Some(0x00) => [0x00, 0x00, 0x00], // v2: no fixed resolution
                _ => [0x00, 0x00, 0x64],          // like a mouse's status
            };
        }
        match self.sliced() {
            Some(0x00) if self.args == [0, 0, 0, 0] => [0x01, 0x47, 0x18],
            Some(0x02) => [0xD0, 0x00, 0x03], // extended, 5 requests, multi-finger, palm
            Some(0x0C) => [0x12, 0x00, 0x00], // clickpad, max dimensions
            Some(0x08) => [0x2F, 0x80, 0x2F], // 47 units/mm
            Some(0x0D) => [0xB8, 0x00, 0x96], // x_max 5888, y_max 4800
            _ => [0x00, 0x00, 0x64],
        }
    }
}

impl Port for Sim {
    fn cmd(&mut self, b: u8) -> bool {
        self.log.push(b);
        if let Some(c) = self.want_arg.take() {
            match c {
                0xE8 => self.args.push(b),
                0xF8 if self.f8 => {
                    self.f8_cmd = Some(b);
                    self.f8 = false;
                }
                _ => {}
            }
            return true;
        }
        match b {
            0xE8 => {
                if self.args.len() == 4 {
                    self.args.clear();
                }
                self.want_arg = Some(0xE8);
            }
            0xE6 => {
                self.e6_run += 1;
                self.args.clear();
            }
            0xF3 => self.want_arg = Some(0xF3),
            0xF8 => {
                self.f8 = true;
                self.want_arg = Some(0xF8);
            }
            0xE9 => {
                let a = self.answer();
                self.out.extend(a);
                self.args.clear();
                self.e6_run = 0;
            }
            0xF5 | 0xF4 | 0xF6 => {
                self.e6_run = 0;
            }
            _ => {}
        }
        true
    }
    fn read(&mut self) -> Option<u8> {
        self.out.pop_front()
    }
}

/// A Synaptics absolute-mode packet (y grows upward on the pad).
fn syn(x: i32, y: i32, z: u8, w: u8, click: bool) -> [u8; 6] {
    let b0 = 0x80 | ((w >> 2) & 3) << 4 | ((w >> 1) & 1) << 2;
    let b3 = 0xC0 | (((y >> 12) & 1) as u8) << 5 | (((x >> 12) & 1) as u8) << 4 | (w & 1) << 2 | click as u8;
    [b0, (((y >> 8) & 0x0F) as u8) << 4 | ((x >> 8) & 0x0F) as u8, z, b3, x as u8, y as u8]
}

/// ELAN v2 packets (the kind that reports pressure): no finger, one, or two.
fn elan2_none() -> [u8; 6] {
    [0x04, 0, 0, 0x02, 0, 0]
}
fn elan2_one(x: i32, y_raw: i32, click: bool) -> [u8; 6] {
    [0x40 | 0x04 | click as u8, 0x30 | ((x >> 8) & 0x0F) as u8, x as u8, 0x02, 0x40 | ((y_raw >> 8) & 0x0F) as u8, y_raw as u8]
}
fn elan2_two(x1: i32, y1: i32, x2: i32, y2: i32) -> [u8; 6] {
    // quarter resolution, 9 bits each
    let (x1, y1, x2, y2) = (x1 >> 2, y1 >> 2, x2 >> 2, y2 >> 2);
    let b0 = 0x80 | 0x04 | (((y1 >> 8) & 1) << 5) as u8 | (((x1 >> 8) & 1) << 4) as u8;
    let b3 = 0x02 | (((y2 >> 8) & 1) << 5) as u8 | (((x2 >> 8) & 1) << 4) as u8;
    [b0, x1 as u8, y1 as u8, b3, x2 as u8, y2 as u8]
}

/// ELAN v4 packets.
fn elan_head(id: u8, x: i32, y: i32, y_max: i32, click: bool) -> [u8; 6] {
    let raw = y_max - y;
    [0x30 | click as u8, 0x50 | ((x >> 8) & 0x0F) as u8, x as u8, (id + 1) << 5 | 0x10 | 0x01, 0x60 | ((raw >> 8) & 0x0F) as u8, raw as u8]
}
fn elan_status(fingers: u8) -> [u8; 6] {
    [0x00, fingers, 0x00, 0x10, 0x00, 0x00]
}
fn elan_motion(id: u8, dx: i8, dy: i8, sid: Option<(u8, i8, i8)>) -> [u8; 6] {
    let (s, dx2, dy2) = sid.map(|(s, a, b)| (s + 1, a, b)).unwrap_or((0, 0, 0));
    [(id + 1) << 5, dx as u8, dy as u8, s << 5 | 0x10 | 0x02, dx2 as u8, dy2 as u8]
}

fn run(pad: &mut Pad, packets: &[[u8; 6]], t0: u64, step: u64) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for (i, p) in packets.iter().enumerate() {
        assert!(pad.packet(p, t0 + i as u64 * step, &mut out), "packet {i} {p:02x?} rejected");
    }
    out
}

fn sum_motion(ev: &[InputEvent]) -> (i32, i32) {
    ev.iter().fold((0, 0), |a, e| match e {
        InputEvent::Mouse { dx, dy, .. } => (a.0 + dx, a.1 + dy),
        _ => a,
    })
}
fn sum_scroll(ev: &[InputEvent]) -> i32 {
    ev.iter().map(|e| if let InputEvent::Scroll { lines } = e { *lines } else { 0 }).sum()
}
fn button_seq(ev: &[InputEvent]) -> Vec<u8> {
    let mut v = Vec::new();
    for e in ev {
        if let InputEvent::Mouse { buttons, .. } = e {
            if v.last() != Some(buttons) {
                v.push(*buttons);
            }
        }
    }
    v
}

fn check(name: &str, ok: bool, detail: String) {
    println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
    if !ok {
        std::process::exit(1);
    }
}

fn main() {
    // ------------------------------------------------ Synaptics
    let mut sim = Sim::new(false);
    let mut pad = Pad::detect(&mut sim).expect("Synaptics pad not detected");
    check("synaptics detect", pad.name.contains("Synaptics"), format!("{} {:?}", pad.name, pad.g));
    check("synaptics mode set", sim.log.ends_with(&[0xE6, 0xE8, 3, 0xE8, 0, 0xE8, 0, 0xE8, 1, 0xF3, 0x14]), format!("tail {:02x?}", &sim.log[sim.log.len() - 11..]));
    // one finger sliding right
    let mv: Vec<_> = (0..20).map(|i| syn(2500 + i * 40, 3000, 60, 6, false)).collect();
    let ev = run(&mut pad, &mv, 1000, 12);
    let (dx, dy) = sum_motion(&ev);
    check("synaptics pointer", dx > 100 && dy.abs() < 5, format!("dx {dx} dy {dy}"));
    run(&mut pad, &[syn(0, 0, 0, 0, false)], 1300, 12);
    // two fingers moving down the pad (Synaptics y decreases)
    let sc: Vec<_> = (0..25).map(|i| syn(3000, 3500 - i * 30, 70, 0, false)).collect();
    let ev = run(&mut pad, &sc, 2000, 12);
    let lines = sum_scroll(&ev);
    check("synaptics two-finger scroll", lines > 5 && sum_motion(&ev) == (0, 0), format!("lines {lines}, natural = positive"));
    run(&mut pad, &[syn(0, 0, 0, 0, false)], 2400, 12);
    // a quick tap
    let ev = run(&mut pad, &[syn(3000, 3000, 60, 6, false), syn(3002, 3000, 60, 6, false), syn(0, 0, 0, 0, false)], 5000, 12);
    check("synaptics tap", button_seq(&ev) == [1, 0], format!("{:?}", button_seq(&ev)));
    // two-finger tap
    let ev = run(&mut pad, &[syn(3000, 3000, 60, 0, false), syn(3001, 3000, 60, 0, false), syn(0, 0, 0, 0, false)], 8000, 12);
    check("synaptics two-finger tap", button_seq(&ev) == [2, 0], format!("{:?}", button_seq(&ev)));
    // clickpad click in the bottom-right corner = right button
    let ev = run(&mut pad, &[syn(5500, 1600, 60, 6, false), syn(5500, 1600, 60, 6, true), syn(5500, 1600, 60, 6, true), syn(5500, 1600, 60, 6, false), syn(0, 0, 0, 0, false)], 11000, 40);
    check("synaptics corner click", button_seq(&ev) == [2, 0], format!("{:?}", button_seq(&ev)));
    // click in the middle = left, drag while held
    let mut pk = vec![syn(3000, 3000, 60, 6, false), syn(3000, 3000, 60, 6, true)];
    pk.extend((1..10).map(|i| syn(3000 + i * 30, 3000, 60, 6, true)));
    pk.push(syn(3300, 3000, 60, 6, false));
    pk.push(syn(0, 0, 0, 0, false));
    let ev = run(&mut pad, &pk, 14000, 12);
    check("synaptics click-drag", button_seq(&ev) == [1, 0] && sum_motion(&ev).0 > 50, format!("{:?} motion {:?}", button_seq(&ev), sum_motion(&ev)));
    // tap, then touch again and drag
    let mut pk = vec![syn(3000, 3000, 60, 6, false), syn(0, 0, 0, 0, false), syn(3000, 3000, 60, 6, false)];
    pk.extend((1..12).map(|i| syn(3000 + i * 25, 3000, 60, 6, false)));
    pk.push(syn(0, 0, 0, 0, false));
    let ev = run(&mut pad, &pk, 20000, 12);
    check("synaptics tap-and-drag", button_seq(&ev) == [1, 0, 1, 0], format!("{:?}", button_seq(&ev)));
    // a byte lost in the stream must not stop decoding: packets resync by first-byte checks
    check("synaptics first-byte check", pad.first_byte_ok(0x80) && !pad.first_byte_ok(0xC0) && !pad.first_byte_ok(0x12), "ok".into());

    // ------------------------------------------------ ELAN v4
    let mut sim = Sim::new(true);
    let mut pad = Pad::detect(&mut sim).expect("ELAN pad not detected");
    check("elan detect", pad.name.contains("ELAN") && pad.name.contains("v4"), format!("{} {:?}", pad.name, pad.g));
    check("elan absolute mode", sim.log.ends_with(&[0xF8, 0x00, 0xF8, 0x07, 0xF8, 0x00, 0xF8, 0x01, 0xE6]), format!("tail {:02x?}", &sim.log[sim.log.len() - 9..]));
    let ym = pad.g.y_max;
    // one finger: head, then motion packets to the right
    let mut pk = vec![elan_head(0, 1000, 1000, ym, false)];
    pk.extend((0..15).map(|_| elan_motion(0, 20, 0, None)));
    let ev = run(&mut pad, &pk, 30000, 12);
    let (dx, dy) = sum_motion(&ev);
    check("elan pointer", dx > 100 && dy.abs() < 5, format!("dx {dx} dy {dy}"));
    run(&mut pad, &[elan_status(0)], 30300, 12);
    // two fingers moving down (ELAN raw y grows upward: negative dy in motion packets)
    let mut pk = vec![elan_head(0, 1000, 800, ym, false), elan_head(1, 1400, 800, ym, false)];
    pk.extend((0..20).map(|_| elan_motion(0, 0, -10, Some((1, 0, -10)))));
    let ev = run(&mut pad, &pk, 31000, 12);
    let lines = sum_scroll(&ev);
    check("elan two-finger scroll", lines >= 4 && sum_motion(&ev) == (0, 0), format!("lines {lines}"));
    run(&mut pad, &[elan_status(0)], 31400, 12);
    // tap
    let ev = run(&mut pad, &[elan_head(0, 1500, 1000, ym, false), elan_status(0)], 34000, 30);
    check("elan tap", button_seq(&ev) == [1, 0], format!("{:?}", button_seq(&ev)));
    // two-finger tap
    let ev = run(&mut pad, &[elan_head(0, 1500, 1000, ym, false), elan_head(1, 1900, 1000, ym, false), elan_status(0)], 37000, 30);
    check("elan two-finger tap", button_seq(&ev) == [2, 0], format!("{:?}", button_seq(&ev)));
    // ------------------------------------------------ ELAN v2 (fw 0x040800: ic 4, reports pressure)
    let mut sim = Sim::new(true);
    sim.fw = [0x04, 0x08, 0x00];
    let mut pad = Pad::detect(&mut sim).expect("ELAN v2 pad not detected");
    check("elan v2 detect", pad.name.contains("v2") && pad.g.x_max == 1152 && pad.g.y_max == 768, format!("{} {:?}", pad.name, pad.g));
    check("elan v2 absolute mode", sim.log.ends_with(&[0xF8, 0x11, 0xF8, 0x21, 0xF8, 0x60, 0xE6]), format!("tail {:02x?}", &sim.log[sim.log.len() - 7..]));
    let mv: Vec<_> = (0..20).map(|i| elan2_one(300 + i * 12, 400, false)).collect();
    let ev = run(&mut pad, &mv, 50000, 12);
    let (dx, dy) = sum_motion(&ev);
    check("elan v2 pointer", dx > 100 && dy.abs() < 5, format!("dx {dx} dy {dy}"));
    run(&mut pad, &[elan2_none()], 50400, 12);
    let sc: Vec<_> = (0..25).map(|i| elan2_two(400, 300 + i * 10, 700, 300 + i * 10)).collect();
    let ev = run(&mut pad, &sc, 51000, 12);
    let lines = sum_scroll(&ev);
    check("elan v2 two-finger scroll", lines.abs() >= 4 && sum_motion(&ev) == (0, 0), format!("lines {lines}"));
    run(&mut pad, &[elan2_none()], 51500, 12);
    let ev = run(&mut pad, &[elan2_one(500, 400, false), elan2_none()], 54000, 30);
    check("elan v2 tap", button_seq(&ev) == [1, 0], format!("{:?}", button_seq(&ev)));
    check("elan v2 rejects a mouse packet", !pad.packet(&[0x08, 0x05, 0x00, 0x08, 0x05, 0x00], 56000, &mut Vec::new()), "ok".into());

    // ------------------------------------------------ I2C precision touchpads (HID descriptors)
    // Pass a file of "name hex-bytes" lines (e.g. the PTP descriptors in Linux's
    // tools/testing/selftests/hid/tests/test_multitouch.py) to check the HID parser.
    if let Some(path) = std::env::args().nth(1) {
        let text = std::fs::read_to_string(&path).expect("descriptor file");
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let (name, hex) = line.split_once(' ').unwrap();
            let bytes: Vec<u8> = hex.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect();
            let d = hid::parse(&bytes);
            let l = hid::touchpad_layout(&d);
            if l.is_none() && d.fields.iter().any(|f| f.app == 0x000D_0004) {
                println!("SKIP {name}: a touch screen, not a touchpad");
                continue;
            }
            check(&format!("{name} layout"), l.is_some(), format!("{} fields", d.fields.len()));
            let l = l.unwrap();
            let size_mm = (l.x_max - l.x_min) / l.res.max(1);
            check(
                &format!("{name} geometry"),
                !l.fingers.is_empty() && l.x_max > l.x_min && l.y_max > l.y_min && (40..=200).contains(&size_mm),
                format!("report {:#04x}, {} fingers, x {}..{} y {}..{}, {} units/mm ({} mm wide), count {:?}, button {:?}", l.report_id, l.fingers.len(), l.x_min, l.x_max, l.y_min, l.y_max, l.res, size_mm, l.contact_count.is_some(), l.button.is_some()),
            );
            let im = l.input_mode.clone();
            check(&format!("{name} input mode feature"), im.is_some(), format!("{:?}", im.as_ref().map(|f| (f.report_id, f.bit_offset, f.bit_size))));
            // build a report: two fingers down, then decode it
            let mut rep = vec![0u8; d.report_bytes(hid::ReportKind::Input, l.report_id)];
            for (k, f) in l.fingers.iter().take(2).enumerate() {
                hid::insert(&mut rep, &f.tip, 1);
                if let Some(c) = &f.confidence {
                    hid::insert(&mut rep, c, 1);
                }
                if let Some(id) = &f.id {
                    hid::insert(&mut rep, id, k as u32);
                }
                hid::insert(&mut rep, &f.x, (100 + k * 300) as u32);
                hid::insert(&mut rep, &f.y, (200 + k * 50) as u32);
            }
            if let Some(c) = &l.contact_count {
                hid::insert(&mut rep, c, 2);
            }
            let (contacts, count, _) = hid::decode_touchpad(&l, &rep);
            let want = l.fingers.len().min(2);
            let ok = contacts.len() == want && contacts[0].x == 100 && (want == 1 || (contacts[1].x == 400 && contacts[1].y == 250)) && count.is_none_or(|c| c == 2);
            check(&format!("{name} decode"), ok, format!("{contacts:?} count {count:?}"));
            if let Some(m) = hid::mouse_layout(&d) {
                println!("     mouse collection: report {:#04x}, {} buttons, wheel {}", m.report_id, m.buttons.len(), m.wheel.is_some());
            }
        }
    }
    println!("all touchpad tests passed");
}
