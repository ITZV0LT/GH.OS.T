//! MediaTek's MT7921AU, a dual-band Wi-Fi 6 chip with two antennas: Netgear A8000 and A7500,
//! Comfast CF-952AX, TP-Link Archer TXE50UH, and many dongles without a known brand.
//!
//! Written for GH.OS.T following Linux's mt76 driver, which served as the reference for the
//! firmware download, register setup, commands and descriptors. The files it follows are under the
//! BSD-3-Clause-Clear licence, whose text is in THIRD-PARTY.md:
//!
//!   Copyright (C) 2020-2023 MediaTek Inc.
//!   Authors: Lorenzo Bianconi, Sean Wang, Deren Wu, Felix Fietkau
//!
//! Unlike the older chips, this one is run by its firmware (MediaTek's, redistributable, built
//! in): it reads the efuse, calibrates, scans, changes channels and picks data rates by itself.
//! The driver loads it, talks to it in commands, and passes frames. Three things to know:
//! * There is no "change the channel" for a station. To join, the firmware is asked to remain on
//!   the network's channel for a while (`stay`); once it knows the network, it keeps to it.
//! * It keeps a table of stations: 0 for nobody in particular, 1 for the access point, and 19 for
//!   ourselves (broadcast frames).
//! * Frames are encrypted by the Wi-Fi layer, so the chip is told not to touch them: it could
//!   turn them into Ethernet frames, or split up aggregated ones.
//!
//! GH.OS.T joins as an 802.11a/g station (20 MHz channels), like in its other drivers. The 6 GHz
//! band isn't used.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

use super::mtusb::{self, MediatekUsb};
use super::rtl8188e::{chan_to_freq, freq_to_chan};
use super::xhci::UsbLink;
use crate::time::{busy_wait_us, uptime_ms};
use crate::wifi::ieee80211::Bss;
use crate::wifi::{Bands, HwKey, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Firmware built into the driver (fetched by tools/firmware, MediaTek redistribution licence):
/// a patch for the chip's ROM, and the program itself.
static PATCH: &[u8] = include_bytes!("../../../firmware/WIFI_MT7961_patch_mcu_1_2_hdr.bin");
static FIRMWARE: &[u8] = include_bytes!("../../../firmware/WIFI_RAM_CODE_MT7961_1.bin");

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "mt7921u";

// ---------------------------------------------------------------- USB requests
// Their type names no recipient USB knows: 0x5F reaches the Wi-Fi half's registers, 0x5E those of
// the chip around it (with another pair of requests).
const TYPE_WIFI: u8 = 0x5F;
const TYPE_CHIP: u8 = 0x5E;
const TYPE_IN: u8 = 0x80;
const REQ_CHIP_READ: u8 = 0x01;
const REQ_CHIP_WRITE: u8 = 0x02;
const REQ_POWER_ON: u8 = 0x04;
const REQ_READ: u8 = 0x63;
const REQ_WRITE: u8 = 0x66;

/// Bulk OUT endpoints, in the order the device lists them: commands, the four classes of data
/// (best effort, background, video, voice), and management frames.
const EP_COMMAND: usize = 0;
const EP_BEST_EFFORT: usize = 1;
const EP_VOICE: usize = 4;
const EP_MANAGEMENT: usize = 5;

// ---------------------------------------------------------------- registers
const CHIP_ID: u32 = 0x7001_0200;
const CHIP_REV: u32 = 0x7001_0204;
const MCU_STATE: u32 = 0x7C06_00F0;
const MCU_MODE: u32 = 0x0041_F23C;
// the chip around the Wi-Fi half
const WIFI_RESET: u32 = 0x7000_2600;
const EP_RESET: u32 = 0x7401_1890;
// USB side of the frame DMA
const USB_TX_SELECT: u32 = 0x7400_0008;
const USB_CFG1: u32 = 0x7400_000C;
const USB_CFG0: u32 = 0x7400_0018;
const USB_STATUS: u32 = 0x7400_0A20;
const USB_STATUS_SELECT: u32 = 0x7400_0A24;
// the frame DMA itself, and the scheduler in front of it
const DMA_CFG: u32 = 0x7C02_4208;
const DMA_TX_RING: u32 = 0x7C02_4600;
const DMA_HOST: u32 = 0x7C02_7030;
const DMA_STATE: u32 = 0x5400_0120;
const SCHED_PAGE: u32 = 0x7C02_600C;
const SCHED_REFILL: u32 = 0x7C02_6010;
const SCHED_MAX_SIZE: u32 = 0x7C02_601C;
const SCHED_QUOTA: u32 = 0x7C02_6020;
const SCHED_QUEUE_MAP: u32 = 0x7C02_6060;
const SCHED_ORDER: u32 = 0x7C02_6070;
// the MAC (these for the first of its two bands; `BAND` further for the second)
const PSE: u32 = 0x820C_8000;
const RX_SPLIT0: u32 = 0x820C_D000;
const RX_SPLIT1: u32 = 0x820C_D004;
const STATION_UPDATE: u32 = 0x820D_4230;
const AGG_CTRL: u32 = 0x820E_2084;
const ARBITER: u32 = 0x820E_3080;
const TMAC_CCK_TIMEOUT: u32 = 0x820E_4090;
const TMAC_OFDM_TIMEOUT: u32 = 0x820E_4094;
const TMAC_SPACING: u32 = 0x820E_40A4;
const TMAC_DELIMITER: u32 = 0x820E_40F4;
const RMAC_AIRTIME: u32 = 0x820E_5380;
const RMAC_TIME: u32 = 0x820E_53C4;
const MAC_DMA: u32 = 0x820E_7000;
const RESPONSE_SIGNAL: u32 = 0x820E_9008;
const MIB_CTRL: u32 = 0x820E_D004;
const MIB_COUNTERS: [u32; 3] = [0x820E_D02C, 0x820E_D054, 0x820E_D058];
const MIB_AGG_COUNTERS: [u32; 2] = [0x820E_D7DC, 0x820E_D7EC];
const BAND: u32 = 0x1_0000;

const MCU_POWERED: u32 = 1;
const MCU_READY: u32 = 3;
const WIFI_RESET_ALL: u32 = 1;
const WIFI_RESET_DONE: u32 = 1 << 22;
const EP_RESET_ALL: u32 = 0x3F << 4 | 7 << 20;
const USB_TX_FIRMWARE: u32 = 1 << 3;
const USB_BUSY: u32 = 3 << 30;
const USB_TX_EN: u32 = 1 << 23;
const USB_RX_EN: u32 = 1 << 22;
const USB_TICK_1US: u32 = 1 << 20;
const USB_RX_FLUSH: u32 = 1 << 19;
const USB_RX_NO_PAD: u32 = 1 << 18;
const USB_TX_TIMEOUT_EN: u32 = 1 << 16;
const DMA_TX_EN: u32 = 1;
const DMA_RX_EN: u32 = 1 << 2;
const DMA_RX_BUSY: u32 = 1 << 3;
const DMA_FIRMWARE_DIRECT: u32 = 1 << 9;
const DMA_OMIT_RX_INFO2: u32 = 1 << 21;
const DMA_OMIT_RX_INFO: u32 = 1 << 27;
const DMA_OMIT_TX_INFO: u32 = 1 << 28;
const DMA_EVENTS_ON_EP4: u32 = 1 << 6;
const RX_SPLIT_AMSDU: u32 = 1 << 15;
const RX_TO_ETHERNET: u32 = 1 << 19;
const ARBITER_OFF: u32 = 3 << 8;

/// Entries in the station table, and which of them stand for what.
const STATIONS: u32 = 20;
const STATION_AP: u8 = 1;
const STATION_SELF: u8 = 19;
/// The interface's "address slot" in entries that aren't a station's.
const NO_ADDRESS: u8 = 0x0E;

// ---------------------------------------------------------------- commands
/// Four generations of commands live side by side in the firmware.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// The ROM's, for loading firmware.
    Boot,
    Extended,
    /// From MediaTek's phone chips: one that sets something, and one that asks.
    Phone,
    PhoneAsk,
    /// The newest: every one is answered with a status.
    Unified,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Cmd(Kind, u8);

const LOAD_AT: Cmd = Cmd(Kind::Boot, 0x01);
const START: Cmd = Cmd(Kind::Boot, 0x02);
const PATCH_AT: Cmd = Cmd(Kind::Boot, 0x05);
const PATCH_FINISH: Cmd = Cmd(Kind::Boot, 0x07);
const PATCH_LOCK: Cmd = Cmd(Kind::Boot, 0x10);
const USE_EFUSE: Cmd = Cmd(Kind::Extended, 0x21);
const SET_PROTECTION: Cmd = Cmd(Kind::Extended, 0x3E);
const MAC_ENABLE: Cmd = Cmd(Kind::Extended, 0x46);
const SET_RX_PATH: Cmd = Cmd(Kind::Extended, 0x4E);
const SCAN: Cmd = Cmd(Kind::Phone, 0x03);
const RX_FILTER: Cmd = Cmd(Kind::Phone, 0x0A);
const CHANNEL_LIST: Cmd = Cmd(Kind::Phone, 0x0F);
const POWER_SAVE_OFF: Cmd = Cmd(Kind::Phone, 0x17);
const CHANNEL_ACCESS: Cmd = Cmd(Kind::Phone, 0x1D);
const RATE_POWER: Cmd = Cmd(Kind::Phone, 0x5D);
const CAPABILITIES: Cmd = Cmd(Kind::Phone, 0x8A);
const READ_REGISTER: Cmd = Cmd(Kind::PhoneAsk, 0xC0);
const LOG_TO_HOST: Cmd = Cmd(Kind::Phone, 0xC5);
const CHIP_CONFIG: Cmd = Cmd(Kind::Phone, 0xCA);
const DEVICE: Cmd = Cmd(Kind::Unified, 0x01);
const NETWORK: Cmd = Cmd(Kind::Unified, 0x02);
const STATION: Cmd = Cmd(Kind::Unified, 0x03);
const REMAIN: Cmd = Cmd(Kind::Unified, 0x27);

/// What the firmware says unasked.
const EVENT_ANSWER: u8 = 0x06;
const EVENT_LOW_POWER: u8 = 0x07;
const EVENT_SCAN_DONE: u8 = 0x0D;
const EVENT_TX_DONE: u8 = 0x0F;
const EVENT_BEACON_LOSS: u8 = 0x13;
const EVENT_SCHED_SCAN_DONE: u8 = 0x23;
const EVENT_DEBUG: u8 = 0x27;
const EVENT_SIGNAL: u8 = 0x96;
const EVENT_CRASH: u8 = 0xF0;
const EVENT_ON_CHANNEL: u8 = 0x27;
/// Bytes in front of an event's contents. The ROM's answers have a result 4 bytes earlier.
const EVENT_HEADER: usize = 36;

const COMMAND_TIMEOUT_MS: u64 = 3000;
/// Firmware goes over in pieces of this size.
const PIECE: usize = 4096;
/// How long to remain on a channel to join, and the least time left to start sending something
/// that will be answered.
const STAY_MS: u32 = 1000;
const STAY_LEFT_MS: u64 = 150;
/// The firmware is restarted at most this often, and at most so many times.
const RESTART_MS: u64 = 15_000;
const RESTARTS: u32 = 5;

/// The most the two antennas may send together, in half dBm: 20 dBm, what most channels allow
/// everywhere. (The firmware also keeps to the efuse's limits.)
const POWER_LIMIT: u8 = 20 * 2;
/// Channels the firmware wants power limits for (the 5 GHz ones include the middles of wider
/// channels).
const POWER_2G: [u8; 14] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14];
const POWER_5G: [u8; 48] = [
    36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64, 100, 102, 104, 106, 108, 110, 112, 114, 116, 118, 120, 122, 124, 126, 128, 132, 134, 136, 138, 140, 142,
    144, 149, 151, 153, 155, 157, 159, 161, 165, 169, 173, 177,
];
/// Channels to scan.
const CHANNELS_2G: [u8; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13];
const CHANNELS_5G: [u8; 25] = [36, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165];
/// Channel flags: only listen until something is heard; radar might be there.
const LISTEN_FIRST: u32 = 1 << 1;
const RADAR: u32 = 1 << 3;

/// Legacy rates in units of 500 kb/s, and the hardware's numbers for them (the 802.11b ones first;
/// 5 GHz has only the others).
const RATES: [(u8, u16); 12] = [
    (2, 0),
    (4, 1),
    (11, 2),
    (22, 3),
    (12, OFDM | 11),
    (18, OFDM | 15),
    (24, OFDM | 10),
    (36, OFDM | 14),
    (48, OFDM | 9),
    (72, OFDM | 13),
    (96, OFDM | 8),
    (108, OFDM | 12),
];
const OFDM: u16 = 1 << 6;

/// Length of the descriptor in front of a frame to send.
const TXD: usize = 64;

fn le32(d: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]])
}
fn be32(d: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]])
}

/// Channel `ch` is in the 5 GHz band.
fn is_5ghz(ch: u8) -> bool {
    ch > 14
}

/// Append a "tag, length, contents" element, which the length counts all of.
fn element(out: &mut Vec<u8>, tag: u16, contents: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(contents.len() as u16 + 4).to_le_bytes());
    out.extend_from_slice(contents);
}

/// The network we join or are in.
#[derive(Clone, Default)]
struct Network {
    bssid: [u8; 6],
    channel: u8,
    beacon_interval: u16,
    short_slot: bool,
    signal: i8,
    /// Rates the access point supports, and those everyone in the network has to: a bit for each
    /// in the band's order.
    rates: u16,
    basic: u16,
    aid: u16,
}

impl Network {
    fn new(bss: &Bss) -> Network {
        let channel = freq_to_chan(bss.freq);
        let known = if is_5ghz(channel) { &RATES[4..] } else { &RATES[..] };
        let bits = |wanted: &dyn Fn(u8) -> bool| {
            let has = |rate: u8| bss.rates.iter().any(|&r| r & 0x7F == rate && wanted(r));
            known.iter().enumerate().filter(|(_, k)| has(k.0)).fold(0u16, |b, (i, _)| b | 1 << i)
        };
        let mut rates = bits(&|_| true);
        if rates == 0 {
            rates = (1 << known.len()) - 1;
        }
        let mut basic = bits(&|r| r & 0x80 != 0);
        if basic == 0 {
            basic = 1 << rates.trailing_zeros();
        }
        Network {
            bssid: bss.bssid,
            channel,
            beacon_interval: bss.beacon_int,
            short_slot: is_5ghz(channel) || bss.capability & 1 << 10 != 0,
            signal: bss.signal,
            rates,
            basic,
            aid: 0,
        }
    }

    /// The hardware's number for the lowest rate everyone in the network understands.
    fn lowest_rate(&self) -> u16 {
        let first = if is_5ghz(self.channel) { 4 } else { 0 };
        RATES.get(first + self.basic.trailing_zeros().min(15) as usize).unwrap_or(&RATES[first]).1
    }
}

/// The firmware remains on the network's channel until then.
struct Stay {
    token: u8,
    until: u64,
}

struct Card {
    io: MediatekUsb,
    rev: u32,
    mac: [u8; 6],
    bands: Bands,
    /// A bit for each antenna.
    antennas: u8,
    /// Both IN endpoints are receiving.
    receiving: bool,
    seq: u8,
    /// The firmware runs, and does what it is told.
    running: bool,
    restarts: u32,
    restart_at: u64,
    scanning: bool,
    scan_seq: u8,
    network: Option<Network>,
    associated: bool,
    token: u8,
    stay: Option<Stay>,
    /// The firmware just said how long it stays (ms).
    granted: Option<u32>,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
}

impl Card {
    fn new(link: UsbLink) -> Card {
        Card {
            io: MediatekUsb::new(link, USB_ID, true),
            rev: 0,
            mac: [0; 6],
            bands: Bands { ghz2: true, ghz5: true },
            antennas: 3,
            receiving: false,
            seq: 0,
            running: false,
            restarts: 0,
            restart_at: 0,
            scanning: false,
            scan_seq: 0,
            network: None,
            associated: false,
            token: 0,
            stay: None,
            granted: None,
            frames: VecDeque::new(),
        }
    }

    // ------------------------------------------------------------ registers
    /// A register; all ones if it can't be read.
    fn r32(&self, a: u32) -> u32 {
        let link = &self.io.link;
        self.io.request(|| link.control_read(TYPE_WIFI | TYPE_IN, REQ_READ, (a >> 16) as u16, a as u16, 4)).map_or(u32::MAX, |b| le32(&b, 0))
    }
    fn w32(&self, a: u32, v: u32) {
        let link = &self.io.link;
        self.io.request(|| link.control_write(TYPE_WIFI, REQ_WRITE, (a >> 16) as u16, a as u16, &v.to_le_bytes()));
    }
    fn set32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) | bits);
    }
    fn clr32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) & !bits);
    }
    /// Replace the bits of `mask` by those of `v`.
    fn rmw(&self, a: u32, mask: u32, v: u32) {
        self.w32(a, self.r32(a) & !mask | v);
    }
    /// A register of the chip around the Wi-Fi half.
    fn chip_r32(&self, a: u32) -> u32 {
        let link = &self.io.link;
        self.io.request(|| link.control_read(TYPE_CHIP | TYPE_IN, REQ_CHIP_READ, (a >> 16) as u16, a as u16, 4)).map_or(u32::MAX, |b| le32(&b, 0))
    }
    fn chip_w32(&self, a: u32, v: u32) {
        let link = &self.io.link;
        self.io.request(|| link.control_write(TYPE_CHIP, REQ_CHIP_WRITE, (a >> 16) as u16, a as u16, &v.to_le_bytes()));
    }
    /// Read a register until the bits of `mask` are `want`, for at most `ms`.
    fn wait32(&self, a: u32, mask: u32, want: u32, ms: u64) -> bool {
        let end = uptime_ms() + ms;
        loop {
            if self.r32(a) & mask == want {
                return true;
            }
            if uptime_ms() >= end || self.io.dead() {
                return false;
            }
            busy_wait_us(1000);
        }
    }
    fn check(&self) -> Result<(), String> {
        match self.io.errors() {
            0 => Ok(()),
            n => Err(format!("{n} register requests failed")),
        }
    }

    // ------------------------------------------------------------ talking to the firmware
    fn next_seq(&mut self) -> u8 {
        self.seq = self.seq % 15 + 1;
        self.seq
    }

    /// One bulk transfer: a word with the length, what there is to send, and zeros up to a
    /// multiple of 4 bytes and 4 more (mt792x_skb_add_usb_sdio_hdr, mt76_skb_adjust_pad).
    fn transfer(&self, ep: usize, parts: [&[u8]; 2]) -> bool {
        let len = parts[0].len() + parts[1].len();
        let mut b = Vec::with_capacity(len + 12);
        b.extend_from_slice(&(len as u32 & 0xFFFF).to_le_bytes());
        b.extend_from_slice(parts[0]);
        b.extend_from_slice(parts[1]);
        b.resize((len + 4).next_multiple_of(4) + 4, 0);
        self.io.link.send_with(ep, &b, false)
    }

    /// Give a command (mt76_connac2_mcu_fill_message).
    fn send_command(&mut self, cmd: Cmd, body: &[u8]) -> Result<u8, String> {
        let seq = self.next_seq();
        let Cmd(kind, id) = cmd;
        let header = if kind == Kind::Unified { 48 } else { 64 };
        let total = header + body.len();
        let mut h = Vec::with_capacity(header);
        h.extend_from_slice(&(total as u32 | 2 << 23 | 0x20 << 25).to_le_bytes());
        h.extend_from_slice(&(1u32 << 31 | 1 << 16).to_le_bytes());
        h.resize(32, 0);
        h.extend_from_slice(&(total as u16 - 32).to_le_bytes());
        if kind == Kind::Unified {
            h.extend_from_slice(&[id, 0, 0, 0xA0, 0, seq, 0, 0, 0, 7]); // "a set command, answer it"
        } else {
            let (id, extended) = if kind == Kind::Extended { (0xED, id) } else { (id, 0) };
            let set = match kind {
                Kind::PhoneAsk => 0,
                Kind::Extended | Kind::Phone => 1,
                _ => 3, // doesn't apply
            };
            h.extend_from_slice(&[0, 0x80, id, 0xA0, set, seq, 0, extended, 0, (extended != 0) as u8]);
        }
        h.resize(header, 0);
        if self.transfer(EP_COMMAND, [&h, body]) {
            Ok(seq)
        } else {
            Err(format!("command {cmd:x?} wasn't accepted"))
        }
    }

    /// Give a command that isn't answered.
    fn tell(&mut self, cmd: Cmd, body: &[u8]) -> Result<(), String> {
        self.send_command(cmd, body).map(|_| ())
    }

    /// Give a command and wait for the answer's contents.
    fn ask(&mut self, cmd: Cmd, body: &[u8]) -> Result<Vec<u8>, String> {
        let seq = self.send_command(cmd, body)?;
        let skip = if matches!(cmd, PATCH_LOCK | PATCH_FINISH) { EVENT_HEADER - 4 } else { EVENT_HEADER };
        let end = uptime_ms() + COMMAND_TIMEOUT_MS;
        while uptime_ms() < end {
            let Some(e) = self.receive() else {
                busy_wait_us(100);
                continue;
            };
            if e.len() < skip || e[29] != seq {
                continue;
            }
            let contents = &e[skip..];
            if cmd.0 == Kind::Unified {
                if contents.len() < 8 || contents[0] != cmd.1 {
                    continue; // about something else
                }
                match le32(contents, 4) {
                    0 => {}
                    status => return Err(format!("command {cmd:x?} failed with status {status}")),
                }
            }
            return Ok(contents.to_vec());
        }
        if self.running {
            self.crashed("doesn't answer");
        }
        Err(format!("no answer to command {cmd:x?}"))
    }

    /// The same where only the first byte of the answer matters.
    fn ask_result(&mut self, cmd: Cmd, body: &[u8]) -> Result<u8, String> {
        self.ask(cmd, body)?.first().copied().ok_or_else(|| "empty answer".into())
    }

    /// The firmware has to be started anew.
    fn crashed(&mut self, how: &str) {
        crate::klog!("{USB_ID}: the firmware {how}");
        self.running = false;
        self.scanning = false;
        self.restart_at = uptime_ms() + 100;
    }

    /// Look at what came in on both IN endpoints. Frames are put aside for the Wi-Fi layer and
    /// news is taken note of, until there is an answer to a command, which is returned.
    fn receive(&mut self) -> Option<Vec<u8>> {
        for n in 0..2 {
            for _ in 0..16 {
                let Some(mut d) = self.io.link.recv_on(n) else { break };
                if d.len() < 24 {
                    continue;
                }
                let head = le32(&d, 0);
                let len = (head & 0xFFFF) as usize;
                if len < 24 || len > d.len() {
                    continue;
                }
                d.truncate(len);
                match (head >> 27, head >> 16 & 0xF) {
                    (2 | 8, _) | (7, 1) => {
                        if let Some(f) = self.frame(&d) {
                            self.frames.push_back(f);
                            if self.frames.len() > 256 {
                                self.frames.pop_front();
                            }
                        }
                    }
                    (7, _) if d.len() >= EVENT_HEADER - 4 && self.is_answer(&d) => return Some(d),
                    _ => {} // about sent frames
                }
            }
        }
        None
    }

    /// Whether an event is the answer to a command; if not, note what it says.
    fn is_answer(&mut self, d: &[u8]) -> bool {
        let (id, seq, option) = (d[28], d[29], d[30]);
        if option & 1 << 2 != 0 {
            // tag, length; network, token, status, channel, sideband, band, width, two middles,
            // purpose, band of the MAC, reserved; how long
            if id == EVENT_ON_CHANNEL && d.len() >= EVENT_HEADER + 24 {
                self.granted = Some(le32(d, EVENT_HEADER + 20));
            }
            return false;
        }
        match id {
            EVENT_ANSWER => true,
            EVENT_SCAN_DONE => {
                self.scanning = false;
                false
            }
            EVENT_CRASH => {
                if self.running {
                    self.crashed("crashed");
                }
                false
            }
            // the Wi-Fi layer watches the access point's beacons itself
            EVENT_BEACON_LOSS | EVENT_SCHED_SCAN_DONE | EVENT_TX_DONE | EVENT_DEBUG | EVENT_LOW_POWER | EVENT_SIGNAL => false,
            _ => seq != 0,
        }
    }

    // ------------------------------------------------------------ power, reset, DMA
    /// Reset the Wi-Fi half of the chip (mt792xu_wfsys_reset).
    fn reset(&self) -> Result<(), String> {
        self.set32(USB_CFG0, USB_RX_FLUSH);
        if !self.wait32(USB_CFG0, USB_BUSY, 0, 1000) {
            crate::klog!("{USB_ID}: DMA is still busy ({:#010x}), resetting anyway", self.r32(USB_CFG0));
        }
        self.keep_endpoints();
        self.chip_w32(WIFI_RESET, self.chip_r32(WIFI_RESET) | WIFI_RESET_ALL);
        busy_wait_us(20);
        self.chip_w32(WIFI_RESET, self.chip_r32(WIFI_RESET) & !WIFI_RESET_ALL);
        self.chip_w32(USB_STATUS_SELECT, 0);
        for _ in 0..10 {
            if self.chip_r32(USB_STATUS) & WIFI_RESET_DONE != 0 {
                return Ok(());
            }
            busy_wait_us(50_000);
        }
        Err("the chip doesn't come out of its reset".into())
    }

    /// Don't reset the USB endpoints along with the rest (mt792xu_epctl_rst_opt).
    fn keep_endpoints(&self) {
        self.chip_w32(EP_RESET, self.chip_r32(EP_RESET) & !EP_RESET_ALL);
    }

    fn power_on(&self) -> Result<(), String> {
        let link = &self.io.link;
        self.io.request(|| link.control_write(TYPE_WIFI, REQ_POWER_ON, 0, 1, &[])).ok_or("the power-on request failed")?;
        if !self.wait32(MCU_STATE, MCU_POWERED, MCU_POWERED, 500) {
            return Err("the microcontroller doesn't power on".into());
        }
        Ok(())
    }

    /// Set up the path between USB and the chip's memory (mt792xu_dma_init).
    fn dma_init(&self) -> Result<(), String> {
        for (ring, at) in [(0, 0x080), (1, 0x0C0), (2, 0x100), (3, 0x140), (4, 0x180), (16, 0x280), (17, 0x2C0u32)] {
            self.rmw(DMA_TX_RING + 4 * ring, 0xFFFF_00FF, at << 16 | 4);
        }
        self.clr32(DMA_CFG, DMA_OMIT_RX_INFO);
        self.set32(DMA_CFG, DMA_OMIT_TX_INFO | DMA_OMIT_RX_INFO2 | DMA_FIRMWARE_DIRECT | DMA_TX_EN | DMA_RX_EN);
        // the scheduler: which queue belongs to which group, and what each group may take
        self.rmw(SCHED_REFILL, 0xFFFF_0000, 0xFFE0_0000);
        self.clr32(SCHED_PAGE, 1 << 16);
        self.rmw(SCHED_MAX_SIZE, 0x0FFF_0FFF, 1);
        for group in 0..16 {
            self.w32(SCHED_QUOTA + 4 * group, if group < 5 { 0xFFF << 16 | 3 } else { 0 });
        }
        for (i, map) in [0x3201_3201, 0x3201_3201, 0x5555_5444, 0x5555_5444].into_iter().enumerate() {
            self.w32(SCHED_QUEUE_MAP + 4 * i as u32, map);
        }
        self.w32(SCHED_ORDER, 0x7654_0132);
        self.w32(SCHED_ORDER + 4, 0xFEDC_BA98);
        self.set32(DMA_STATE, 1 << 1);

        // one frame per transfer
        self.clr32(USB_CFG0, USB_RX_FLUSH);
        self.set32(USB_CFG0, USB_RX_EN | USB_TX_EN | USB_RX_NO_PAD | USB_TICK_1US);
        self.rmw(USB_CFG1, 0xF_FFFF << 8, 50_000 << 8);
        self.set32(USB_CFG0, USB_TX_TIMEOUT_EN);
        self.clr32(USB_CFG0, 0xFFFF);
        self.clr32(USB_CFG1, 0xFF);

        // events come in where frames do
        if !self.wait32(DMA_CFG, DMA_RX_BUSY, 0, 10) {
            return Err("the receive DMA stays busy".into());
        }
        self.clr32(DMA_CFG, DMA_RX_EN);
        self.set32(DMA_HOST, DMA_EVENTS_ON_EP4);
        self.set32(DMA_CFG, DMA_RX_EN);
        self.keep_endpoints();
        Ok(())
    }

    // ------------------------------------------------------------ firmware
    /// Send a part of the firmware to where the chip was told to expect it.
    fn send_firmware(&mut self, data: &[u8]) -> Result<(), String> {
        for (i, piece) in data.chunks(PIECE).enumerate() {
            self.next_seq();
            if !self.transfer(EP_BEST_EFFORT, [piece, &[]]) {
                return Err(format!("firmware piece {i} wasn't accepted"));
            }
        }
        Ok(())
    }

    /// Announce `len` bytes for address `addr` (mt76_connac_mcu_init_download).
    fn announce(&mut self, addr: u32, len: u32, mode: u32) -> Result<(), String> {
        let cmd = if matches!(addr, 0x20_0000 | 0x90_0000) { PATCH_AT } else { LOAD_AT };
        let mut b = [0; 12];
        b[..4].copy_from_slice(&addr.to_le_bytes());
        b[4..8].copy_from_slice(&len.to_le_bytes());
        b[8..].copy_from_slice(&mode.to_le_bytes());
        self.ask(cmd, &b).map(|_| ())
    }

    /// Patch the chip's ROM, unless that has been done (mt76_connac2_load_patch).
    fn patch_rom(&mut self) -> Result<(), String> {
        match self.ask_result(PATCH_LOCK, &1u32.to_le_bytes())? {
            1 => {
                crate::klog!("{USB_ID}: the ROM is patched already");
                return Ok(());
            }
            2 => {}
            n => return Err(format!("the ROM can't be patched now ({n})")),
        }
        let done = self.send_patch();
        let released = self.ask_result(PATCH_LOCK, &0u32.to_le_bytes())?;
        done?;
        if released != 3 {
            return Err(format!("the ROM patch wasn't taken ({released})"));
        }
        Ok(())
    }

    fn send_patch(&mut self) -> Result<(), String> {
        const HEADER: usize = 96;
        const SECTION: usize = 64;
        const BAD: &str = "the ROM patch is damaged";
        let sections = be32(PATCH.get(..HEADER).ok_or(BAD)?, 44) as usize;
        for i in 0..sections {
            let s = PATCH.get(HEADER + i * SECTION..HEADER + (i + 1) * SECTION).ok_or(BAD)?;
            let [kind, at, _, addr, len, key] = [0, 4, 8, 12, 16, 20].map(|o| be32(s, o));
            if kind & 0xFFFF != 2 {
                return Err(BAD.into());
            }
            let data = PATCH.get(at as usize..at as usize + len as usize).ok_or(BAD)?;
            // how it is encrypted: not at all, with one of the chip's keys, or scrambled
            let mode = match key >> 24 {
                _ if key == u32::MAX => 0,
                1 => 1 | (key & 3) << 1 | 1 << 3,
                2 => 1 | 1 << 6 | 1 << 3,
                _ => 0,
            };
            self.announce(addr, len, 1 << 31 | mode)?;
            self.send_firmware(data)?;
        }
        self.ask(PATCH_FINISH, &[0; 4]).map(|_| ())
    }

    /// Load the firmware and start it (mt76_connac_mcu_send_ram_firmware).
    fn load_firmware(&mut self) -> Result<(), String> {
        const TRAILER: usize = 36;
        const REGION: usize = 40;
        const BAD: &str = "the firmware is damaged";
        let table_end = FIRMWARE.len().checked_sub(TRAILER).ok_or(BAD)?;
        let trailer = &FIRMWARE[table_end..];
        let regions = trailer[2] as usize;
        let table = table_end.checked_sub(regions * REGION).ok_or(BAD)?;
        let mut at = 0;
        let mut start = 0;
        for i in 0..regions {
            let r = &FIRMWARE[table + i * REGION..][..REGION];
            let (addr, len, flags) = (le32(r, 16), le32(r, 20), r[24] as u32);
            let data = FIRMWARE.get(at..at + len as usize).filter(|_| at + len as usize <= table).ok_or(BAD)?;
            at += len as usize;
            if flags & 1 << 6 != 0 {
                continue; // tables for the driver
            }
            if flags & 1 << 5 != 0 {
                start = addr;
            }
            let encrypted = if flags & 1 != 0 { 1 | 1 << 3 } else { 0 };
            let scrambled = if flags & 1 << 4 != 0 { 1 << 6 } else { 0 };
            self.announce(addr, len, 1 << 31 | encrypted | scrambled | flags & 6)?;
            self.send_firmware(data)?;
        }
        let mut b = [0; 8];
        b[0] = (start != 0) as u8; // not at the usual address
        b[4..].copy_from_slice(&start.to_le_bytes());
        self.ask(START, &b)?;
        if !self.wait32(MCU_STATE, MCU_READY, MCU_READY, 1500) {
            return Err(format!("the firmware doesn't start (state {:#x})", self.r32(MCU_STATE)));
        }
        let text = |range| String::from_utf8_lossy(&trailer[range]).trim_matches(['\0', '_', ' ']).into();
        let (version, date): (String, String) = (text(7..17), text(17..31));
        crate::klog!("{USB_ID}: firmware {version} of {date} runs");
        Ok(())
    }

    /// What the chip can do (mt7921_mcu_get_nic_capability).
    fn read_capabilities(&mut self) -> Result<(), String> {
        let d = self.ask(CAPABILITIES, &[])?;
        if d.len() < 4 {
            return Err("the chip doesn't say what it can do".into());
        }
        let mut rest = &d[4..];
        for _ in 0..u16::from_le_bytes([d[0], d[1]]) {
            if rest.len() < 8 {
                break;
            }
            let (kind, len) = (le32(rest, 0), le32(rest, 4) as usize);
            let Some(v) = rest[8..].get(..len) else { break };
            match kind {
                7 if len >= 6 => self.mac.copy_from_slice(&v[..6]),
                // 11n, 11ac, 5 GHz, width, antennas, both bands at once, 4 of coding, bands
                8 if len >= 11 => {
                    if (1..=4).contains(&v[4]) {
                        self.antennas = (1 << v[4]) - 1;
                    }
                    self.bands = Bands { ghz2: v[10] & 1 != 0, ghz5: v[10] & 2 != 0 };
                }
                _ => {}
            }
            rest = &rest[8 + len..];
        }
        if !self.bands.ghz2 && !self.bands.ghz5 {
            return Err("the chip has no usable band".into());
        }
        Ok(())
    }

    /// A setting by name (mt76_connac_mcu_chip_config).
    fn configure(&mut self, setting: &str) -> Result<(), String> {
        let mut b = [0; 328];
        b[8..8 + setting.len()].copy_from_slice(setting.as_bytes());
        self.tell(CHIP_CONFIG, &b)
    }

    // ------------------------------------------------------------ MAC
    /// Forget what was counted about a station (mt7921_mac_wtbl_update).
    fn clear_station(&self, station: u32) {
        self.rmw(STATION_UPDATE, 0x3FF, station | 1 << 12);
        self.wait32(STATION_UPDATE, 1 << 31, 0, 5);
    }

    /// mt7921_mac_init, except that received frames are left as they are.
    fn mac_init(&mut self) -> Result<(), String> {
        self.rmw(RX_SPLIT1, 0x1FFF << 3, 1536 << 3); // longest frame, in units of 8 bytes
        self.clr32(RX_SPLIT0, RX_SPLIT_AMSDU | RX_TO_ETHERNET);
        for i in 0..STATIONS {
            self.clear_station(i);
        }
        for band in [0, BAND] {
            self.rmw(TMAC_DELIMITER + band, 0x3F, 0x3F);
            self.set32(TMAC_DELIMITER + band, 3 << 17);
            self.set32(RMAC_TIME + band, 1 << 30);
            self.set32(RMAC_AIRTIME + band, 1 << 30);
            self.set32(MIB_CTRL + band, 1 << 8);
            self.set32(MIB_CTRL + band, 1 << 9);
            self.rmw(MAC_DMA + band, 0x1FFF << 3, 1536 << 3);
            self.clr32(MAC_DMA + band, 1 << 23);
            // measure every frame's signal, not an average
            self.rmw(RESPONSE_SIGNAL + band, 3 << 30 | 3 << 24, 3 << 24);
        }
        // announce frames from this length on (which none has)
        let mut b = [1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0];
        b[4..8].copy_from_slice(&0x92Bu32.to_le_bytes());
        self.ask(SET_PROTECTION, &b).map(|_| ())
    }

    /// Which channels there are, and where to only listen: the rules that hold everywhere
    /// (mt76_connac_mcu_set_channel_domain).
    fn set_channel_list(&mut self) -> Result<(), String> {
        let (n2, n5) = (if self.bands.ghz2 { CHANNELS_2G.len() } else { 0 }, if self.bands.ghz5 { CHANNELS_5G.len() } else { 0 });
        let mut b = Vec::from([b'0', b'0', 0, 0, 0, 3, 3, 0, n2 as u8, n5 as u8, 0, 0]);
        for &ch in CHANNELS_2G[..n2].iter().chain(&CHANNELS_5G[..n5]) {
            let flags = match ch {
                1..=11 => 0,
                52..=144 => LISTEN_FIRST | RADAR,
                _ => LISTEN_FIRST,
            };
            b.extend_from_slice(&[ch, 0, 0, 0]);
            b.extend_from_slice(&flags.to_le_bytes());
        }
        self.tell(CHANNEL_LIST, &b)
    }

    /// Limit the transmit power (mt76_connac_mcu_set_rate_txpower): for each channel, a limit for
    /// each of 161 rates and widths.
    fn set_power(&mut self) -> Result<(), String> {
        let last = if self.bands.ghz5 { POWER_5G[47] } else { POWER_2G[13] };
        for five in [false, true] {
            if !(if five { self.bands.ghz5 } else { self.bands.ghz2 }) {
                continue;
            }
            let mut limits = [POWER_LIMIT; 161];
            if five {
                limits[..4].fill(127); // no 802.11b here
            }
            for width in 0..4 {
                limits[29 + 12 * width + 10..][..2].fill(127); // 11ac has only 10 rates
            }
            let channels = if five { &POWER_5G[..] } else { &POWER_2G[..] };
            for batch in channels.chunks(8) {
                let mut b = Vec::from([0, 0, 0, 0, batch.len() as u8, 1 + five as u8, batch.ends_with(&[last]) as u8, 0, b'0', b'0']);
                b.resize(44, 0);
                for &ch in batch {
                    b.push(ch);
                    b.extend_from_slice(&limits);
                }
                self.tell(RATE_POWER, &b)?;
                // a command with an answer, so that they don't overrun its buffers
                let mut b = [0; 8];
                b[..4].copy_from_slice(&PSE.to_le_bytes());
                self.ask(READ_REGISTER, &b)?;
            }
        }
        Ok(())
    }

    /// Start the MAC and introduce ourselves (__mt7921_start, mt7921_add_interface).
    fn start_mac(&mut self) -> Result<(), String> {
        self.ask(MAC_ENABLE, &[1, 0, 0, 0])?;
        self.set_channel_list()?;
        // the first channel of the highest band, 20 MHz wide, with all antennas
        let first = if self.bands.ghz5 { CHANNELS_5G[0] } else { CHANNELS_2G[0] };
        let mut b = [0; 76];
        b[..5].copy_from_slice(&[first, first, 0, self.antennas.count_ones() as u8, self.antennas]);
        b[10] = self.bands.ghz5 as u8;
        self.ask(SET_RX_PATH, &b)?;
        self.set_power()?;
        for a in 0..4 {
            self.r32(MIB_AGG_COUNTERS[0] + 4 * a);
            self.r32(MIB_AGG_COUNTERS[1] + 4 * a);
        }
        for a in MIB_COUNTERS {
            self.r32(a);
        }
        self.set32(RMAC_TIME, 1 << 31);
        self.set32(RMAC_AIRTIME, 1 << 31);

        let mut b = Vec::from([0; 4]);
        let mut me = [1, 0, 0, 0, 0, 0, 0, 0];
        me[2..].copy_from_slice(&self.mac);
        element(&mut b, 0, &me);
        self.ask(DEVICE, &b)?;
        self.describe_network(false, false)?;
        self.clear_station(STATION_SELF as u32);
        // receive only what is for us
        self.set_filter(1 << 31, 0, 0)
    }

    /// mt7921_mcu_set_rxfilter: either set the whole filter, or clear (2) or set (1) some bits.
    fn set_filter(&mut self, filter: u32, change: u8, bits: u32) -> Result<(), String> {
        let mut b = [0; 68];
        b[4] = if filter != 0 { 1 } else { 2 };
        b[8..12].copy_from_slice(&filter.to_le_bytes());
        b[12..16].copy_from_slice(&bits.to_le_bytes());
        b[16] = change;
        self.tell(RX_FILTER, &b)
    }

    // ------------------------------------------------------------ the network
    /// Tell the firmware about the network (mt76_connac_mcu_uni_add_bss): `joined` or left. When
    /// it isn't `known`, only introduce the interface (mt76_connac_mcu_uni_add_dev).
    fn describe_network(&mut self, known: bool, joined: bool) -> Result<(), String> {
        let n = self.network.clone().unwrap_or_default();
        let five = is_5ghz(n.channel);
        let station = if known { STATION_SELF } else { 0 };
        let mut c = Vec::from([1, 0, 0, 0]);
        c.extend_from_slice(&0x1_0001u32.to_le_bytes()); // we are a station
        c.extend_from_slice(&[!(known && joined) as u8, 0]);
        c.extend_from_slice(if known && joined { &n.bssid } else { &[0; 6] });
        c.extend_from_slice(&[station, 0]);
        if known {
            c.extend_from_slice(&n.beacon_interval.to_le_bytes());
            c.push(1); // which beacons announce broadcasts: we don't sleep, so it doesn't matter
            // what we could do: 802.11a, n, ac, ax or b, g, n, ax
            c.push(if five { 0xB1 } else { 0x4E });
        } else {
            c.extend_from_slice(&[0; 4]);
        }
        c.extend_from_slice(&[station, 0]);
        c.extend_from_slice(&[if !known { 0 } else if five { 0x78 } else { 0x53 }, 0, 0, 0]); // the same as another list
        let mut b = Vec::from([0; 4]);
        element(&mut b, 0, &c);
        if known {
            element(&mut b, 15, &[0; 4]); // without quality of service
        }
        self.ask(NETWORK, &b)?;
        if !known {
            return Ok(());
        }
        // the channel: 20 MHz wide
        let mut b = Vec::from([0; 4]);
        element(&mut b, 2, &[n.channel, n.channel, 0, 0, self.antennas.count_ones() as u8, self.antennas, 1, 0, 0, five as u8, 0, 0]);
        self.ask(NETWORK, &b).map(|_| ())
    }

    /// Set up, or remove, an entry of the station table (mt76_connac_mcu_sta_cmd): the access
    /// point's or our own. `new`: the access point's, before we are associated.
    fn describe_station(&mut self, station: u8, present: bool, new: bool) -> Result<(), String> {
        let n = self.network.clone().unwrap_or_default();
        let ap = station == STATION_AP;
        let address = if ap { 0 } else { NO_ADDRESS };
        let mut b = Vec::from([0, station, 0, 0, 1, address, 0, 0]);
        let mut elements = 1;
        if ap {
            let mut c = Vec::from(0x1_0002u32.to_le_bytes()); // it is an access point
            c.extend_from_slice(&[if present { 2 } else { 0 }, 0]);
            c.extend_from_slice(&n.aid.to_le_bytes());
            c.extend_from_slice(&n.bssid);
            c.extend_from_slice(&[1 | ((present && new) as u8) << 1, 0]);
            element(&mut b, 0, &c);
            elements += 1;
        }
        if ap && present {
            let five = is_5ghz(n.channel);
            let mut c = Vec::from(n.basic.to_le_bytes());
            let signal = (n.signal as i16 * 2 + 220).clamp(0, 220) as u8;
            c.extend_from_slice(&[if five { 8 } else { 3 }, 0, 0, signal, 0, 0]); // 802.11a, or b and g
            element(&mut b, 0x15, &c);
            let rates = if five { n.rates << 6 } else { (n.rates >> 4) << 6 | n.rates & 0xF };
            let mut c = Vec::from(rates.to_le_bytes());
            c.resize(12, 0); // and no 802.11n ones
            element(&mut b, 1, &c);
            element(&mut b, 7, &[0, 0, 0, 0, if new { 0 } else { 2 }, 0, 0, 0]);
            elements += 3;
        }
        // the hardware's own table
        let mut c = Vec::from([station, 1, 0, 0, 0, 0, 0, 0]);
        if present {
            c[2] = 3 + ap as u8;
            let mut e = Vec::from(n.bssid);
            e.extend_from_slice(&[address, 0, 0, 0, 0, 0]);
            e.extend_from_slice(&(if ap { n.aid } else { 0 }).to_le_bytes());
            e.extend_from_slice(&[0; 2]);
            element(&mut c, 0, &e);
            element(&mut c, 1, &[0, 1, 1, 1, 0, 0, 0, 0]); // which addresses to compare
            element(&mut c, 6, &[1, 0, 1, 0]); // leave its frames as they are
            if ap {
                element(&mut c, 13, &[0; 4]);
            }
        }
        element(&mut b, 13, &c);
        b[2] = elements;
        self.ask(STATION, &b).map(|_| ())
    }

    /// Waiting times for the band and the network's slot time (mt792x_mac_set_timeing).
    fn set_timing(&self) {
        let (five, short) = self.network.as_ref().map_or((false, true), |n| (is_5ghz(n.channel), n.short_slot));
        self.set32(ARBITER, ARBITER_OFF);
        self.w32(TMAC_CCK_TIMEOUT, 48 << 16 | 231);
        self.w32(TMAC_OFDM_TIMEOUT, 28 << 16 | 60);
        let (sifs, slot) = (if five { 16 } else { 10 }, if short { 9 } else { 20u32 });
        self.w32(TMAC_SPACING, 360 | 2 << 10 | sifs << 16 | slot << 24);
        self.rmw(AGG_CTRL, 0x3FFF, if short || five { 0x49 } else { 0x03 });
        self.clr32(ARBITER, ARBITER_OFF);
    }

    /// Random waiting before sending, by the rules of a network without quality of service
    /// (mt7921_mcu_set_tx): the same for all four queues.
    fn set_channel_access(&mut self) -> Result<(), String> {
        let mut b = Vec::new();
        for _ in 0..4 {
            for v in [15u16, 1023, 0, 2, 0] {
                b.extend_from_slice(&v.to_le_bytes());
            }
        }
        b.extend_from_slice(&[0; 4]);
        self.tell(CHANNEL_ACCESS, &b)
    }

    /// Let every beacon through, as the Wi-Fi layer watches them, and don't sleep between them
    /// (mt7921_mcu_set_beacon_filter).
    fn hear_beacons(&mut self) -> Result<(), String> {
        self.tell(POWER_SAVE_OFF, &[0; 4])?;
        self.set_filter(0, 2, 1 << 11)
    }

    /// Have the firmware remain on the network's channel (mt7921_set_roc), if it doesn't for long
    /// enough to get an answer to what is about to be sent.
    fn stay(&mut self) {
        let Some(ch) = self.network.as_ref().map(|n| n.channel) else { return };
        if self.stay.as_ref().is_some_and(|s| uptime_ms() + STAY_LEFT_MS < s.until) || !self.running {
            return;
        }
        self.move_on();
        self.token = self.token.wrapping_add(1);
        self.granted = None;
        let mut c = Vec::from([0, self.token, ch, 0, 1 + is_5ghz(ch) as u8, 0, ch, 0, 0, ch, 0, 0]);
        c.extend_from_slice(&STAY_MS.to_le_bytes());
        c.extend_from_slice(&[0xFF, 0, 0, 0]);
        let mut b = Vec::from([0; 4]);
        element(&mut b, 0, &c);
        if let Err(e) = self.tell(REMAIN, &b) {
            crate::klog!("{USB_ID}: {e}");
            return;
        }
        self.stay = Some(Stay { token: self.token, until: uptime_ms() + 1000 });
        let end = uptime_ms() + 1000;
        while uptime_ms() < end {
            self.receive();
            if let Some(ms) = self.granted.take() {
                self.stay = Some(Stay { token: self.token, until: uptime_ms() + ms.min(10_000) as u64 });
                return;
            }
            busy_wait_us(100);
        }
        crate::klog!("{USB_ID}: the firmware doesn't go to channel {ch}");
        self.move_on();
    }

    /// The firmware may leave the channel, or needn't be held there any more (mt7921_abort_roc).
    fn move_on(&mut self) {
        let Some(s) = self.stay.take() else { return };
        let mut b = Vec::from([0; 4]);
        element(&mut b, 1, &[0, s.token, 0xFF, 0, 0, 0, 0, 0]);
        if let Err(e) = self.tell(REMAIN, &b) {
            crate::klog!("{USB_ID}: {e}");
        }
    }

    fn join(&mut self, bss: &Bss) -> Result<(), String> {
        if self.network.is_some() {
            self.leave()?;
        }
        self.network = Some(Network::new(bss));
        self.clear_station(STATION_AP as u32);
        self.describe_station(STATION_AP, true, true)?;
        self.stay();
        Ok(())
    }

    fn joined(&mut self, aid: u16) -> Result<(), String> {
        if let Some(n) = self.network.as_mut() {
            n.aid = aid;
        }
        self.associated = true;
        self.describe_network(true, true)?;
        self.clear_station(STATION_AP as u32);
        self.describe_station(STATION_AP, true, false)?;
        self.set_timing();
        self.set_channel_access()?;
        self.describe_station(STATION_SELF, true, false)?;
        self.hear_beacons()
    }

    fn leave(&mut self) -> Result<(), String> {
        self.associated = false;
        self.move_on();
        self.describe_station(STATION_AP, false, false)?;
        self.clear_station(STATION_AP as u32);
        self.describe_network(true, false)?;
        self.network = None;
        self.describe_station(STATION_SELF, true, false)?;
        self.hear_beacons()
    }

    /// Start a scan of all channels (mt76_connac_mcu_hw_scan). With `ssid`, also ask for that
    /// network by name, as it may be hidden.
    fn scan(&mut self, ssid: &str) -> Result<(), String> {
        self.scan_seq = (self.scan_seq + 1) & 0x7F;
        let mut b = [0; 1186];
        let name = &ssid.as_bytes()[..ssid.len().min(32)];
        // actively, two requests per channel; every network, or also the named one; dwell in parts
        b[..8].copy_from_slice(&[self.scan_seq, 0, 1, if name.is_empty() { 1 } else { 4 }, !name.is_empty() as u8, 2, 1 << 5, 1]);
        b[8] = name.len() as u8;
        b[12..12 + name.len()].copy_from_slice(name);
        let mut channels = Vec::new();
        if self.bands.ghz2 {
            channels.extend(CHANNELS_2G.map(|ch| [1, ch]));
        }
        if self.bands.ghz5 {
            channels.extend(CHANNELS_5G.map(|ch| [2, ch]));
        }
        // these channels: 32 here and the others further down
        let first = channels.len().min(32);
        b[158] = 4;
        b[159] = first as u8;
        b[826] = (channels.len() - first) as u8;
        for (i, ch) in channels.into_iter().enumerate() {
            let at = if i < 32 { 160 + 2 * i } else { 830 + 2 * (i - 32) };
            b[at..at + 2].copy_from_slice(&ch);
        }
        // what the requests say about us: our rates
        let ies = [1, 8, 0x02, 0x04, 0x0B, 0x16, 0x0C, 0x12, 0x18, 0x24, 50, 4, 0x30, 0x48, 0x60, 0x6C];
        b[224] = ies.len() as u8;
        b[226..226 + ies.len()].copy_from_slice(&ies);
        b[1110..1116].fill(0xFF);
        self.tell(SCAN, &b)?;
        self.scanning = true;
        Ok(())
    }

    // ------------------------------------------------------------ start
    fn bring_up(&mut self) -> Result<(), String> {
        let id = self.r32(CHIP_ID);
        self.rev = id << 16 | self.r32(CHIP_REV) & 0xFF;
        self.check()?;
        if id != 0x7961 {
            return Err(format!("this isn't an MT7921AU (chip {id:#x})"));
        }
        if self.io.link.out_endpoints() < 6 || self.io.link.in_endpoints() < 2 {
            return Err("bulk endpoints are missing".into());
        }
        // still running from before a restart of the PC, or from Windows
        if self.r32(MCU_STATE) & MCU_READY != 0 {
            crate::klog!("{USB_ID}: the chip was running, resetting it");
            self.reset()?;
        }
        self.power_on()?;
        if !self.receiving {
            self.io.link.rx_start_on(0);
            self.io.link.rx_start_on(1);
            self.receiving = true;
        }
        self.dma_init()?;
        self.check()?;
        crate::klog!("{USB_ID}: chip {:#010x} powered on", self.rev);

        self.w32(MCU_MODE, 0);
        self.set32(USB_TX_SELECT, USB_TX_FIRMWARE);
        self.patch_rom()?;
        self.load_firmware()?;
        self.read_capabilities()?;
        self.configure("DowngradeTxStreamTemp 105 115")?; // one antenna when it gets this hot (°C)
        self.tell(LOG_TO_HOST, &[1, 0, 0, 0])?;
        self.clr32(USB_TX_SELECT, USB_TX_FIRMWARE);
        mtusb::check_mac(&mut self.mac, USB_ID);
        self.ask(USE_EFUSE, &[0, 1, 0, 0])?;
        self.mac_init()?;
        self.configure("KeepFullPwr 1")?;
        self.check()?;
        crate::klog!(
            "{USB_ID}: address {}, {} antenna(s), {}",
            crate::net::fmt_mac(self.mac),
            self.antennas.count_ones(),
            match self.bands {
                Bands { ghz2: true, ghz5: true } => "2.4 and 5 GHz",
                Bands { ghz5: true, .. } => "5 GHz",
                _ => "2.4 GHz",
            }
        );
        self.start_mac()?;
        self.check()?;
        self.running = true;
        crate::klog!("{USB_ID}: ready");
        Ok(())
    }

    /// Start the firmware anew after it failed. The Wi-Fi layer notices that the connection is
    /// gone and joins again.
    fn restart(&mut self) {
        if self.running || self.restarts >= RESTARTS || uptime_ms() < self.restart_at || self.io.dead() {
            return;
        }
        self.restarts += 1;
        self.restart_at = uptime_ms() + RESTART_MS;
        self.network = None;
        self.associated = false;
        self.stay = None;
        crate::klog!("{USB_ID}: restarting it (try {} of {RESTARTS})", self.restarts);
        if let Err(e) = self.bring_up() {
            crate::klog!("{USB_ID}: restart failed: {e}");
        }
    }

    // ------------------------------------------------------------ frames
    /// Send a frame (mt76_connac2_mac_write_txwi). Management, broadcast and handshake frames go
    /// out at the lowest rate; for the rest the firmware picks one.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 || !self.running {
            return false;
        }
        let (kind, subtype) = (f[0] >> 2 & 3, f[0] >> 4);
        let bmc = f[4] & 1 != 0;
        let data = kind == 2 && subtype & 4 == 0;
        let eapol = data && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let to_ap = self.network.as_ref().is_some_and(|n| f[4..10] == n.bssid);
        if kind == 0 && to_ap && !self.associated {
            self.stay(); // it is about to be answered
        }
        let fixed = kind != 2 || bmc || eapol || !self.associated;
        // disassociation and action frames wait their turn among data
        let (queue, ep) = match (kind, subtype) {
            (0, 10 | 13) => (3, EP_VOICE),
            _ if data => (1, EP_BEST_EFFORT),
            _ => (16, EP_MANAGEMENT),
        };
        let header = mtusb::header_len(f);
        let tid = match subtype & 8 {
            _ if !data => 7, // the highest priority
            0 => 0,
            _ => f[header - 2] as u32 & 7,
        };
        let station = if to_ap { STATION_AP } else { STATION_SELF } as u32;
        let what = (kind as u32) << 4 | subtype as u32;
        let mut words = [0u32; TXD / 4];
        words[0] = (f.len() + TXD) as u32 | 1 << 23 | queue << 25;
        words[1] = 1 << 31 | tid << 20 | 2 << 16 | (header as u32 / 2) << 11 | station;
        words[2] = what | (bmc as u32) << 10;
        words[3] = 15 << 11 | bmc as u32; // tries, and whether to do without an acknowledgement
        words[5] = !bmc as u32; // no report about it, please
        if fixed {
            let rate = self.network.as_ref().map_or(RATES[if self.bands.ghz5 { 4 } else { 0 }].1, |n| n.lowest_rate());
            words[2] |= 1 << 31 | 1 << 13;
            words[3] |= 1 << 28;
            words[6] = 1 << 2 | (rate as u32) << 16;
            // which antennas: "both" has a number of its own
            words[7] = match self.antennas {
                1 => 0,
                2 => 1,
                _ => 24,
            } << 11;
        }
        words[8] = what;
        let mut txd = [0; TXD];
        for (b, w) in txd.chunks_exact_mut(4).zip(words) {
            b.copy_from_slice(&w.to_le_bytes());
        }
        self.transfer(ep, [&txd, f])
    }

    /// Take a received frame out from behind its descriptor (mt7921_mac_fill_rx).
    fn frame(&self, d: &[u8]) -> Option<(Vec<u8>, i8, u16)> {
        let word = |i: usize| d.get(4 * i..4 * i + 4).map(|_| le32(d, 4 * i));
        let (flags, layout, channel) = (word(1)?, word(2)?, word(3)? >> 8 & 0xFF);
        // damaged; from the MAC's second band
        if flags & (1 << 25 | 1 << 27 | 1 << 28) != 0 || !self.running {
            return None;
        }
        // damaged in other ways; made into an Ethernet frame
        if layout & (1 << 13 | 1 << 23 | 1 << 24) != 0 || channel == 0 || channel > 180 {
            return None;
        }
        // optional groups of words follow: header fields, encryption, time, and the radio's
        let mut at = 6;
        for (bit, words) in [(14, 4), (11, 4), (12, 2)] {
            if flags & 1 << bit != 0 {
                at += words;
            }
        }
        let mut signal = -75; // if it isn't told
        if flags & 1 << 13 != 0 {
            let mut levels = word(at + 1)?;
            at += 2;
            if flags & 1 << 15 != 0 {
                levels = word(at + 6)?;
                at += 18;
            }
            signal = self.signal(levels);
        }
        let f = d.get(4 * at + 2 * (layout as usize >> 14 & 3)..)?;
        if f.len() < 10 {
            return None;
        }
        Some((f.to_vec(), signal, chan_to_freq(channel as u8)))
    }

    /// Signal strength in dBm from the antennas' readings, a byte each (mt76_rx_signal).
    fn signal(&self, levels: u32) -> i8 {
        let mut signal = -128i32;
        for i in 0..4 {
            let v = ((levels >> (8 * i) & 0xFF) as i32 - 220) >> 1;
            if self.antennas >> i & 1 == 0 || v > 0 {
                continue;
            }
            let (high, low) = (signal.max(v), signal.min(v));
            signal = high
                + match high - low {
                    0 => 3,
                    1..=2 => 2,
                    3..=6 => 1,
                    _ => 0,
                };
        }
        signal.clamp(-120, 0) as i8
    }
}

struct Radio {
    card: Card,
}

impl Radio {
    /// Log what went wrong; the Wi-Fi layer notices by itself when joining gets nowhere.
    fn log(r: Result<(), String>, what: &str) -> bool {
        if let Err(e) = &r {
            crate::klog!("{USB_ID}: {what}: {e}");
        }
        r.is_ok()
    }
}

impl WifiHw for Radio {
    fn mac(&self) -> [u8; 6] {
        self.card.mac
    }
    fn bands(&self) -> Bands {
        self.card.bands
    }
    /// The firmware changes channels: for scans, and when told which network to join.
    fn set_channel(&mut self, _freq: u16) {}
    fn tx(&mut self, frame: &[u8]) -> bool {
        self.card.send(frame)
    }
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool {
        if self.card.frames.is_empty() {
            self.card.receive();
        }
        match self.card.frames.pop_front() {
            Some((frame, signal, freq)) => {
                f(&frame, signal, freq);
                true
            }
            None => false,
        }
    }
    fn hw_scan(&mut self, ssid: &str) -> bool {
        // always "true": there is no other way to scan with this chip
        if self.card.running {
            Radio::log(self.card.scan(ssid), "scanning");
        }
        true
    }
    fn scanning(&self) -> bool {
        self.card.scanning
    }
    fn prepare(&mut self, bss: &Bss) {
        Radio::log(self.card.join(bss), "getting ready to join");
    }
    fn associated(&mut self, _bss: &Bss, aid: u16) {
        Radio::log(self.card.joined(aid), "joining");
    }
    fn disconnected(&mut self) {
        if self.card.network.is_some() && self.card.running {
            Radio::log(self.card.leave(), "leaving");
        }
        self.card.network = None;
        self.card.associated = false;
    }
    /// Encryption stays with the Wi-Fi layer. But keys mean that the handshake is over, so the
    /// firmware needn't be held on the channel any more.
    fn set_key(&mut self, _k: &HwKey) -> bool {
        self.card.move_on();
        false
    }
    fn poll(&mut self) {
        let c = &mut self.card;
        c.receive();
        if c.stay.as_ref().is_some_and(|s| uptime_ms() >= s.until) {
            c.move_on();
        }
        c.restart();
    }
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it). Runs outside the
/// USB controller's lock and takes a few seconds, most of them for the firmware.
pub fn start_usb(link: UsbLink, name: &str) -> Result<(), String> {
    crate::klog!(
        "{USB_ID}: {name} ({:04x}:{:04x}), {} bulk OUT endpoint(s), {}",
        link.vid,
        link.pid,
        link.out_endpoints(),
        link.speed_name()
    );
    let t = uptime_ms();
    let mut card = Card::new(link);
    if let Err(first) = card.bring_up() {
        // a fresh start often helps; it begins with a reset, as the chip is powered on by now
        crate::klog!("{USB_ID}: {first}; trying once more");
        if card.io.dead() || card.io.errors() != 0 {
            return Err(first);
        }
        if let Err(e) = card.bring_up() {
            crate::klog!("{USB_ID}: start failed: {e}");
            return Err(e);
        }
    }
    crate::klog!("{USB_ID}: started in {} ms", uptime_ms() - t);
    crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
    Ok(())
}
