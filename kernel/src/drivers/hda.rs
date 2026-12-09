//! Intel High Definition Audio: the sound hardware in nearly every PC since 2006 (Intel, AMD
//! and Nvidia chipsets, with Realtek, Conexant, Cirrus, IDT... codecs).
//!
//! Written from the Intel HD Audio specification 1.0a. The controller talks to the codecs through
//! the CORB/RIRB command rings (or the immediate command registers), and moves audio with one
//! output stream and one input stream, each a cyclic DMA buffer described by a buffer
//! descriptor list. In the codec, the driver finds the audio function group, reads every pin's
//! configuration default (headphone jack, speakers, line out, microphones), routes each through
//! mixers and selectors to a DAC (or from an ADC), unmutes the path, and follows headphones being
//! plugged in with pin sense. Volume is applied in the mixer (crate::audio), so it behaves the
//! same on every codec.
//!
//! Everything is polled: whenever the hardware's position has moved, the driver asks the mixer
//! for more audio, keeping about 120 ms queued. Laptops whose speaker amplifier needs a
//! vendor-specific GPIO or coefficient poke may only play through headphones for now.

use super::pci::Device;
use super::{Driver, Kind, Manifest};
use crate::input::InputEvent;
use crate::time::{busy_wait_us, uptime_ms};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

static MANIFEST: Manifest = Manifest {
    id: "hda",
    name: "Sound (Intel HD Audio)",
    version: "0.1.0",
    kind: Kind::Audio,
    description: "Speakers, headphones and microphones on Intel HD Audio controllers (almost every PC since 2006).",
    essential: false,
};

// controller registers
const GCAP: usize = 0x00;
const GCTL: usize = 0x08;
const STATESTS: usize = 0x0E;
const INTCTL: usize = 0x20;
const CORBLBASE: usize = 0x40;
const CORBUBASE: usize = 0x44;
const CORBWP: usize = 0x48;
const CORBRP: usize = 0x4A;
const CORBCTL: usize = 0x4C;
const CORBSIZE: usize = 0x4E;
const RIRBLBASE: usize = 0x50;
const RIRBUBASE: usize = 0x54;
const RIRBWP: usize = 0x58;
const RINTCNT: usize = 0x5A;
const RIRBCTL: usize = 0x5C;
const RIRBSTS: usize = 0x5D;
const RIRBSIZE: usize = 0x5E;
const ICOI: usize = 0x60;
const ICII: usize = 0x64;
const ICIS: usize = 0x68;
// stream descriptor registers (relative to the descriptor)
const SD_CTL: usize = 0x00;
const SD_LPIB: usize = 0x04;
const SD_CBL: usize = 0x08;
const SD_LVI: usize = 0x0C;
const SD_FMT: usize = 0x12;
const SD_BDPL: usize = 0x18;
const SD_BDPU: usize = 0x1C;

// codec parameters (GET_PARAMETER)
const P_VENDOR: u32 = 0x00;
const P_NODES: u32 = 0x04;
const P_FG_TYPE: u32 = 0x05;
const P_WIDGET_CAP: u32 = 0x09;
const P_PIN_CAP: u32 = 0x0C;
const P_CONN_LEN: u32 = 0x0E;
// verbs
const V_GET_PARAM: u32 = 0xF00;
const V_SET_SELECT: u32 = 0x701;
const V_GET_CONN: u32 = 0xF02;
const V_SET_POWER: u32 = 0x705;
const V_SET_STREAM: u32 = 0x706;
const V_SET_PIN: u32 = 0x707;
const V_PIN_SENSE: u32 = 0xF09;
const V_EXEC_SENSE: u32 = 0x709;
const V_SET_EAPD: u32 = 0x70C;
const V_GET_CONFIG: u32 = 0xF1C;
const V_RESET: u32 = 0x7FF;
const V4_SET_FORMAT: u32 = 0x2;
const V4_SET_AMP: u32 = 0x3;

// widget types
const W_OUT: u32 = 0;
const W_IN: u32 = 1;
const W_MIXER: u32 = 2;
const W_SELECTOR: u32 = 3;
const W_PIN: u32 = 4;
/// Widget capability: digital (S/PDIF, HDMI) rather than analog.
const DIGITAL: u32 = 1 << 9;

/// 48 kHz, 16 bits, 2 channels.
const FORMAT: u16 = 0x0011;
const BUF: usize = 65536;
const BDL_ENTRIES: usize = 8;
/// How much audio to keep queued ahead of the hardware (bytes): 120 ms.
const LEAD: usize = 48_000 * 4 * 120 / 1000;
const OUT_TAG: u32 = 1;
const IN_TAG: u32 = 2;

#[derive(Clone, Default)]
struct Widget {
    nid: u8,
    typ: u32,
    caps: u32,
    pin_caps: u32,
    config: u32,
    conns: Vec<u8>,
}

impl Widget {
    fn device(&self) -> u32 {
        (self.config >> 20) & 0xF
    }
    fn connectivity(&self) -> u32 {
        self.config >> 30
    }
}

/// One output (or input) route: pin, then the nodes towards the converter with the connection
/// index chosen at each.
#[derive(Clone)]
struct Route {
    pin: u8,
    /// pin, ..., converter
    nodes: Vec<(u8, usize)>,
    kind: &'static str,
    /// a jack whose presence can be sensed
    jack: bool,
}

struct Stream {
    sd: usize,
    buf: usize,
    pos: usize,
    running: bool,
}

struct Hda {
    base: usize,
    corb: usize,
    rirb: usize,
    corb_n: usize,
    rirb_n: usize,
    corb_wp: usize,
    rirb_rp: usize,
    immediate: bool,
    cad: u32,
    afg: u8,
    widgets: Vec<Widget>,
    outputs: Vec<Route>,
    input: Option<Route>,
    out: Stream,
    inp: Option<Stream>,
    hp_in: bool,
    last_sense: u64,
    vendor: u32,
}

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

impl Hda {
    fn r8(&self, o: usize) -> u8 {
        unsafe { ((self.base + o) as *const u8).read_volatile() }
    }
    fn r16(&self, o: usize) -> u16 {
        unsafe { ((self.base + o) as *const u16).read_volatile() }
    }
    fn r32(&self, o: usize) -> u32 {
        unsafe { ((self.base + o) as *const u32).read_volatile() }
    }
    fn w8(&self, o: usize, v: u8) {
        unsafe { ((self.base + o) as *mut u8).write_volatile(v) }
    }
    fn w16(&self, o: usize, v: u16) {
        unsafe { ((self.base + o) as *mut u16).write_volatile(v) }
    }
    fn w32(&self, o: usize, v: u32) {
        unsafe { ((self.base + o) as *mut u32).write_volatile(v) }
    }

    // ------------------------------------------------------------ controller
    fn reset(&mut self) -> Result<(), String> {
        self.w32(GCTL, self.r32(GCTL) & !1);
        for _ in 0..1000 {
            if self.r32(GCTL) & 1 == 0 {
                break;
            }
            busy_wait_us(10);
        }
        busy_wait_us(100);
        self.w32(GCTL, self.r32(GCTL) | 1);
        let mut up = false;
        for _ in 0..1000 {
            if self.r32(GCTL) & 1 != 0 {
                up = true;
                break;
            }
            busy_wait_us(10);
        }
        if !up {
            return Err("controller didn't leave reset".into());
        }
        // codecs announce themselves within 521 us of the reset ending
        busy_wait_us(1000);
        self.w32(INTCTL, 0);
        Ok(())
    }

    fn rings(&mut self) -> Result<(), String> {
        // CORB
        self.w8(CORBCTL, 0);
        busy_wait_us(100);
        let (code, n) = match self.r8(CORBSIZE) >> 4 {
            c if c & 4 != 0 => (2, 256),
            c if c & 2 != 0 => (1, 16),
            _ => (0, 2),
        };
        self.corb_n = n;
        self.w8(CORBSIZE, code);
        self.w32(CORBLBASE, self.corb as u32);
        self.w32(CORBUBASE, (self.corb as u64 >> 32) as u32);
        self.w16(CORBRP, 0x8000);
        for _ in 0..100 {
            if self.r16(CORBRP) & 0x8000 != 0 {
                break;
            }
            busy_wait_us(10);
        }
        self.w16(CORBRP, 0);
        for _ in 0..100 {
            if self.r16(CORBRP) & 0x8000 == 0 {
                break;
            }
            busy_wait_us(10);
        }
        self.w16(CORBWP, 0);
        self.corb_wp = 0;
        self.w8(CORBCTL, 2);
        // RIRB
        self.w8(RIRBCTL, 0);
        busy_wait_us(100);
        let (code, n) = match self.r8(RIRBSIZE) >> 4 {
            c if c & 4 != 0 => (2, 256),
            c if c & 2 != 0 => (1, 16),
            _ => (0, 2),
        };
        self.rirb_n = n;
        self.w8(RIRBSIZE, code);
        self.w32(RIRBLBASE, self.rirb as u32);
        self.w32(RIRBUBASE, (self.rirb as u64 >> 32) as u32);
        self.w16(RIRBWP, 0x8000);
        self.w16(RINTCNT, 1);
        self.rirb_rp = 0;
        // DMA on, and the response flag too: some controllers (QEMU's among them) hold back the
        // next command until that flag is acknowledged. Global interrupts stay off.
        self.w8(RIRBCTL, 3);
        busy_wait_us(100);
        Ok(())
    }

    /// Send one codec command and return the response.
    fn cmd(&mut self, word: u32) -> Option<u32> {
        if self.immediate {
            return self.cmd_immediate(word);
        }
        self.corb_wp = (self.corb_wp + 1) % self.corb_n;
        unsafe { ((self.corb + self.corb_wp * 4) as *mut u32).write_volatile(word) };
        fence(Ordering::SeqCst);
        self.w16(CORBWP, self.corb_wp as u16);
        for _ in 0..2000 {
            let wp = (self.r16(RIRBWP) & 0xFF) as usize % self.rirb_n;
            while self.rirb_rp != wp {
                self.rirb_rp = (self.rirb_rp + 1) % self.rirb_n;
                let e = self.rirb + self.rirb_rp * 8;
                let (resp, ext) = unsafe { ((e as *const u32).read_volatile(), ((e + 4) as *const u32).read_volatile()) };
                self.w8(RIRBSTS, 0x05);
                if ext & 0x10 == 0 {
                    return Some(resp);
                }
            }
            busy_wait_us(5);
        }
        None
    }

    fn cmd_immediate(&mut self, word: u32) -> Option<u32> {
        for _ in 0..1000 {
            if self.r16(ICIS) & 1 == 0 {
                break;
            }
            busy_wait_us(5);
        }
        self.w16(ICIS, self.r16(ICIS) | 2);
        self.w32(ICOI, word);
        self.w16(ICIS, self.r16(ICIS) | 1);
        for _ in 0..2000 {
            let s = self.r16(ICIS);
            if s & 1 == 0 && s & 2 != 0 {
                return Some(self.r32(ICII));
            }
            busy_wait_us(5);
        }
        None
    }

    fn verb(&mut self, nid: u8, verb: u32, payload: u32) -> u32 {
        self.cmd(self.cad << 28 | (nid as u32) << 20 | verb << 8 | (payload & 0xFF)).unwrap_or(0)
    }
    fn verb4(&mut self, nid: u8, verb: u32, payload: u32) -> u32 {
        self.cmd(self.cad << 28 | (nid as u32) << 20 | verb << 16 | (payload & 0xFFFF)).unwrap_or(0)
    }
    fn param(&mut self, nid: u8, p: u32) -> u32 {
        self.verb(nid, V_GET_PARAM, p)
    }

    // ------------------------------------------------------------ codec
    /// Read the audio function group's widgets.
    fn scan_codec(&mut self) -> Result<(), String> {
        self.vendor = self.param(0, P_VENDOR);
        let nodes = self.param(0, P_NODES);
        let (start, count) = ((nodes >> 16) & 0xFF, nodes & 0xFF);
        for nid in start..start + count {
            if self.param(nid as u8, P_FG_TYPE) & 0xFF == 1 {
                self.afg = nid as u8;
                break;
            }
        }
        if self.afg == 0 {
            return Err("no audio function group".into());
        }
        let afg = self.afg;
        self.verb(afg, V_RESET, 0);
        busy_wait_us(20_000);
        self.verb(afg, V_SET_POWER, 0);
        busy_wait_us(10_000);
        let nodes = self.param(afg, P_NODES);
        let (start, count) = ((nodes >> 16) & 0xFF, nodes & 0xFF);
        for nid in start..(start + count).min(256) {
            let nid = nid as u8;
            let caps = self.param(nid, P_WIDGET_CAP);
            let typ = (caps >> 20) & 0xF;
            let mut w = Widget { nid, typ, caps, ..Widget::default() };
            if typ == W_PIN {
                w.pin_caps = self.param(nid, P_PIN_CAP);
                w.config = self.verb(nid, V_GET_CONFIG, 0);
            }
            if caps & (1 << 8) != 0 {
                let len_info = self.param(nid, P_CONN_LEN);
                let long = len_info & 0x80 != 0;
                let len = (len_info & 0x7F) as usize;
                let per = if long { 2 } else { 4 };
                let mut i = 0;
                while i < len {
                    let r = self.verb(nid, V_GET_CONN, i as u32);
                    for k in 0..per {
                        if i + k >= len {
                            break;
                        }
                        let e = if long { (r >> (16 * k)) & 0xFFFF } else { (r >> (8 * k)) & 0xFF };
                        let range = if long { e & 0x8000 != 0 } else { e & 0x80 != 0 };
                        let v = (if long { e & 0x7FFF } else { e & 0x7F }) as u8;
                        if range {
                            // a range "previous..v": fill in the members
                            if let Some(&prev) = w.conns.last() {
                                for x in prev.saturating_add(1)..=v {
                                    w.conns.push(x);
                                }
                                continue;
                            }
                        }
                        w.conns.push(v);
                    }
                    i += per;
                }
            }
            self.widgets.push(w);
        }
        Ok(())
    }

    fn widget(&self, nid: u8) -> Option<&Widget> {
        self.widgets.iter().find(|w| w.nid == nid)
    }

    /// Path from `pin` back to a converter of type `want` (DAC or ADC), depth-first.
    fn find_path(&self, from: u8, want: u32, depth: usize, seen: &mut Vec<u8>) -> Option<Vec<(u8, usize)>> {
        if depth > 6 || seen.contains(&from) {
            return None;
        }
        seen.push(from);
        let w = self.widget(from)?.clone();
        for (i, &c) in w.conns.iter().enumerate() {
            let Some(cw) = self.widget(c) else { continue };
            if cw.typ == want {
                return Some(vec![(from, i), (c, 0)]);
            }
            if matches!(cw.typ, W_MIXER | W_SELECTOR) {
                if let Some(mut rest) = self.find_path(c, want, depth + 1, seen) {
                    rest.insert(0, (from, i));
                    return Some(rest);
                }
            }
        }
        None
    }

    /// Input: from an ADC forward through its connections to the microphone pin.
    fn find_input(&self, adc: u8, pin: u8, depth: usize, seen: &mut Vec<u8>) -> Option<Vec<(u8, usize)>> {
        if depth > 6 || seen.contains(&adc) {
            return None;
        }
        seen.push(adc);
        let w = self.widget(adc)?.clone();
        for (i, &c) in w.conns.iter().enumerate() {
            if c == pin {
                return Some(vec![(adc, i), (pin, 0)]);
            }
            if let Some(cw) = self.widget(c) {
                if matches!(cw.typ, W_MIXER | W_SELECTOR) {
                    if let Some(mut rest) = self.find_input(c, pin, depth + 1, seen) {
                        rest.insert(0, (adc, i));
                        return Some(rest);
                    }
                }
            }
        }
        None
    }

    fn plan_routes(&mut self) {
        let mut pins: Vec<Widget> = self
            .widgets
            .iter()
            .filter(|w| w.typ == W_PIN && w.connectivity() != 1 && w.pin_caps & (1 << 4) != 0 && w.caps & DIGITAL == 0)
            .filter(|w| matches!(w.device(), 0 | 1 | 2))
            .cloned()
            .collect();
        // headphones first, then speakers, then line out
        pins.sort_by_key(|w| match w.device() {
            2 => 0,
            1 => 1,
            _ => 2,
        });
        for p in pins {
            if let Some(nodes) = self.find_path(p.nid, W_OUT, 0, &mut Vec::new()) {
                let kind = match p.device() {
                    2 => "Headphones",
                    1 => "Speakers",
                    _ => if p.connectivity() == 2 { "Speakers" } else { "Line out" },
                };
                let jack = p.connectivity() != 2 && p.pin_caps & (1 << 2) != 0 && p.config & (1 << 8) == 0;
                self.outputs.push(Route { pin: p.nid, nodes, kind, jack });
            }
        }
        // microphone: a plugged-in headset mic before the built-in one
        let mut mics: Vec<Widget> =
            self.widgets.iter().filter(|w| w.typ == W_PIN && w.connectivity() != 1 && w.pin_caps & (1 << 5) != 0 && matches!(w.device(), 0xA | 8)).cloned().collect();
        mics.sort_by_key(|w| (w.device() != 0xA, w.connectivity() == 2));
        let adcs: Vec<u8> = self.widgets.iter().filter(|w| w.typ == W_IN && w.caps & DIGITAL == 0).map(|w| w.nid).collect();
        'outer: for m in mics {
            for &a in &adcs {
                if let Some(nodes) = self.find_input(a, m.nid, 0, &mut Vec::new()) {
                    let kind = match (m.device(), m.connectivity()) {
                        (8, _) => "Line in",
                        (_, 2) => "Built-in microphone",
                        _ => "Microphone jack",
                    };
                    self.input = Some(Route { pin: m.nid, nodes, kind, jack: false });
                    break 'outer;
                }
            }
        }
    }

    /// Unmute an amplifier at its 0 dB step (or the top if 0 dB isn't reachable).
    fn amp_on(&mut self, nid: u8, output: bool, index: usize) {
        let caps_param = if output { 0x12 } else { 0x0D };
        let mut caps = self.param(nid, caps_param);
        if caps == 0 {
            caps = self.param(self.afg, caps_param);
        }
        let gain = caps & 0x7F; // the offset step is 0 dB
        let dir = if output { 1 << 15 } else { 1 << 14 };
        self.verb4(nid, V4_SET_AMP, dir | 3 << 12 | (index as u32 & 0xF) << 8 | gain);
    }

    fn setup_output(&mut self, r: &Route) {
        for (k, &(nid, sel)) in r.nodes.iter().enumerate() {
            let Some(w) = self.widget(nid).cloned() else { continue };
            self.verb(nid, V_SET_POWER, 0);
            if w.conns.len() > 1 && w.typ != W_MIXER {
                self.verb(nid, V_SET_SELECT, sel as u32);
            }
            if w.caps & (1 << 1) != 0 && k + 1 < r.nodes.len() {
                // input amp on the connection we use (mixers mute the others by default)
                self.amp_on(nid, false, sel);
            }
            if w.caps & (1 << 2) != 0 {
                self.amp_on(nid, true, 0);
            }
            if w.typ == W_OUT {
                self.verb4(nid, V4_SET_FORMAT, FORMAT as u32);
                self.verb(nid, V_SET_STREAM, OUT_TAG << 4);
            }
        }
        let Some(pin) = self.widget(r.pin).cloned() else { return };
        if pin.pin_caps & (1 << 16) != 0 {
            self.verb(r.pin, V_SET_EAPD, 2);
        }
        let hp = if pin.pin_caps & (1 << 3) != 0 && r.kind == "Headphones" { 0x80 } else { 0 };
        self.verb(r.pin, V_SET_PIN, 0x40 | hp);
    }

    fn setup_input(&mut self, r: &Route) {
        for (k, &(nid, sel)) in r.nodes.iter().enumerate() {
            let Some(w) = self.widget(nid).cloned() else { continue };
            self.verb(nid, V_SET_POWER, 0);
            if w.conns.len() > 1 && w.typ != W_MIXER && k + 1 < r.nodes.len() {
                self.verb(nid, V_SET_SELECT, sel as u32);
            }
            if w.caps & (1 << 1) != 0 && k + 1 < r.nodes.len() {
                self.amp_on(nid, false, sel);
            }
            if w.caps & (1 << 2) != 0 && w.typ != W_IN {
                self.amp_on(nid, true, 0);
            }
            if w.typ == W_IN {
                self.verb4(nid, V4_SET_FORMAT, FORMAT as u32);
                self.verb(nid, V_SET_STREAM, IN_TAG << 4);
            }
        }
        // pin: input on, with mic bias (VREF 80% if the pin can, else 50%)
        let caps = self.widget(r.pin).map(|w| w.pin_caps).unwrap_or(0);
        let vref = (caps >> 8) & 0xFF;
        let bias = if vref & (1 << 4) != 0 { 4 } else if vref & (1 << 1) != 0 { 1 } else { 0 };
        self.verb(r.pin, V_SET_PIN, 0x20 | bias);
        if self.widget(r.pin).is_some_and(|w| w.caps & (1 << 1) != 0) {
            self.amp_on(r.pin, false, 0);
        }
    }

    /// Headphones present? (pin sense on the first headphone jack)
    fn headphones_in(&mut self) -> bool {
        let Some(r) = self.outputs.iter().find(|r| r.kind == "Headphones" && r.jack).cloned() else { return false };
        self.verb(r.pin, V_EXEC_SENSE, 0);
        self.verb(r.pin, V_PIN_SENSE, 0) & (1 << 31) != 0
    }

    /// Speakers on unless headphones are plugged in; line outs always on.
    fn apply_jacks(&mut self) {
        let hp = self.headphones_in();
        let has_hp = self.outputs.iter().any(|r| r.kind == "Headphones");
        let outs = self.outputs.clone();
        for r in &outs {
            let on = match r.kind {
                "Speakers" => !hp || !has_hp,
                "Headphones" => hp || !outs.iter().any(|o| o.kind == "Speakers"),
                _ => true,
            };
            let caps = self.widget(r.pin).map(|w| w.pin_caps).unwrap_or(0);
            let hpbit = if caps & (1 << 3) != 0 && r.kind == "Headphones" { 0x80 } else { 0 };
            self.verb(r.pin, V_SET_PIN, if on { 0x40 | hpbit } else { 0 });
        }
        let name = if hp && has_hp {
            "Headphones"
        } else {
            outs.iter().find(|r| r.kind != "Headphones").or(outs.first()).map(|r| r.kind).unwrap_or("Speakers")
        };
        if hp != self.hp_in {
            crate::klog!("hda: {}", if hp { "headphones plugged in" } else { "headphones unplugged" });
        }
        self.hp_in = hp;
        crate::audio::set_output(name);
    }

    // ------------------------------------------------------------ streams
    fn stream_new(&self, index: usize) -> Result<Stream, String> {
        let sd = 0x80 + 0x20 * index;
        let buf = dma(BUF, 128)?;
        let bdl = dma(BDL_ENTRIES * 16, 128)?;
        unsafe { core::ptr::write_bytes(buf as *mut u8, 0, BUF) };
        let chunk = BUF / BDL_ENTRIES;
        for i in 0..BDL_ENTRIES {
            let e = bdl + i * 16;
            unsafe {
                ((e) as *mut u64).write_volatile((buf + i * chunk) as u64);
                ((e + 8) as *mut u32).write_volatile(chunk as u32);
                ((e + 12) as *mut u32).write_volatile(0);
            }
        }
        // reset the stream
        self.w8(sd + SD_CTL, 1);
        for _ in 0..1000 {
            if self.r8(sd + SD_CTL) & 1 != 0 {
                break;
            }
            busy_wait_us(10);
        }
        self.w8(sd + SD_CTL, 0);
        for _ in 0..1000 {
            if self.r8(sd + SD_CTL) & 1 == 0 {
                break;
            }
            busy_wait_us(10);
        }
        self.w32(sd + SD_BDPL, bdl as u32);
        self.w32(sd + SD_BDPU, (bdl as u64 >> 32) as u32);
        self.w32(sd + SD_CBL, BUF as u32);
        self.w16(sd + SD_LVI, (BDL_ENTRIES - 1) as u16);
        self.w16(sd + SD_FMT, FORMAT);
        Ok(Stream { sd, buf, pos: 0, running: false })
    }

    fn stream_run(&self, s: &mut Stream, tag: u32) {
        // stream number in bits 23:20 (byte 2), then RUN
        self.w8(s.sd + SD_CTL + 2, (tag << 4) as u8);
        fence(Ordering::SeqCst);
        self.w8(s.sd + SD_CTL, 0x02);
        s.running = true;
    }

    fn stream_stop(&self, s: &mut Stream) {
        self.w8(s.sd + SD_CTL, 0);
        s.running = false;
    }

    /// Keep the output buffer LEAD bytes ahead of the hardware.
    fn pump_out(&mut self) {
        let lpib = self.r32(self.out.sd + SD_LPIB) as usize % BUF;
        let queued = (self.out.pos + BUF - lpib) % BUF;
        if queued > LEAD + 4096 {
            // we fell behind (the hardware passed us): start again just ahead of it
            self.out.pos = (lpib + 1920) & !3;
        }
        let queued = (self.out.pos + BUF - lpib) % BUF;
        if queued >= LEAD {
            return;
        }
        let bytes = (LEAD - queued) & !3;
        let mut samples = vec![0i16; bytes / 2];
        crate::audio::mix(&mut samples);
        let src = samples.as_ptr() as *const u8;
        let first = bytes.min(BUF - self.out.pos);
        unsafe {
            core::ptr::copy_nonoverlapping(src, (self.out.buf + self.out.pos) as *mut u8, first);
            if first < bytes {
                core::ptr::copy_nonoverlapping(src.add(first), self.out.buf as *mut u8, bytes - first);
            }
        }
        fence(Ordering::SeqCst);
        self.out.pos = (self.out.pos + bytes) % BUF;
    }

    /// Hand recorded audio to the mixer.
    fn pump_in(&mut self) {
        let Some(s) = self.inp.as_mut() else { return };
        let sd = s.sd;
        let lpib = unsafe { ((self.base + sd + SD_LPIB) as *const u32).read_volatile() } as usize % BUF;
        let avail = (lpib + BUF - s.pos) % BUF & !3;
        if avail < 1920 {
            return;
        }
        let mut data = vec![0i16; avail / 2];
        let dst = data.as_mut_ptr() as *mut u8;
        let first = avail.min(BUF - s.pos);
        unsafe {
            core::ptr::copy_nonoverlapping((s.buf + s.pos) as *const u8, dst, first);
            if first < avail {
                core::ptr::copy_nonoverlapping(s.buf as *const u8, dst.add(first), avail - first);
            }
        }
        s.pos = (s.pos + avail) % BUF;
        crate::audio::push_capture(&data);
    }
}

fn codec_name(v: u32) -> String {
    let dev = v & 0xFFFF;
    match v >> 16 {
        0x10EC => format!("Realtek ALC{dev:X}"),
        0x14F1 => format!("Conexant CX{dev:04X}"),
        0x1013 => format!("Cirrus Logic CS{dev:04X}"),
        0x111D | 0x8384 => format!("IDT 92HD {dev:04X}"),
        0x11D4 => format!("Analog Devices AD{dev:04X}"),
        0x1106 => format!("VIA VT{dev:04X}"),
        0x1AF4 => String::from("QEMU HD Audio"),
        0x8086 => String::from("Intel HDMI audio"),
        0x1002 => String::from("AMD HDMI audio"),
        0x10DE => String::from("Nvidia HDMI audio"),
        v => format!("HD Audio codec {v:04X}:{dev:04X}"),
    }
}

/// Chipset-specific setup in PCI configuration space: make DMA snoop the CPU caches.
fn pci_quirks(d: &Device) {
    match d.vendor {
        0x8086 => {
            // traffic class 0 (TCSEL) and snooping on (clear NOSNOOP in DEVC)
            let v = d.read(0x44);
            d.write(0x44, v & !0x7);
            let v = d.read(0x78);
            d.write(0x78, v & !(1 << 11));
        }
        0x1002 | 0x1022 => {
            // ATI/AMD: snoop enable in MISC_CNTR2
            let v = d.read(0x40);
            let b = ((v >> 16) & 0xFF) as u8;
            let nb = (b & !0x07) | 0x02;
            d.write(0x40, (v & !0x00FF_0000) | (nb as u32) << 16);
        }
        _ => {}
    }
}

#[derive(Default)]
pub struct HdAudio {
    dev: Option<Hda>,
    summary: String,
}

impl HdAudio {
    fn open(d: &Device) -> Result<Hda, String> {
        let base = d.bar(0).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        pci_quirks(d);
        let mut h = Hda {
            base,
            corb: dma(1024, 128)?,
            rirb: dma(2048, 128)?,
            corb_n: 256,
            rirb_n: 256,
            corb_wp: 0,
            rirb_rp: 0,
            immediate: false,
            cad: 0,
            afg: 0,
            widgets: Vec::new(),
            outputs: Vec::new(),
            input: None,
            out: Stream { sd: 0, buf: 0, pos: 0, running: false },
            inp: None,
            hp_in: false,
            last_sense: 0,
            vendor: 0,
        };
        h.reset()?;
        let present = h.r16(STATESTS);
        if present & 0x7FFF == 0 {
            return Err("no codec answered".into());
        }
        h.rings()?;
        let gcap = h.r16(GCAP);
        let (iss, oss) = (((gcap >> 8) & 0xF) as usize, ((gcap >> 12) & 0xF) as usize);
        if oss == 0 {
            return Err("no output streams".into());
        }
        // the first codec with an analog output (HDMI codecs only have digital pins)
        let mut chosen = None;
        for cad in 0..15u32 {
            if present & (1 << cad) == 0 {
                continue;
            }
            h.cad = cad;
            if h.cmd(cad << 28 | V_GET_PARAM << 8).is_none() && !h.immediate {
                crate::klog!("hda: command ring silent; using immediate commands");
                h.immediate = true;
            }
            h.widgets.clear();
            h.outputs.clear();
            h.input = None;
            h.afg = 0;
            let key = alloc::format!("pci:{}", d.location());
            if let Err(e) = h.scan_codec() {
                crate::klog!("hda: codec {cad}: {e} (vendor {:08x})", h.vendor);
                crate::devinfo::note(&key, &alloc::format!("Codec {cad}"), alloc::format!("{} (ID {:08X}): {e}", codec_name(h.vendor), h.vendor));
                continue;
            }
            h.plan_routes();
            crate::klog!("hda: codec {cad}: {} ({:08x}), {} widgets, outputs {:?}, input {:?}", codec_name(h.vendor), h.vendor, h.widgets.len(), h.outputs.iter().map(|r| r.kind).collect::<Vec<_>>(), h.input.as_ref().map(|r| r.kind));
            let outs: Vec<&str> = h.outputs.iter().map(|r| r.kind).collect();
            let what = if outs.is_empty() { String::from("no analog outputs (HDMI / DisplayPort audio)") } else { alloc::format!("outputs: {}{}", outs.join(", "), h.input.as_ref().map(|r| alloc::format!("; input: {}", r.kind)).unwrap_or_default()) };
            crate::devinfo::note(&key, &alloc::format!("Codec {cad}"), alloc::format!("{} (ID {:08X}, {} widgets), {what}", codec_name(h.vendor), h.vendor, h.widgets.len()));
            if !h.outputs.is_empty() {
                chosen = Some(cad);
                break;
            }
        }
        if chosen.is_none() {
            return Err("no analog outputs (HDMI audio only)".into());
        }
        for r in h.outputs.clone() {
            h.setup_output(&r);
        }
        if let Some(r) = h.input.clone() {
            h.setup_input(&r);
        }
        h.out = h.stream_new(iss)?;
        if iss > 0 && h.input.is_some() {
            h.inp = Some(h.stream_new(0)?);
        }
        h.apply_jacks();
        let mut out = core::mem::replace(&mut h.out, Stream { sd: 0, buf: 0, pos: 0, running: false });
        h.stream_run(&mut out, OUT_TAG);
        h.out = out;
        if let Some(mut s) = h.inp.take() {
            h.stream_run(&mut s, IN_TAG);
            h.inp = Some(s);
        }
        Ok(h)
    }
}

impl Driver for HdAudio {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        !super::pci::find(|d| d.class == 0x04 && d.subclass == 0x03).is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.class == 0x04 && d.subclass == 0x03
    }
    fn start(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        for d in super::pci::find(|d| d.class == 0x04 && d.subclass == 0x03) {
            match Self::open(&d) {
                Ok(mut h) => {
                    let name = codec_name(h.vendor);
                    crate::klog!("hda: {name} at {} ready", d.location());
                    crate::audio::set_device(Some(crate::audio::Device { name: name.clone(), output: "Speakers", has_input: h.inp.is_some() }));
                    h.apply_jacks();
                    self.summary = name;
                    self.dev = Some(h);
                    return Ok(());
                }
                Err(e) => {
                    crate::klog!("hda: controller at {}: {e}", d.location());
                    errors.push(e);
                }
            }
        }
        Err(errors.join("; "))
    }
    fn stop(&mut self) {
        if let Some(mut h) = self.dev.take() {
            let mut out = core::mem::replace(&mut h.out, Stream { sd: 0, buf: 0, pos: 0, running: false });
            h.stream_stop(&mut out);
            if let Some(mut s) = h.inp.take() {
                h.stream_stop(&mut s);
            }
        }
        crate::audio::set_device(None);
    }
    fn poll(&mut self, _out: &mut Vec<InputEvent>) {
        let Some(h) = self.dev.as_mut() else { return };
        h.pump_out();
        h.pump_in();
        let now = uptime_ms();
        if now - h.last_sense >= 500 {
            h.last_sense = now;
            if h.outputs.iter().any(|r| r.jack) {
                let before = h.hp_in;
                h.apply_jacks();
                if before != h.hp_in {
                    crate::audio::sounds::play(if h.hp_in { crate::audio::sounds::Sys::PlugIn } else { crate::audio::sounds::Sys::PlugOut });
                }
            }
        }
    }
    fn details(&self) -> String {
        match &self.dev {
            Some(h) => format!("{} - {}{}", self.summary, if h.hp_in { "Headphones" } else { h.outputs.iter().find(|r| r.kind != "Headphones").map(|r| r.kind).unwrap_or("Speakers") }, if h.inp.is_some() { ", microphone" } else { "" }),
            None => String::from("No sound card running"),
        }
    }
}
