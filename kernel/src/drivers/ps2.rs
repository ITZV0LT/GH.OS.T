//! PS/2 (i8042) keyboard and mouse drivers.
//!
//! Both devices share one controller, so a small shared layer reads bytes from port 0x60 and
//! routes them by the status register's AUX bit; each driver then decodes its own stream.

use super::{Driver, Kind, Manifest};
use crate::arch::{inb, outb};
use crate::input::{InputEvent, Key, KeyEvent, Mods};
use crate::time::busy_wait_us;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

const DATA: u16 = 0x60;
const CMD: u16 = 0x64;

struct Queues {
    kbd: VecDeque<u8>,
    mouse: VecDeque<u8>,
    kbd_on: bool,
    mouse_on: bool,
}

static Q: Mutex<Queues> =
    Mutex::new(Queues { kbd: VecDeque::new(), mouse: VecDeque::new(), kbd_on: false, mouse_on: false });

fn wait_write() -> bool {
    for _ in 0..20_000 {
        if unsafe { inb(CMD) } & 2 == 0 {
            return true;
        }
        busy_wait_us(5);
    }
    false
}

fn wait_read() -> bool {
    for _ in 0..20_000 {
        if unsafe { inb(CMD) } & 1 != 0 {
            return true;
        }
        busy_wait_us(5);
    }
    false
}

fn cmd(c: u8) {
    wait_write();
    unsafe { outb(CMD, c) };
}

fn write_data(b: u8) {
    wait_write();
    unsafe { outb(DATA, b) };
}

fn read_data() -> Option<u8> {
    if wait_read() { Some(unsafe { inb(DATA) }) } else { None }
}

fn flush() {
    for _ in 0..64 {
        if unsafe { inb(CMD) } & 1 == 0 {
            break;
        }
        unsafe { inb(DATA) };
    }
}

/// Send a byte to the mouse and wait for ACK (0xFA).
fn mouse_write(b: u8) -> bool {
    cmd(0xD4);
    write_data(b);
    for _ in 0..4 {
        match read_data() {
            Some(0xFA) => return true,
            Some(_) => continue,
            None => return false,
        }
    }
    false
}

/// Reset the mouse (or touchpad): every mode a protocol probe may have set is undone, and
/// reporting is off. The self-test answer (AA, then the device id) can take most of a second.
/// The device id, or None if it didn't finish.
fn reset_mouse() -> Option<u8> {
    if !mouse_write(0xFF) {
        return None;
    }
    for _ in 0..15 {
        match read_data() {
            Some(0xAA) => return Some(read_data().unwrap_or(0xFF)),
            Some(_) => continue,
            None => {}
        }
    }
    None
}

/// Read every pending controller byte into the right queue.
fn pump() {
    let mut q = Q.lock();
    for _ in 0..64 {
        let status = unsafe { inb(CMD) };
        if status & 1 == 0 {
            break;
        }
        let b = unsafe { inb(DATA) };
        if status & 0x20 != 0 {
            if q.mouse_on {
                q.mouse.push_back(b);
            }
        } else if q.kbd_on {
            q.kbd.push_back(b);
        }
    }
}

static CONTROLLER_READY: Mutex<bool> = Mutex::new(false);

/// Reset the controller into polled mode with both ports enabled and scancode translation on.
fn init_controller() -> bool {
    let mut ready = CONTROLLER_READY.lock();
    if *ready {
        return true;
    }
    // A missing controller usually reads as 0xFF.
    if unsafe { inb(CMD) } == 0xFF {
        return false;
    }
    cmd(0xAD);
    cmd(0xA7);
    flush();
    cmd(0x20);
    let mut cfg = read_data().unwrap_or(0x45);
    cfg &= !0b0011_0000; // clear clock-disable bits
    cfg |= 0b0000_0011; // IRQ1/IRQ12 on: input wakes the CPU instantly (data is still polled)
    cfg |= 0x40; // translate to scancode set 1
    cmd(0x60);
    write_data(cfg);
    cmd(0xAE);
    cmd(0xA8);
    flush();
    *ready = true;
    true
}

// ---------------------------------------------------------------- keyboard

static KBD_MANIFEST: Manifest = Manifest {
    id: "ps2-kbd",
    name: "PS/2 keyboard",
    version: "0.1.0",
    kind: Kind::Input,
    description: "Built-in laptop keyboards and PS/2 keyboards (US layout, scancode set 1).",
    essential: true,
};

#[derive(Default)]
pub struct Ps2Keyboard {
    set1: Set1,
}

/// Scancode set 1 to key events, with modifier and Caps Lock state. USB keyboards translate
/// their reports to set 1 and use this too.
#[derive(Default)]
pub struct Set1 {
    e0: bool,
    pub mods: Mods,
}

impl Set1 {
    pub fn feed(&mut self, b: u8, out: &mut Vec<InputEvent>) {
        if b == 0xE0 {
            self.e0 = true;
            return;
        }
        let ext = core::mem::take(&mut self.e0);
        let release = b & 0x80 != 0;
        let code = b & 0x7F;
        match (ext, code) {
            (_, 0x2A) | (_, 0x36) => {
                self.mods.shift = !release;
                crate::input::set_held(self.mods);
                return;
            }
            (_, 0x1D) => {
                self.mods.ctrl = !release;
                crate::input::set_held(self.mods);
                return;
            }
            (_, 0x38) => {
                self.mods.alt = !release;
                crate::input::set_held(self.mods);
                return;
            }
            (true, 0x5B) | (true, 0x5C) => {
                self.mods.sup = !release;
                let key = if release { Key::SuperUp } else { Key::Super };
                out.push(InputEvent::Key(KeyEvent { key, mods: self.mods }));
                return;
            }
            (false, 0x3A) => {
                if !release {
                    self.mods.caps = !self.mods.caps;
                }
                return;
            }
            _ => {}
        }
        if release {
            return;
        }
        let key = if ext { ext_key(code) } else { base_key(code, self.mods) };
        if let Some(key) = key {
            out.push(InputEvent::Key(KeyEvent { key, mods: self.mods }));
        }
    }
}

impl Driver for Ps2Keyboard {
    fn manifest(&self) -> &'static Manifest {
        &KBD_MANIFEST
    }
    fn probe(&mut self) -> bool {
        init_controller()
    }
    fn start(&mut self) -> Result<(), String> {
        Q.lock().kbd_on = true;
        Ok(())
    }
    fn stop(&mut self) {
        let mut q = Q.lock();
        q.kbd_on = false;
        q.kbd.clear();
    }
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        pump();
        let bytes: Vec<u8> = Q.lock().kbd.drain(..).collect();
        for b in bytes {
            self.set1.feed(b, out);
        }
    }
}

fn ext_key(code: u8) -> Option<Key> {
    Some(match code {
        0x48 => Key::Up,
        0x50 => Key::Down,
        0x4B => Key::Left,
        0x4D => Key::Right,
        0x47 => Key::Home,
        0x4F => Key::End,
        0x49 => Key::PageUp,
        0x51 => Key::PageDown,
        0x53 => Key::Delete,
        0x52 => Key::Insert,
        0x5B | 0x5C => Key::Super,
        0x1C => Key::Enter,
        0x35 => Key::Char('/'),
        0x30 => Key::VolumeUp,
        0x2E => Key::VolumeDown,
        0x20 => Key::Mute,
        0x37 => Key::PrintScreen,
        _ => return None,
    })
}

const NORMAL: &[u8; 0x3A] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\n\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
const SHIFTED: &[u8; 0x3A] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\n\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";

fn base_key(code: u8, m: Mods) -> Option<Key> {
    match code {
        0x01 => return Some(Key::Escape),
        0x0E => return Some(Key::Backspace),
        0x0F => return Some(Key::Tab),
        0x1C => return Some(Key::Enter),
        0x3B..=0x44 => return Some(Key::F(code - 0x3A)),
        0x57 => return Some(Key::F(11)),
        0x58 => return Some(Key::F(12)),
        0x47 => return Some(Key::Home),
        0x48 => return Some(Key::Up),
        0x49 => return Some(Key::PageUp),
        0x4B => return Some(Key::Left),
        0x4D => return Some(Key::Right),
        0x4F => return Some(Key::End),
        0x50 => return Some(Key::Down),
        0x51 => return Some(Key::PageDown),
        0x53 => return Some(Key::Delete),
        _ => {}
    }
    if (code as usize) < NORMAL.len() {
        let n = NORMAL[code as usize];
        if n == 0 {
            return None;
        }
        let mut ch = if m.shift { SHIFTED[code as usize] } else { n } as char;
        if m.caps && ch.is_ascii_alphabetic() {
            ch = if m.shift { ch.to_ascii_lowercase() } else { ch.to_ascii_uppercase() };
        }
        return Some(Key::Char(ch));
    }
    Some(Key::Other)
}

// ---------------------------------------------------------------- mouse

static MOUSE_MANIFEST: Manifest = Manifest {
    id: "ps2-mouse",
    name: "PS/2 mouse and touchpad",
    version: "0.2.0",
    kind: Kind::Input,
    description: "PS/2 mice with scroll wheel, and Synaptics / ELAN laptop touchpads with tap to click and two-finger scrolling.",
    essential: false,
};

/// The PS/2 aux port, as touchpad protocols see it.
struct AuxPort;

impl super::touchpad::Port for AuxPort {
    fn cmd(&mut self, b: u8) -> bool {
        mouse_write(b)
    }
    fn read(&mut self) -> Option<u8> {
        read_data()
    }
}

#[derive(Default)]
pub struct Ps2Mouse {
    packet: [u8; 6],
    idx: usize,
    wheel: bool,
    last_byte: u64,
    /// A touchpad in absolute mode (None = plain mouse protocol).
    pad: Option<super::touchpad::Pad>,
    /// Packets in a row that didn't decode (too many: fall back to mouse mode).
    bad_run: u32,
    /// Plain-mouse packets decoded (the first is logged: proof the device reports).
    packets: u64,
}

impl Ps2Mouse {
    /// Plain mouse protocol: IntelliMouse wheel if present, 200 Hz, 8 counts/mm.
    fn mouse_mode(&mut self) {
        mouse_write(0xF6);
        // IntelliMouse magic sequence enables the scroll wheel (4-byte packets).
        for rate in [200u8, 100, 80] {
            mouse_write(0xF3);
            mouse_write(rate);
        }
        mouse_write(0xF2);
        self.wheel = read_data() == Some(3);
        // The detection sequence leaves the rate at 80 Hz; go back to 200 Hz for smooth motion,
        // 8 counts/mm resolution and linear (1:1) scaling.
        mouse_write(0xF3);
        mouse_write(200);
        mouse_write(0xE8);
        mouse_write(3);
        mouse_write(0xE6);
    }
}

impl Driver for Ps2Mouse {
    fn manifest(&self) -> &'static Manifest {
        &MOUSE_MANIFEST
    }
    fn probe(&mut self) -> bool {
        init_controller()
    }
    fn start(&mut self) -> Result<(), String> {
        // start from a known state: the firmware may have left the device reporting, or in a
        // mode of its own
        let t0 = crate::time::uptime_ms();
        let reset = reset_mouse();
        if !mouse_write(0xF5) && !mouse_write(0xF6) {
            return Err("mouse did not respond".into());
        }
        match reset {
            Some(id) => crate::klog!("ps2: mouse reset: device id {id:02x} ({} ms)", crate::time::uptime_ms() - t0),
            None => crate::klog!("ps2: the mouse didn't finish its reset (continuing)"),
        }
        self.pad = None;
        // A laptop touchpad? Switch it to absolute mode for gestures.
        if crate::settings::on("touchpad") && !crate::drivers::vmmouse::ACTIVE.load(core::sync::atomic::Ordering::Relaxed) {
            match super::touchpad::Pad::detect(&mut AuxPort) {
                Ok(p) => {
                    crate::klog!("ps2: {} ({}x{} units, {} per mm)", p.name, p.g.x_max - p.g.x_min, p.g.y_max - p.g.y_min, p.g.res);
                    self.pad = Some(p);
                }
                Err(why) => {
                    crate::klog!("ps2: no Synaptics or ELAN touchpad ({why}), using mouse mode");
                    // a probe that got halfway may have left absolute mode on
                    reset_mouse();
                }
            }
        }
        if self.pad.is_none() {
            self.mouse_mode();
            crate::klog!("ps2: mouse mode, {}", if self.wheel { "IntelliMouse wheel" } else { "3 buttons, no wheel" });
        }
        if !mouse_write(0xF4) {
            crate::klog!("ps2: the mouse didn't accept 'start reporting'");
        }
        self.idx = 0;
        self.bad_run = 0;
        Q.lock().mouse_on = true;
        Ok(())
    }
    fn stop(&mut self) {
        let mut q = Q.lock();
        q.mouse_on = false;
        q.mouse.clear();
    }
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        pump();
        let bytes: Vec<u8> = Q.lock().mouse.drain(..).collect();
        if crate::drivers::vmmouse::ACTIVE.load(core::sync::atomic::Ordering::Relaxed) {
            self.idx = 0;
            return; // the VM absolute pointer is in charge
        }
        let now = crate::time::uptime_ms();
        if self.pad.is_some() {
            self.poll_pad(bytes, now, out);
            return;
        }
        // an I2C touchpad that is reporting may also show up here through the firmware's PS/2
        // emulation: drop that copy of the movement
        if now.saturating_sub(super::i2c_hid::LAST_REPORT_MS.load(core::sync::atomic::Ordering::Relaxed)) < 150 {
            self.idx = 0;
            return;
        }
        let size = if self.wheel { 4 } else { 3 };
        if self.idx != 0 && !bytes.is_empty() && now - self.last_byte > 25 {
            self.idx = 0; // a half packet went stale: a byte was lost, start over
        }
        if !bytes.is_empty() {
            self.last_byte = now;
        }
        for b in bytes {
            if self.idx == 0 && b & 0x08 == 0 {
                continue; // resync: first byte always has bit 3 set
            }
            self.packet[self.idx] = b;
            self.idx += 1;
            if self.idx == size {
                self.idx = 0;
                let p = self.packet;
                if p[0] & 0xC0 != 0 {
                    continue; // overflow
                }
                let dx = p[1] as i32 - (((p[0] as i32) << 4) & 0x100);
                let dy = p[2] as i32 - (((p[0] as i32) << 3) & 0x100);
                let wheel = if self.wheel { (p[3] as i8) as i32 } else { 0 };
                if !(-8..=7).contains(&wheel) {
                    // Wheel bytes are 4-bit values: anything else means we're misaligned.
                    self.idx = 0;
                    continue;
                }
                // IntelliMouse counts wheel-down as positive; events use positive = up
                out.push(InputEvent::Mouse { dx, dy: -dy, wheel: -wheel, buttons: p[0] & 7 });
                self.packets += 1;
                if self.packets == 1 {
                    crate::klog!("ps2: first mouse packet");
                }
            }
        }
    }
    fn details(&self) -> String {
        match &self.pad {
            Some(p) => alloc::format!("{} - {} packets", p.name, p.good),
            None if self.wheel => alloc::format!("IntelliMouse (wheel) - {} packets", self.packets),
            None => alloc::format!("Standard 3-button - {} packets", self.packets),
        }
    }
}

impl Ps2Mouse {
    /// Touchpad packets are 6 bytes; a lost byte shifts the stream, so packets that don't
    /// decode are re-synchronized one byte at a time.
    fn poll_pad(&mut self, bytes: Vec<u8>, now: u64, out: &mut Vec<InputEvent>) {
        if self.idx != 0 && !bytes.is_empty() && now - self.last_byte > 30 {
            self.idx = 0;
        }
        if !bytes.is_empty() {
            self.last_byte = now;
        }
        let Some(pad) = self.pad.as_mut() else { return };
        for b in bytes {
            if self.idx == 0 && !pad.first_byte_ok(b) {
                continue;
            }
            self.packet[self.idx] = b;
            self.idx += 1;
            if self.idx < 6 {
                continue;
            }
            self.idx = 0;
            let pk = self.packet;
            if pad.packet(&pk, now, out) {
                self.bad_run = 0;
                continue;
            }
            self.bad_run += 1;
            // shift by one byte and look for a packet start in the rest
            if let Some(k) = (1..6).find(|&k| pad.first_byte_ok(pk[k])) {
                self.packet[..6 - k].copy_from_slice(&pk[k..]);
                self.idx = 6 - k;
            }
        }
        if self.bad_run > 40 && pad.good == 0 {
            // the pad isn't speaking the protocol we expected: plain mouse mode instead
            crate::klog!("ps2: {} sent no valid packets, switching to mouse mode", pad.name);
            self.pad = None;
            Q.lock().mouse_on = false;
            reset_mouse();
            self.mouse_mode();
            mouse_write(0xF4);
            self.idx = 0;
            Q.lock().mouse_on = true;
        }
    }
}
