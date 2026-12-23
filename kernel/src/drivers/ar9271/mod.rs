//! Qualcomm Atheros AR9271, the 2.4 GHz 802.11n chip with one antenna in the TP-Link TL-WN722N v1,
//! ALFA AWUS036NHA, Netgear WNA1100 and other "150 Mbps" sticks of their time.
//!
//! Written for GH.OS.T following OpenBSD's athn(4) driver, which served as the reference for the
//! firmware's messages, register setup, calibration and transmit power. It is used under its
//! licence:
//!
//!   Copyright (c) 2009-2011 Damien Bergamini <damien.bergamini@free.fr>
//!   Copyright (c) 2008-2010 Atheros Communications Inc.
//!   Copyright (c) 2018 Stefan Sperling <stsp@openbsd.org>
//!
//!   Permission to use, copy, modify, and/or distribute this software for any purpose with or
//!   without fee is hereby granted, provided that the above copyright notice and this permission
//!   notice appear in all copies.
//!
//!   THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH REGARD TO THIS
//!   SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL
//!   THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY
//!   DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF
//!   CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE
//!   OR PERFORMANCE OF THIS SOFTWARE.
//!
//! The chip runs the open-source ath9k_htc firmware (built in). It moves the frames, retries them
//! and picks their rates; the driver sets the radio up (hw.rs) with register reads and writes that
//! travel as messages to the firmware ("WMI" commands, inside "HTC" frames that name the service
//! they are for). Frames go out at legacy rates in 20 MHz channels, like in GH.OS.T's other
//! drivers; scanning, joining and encryption are the Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

mod hw;
mod tables;

use super::rtl8188e::{chan_to_freq, freq_to_chan};
use super::xhci::UsbLink;
use crate::time::{busy_wait_us, uptime_ms};
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, Ordering};
use tables::*;

/// Firmware built into the driver (fetched by tools/firmware; open source, its licence travels
/// with it).
static FIRMWARE: &[u8] = include_bytes!("../../../firmware/htc_9271-1.4.0.fw");

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "ar9271";

// USB requests and endpoints
const REQ_FW_DOWNLOAD: u8 = 0x30;
const REQ_FW_START: u8 = 0x31;
const EP_DATA_OUT: u8 = 1;
const EP_DATA_IN: u8 = 2;
const EP_COMMAND_IN: u8 = 3;
const EP_COMMAND_OUT: u8 = 4;

// messages of the firmware's transport ("HTC endpoint" 0)
const MSG_READY: u16 = 1;
const MSG_CONNECT: u16 = 2;
const MSG_CONNECTED: u16 = 3;
const MSG_SETUP_COMPLETE: u16 = 4;
const MSG_CONFIG_PIPE: u16 = 5;
const MSG_PIPE_CONFIGURED: u16 = 6;
const HTC_TRAILER: u8 = 0x02;

// its services
const SVC_CONTROL: u16 = 0x100;
const SVC_BEACON: u16 = 0x101;
const SVC_AFTER_BEACON: u16 = 0x102;
const SVC_POWER_SAVE: u16 = 0x103;
const SVC_MANAGEMENT: u16 = 0x104;
const SVC_VOICE: u16 = 0x105;
const SVC_VIDEO: u16 = 0x106;
const SVC_BEST_EFFORT: u16 = 0x107;
const SVC_BACKGROUND: u16 = 0x108;
/// Buffers the firmware sets aside for frames to send.
const TX_CREDITS: u8 = 33;

// commands of the control service
const CMD_DISABLE_INTR: u16 = 0x04;
const CMD_ENABLE_INTR: u16 = 0x05;
const CMD_INIT: u16 = 0x06;
const CMD_DRAIN_TX: u16 = 0x0B;
const CMD_START_RX: u16 = 0x0C;
const CMD_STOP_RX: u16 = 0x0D;
const CMD_FLUSH_RX: u16 = 0x0E;
const CMD_SET_MODE: u16 = 0x0F;
const CMD_NODE_CREATE: u16 = 0x10;
const CMD_NODE_REMOVE: u16 = 0x11;
const CMD_VAP_CREATE: u16 = 0x13;
const CMD_REG_READ: u16 = 0x14;
const CMD_REG_WRITE: u16 = 0x15;
const CMD_RATES: u16 = 0x17;
const CMD_CAPABILITIES: u16 = 0x18;
/// Events have numbers from 0x1000 on.
const EVENT_FATAL: u16 = 0x1003;
const MODE_2GHZ: u16 = 1;
/// Register writes per command.
const WRITES: usize = 32;

/// After this many failed commands in a row the device counts as dead, and isn't asked any more.
const DEAD: u32 = 5;

// received and sent frames
const RX_TAG: u16 = 0x4E00;
const TX_TAG: u16 = 0x697E;
const RX_STATUS: usize = 40;
const RX_MAX: usize = 2048;
/// What the signal readings are relative to, in dBm.
const NOISE_FLOOR: i32 = -95;
const FCS: usize = 4;

/// The firmware's station table: ourselves (for frames before a network is joined), the access point.
const NODE_SELF: u8 = 0;
const NODE_AP: u8 = 1;

fn be16(d: &[u8]) -> u16 {
    u16::from_be_bytes([d[0], d[1]])
}
fn be32(d: &[u8]) -> u32 {
    u32::from_be_bytes([d[0], d[1], d[2], d[3]])
}

/// Received data is one stream of frames that ignores where transfers end.
#[derive(Default)]
struct Stream {
    part: Vec<u8>,
    /// Bytes still missing of the frame in `part`, and whether it is one to throw away.
    left: usize,
    skip: bool,
}

impl Stream {
    fn feed(&mut self, mut d: &[u8], mut f: impl FnMut(&[u8])) {
        if self.left > 0 {
            let n = self.left.min(d.len());
            if !self.skip {
                self.part.extend_from_slice(&d[..n]);
            }
            self.left -= n;
            if self.left > 0 {
                return;
            }
            if !self.skip {
                f(&self.part);
            }
            d = d.get(n.next_multiple_of(4)..).unwrap_or(&[]);
        }
        while d.len() >= 4 {
            let len = u16::from_le_bytes([d[0], d[1]]) as usize;
            if u16::from_le_bytes([d[2], d[3]]) != RX_TAG {
                return;
            }
            d = &d[4..];
            if len > d.len() {
                self.left = len - d.len();
                self.skip = len > RX_MAX;
                self.part.clear();
                if !self.skip {
                    self.part.extend_from_slice(d);
                }
                return;
            }
            if len <= RX_MAX {
                f(&d[..len]);
            }
            d = d.get(len.next_multiple_of(4)..).unwrap_or(&[]);
        }
    }
}

struct Card {
    link: UsbLink,
    // places of its endpoints in the USB driver's lists
    data_out: usize,
    data_in: usize,
    command_out: usize,
    command_in: usize,
    // the firmware's numbers for its services
    control: u8,
    management: u8,
    best_effort: u8,
    seq: Cell<u16>,
    /// Register writes not sent yet: address and value of each.
    writes: RefCell<Vec<u8>>,
    /// Commands that failed (only the first is logged), and how many of the last ones.
    errors: Cell<u32>,
    failing: Cell<u32>,
    crashed: Cell<bool>,
    /// The EEPROM's contents: identity and factory calibration.
    rom: Vec<u8>,
    rom_swapped: bool,
    /// Its version (14.x).
    rom_minor: u16,
    /// The chip's first revision, which needs two registers set differently.
    old: bool,
    mac: [u8; 6],
    channel: u8,
    stream: Stream,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    /// The network joined: its address and our number in it.
    bss: Option<([u8; 6], u16)>,
}

impl Card {
    fn new(link: UsbLink) -> Option<Card> {
        let card = Card {
            data_out: link.out_at(EP_DATA_OUT)?,
            data_in: link.in_at(EP_DATA_IN)?,
            command_out: link.out_at(EP_COMMAND_OUT)?,
            command_in: link.in_at(EP_COMMAND_IN)?,
            link,
            control: 0,
            management: 0,
            best_effort: 0,
            seq: Cell::new(0),
            writes: RefCell::new(Vec::new()),
            errors: Cell::new(0),
            failing: Cell::new(0),
            crashed: Cell::new(false),
            rom: Vec::new(),
            rom_swapped: false,
            rom_minor: 0,
            old: false,
            mac: [0; 6],
            channel: 0,
            stream: Stream::default(),
            frames: VecDeque::new(),
            bss: None,
        };
        Some(card)
    }

    // ------------------------------------------------------------ messages
    /// Look at messages from the firmware until `take` finds the one it wants.
    fn wait<T>(&self, ms: u64, mut take: impl FnMut(u8, &[u8]) -> Option<T>) -> Option<T> {
        let end = uptime_ms() + ms;
        loop {
            match self.message() {
                Some(m) if m.len() >= 8 => {
                    if let Some(t) = take(m[0], &m[8..]) {
                        return Some(t);
                    }
                    self.event(m[0], &m[8..]);
                }
                Some(_) => {}
                None if uptime_ms() >= end => return None,
                None => busy_wait_us(50),
            }
        }
    }

    /// The next message, HTC header included (empty if it made no sense).
    fn message(&self) -> Option<Vec<u8>> {
        let mut d = self.link.recv_on(self.command_in)?;
        if d.starts_with(&[0x00, 0xC6, 0x00, 0x00]) {
            d.drain(..4); // a watchdog's pattern
        }
        if d.len() >= 8 && d[0] != 0 && d[1] & HTC_TRAILER != 0 {
            let trailer = d[4] as usize;
            d.truncate((d.len() - 8).checked_sub(trailer).map_or(0, |n| n + 8));
        }
        Some(d)
    }

    fn event(&self, endpoint: u8, m: &[u8]) {
        if endpoint == self.control && m.len() >= 4 && be16(m) == EVENT_FATAL && !self.crashed.replace(true) {
            crate::klog!("{USB_ID}: the firmware reports a fatal error (unplug the dongle and plug it in again)");
        }
    }

    /// Events nobody waits for (frames sent, beacons missed).
    fn drain(&self) {
        for _ in 0..64 {
            let Some(m) = self.message() else { return };
            if m.len() >= 8 {
                self.event(m[0], &m[8..]);
            }
        }
    }

    /// Send `body` to one of the firmware's services on the command endpoint.
    fn post(&self, endpoint: u8, body: &[u8]) -> bool {
        let mut b = Vec::with_capacity(8 + body.len());
        b.extend_from_slice(&[endpoint, 0]);
        b.extend_from_slice(&(body.len() as u16).to_be_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(body);
        self.link.send(self.command_out, &b)
    }

    /// A message to the transport itself; returns the answer numbered `answer`.
    fn transport(&self, msg: u16, body: &[u8], answer: u16) -> Result<Vec<u8>, String> {
        self.drain();
        let mut b = msg.to_be_bytes().to_vec();
        b.extend_from_slice(body);
        if !self.post(0, &b) {
            return Err(format!("message {msg} wasn't accepted"));
        }
        self.wait_transport(answer).ok_or_else(|| format!("the firmware didn't answer message {msg}"))
    }
    fn wait_transport(&self, id: u16) -> Option<Vec<u8>> {
        self.wait(1000, |ep, m| (ep == 0 && m.len() >= 2 && be16(m) == id).then(|| m[2..].to_vec()))
    }

    /// Give the firmware a command and wait for its answer.
    fn command(&self, cmd: u16, data: &[u8]) -> Option<Vec<u8>> {
        if cmd != CMD_REG_WRITE {
            self.flush();
        }
        if self.failing.get() >= DEAD {
            return None;
        }
        self.drain(); // also late answers to earlier commands
        let seq = self.seq.get().wrapping_add(1);
        self.seq.set(seq);
        let mut b = Vec::with_capacity(4 + data.len());
        b.extend_from_slice(&cmd.to_be_bytes());
        b.extend_from_slice(&seq.to_be_bytes());
        b.extend_from_slice(data);
        let sent = self.post(self.control, &b);
        let answer = if sent { self.wait(1000, |ep, m| (ep == self.control && m.len() >= 4 && be16(m) == cmd).then(|| m[4..].to_vec())) } else { None };
        if answer.is_some() {
            self.failing.set(0);
        } else {
            if self.errors.get() == 0 {
                crate::klog!("{USB_ID}: command {cmd:#04x} {}", if sent { "wasn't answered" } else { "wasn't accepted" });
            }
            self.errors.set(self.errors.get().saturating_add(1));
            self.failing.set(self.failing.get() + 1);
        }
        answer
    }

    /// A command that has to work.
    fn ask(&self, what: &str, cmd: u16, data: &[u8]) -> Result<(), String> {
        self.command(cmd, data).map(|_| ()).ok_or_else(|| format!("the firmware didn't take the command to {what}"))
    }

    fn check(&self) -> Result<(), String> {
        match self.errors.get() {
            _ if self.crashed.get() => Err("the firmware crashed".into()),
            0 => Ok(()),
            n => Err(format!("{n} commands failed")),
        }
    }

    // ------------------------------------------------------------ registers
    /// Up to eight registers at once; all ones if they can't be read.
    fn read_many<const N: usize>(&self, addrs: [u32; N]) -> [u32; N] {
        let mut b = Vec::with_capacity(4 * N);
        for a in addrs {
            b.extend_from_slice(&a.to_be_bytes());
        }
        let mut v = [u32::MAX; N];
        if let Some(d) = self.command(CMD_REG_READ, &b) {
            for (v, d) in v.iter_mut().zip(d.chunks_exact(4)) {
                *v = be32(d);
            }
        }
        v
    }
    fn r32(&self, a: u32) -> u32 {
        self.read_many([a])[0]
    }
    /// Writes are collected, and sent before anything else happens.
    fn w32(&self, a: u32, v: u32) {
        let full = {
            let mut w = self.writes.borrow_mut();
            w.extend_from_slice(&a.to_be_bytes());
            w.extend_from_slice(&v.to_be_bytes());
            w.len() >= WRITES * 8
        };
        if full {
            self.flush();
        }
    }
    fn flush(&self) {
        let w = core::mem::take(&mut *self.writes.borrow_mut());
        if !w.is_empty() {
            self.command(CMD_REG_WRITE, &w);
        }
    }
    fn set32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) | bits);
    }
    fn clr32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) & !bits);
    }
    /// Set fields (given as masks) of a register.
    fn fields(&self, a: u32, fields: &[(u32, u32)]) {
        self.w32(a, fields.iter().fold(self.r32(a), |r, &(field, v)| r & !field | field_of(field, v)));
    }
    /// Send what is waiting, then wait.
    fn settle(&self, us: u64) {
        self.flush();
        busy_wait_us(us);
    }
    /// Read a register until `ok` accepts it, at most `n` times, `wait_us` apart.
    fn poll32(&self, a: u32, n: usize, wait_us: u64, ok: impl Fn(u32) -> bool) -> bool {
        (0..n).any(|i| {
            if i > 0 {
                busy_wait_us(wait_us);
            }
            self.failing.get() < DEAD && ok(self.r32(a))
        })
    }

    // ------------------------------------------------------------ start
    /// athn_usb_load_firmware
    fn load_firmware(&self) -> Result<(), String> {
        for (i, part) in FIRMWARE.chunks(2048).enumerate() {
            let at = FIRMWARE_ADDR as usize + i * 2048;
            self.link.vendor_write(REQ_FW_DOWNLOAD, (at >> 8) as u16, 0, part).map_err(|e| format!("it didn't take the firmware: {e}"))?;
        }
        self.link.vendor_write(REQ_FW_START, (FIRMWARE_TEXT >> 8) as u16, 0, &[]).map_err(|e| format!("the firmware can't be started: {e}"))?;
        self.wait_transport(MSG_READY).map(|_| ()).ok_or_else(|| "the firmware didn't start".into())
    }

    /// athn_usb_htc_setup: connect each service to its USB endpoints.
    fn connect_services(&mut self) -> Result<(), String> {
        let connect = |service: u16| {
            let (send, receive) = if service == SVC_CONTROL { (EP_COMMAND_OUT, EP_COMMAND_IN) } else { (EP_DATA_OUT, EP_DATA_IN) };
            let s = service.to_be_bytes();
            let r = self.transport(MSG_CONNECT, &[s[0], s[1], 0, 0, receive, send, 0, 0], MSG_CONNECTED)?;
            match r[..] {
                [_, _, 0, endpoint, ..] => Ok(endpoint),
                [_, _, e, ..] => Err(format!("the firmware refuses service {service:#x} (error {e})")),
                _ => Err(format!("the answer about service {service:#x} is too short")),
            }
        };
        let control = connect(SVC_CONTROL)?;
        connect(SVC_BEACON)?;
        connect(SVC_AFTER_BEACON)?;
        connect(SVC_POWER_SAVE)?;
        let management = connect(SVC_MANAGEMENT)?;
        let best_effort = connect(SVC_BEST_EFFORT)?;
        connect(SVC_BACKGROUND)?;
        connect(SVC_VIDEO)?;
        connect(SVC_VOICE)?;
        self.transport(MSG_CONFIG_PIPE, &[EP_DATA_OUT, TX_CREDITS], MSG_PIPE_CONFIGURED)?;
        if !self.post(0, &MSG_SETUP_COMPLETE.to_be_bytes()) {
            return Err("the firmware's setup can't be completed".into());
        }
        (self.control, self.management, self.best_effort) = (control, management, best_effort);
        Ok(())
    }

    fn bring_up(&mut self) -> Result<(), String> {
        /// A dongle was told to restart already (once is enough, should it not help).
        static RESTARTED: AtomicBool = AtomicBool::new(false);
        // running firmware turns the command endpoints into bulk ones
        if self.command_out < self.link.out_endpoints() && !RESTARTED.swap(true, Ordering::Relaxed) {
            self.link.send(self.command_out, &[0xFF; 4]);
            return Err("it was still running from before; told it to restart (it should appear again)".into());
        }
        self.link.rx_start_on(self.command_in);
        self.load_firmware()?;
        crate::klog!("{USB_ID}: firmware running");
        self.connect_services()?;
        crate::klog!("{USB_ID}: connected to the firmware's services");
        self.attach()?;
        self.check()?;
        crate::klog!("{USB_ID}: EEPROM version 14.{}, address {}", self.rom_minor, crate::net::fmt_mac(self.mac));

        // athn_usb_init
        self.power_awake()?;
        self.ask("empty the receiver", CMD_FLUSH_RX, &[])?;
        self.reset(1, true)?;
        self.set_power(1);
        self.check()?;
        crate::klog!("{USB_ID}: radio set up and calibrated");
        self.ask("select the band", CMD_SET_MODE, &MODE_2GHZ.to_be_bytes())?;
        self.ask("initialize", CMD_INIT, &[])?;
        self.ask("start receiving", CMD_START_RX, &[])?;
        self.receiver_on();
        // our interface: index, "station", address, RTS threshold (never), room for its own data
        let mut vif = [0u8; 24];
        vif[4] = 1;
        vif[5..11].copy_from_slice(&self.mac);
        vif[12..14].copy_from_slice(&2347u16.to_be_bytes());
        self.ask("create the interface", CMD_VAP_CREATE, &vif)?;
        self.ask("create our station", CMD_NODE_CREATE, &node(NODE_SELF, &self.mac, &[0; 6]))?;
        let mut capabilities = 0xFFFFu32.to_be_bytes().to_vec();
        capabilities.extend_from_slice(&[20, 0, self.tx_chains(), 0]);
        self.ask("set its abilities", CMD_CAPABILITIES, &capabilities)?;
        self.channel = 1;
        self.link.rx_start_on(self.data_in);
        // the reference does this whenever a scan starts; it also enables the firmware's interrupts
        self.switch_channel(1)?;
        self.check()?;
        crate::klog!("{USB_ID}: ready on channel 1");
        Ok(())
    }

    /// athn_usb_switch_chan
    fn switch_channel(&mut self, ch: u8) -> Result<(), String> {
        let stopped = [CMD_DISABLE_INTR, CMD_DRAIN_TX, CMD_STOP_RX].iter().all(|&c| self.command(c, &[]).is_some());
        if !stopped || self.tune(ch).is_err() {
            crate::klog!("{USB_ID}: channel {ch}: resetting the radio");
            self.reset(ch, false)?;
            self.tune(ch)?;
        }
        self.channel = ch;
        self.set_power(ch);
        self.ask("start receiving", CMD_START_RX, &[])?;
        self.receiver_on();
        if let Some((bssid, aid)) = self.bss {
            self.set_bss(&bssid, aid); // a reset forgets it
        }
        self.ask("select the band", CMD_SET_MODE, &MODE_2GHZ.to_be_bytes())?;
        self.ask("enable interrupts", CMD_ENABLE_INTR, &[])
    }

    // ------------------------------------------------------------ frames
    /// The firmware picks the rate: the lowest one for management frames, what works best for data.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 || self.crashed.get() {
            return false;
        }
        let node = if self.bss.is_some() { NODE_AP } else { NODE_SELF };
        let data = f[0] >> 2 & 3 == 2;
        const NO_KEY: u8 = 0xFF;
        let head: &[u8] = if data { &[2, node, 0, 0, 0, 0, 0, 0, 0, NO_KEY, node, 0] } else { &[node, 0, 0, 0, 0, NO_KEY, node, 0] };
        let body = head.len() + f.len();
        let mut b = Vec::with_capacity(12 + body);
        b.extend_from_slice(&(body as u16 + 8).to_le_bytes());
        b.extend_from_slice(&TX_TAG.to_le_bytes());
        b.extend_from_slice(&[if data { self.best_effort } else { self.management }, 0]);
        b.extend_from_slice(&(body as u16).to_be_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(head);
        b.extend_from_slice(f);
        self.link.send(self.data_out, &b)
    }

    fn rx_poll(&mut self) {
        let freq = chan_to_freq(self.channel);
        for _ in 0..8 {
            let Some(d) = self.link.recv_on(self.data_in) else { break };
            let frames = &mut self.frames;
            self.stream.feed(&d, |d| {
                if let Some((f, signal)) = received(d) {
                    frames.push_back((f, signal, freq));
                }
            });
        }
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }
}

/// `v` in the place `field` (a mask) marks.
fn field_of(field: u32, v: u32) -> u32 {
    v << field.trailing_zeros() & field
}

/// A station for the firmware's table.
fn node(index: u8, address: &[u8; 6], bssid: &[u8; 6]) -> [u8; 38] {
    let mut n = [0u8; 38];
    n[..6].copy_from_slice(address);
    n[6..12].copy_from_slice(bssid);
    n[12] = index;
    n[14] = (index == NODE_SELF) as u8;
    n[19..21].copy_from_slice(&0xFFFFu16.to_be_bytes()); // no limit for aggregates
    n
}

/// A received frame and its signal in dBm (athn_usb_rx_frame): behind an HTC header and a status.
fn received(d: &[u8]) -> Option<(Vec<u8>, i8)> {
    if d.len() < 8 || d[0] == 0 {
        return None;
    }
    let trailer = if d[1] & HTC_TRAILER != 0 { d[4] as usize } else { 0 };
    let d = d.get(8..d.len().checked_sub(trailer)?)?;
    let f = d.get(RX_STATUS..RX_STATUS + be16(d.get(8..10)?) as usize)?;
    if d[10] != 0 || f.len() < 24 + FCS {
        return None; // damaged
    }
    let f = &f[..f.len() - FCS];
    let kind = f[0] >> 2 & 3;
    let mut header = 24;
    if kind == 2 {
        header += if f[1] & 3 == 3 { 6 } else { 0 } + if f[0] & 0x80 != 0 { 2 } else { 0 };
    }
    let mut v = f.to_vec();
    if kind != 1 && header % 4 != 0 {
        // the chip puts two bytes between header and body
        if f.len() < header + 2 {
            return None;
        }
        v.drain(header..header + 2);
    }
    let rssi = d[12] as i8 as i32;
    let signal = if rssi == -128 { NOISE_FLOOR } else { (NOISE_FLOOR + rssi).clamp(-120, 0) };
    Some((v, signal as i8))
}

struct Radio {
    card: Card,
}

impl Radio {
    fn tune(&mut self, freq: u16) {
        let ch = freq_to_chan(freq);
        if (1..=14).contains(&ch) && ch != self.card.channel {
            if let Err(e) = self.card.switch_channel(ch) {
                crate::klog!("{USB_ID}: channel {ch}: {e}");
            }
        }
    }
}

impl WifiHw for Radio {
    fn mac(&self) -> [u8; 6] {
        self.card.mac
    }
    fn bands(&self) -> Bands {
        Bands { ghz2: true, ghz5: false }
    }
    fn set_channel(&mut self, freq: u16) {
        self.tune(freq);
    }
    fn tx(&mut self, frame: &[u8]) -> bool {
        self.card.send(frame)
    }
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool {
        if self.card.frames.is_empty() {
            self.card.rx_poll();
        }
        match self.card.frames.pop_front() {
            Some((frame, signal, freq)) => {
                f(&frame, signal, freq);
                true
            }
            None => false,
        }
    }
    fn prepare(&mut self, bss: &crate::wifi::ieee80211::Bss) {
        self.disconnected();
        self.tune(bss.freq);
    }
    fn associated(&mut self, bss: &crate::wifi::ieee80211::Bss, aid: u16) {
        self.disconnected();
        let c = &mut self.card;
        c.led(true);
        c.command(CMD_NODE_CREATE, &node(NODE_AP, &bss.bssid, &bss.bssid));
        // the rates both sides can send at (legacy ones only), for the firmware's rate control
        let mut rates: Vec<u8> = bss.rates.iter().map(|r| r & 0x7F).filter(|r| [2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108].contains(r)).collect();
        rates.sort_unstable();
        rates.dedup();
        let mut d = [0u8; 70];
        d[..2].copy_from_slice(&[NODE_AP, 1]);
        d[8] = rates.len() as u8;
        d[9..9 + rates.len()].copy_from_slice(&rates);
        c.command(CMD_RATES, &d);
        c.bss = Some((bss.bssid, aid));
        c.set_bss(&bss.bssid, aid);
        c.command(CMD_DISABLE_INTR, &[]);
        c.follow_beacons(bss.beacon_int);
        c.command(CMD_ENABLE_INTR, &INTR_BEACON_MISSED.to_be_bytes());
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        if c.bss.take().is_some() {
            c.command(CMD_NODE_REMOVE, &[NODE_AP]);
            c.all_beacons();
            c.led(false);
            c.flush();
        }
    }
    fn poll(&mut self) {
        self.card.drain();
        self.card.rx_poll();
    }
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it). Runs outside the
/// USB controller's lock and takes a few seconds: every register access is a USB transfer.
pub fn start_usb(link: UsbLink, name: &str) -> Result<(), String> {
    crate::klog!("{USB_ID}: {name} ({:04x}:{:04x}), {}", link.vid, link.pid, link.speed_name());
    let t = uptime_ms();
    let r = match Card::new(link) {
        Some(mut card) => card.bring_up().map(|_| card),
        None => Err("endpoints are missing".into()),
    };
    match r {
        Ok(card) => {
            crate::klog!("{USB_ID}: started in {} ms", uptime_ms() - t);
            crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
            Ok(())
        }
        Err(e) => {
            crate::klog!("{USB_ID}: start failed: {e}");
            Err(e)
        }
    }
}
