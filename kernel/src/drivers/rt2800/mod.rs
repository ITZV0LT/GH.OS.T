//! Ralink's 802.11n USB chips, the "RT2800" family: RT2870, RT2770, RT3070 (TP-Link TL-WN727N v1-v3
//! and countless cheap sticks), RT3071, RT3072, RT3370, RT3572, RT3573, RT5370, RT5372 and RT5572.
//! All have the same MAC; what differs is the radio, which is programmed here for each of them.
//! The RT2770/RT2870 with a dual-band radio, the RT3572, RT3573 and RT5572 also do 5 GHz.
//!
//! Written for GH.OS.T following OpenBSD's run(4) driver, which served as the reference for the
//! firmware download, register setup, calibration and descriptors. It is used under its licence:
//!
//!   Copyright (c) 2008-2010 Damien Bergamini <damien.bergamini@free.fr>
//!   Copyright (c) 2013-2014 Kevin Lo
//!
//!   Permission to use, copy, modify, and distribute this software for any purpose with or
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
//! Ralink's firmware (rt2870.bin, redistributable) is built in. Frames go out at legacy rates in
//! 20 MHz channels, like in GH.OS.T's other drivers; scanning, joining and encryption are the
//! Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

mod tables;

use super::mtusb::{self, MediatekUsb};
use super::rtw88::{chan_to_freq, freq_to_chan};
use super::xhci::UsbLink;
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use tables::*;

/// Firmware built into the driver (fetched by tools/firmware, Ralink redistribution licence): two
/// images of 4 KiB, the first for the RT2860, RT2872 and RT3070, the second for all others.
static FIRMWARE: &[u8] = include_bytes!("../../../firmware/rt2870.bin");
const FW_SIZE: usize = 4096;

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "rt2800usb";

// ---------------------------------------------------------------- registers
const OPT_14: u32 = 0x0114;
const WPDMA_GLO_CFG: u32 = 0x0208;
const WMM_AIFSN_CFG: u32 = 0x0214;
const WMM_CWMIN_CFG: u32 = 0x0218;
const WMM_CWMAX_CFG: u32 = 0x021C;
const WMM_TXOP0_CFG: u32 = 0x0220;
const WMM_TXOP1_CFG: u32 = 0x0224;
const GPIO_CTRL: u32 = 0x0228;
const USB_DMA_CFG: u32 = 0x02A0;
const US_CYC_CNT: u32 = 0x02A4;
const SYS_CTRL: u32 = 0x0400;
const HOST_CMD: u32 = 0x0404;
/// The radio's registers, on the RT3070 and later chips.
const RF_CSR: u32 = 0x0500;
const EFUSE_CTRL: u32 = 0x0580;
/// The efuse's four data words, the lowest addresses in the last one.
const EFUSE_DATA: [u32; 4] = [0x059C, 0x0598, 0x0594, 0x0590];
const LDO_CFG0: u32 = 0x05D4;
const GPIO_SWITCH: u32 = 0x05DC;
const DEBUG_INDEX: u32 = 0x05E8;
const ASIC_VER_ID: u32 = 0x1000;
const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_ADDR: u32 = 0x1008;
const MAC_BSSID: u32 = 0x1010;
const MAX_LEN_CFG: u32 = 0x1018;
/// The radio's registers, on the first chips.
const RF_CSR_CFG0: u32 = 0x1020;
const BKOFF_SLOT_CFG: u32 = 0x1104;
const BCN_TIME_CFG: u32 = 0x1114;
const MAC_STATUS: u32 = 0x1200;
/// Per-rate transmit power, five registers.
const TX_PWR_CFG: u32 = 0x1314;
const TX_PIN_CFG: u32 = 0x1328;
const TX_BAND_CFG: u32 = 0x132C;
const TX_SW_CFG0: u32 = 0x1330;
const TX_SW_CFG1: u32 = 0x1334;
const TX_SW_CFG2: u32 = 0x1338;
const TXOP_CTRL_CFG: u32 = 0x1340;
const HT_FBK_CFG1: u32 = 0x1358;
const LG_FBK_CFG0: u32 = 0x135C;
const LG_FBK_CFG1: u32 = 0x1360;
const RX_FILTER: u32 = 0x1400;
const AUTO_RSP_CFG: u32 = 0x1404;
const LEGACY_BASIC_RATE: u32 = 0x1408;
const TXOP_HLDR_ET: u32 = 0x1608;
/// Stations' addresses, 8 bytes each.
const WCID_ENTRY: u32 = 0x1800;
const FW_BASE: u32 = 0x3000;
const WCID_ATTR: u32 = 0x6800;
const SHARED_KEYS: u32 = 0x6C00;
const SHARED_KEY_MODE: u32 = 0x7000;
const H2M_MAILBOX: u32 = 0x7010;
const H2M_MAILBOX_CID: u32 = 0x7014;
const H2M_MAILBOX_STATUS: u32 = 0x701C;
const H2M_INTSRC: u32 = 0x7024;
const H2M_BBPAGENT: u32 = 0x7028;

const DMA_BUSY: u32 = 1 << 3 | 1 << 1;
const DMA_ENABLE: u32 = 1 << 2 | 1;
const DMA_WRITE_BACK: u32 = 1 << 6;
const USB_TX_EN: u32 = 1 << 23;
const USB_RX_EN: u32 = 1 << 22;
const USB_RX_AGG_EN: u32 = 1 << 21;
const MCU_READY: u32 = 1 << 7;
const PME_OEN: u32 = 1 << 13;
const MAC_RX_EN: u32 = 1 << 3;
const MAC_TX_EN: u32 = 1 << 2;
const RF_KICK: u32 = 1 << 17;
const RF_WRITE: u32 = 1 << 16;
const SEL_EFUSE: u32 = 1 << 31;
const CRYSTAL_40MHZ: u32 = 1 << 31;
const MAILBOX_BUSY: u32 = 1 << 24;
/// Beacon clock: count, raise beacon interrupts, follow the access point's clock.
const TSF_FOLLOW: u32 = 1 << 16 | 1 << 19 | 1 << 17;
const TSF_OFF: u32 = 1 << 20 | 1 << 19 | 1 << 16;
/// Received frames to drop: damaged ones, unicast to others, duplicates, control frames.
const RX_DROP: u32 = 0x1_7F97;

// commands for the microcontroller
const CMD_LEDS: u8 = 0x50;
const CMD_LED1: u8 = 0x52;
const CMD_RF_RESET: u8 = 0x72;
const CMD_ANTENNA: u8 = 0x73;
const CMD_FREQ_OFFSET: u8 = 0x74;
const LED_RADIO: u16 = 1 << 13;
const LED_LINK_2GHZ: u16 = 1 << 14;
const LED_LINK_5GHZ: u16 = 1 << 15;

// radios, as the EEPROM names them
const RF_2820: u16 = 0x0001;
const RF_2850_DUAL: u16 = 0x0002;
const RF_2750: u16 = 0x0004;
const RF_3020: u16 = 0x0005;
const RF_3052: u16 = 0x0009;
const RF_3053: u16 = 0x000D;
const RF_5592_DUAL: u16 = 0x000F;
const RF_5370: u16 = 0x5370;

// flags in the word behind a received frame
const RX_CRC_ERROR: u32 = 1 << 8;
const RX_PADDED: u32 = 1 << 14;
/// Bulk OUT endpoint for frames.
const EP_BEST_EFFORT: usize = 0;
/// The access point's place in the station table, and what stands for "none".
const STATION_AP: u8 = 1;
const STATION_NONE: u8 = 0xFF;
const OFDM: u16 = 1 << 14;

/// Length of the EEPROM's part that is used, in bytes.
const ROM_LEN: usize = 0x150;

/// Transmit power where the factory set none (or nonsense): a low one.
const POWER_DEFAULT: i8 = 5;

/// What the EEPROM (or efuse) says about the board.
#[derive(Default)]
struct Board {
    mac: [u8; 6],
    radio: u16,
    /// Transmitters and receivers.
    tx: u8,
    rx: u8,
    /// Baseband and radio registers the vendor wants changed.
    bbp: Vec<(u8, u8)>,
    rf: Vec<(u8, u8)>,
    freq_offset: u8,
    leds: u8,
    led: [u16; 3],
    patch_dac: bool,
    /// Amplifiers for the receiver outside the chip.
    ext_lna_2ghz: bool,
    ext_lna_5ghz: bool,
    /// Transmit power of each transmitter, per entry of the channel table.
    power: [Vec<i8>; 3],
    rate_power: [u32; 5],
    /// What each receiver's signal readings are off by.
    rssi_2ghz: [i8; 3],
    rssi_5ghz: [i8; 3],
    mixer_gain_2ghz: u8,
    mixer_gain_5ghz: u8,
    /// Gain of the receiver's amplifier per group of channels.
    lna: [u8; 4],
}

struct Card {
    io: MediatekUsb,
    /// Chip and revision, such as 0x3070 and 0x0201.
    chip: u16,
    rev: u16,
    rom: Vec<u8>,
    board: Board,
    /// Setting of the 20 MHz channel filter, as calibrated.
    filter: u8,
    /// Baseband registers 25 and 26 as they were at the start (RT3572, RT3593).
    bbp25: u8,
    bbp26: u8,
    channel: u8,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    connected: bool,
}

impl core::ops::Deref for Card {
    type Target = MediatekUsb;
    fn deref(&self) -> &MediatekUsb {
        &self.io
    }
}

/// 0 for 2.4 GHz, 1 to 3 for the parts of the 5 GHz band.
fn group(ch: u8) -> usize {
    match ch {
        0..=14 => 0,
        15..=64 => 1,
        65..=128 => 2,
        _ => 3,
    }
}

impl Card {
    fn new(link: UsbLink) -> Card {
        Card {
            io: MediatekUsb::new(link, USB_ID, false),
            chip: 0,
            rev: 0,
            rom: vec![0xFF; ROM_LEN],
            board: Board::default(),
            filter: 0x1F,
            bbp25: 0,
            bbp26: 0,
            channel: 0,
            frames: VecDeque::new(),
            connected: false,
        }
    }

    fn dual_band(&self) -> bool {
        matches!(self.board.radio, RF_2850_DUAL | RF_2750 | RF_3052 | RF_3053 | RF_5592_DUAL)
    }

    // ------------------------------------------------------------ radio access
    /// First radios (RF2820, RF2850, RF2720, RF2750): 22 bits, write only.
    fn rf_write_old(&self, reg: u32, v: u32) {
        self.poll32(RF_CSR_CFG0, 10, 10, |v| v & 1 << 31 == 0);
        self.w32(RF_CSR_CFG0, 1 << 31 | 24 << 24 | (v & 0x3F_FFFF) << 2 | reg);
    }
    fn rf_ready(&self) -> bool {
        self.poll32(RF_CSR, 100, 10, |v| v & RF_KICK == 0)
    }
    fn rf_read(&self, reg: u8) -> u8 {
        self.rf_ready();
        self.w32(RF_CSR, RF_KICK | (reg as u32) << 8);
        self.rf_ready();
        self.r32(RF_CSR) as u8
    }
    fn rf_write(&self, reg: u8, v: u8) {
        self.rf_ready();
        self.w32(RF_CSR, RF_KICK | RF_WRITE | (reg as u32) << 8 | v as u32);
    }
    /// Replace the bits of `mask` by those of `v`.
    fn rf_rmw(&self, reg: u8, mask: u8, v: u8) {
        self.rf_write(reg, self.rf_read(reg) & !mask | v);
    }
    fn rf_table(&self, table: &[(u8, u8)]) {
        for &(reg, v) in table {
            self.rf_write(reg, v);
        }
    }
    fn bbp_rmw(&self, reg: u8, mask: u8, v: u8) {
        self.bbp_write(reg, self.bbp_read(reg) & !mask | v);
    }

    // ------------------------------------------------------------ microcontroller
    /// run_mcu_cmd
    fn mcu(&self, cmd: u8, arg: u16) {
        if !self.poll32(H2M_MAILBOX, 100, 100, |v| v & MAILBOX_BUSY == 0) {
            crate::klog!("{USB_ID}: the microcontroller is busy, command {cmd:#04x} not given");
            return;
        }
        self.w32(H2M_MAILBOX, MAILBOX_BUSY | 0xFF << 16 | arg as u32);
        self.w32(HOST_CMD, cmd as u32);
    }

    fn leds(&self, which: u16) {
        self.mcu(CMD_LEDS, which | (self.board.leds & 0x7F) as u16);
    }

    /// run_load_microcode
    fn load_firmware(&self) -> Result<(), String> {
        let first = matches!(self.chip, 0x2860 | 0x2872 | 0x3070);
        let image = &FIRMWARE[if first { 0 } else { FW_SIZE }..][..FW_SIZE];
        for (i, w) in image.chunks_exact(4).enumerate() {
            self.w32(FW_BASE + 4 * i as u32, u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
        }
        self.check()?;
        self.w32(H2M_MAILBOX_CID, u32::MAX);
        self.w32(H2M_MAILBOX_STATUS, u32::MAX);
        if !self.mode(8, &[]) {
            return Err("the request to start the firmware wasn't accepted".into());
        }
        busy_wait_us(10_000);
        self.w32(H2M_BBPAGENT, 0);
        self.w32(H2M_MAILBOX, 0);
        self.w32(H2M_INTSRC, 0);
        self.mcu(CMD_RF_RESET, 0);
        if !self.poll32(SYS_CTRL, 1000, 1000, |v| v != u32::MAX && v & MCU_READY != 0) {
            return Err(format!("the firmware didn't start (status {:#010x})", self.r32(SYS_CTRL)));
        }
        Ok(())
    }

    // ------------------------------------------------------------ EEPROM
    /// A 16-bit word of the EEPROM.
    fn word(&self, n: usize) -> u16 {
        u16::from_le_bytes([self.rom[2 * n], self.rom[2 * n + 1]])
    }

    fn read_rom(&mut self) -> Result<(), String> {
        let efuse = self.chip >= 0x3070 && (self.chip == 0x3593 || self.r32(EFUSE_CTRL) & SEL_EFUSE != 0);
        if efuse {
            for at in (0..ROM_LEN).step_by(16) {
                let block = self.efuse_block(EFUSE_CTRL, EFUSE_DATA, at as u16)?;
                self.rom[at..at + 16].copy_from_slice(&block);
            }
        } else {
            for at in (0..ROM_LEN).step_by(2) {
                let w = self.eeprom_word(at as u16);
                self.rom[at..at + 2].copy_from_slice(&w);
            }
        }
        crate::klog!("{USB_ID}: calibration read from the {}", if efuse { "efuse" } else { "EEPROM" });
        self.check()
    }

    /// Make sense of the EEPROM (run_read_eeprom).
    fn parse_rom(&mut self) {
        let chip = self.chip;
        let v3593 = chip == 0x3593;
        let known = |b: u16| if b & 0xFF == 0xFF { None } else { Some(b as u8) };
        let mut b = Board::default();
        b.mac.copy_from_slice(&self.rom[4..10]);
        mtusb::check_mac(&mut b.mac, USB_ID);

        let pairs = |base: usize, n: usize| {
            (0..n).map(|i| self.word(base + i).to_be_bytes()).filter(|p| p[0] != 0 && p[0] != 0xFF).map(|p| (p[0], p[1])).collect::<Vec<_>>()
        };
        if chip < 0x3593 {
            b.bbp = pairs(0x78, 8);
            if chip >= 0x3071 {
                b.rf = pairs(0x82, 10);
            }
        }

        b.freq_offset = known(self.word(if v3593 { 0x22 } else { 0x1D })).unwrap_or(0) & 0x7F;
        (b.leds, b.led) = match known(self.word(if v3593 { 0x21 } else { 0x1D }) >> 8) {
            Some(mode) => {
                let at = if v3593 { 0x22 } else { 0x1E };
                (mode, [self.word(at), self.word(at + 1), self.word(at + 2)])
            }
            None => (0x01, [0x5555, 0x2221, 0x5627]),
        };

        let antenna = self.word(0x1A);
        let named = matches!(chip, 0x5390 | 0x5392); // the radio's name is in the first word
        let id = if named { self.word(0) } else { antenna };
        (b.radio, b.tx, b.rx) = match id {
            0xFFFF if chip == 0x3572 => (RF_3052, 2, 2),
            0xFFFF if chip >= 0x3070 => (RF_3020, 1, 1),
            0xFFFF => (RF_2820, 1, 2),
            _ => (if named { id } else { id >> 8 & 0xF }, (antenna >> 4) as u8 & 0xF, antenna as u8 & 0xF),
        };
        b.tx = b.tx.clamp(1, 3);
        b.rx = b.rx.clamp(1, 3);

        let config = self.word(0x1B);
        b.patch_dac = config >> 8 != 0xFF && config >> 15 != 0;
        if let Some(c) = known(config) {
            b.ext_lna_5ghz = c & 1 << 3 != 0;
            b.ext_lna_2ghz = c & 1 << 2 != 0;
        }

        // transmit power: 14 channels at 2.4 GHz, 40 at 5 GHz
        let bases: [(usize, usize); 3] = match (v3593, b.tx) {
            (true, 3) => [(0x30, 0x4B), (0x37, 0x65), (0x3E, 0x7F)],
            (true, _) => [(0x29, 0x4B), (0x30, 0x65), (0, 0)],
            _ => [(0x29, 0x3C), (0x30, 0x53), (0, 0)],
        };
        let max2 = if chip >= 0x5390 { 27 } else { 31 };
        let range5 = match chip {
            0x3593 => 0..=31,
            0x5592 => 0..=0x3F,
            _ => -7..=15,
        };
        for (power, &(at2, at5)) in b.power.iter_mut().zip(&bases) {
            if at2 == 0 {
                *power = vec![POWER_DEFAULT; RF_2850.len()];
                continue;
            }
            let entry = |base: usize, i: usize| self.rom[2 * base + i] as i8;
            power.extend((0..14).map(|i| entry(at2, i)).map(|p| if (0..=max2).contains(&p) { p } else { POWER_DEFAULT }));
            power.extend((0..40).map(|i| entry(at5, i)).map(|p| if range5.contains(&p) { p } else { POWER_DEFAULT }));
        }
        for (i, r) in b.rate_power.iter_mut().enumerate() {
            *r = self.word(0x6F + 2 * i) as u32 | (self.word(0x70 + 2 * i) as u32) << 16;
        }

        // the receiver's gain and offsets
        let (rssi, lna) = if v3593 { (0x28, 0x26) } else { (0x23, 0x22) };
        let [a, second, c, last] = [0, 1, 2, 3].map(|i| self.word(rssi + i));
        b.rssi_2ghz = [a as i8, (a >> 8) as i8, 0];
        b.rssi_5ghz = [c as i8, (c >> 8) as i8, 0];
        if chip < 0x3070 || v3593 {
            b.rssi_2ghz[2] = second as i8;
        } else {
            b.mixer_gain_2ghz = known(second).unwrap_or(0) & 0x7;
        }
        if chip == 0x3572 {
            b.mixer_gain_5ghz = known(last).unwrap_or(0) & 0x7;
        } else {
            b.rssi_5ghz[2] = last as i8;
        }
        for o in b.rssi_2ghz.iter_mut().chain(&mut b.rssi_5ghz) {
            if !(-10..=10).contains(o) {
                *o = 0;
            }
        }
        let low = self.word(lna);
        let high = if v3593 { [self.word(0x27); 2] } else { [second, last] };
        b.lna = [low as u8, (low >> 8) as u8, (high[0] >> 8) as u8, (high[1] >> 8) as u8];
        if b.lna[0] == 0xFF {
            b.lna[0] = 0;
        }
        if b.lna[1] == 0xFF {
            b.lna[1] = 0;
        }
        for i in 2..4 {
            if matches!(b.lna[i], 0 | 0xFF) {
                b.lna[i] = b.lna[1];
            }
        }
        self.board = b;
    }

    // ------------------------------------------------------------ setup
    fn dma_idle(&self) -> Result<(), String> {
        if self.poll32(WPDMA_GLO_CFG, 200, 1000, |v| v & DMA_BUSY == 0) { Ok(()) } else { Err("the DMA engine is stuck".into()) }
    }

    /// The MAC's part of run_init.
    fn mac_init(&self) -> Result<(), String> {
        self.dma_idle()?;
        self.w32(WPDMA_GLO_CFG, self.r32(WPDMA_GLO_CFG) & 0xFF0 | DMA_WRITE_BACK);
        self.clr32(SYS_CTRL, PME_OEN); // (or it draws too much current)
        self.w32(MAC_SYS_CTRL, 0x3); // reset MAC and baseband
        self.w32(USB_DMA_CFG, 0);
        if !self.mode(1, &[]) {
            return Err("the chip can't be reset".into());
        }
        self.w32(MAC_SYS_CTRL, 0);
        for (i, &v) in self.board.rate_power.iter().enumerate() {
            if v != u32::MAX {
                self.w32(TX_PWR_CFG + 4 * i as u32, v);
            }
        }
        for &(a, v) in MAC {
            self.w32(a as u32, v);
        }
        self.w32(WMM_AIFSN_CFG, 0x2273);
        self.w32(WMM_CWMIN_CFG, 0x2344);
        self.w32(WMM_CWMAX_CFG, 0x34AA);
        match self.chip {
            0x5390.. => {
                self.w32(TX_SW_CFG0, 4 << 8 | 4);
                if self.chip == 0x5592 {
                    self.w32(MAX_LEN_CFG, 0x2FFF);
                    self.w32(HT_FBK_CFG1, 0xEDCB_A980);
                    self.w32(TXOP_HLDR_ET, 0x82);
                } else if self.chip >= 0x5392 {
                    self.w32(MAX_LEN_CFG, 0x2FFF);
                    self.w32(HT_FBK_CFG1, 0xEDCB_4980);
                }
            }
            0x3593 => self.w32(TX_SW_CFG0, 4 << 8 | 2),
            0x3070.. => self.w32(TX_SW_CFG0, 4 << 8), // power amplifier on 1 us before a frame
            _ => {}
        }
        if !self.poll32(MAC_STATUS, 100, 1000, |v| v & 0x3 == 0) {
            return Err("the MAC doesn't come to rest".into());
        }
        self.w32(H2M_BBPAGENT, 0);
        self.w32(H2M_MAILBOX, 0);
        busy_wait_us(1000);
        Ok(())
    }

    /// What run_init sets in the MAC once the baseband works.
    fn mac_tables(&self) {
        self.write_mac(MAC_ADDR, &self.board.mac, 0xFF);
        self.clr32(BCN_TIME_CFG, TSF_OFF);
        self.fill(WCID_ENTRY, 0, 512);
        // no keys in the hardware
        self.fill(WCID_ATTR, 0, 256);
        self.fill(SHARED_KEYS, 0, 256);
        self.fill(SHARED_KEY_MODE, 0, 4);
        self.rmw(US_CYC_CNT, 0xFF, 0x1E);
        if self.rev != 0x0101 {
            self.w32(TXOP_CTRL_CFG, 0x583F);
        }
        self.w32(WMM_TXOP0_CFG, 0);
        self.w32(WMM_TXOP1_CFG, 48 << 16 | 96);
        // one rate lower per retry: 54, 48, 36, 24, 18, 12, 9, 6 and 11, 5.5, 2, 1 Mb/s
        self.w32(LG_FBK_CFG0, 0xEDCB_A988);
        self.w32(LG_FBK_CFG1, 0x2100);
    }

    /// run_bbp_init and run_rt5390_bbp_init
    fn bbp_init(&self) -> Result<(), String> {
        let awake = (0..20).any(|i| {
            if i > 0 {
                busy_wait_us(1000);
            }
            let v = self.bbp_read(0);
            v != 0 && v != 0xFF
        });
        if !awake {
            return Err("the baseband doesn't answer".into());
        }
        let chip = self.chip;
        if chip >= 0x5390 {
            if self.board.rx > 1 {
                self.bbp_rmw(105, 0, 1 << 2); // two streams: maximum likelihood detection
            }
            self.bbp_rmw(4, 0, 1 << 6); // (avoids lost data and checksum errors)
            if chip == 0x5592 {
                self.bbp_table(BBP_5592);
                for (i, &v) in BBP_5592_R196.iter().enumerate() {
                    self.bbp_table(&[(195, 0x80 + i as u8), (196, v)]);
                }
            } else {
                self.bbp_table(BBP_5390);
            }
            if chip == 0x5392 {
                self.bbp_table(&[(88, 0x90), (95, 0x9A), (98, 0x12), (106, 0x12), (134, 0xD0), (135, 0xF6), (148, 0x84)]);
            }
            self.bbp_rmw(152, 0, 0x80);
            if chip == 0x5592 && self.rev >= 0x0221 {
                self.bbp_rmw(254, 0, 0x80);
            }
            if chip == 0x5390 {
                self.bbp_write(154, 0); // no automatic choice of the antenna
            }
            self.bbp_table(&[(142, 1), (143, 57)]);
        } else {
            self.bbp_table(BBP_2860);
        }
        if chip == 0x3593 {
            self.bbp_table(&[(79, 0x13), (80, 0x05), (81, 0x33), (86, 0x46), (137, 0x0F)]);
        }
        if chip == 0x2860 && self.rev != 0x0101 {
            self.bbp_write(84, 0x19);
        }
        if chip >= 0x3070 && chip != 0x3593 && chip != 0x5592 {
            self.bbp_table(&[(79, 0x13), (80, 0x05), (81, 0x33)]);
        } else if chip == 0x2860 && self.rev == 0x0100 {
            self.bbp_table(&[(69, 0x16), (73, 0x12)]);
        }
        Ok(())
    }

    /// Use the main antenna (run_set_rx_antenna).
    fn main_antenna(&self) {
        if self.board.radio == RF_5370 {
            self.bbp_rmw(152, 0, 0x80);
        } else {
            self.mcu(CMD_ANTENNA, 1);
            self.clr32(GPIO_CTRL, 0x0808);
        }
    }

    /// Correct the crystal's frequency; the microcontroller does it (run_adjust_freq_offset).
    fn adjust_freq_offset(&self) {
        let old = self.rf_read(17);
        let new = (old & 0x80 | self.board.freq_offset).min(0x5F);
        if new != old {
            self.mcu(CMD_FREQ_OFFSET, (old as u16) << 8 | new as u16);
        }
    }

    /// Find the setting of the 20 MHz channel filter: raise it until a tone outside the channel
    /// comes through `target` weaker than one inside (run_rt3070_filter_calib).
    fn calibrate_filter(&self, init: u8, target: u8) -> Option<u8> {
        let mut v = self.rf_read(24) & 0xC0 | init;
        self.rf_write(24, v);
        self.rf_rmw(22, 0, 0x01); // loop the baseband back
        let tone = |power: u8| {
            self.bbp_write(24, power);
            move || {
                self.bbp_write(25, 0x90);
                busy_wait_us(1000);
                self.bbp_read(55)
            }
        };
        let mut found = None;
        let pass = tone(0x00);
        if let Some(inside) = (0..100).map(|_| pass()).find(|&p| p != 0) {
            let stop = tone(0x06);
            while v & 0x3F != 0x3F {
                if inside.saturating_sub(stop()) > target {
                    if v & 0x3F != init {
                        v -= 1;
                    }
                    self.rf_write(24, v);
                    found = Some(v);
                    break;
                }
                v += 1;
                self.rf_write(24, v);
            }
        }
        self.bbp_write(24, 0x00);
        self.rf_rmw(22, 0x01, 0);
        found
    }

    /// Radios of the RT3070, RT3071, RT3072, RT3370 and RT3572 (run_rt3070_rf_init).
    fn rf_init_3070(&mut self) {
        let (chip, rev) = (self.chip, self.rev);
        let v = self.rf_read(30);
        self.rf_write(30, v | 0x80);
        busy_wait_us(1000);
        self.rf_write(30, v & !0x80);
        self.rf_table(if chip == 0x3572 { RF_3572 } else { RF_3070 });
        match chip {
            // 1.35 V instead of 1.2 V, or its transmitter distorts (fixed in later revisions)
            0x3070 if rev < 0x0201 => self.rmw(LDO_CFG0, 0x0F00_0000, 0x0D00_0000),
            0x3071 => {
                self.rf_rmw(6, 0, 0x40);
                self.rf_write(31, 0x14);
                self.rmw(LDO_CFG0, 0x1F00_0000, if rev < 0x0211 { 0x0D00_0000 } else { 0x0100_0000 });
                self.clr32(GPIO_SWITCH, 0x20);
            }
            0x3572 => {
                self.rf_rmw(6, 0, 0x40);
                self.rmw(LDO_CFG0, 0x1F00_0000, 0x0D00_0000);
                if rev < 0x0211 || !self.board.patch_dac {
                    busy_wait_us(1000);
                    self.rmw(LDO_CFG0, 0x1F00_0000, 0x0100_0000);
                }
            }
            _ => {}
        }
        self.rf_rmw(31, 0x20, 0); // 20 MHz
        match self.calibrate_filter(0x07, if chip < 0x3071 { 0x16 } else { 0x13 }) {
            Some(v) => self.filter = v,
            None => crate::klog!("{USB_ID}: the channel filter's calibration didn't finish (using a default)"),
        }
        self.bbp_rmw(4, 0x18, 0); // 20 MHz
        if chip == 0x3572 {
            self.bbp25 = self.bbp_read(25);
            self.bbp26 = self.bbp_read(26);
        } else if rev < 0x0211 {
            self.rf_write(27, 0x03);
        }
        self.set32(OPT_14, 1);
        if matches!(chip, 0x3070 | 0x3071) {
            let mut v = self.rf_read(17) & !0x08;
            if (chip == 0x3070 || rev >= 0x0211) && !self.board.ext_lna_2ghz {
                v |= 0x20; // (better reception from afar)
            }
            if self.board.mixer_gain_2ghz >= if chip == 0x3070 { 1 } else { 2 } {
                v = v & !0x7 | self.board.mixer_gain_2ghz;
            }
            self.rf_write(17, v);
        }
        if chip == 0x3071 {
            self.rf_rmw(1, 0x0C, 0x31); // second receiver and transmitter on, first ones off
            self.rf_rmw(15, 0x08, 0);
            self.rf_rmw(20, 0x08, 0);
            self.rf_rmw(21, 0x08, 0);
        }
        if matches!(chip, 0x3070 | 0x3071) {
            self.rf_rmw(27, 0x77, if rev < 0x0211 { 0x03 } else { 0 });
        }
    }

    /// Radio of the RT3573 (run_rt3593_rf_init).
    fn rf_init_3593(&mut self) {
        self.clr32(GPIO_SWITCH, 1 << 4 | 1 << 7);
        self.rf_table(RF_3593);
        self.rf_write(2, 0x80); // calibrate
        self.adjust_freq_offset();
        self.rf_rmw(18, 0, 1 << 6);
        self.rmw(LDO_CFG0, 0x1F00_0000, 0x0D00_0000);
        busy_wait_us(1000);
        self.rmw(LDO_CFG0, 0x1F00_0000, 0x0100_0000);
        self.bbp25 = self.bbp_read(25);
        self.bbp26 = self.bbp_read(26);
        self.set32(OPT_14, 1);
    }

    /// Radios of the RT5370, RT5372 and RT5572 (run_rt5390_rf_init).
    fn rf_init_5390(&self) {
        if self.chip == 0x5390 {
            let v = self.rf_read(2);
            self.rf_write(2, v | 0x80);
            busy_wait_us(10);
            self.rf_write(2, v & !0x80);
        } else {
            self.rf_write(2, 0x80);
            busy_wait_us(10);
        }
        match self.chip {
            0x5592 => {
                self.rf_table(RF_5592);
                self.adjust_freq_offset();
            }
            0x5392 => {
                self.rf_table(RF_5392);
                if self.rev >= 0x0223 {
                    self.rf_table(&[(23, 0x0F), (24, 0x3E), (51, 0x32), (53, 0x22), (56, 0xC1), (59, 0x0F)]);
                }
            }
            _ => {
                self.rf_table(RF_5390);
                if self.rev >= 0x0502 {
                    self.rf_table(&[(6, 0xE0), (25, 0x80), (46, 0x73), (53, 0x00), (56, 0x42), (61, 0xD1)]);
                }
            }
        }
        if self.rev < 0x0211 {
            self.rf_write(27, 0x03);
        }
        self.set32(OPT_14, 1);
    }

    /// Switch off the converters of transmitters and receivers the board doesn't have.
    fn unused_converters(&self) {
        self.bbp_rmw(138, if self.board.rx == 1 { 0x02 } else { 0 }, if self.board.tx == 1 { 0x20 } else { 0 });
    }

    /// run_rt3070_rf_setup
    fn rf_setup_3070(&self) {
        let (chip, rev) = (self.chip, self.rev);
        let dac = if self.board.patch_dac { 0x2C } else { 0x0F };
        match chip {
            0x3572 => {
                if rev >= 0x0201 {
                    self.bbp_write(103, 0xC0); // DC filter
                }
                self.unused_converters();
                if rev >= 0x0211 {
                    self.bbp_rmw(31, 0x03, 0); // (saves power)
                }
                self.rf_rmw(16, 0x07, self.board.mixer_gain_2ghz);
            }
            0x3071 => {
                if rev >= 0x0211 {
                    self.bbp_write(103, 0xC0);
                    self.bbp_rmw(31, 0x03, 0);
                }
                self.unused_converters();
                self.w32(TX_SW_CFG1, 0);
                self.w32(TX_SW_CFG2, if rev < 0x0211 { dac } else { 0 });
            }
            0x3070 => {
                if rev >= 0x0201 {
                    self.bbp_write(103, 0xC0);
                    self.bbp_rmw(31, 0x03, 0);
                    self.w32(TX_SW_CFG2, 0);
                } else {
                    self.w32(TX_SW_CFG1, 0);
                    self.w32(TX_SW_CFG2, 0x2C);
                }
            }
            _ => {}
        }
        self.rf_table(&self.board.rf);
    }

    /// run_rt3593_rf_setup
    fn rf_setup_3593(&self) {
        if self.rev >= 0x0211 {
            self.bbp_write(103, 0xC0);
        }
        self.w32(TX_SW_CFG1, 0);
        self.w32(TX_SW_CFG2, if self.rev >= 0x0211 { 0 } else if self.board.patch_dac { 0x2C } else { 0x0F });
        self.rf_rmw(50, 1 << 4, 0);
        self.rf_rmw(51, 1 << 4 | 0x0C, self.board.mixer_gain_2ghz << 2);
        self.rf_rmw(38, 1 << 5, 0);
        self.rf_rmw(39, 1 << 7, 0);
        self.rf_rmw(1, 0x03, 0);
        self.rf_rmw(30, 0x18, 0x10);
        if self.board.rx > 1 {
            self.bbp_rmw(105, 0, 1 << 2);
        }
        self.bbp_rmw(4, 0, 1 << 6);
        self.bbp_table(&[(92, 0x02), (82, 0x82), (106, 0x05), (104, 0x92), (88, 0x90), (148, 0xC8), (47, 0x48), (120, 0x50), (163, 0x9D)]);
        self.bbp_table(&[(142, 0x06), (143, 0xA0), (142, 0x07), (143, 0xA1), (142, 0x08), (143, 0xA2)]);
        self.bbp_table(&[(31, 0x08), (68, 0x0B), (105, 0x04)]);
    }

    /// run_rt5390_rf_setup
    fn rf_setup_5390(&self) {
        if self.rev >= 0x0211 {
            self.bbp_write(103, 0xC0);
            if self.chip != 0x5592 {
                self.bbp_rmw(31, 0x03, 0);
            }
        }
        self.unused_converters();
        self.rf_rmw(38, 1 << 5, 0);
        self.rf_rmw(39, 1 << 7, 0);
        self.bbp_rmw(4, 0, 1 << 6);
        self.rf_rmw(30, 0x18, 0x10);
        if self.chip != 0x5592 {
            self.w32(TX_SW_CFG1, 0);
            self.w32(TX_SW_CFG2, if self.rev >= 0x0211 { 0 } else if self.board.patch_dac { 0x2C } else { 0x0F });
        }
    }

    fn radio_init(&mut self) {
        match self.chip {
            0x5390.. => self.rf_init_5390(),
            0x3593 => self.rf_init_3593(),
            0x3070.. => self.rf_init_3070(),
            _ => {}
        }
        // only the receivers and transmitters there are
        self.bbp_rmw(3, 1 << 3 | 1 << 4, [0, 1 << 3, 1 << 4][self.board.rx as usize - 1]);
        if self.board.tx == 1 {
            self.bbp_rmw(1, 1 << 3 | 1 << 4, 0);
        }
        match self.chip {
            0x5390.. => self.rf_setup_5390(),
            0x3593 => self.rf_setup_3593(),
            0x3070.. => self.rf_setup_3070(),
            _ => {}
        }
    }

    // ------------------------------------------------------------ channels
    /// First radios (run_rt2870_set_chan).
    fn tune_2870(&self, i: usize) {
        let (ch, r1, mut r2, r3, r4) = RF_2850[i];
        if self.board.tx == 1 {
            r2 |= 1 << 12;
        }
        r2 |= match self.board.rx {
            1 => 1 << 15 | 1 << 4,
            2 => 1 << 4,
            _ => 0,
        };
        let power = |chain: usize| {
            let p = self.board.power[chain][i] as i32;
            (match (ch > 14, p >= 0) {
                (false, _) => p,
                (true, true) => p << 1 | 1,
                (true, false) => (7 + p) << 1,
            }) as u32
        };
        let r3 = r3 | power(0) << 7;
        let r4 = r4 | (self.board.freq_offset as u32) << 13 | power(1) << 4;
        for tune in [0, 1, 0] {
            for (reg, v) in [(0, r1), (2, r2), (1, r3 | tune), (3, r4)] {
                self.rf_write_old(reg, v);
            }
            busy_wait_us(200);
        }
    }

    /// Bits that switch off the transmitters and receivers the board doesn't have, in register 1.
    fn unused_chains(&self) -> u8 {
        let tx = match self.board.tx {
            1 => 1 << 7 | 1 << 5,
            2 => 1 << 7,
            _ => 0,
        };
        let rx = match self.board.rx {
            1 => 1 << 6 | 1 << 4,
            2 => 1 << 6,
            _ => 0,
        };
        tx | rx
    }

    /// run_rt3070_set_chan
    fn tune_3070(&self, i: usize) {
        let (n, r, k) = FREQS[i];
        self.rf_write(2, n);
        self.rf_rmw(3, 0x0F, k);
        self.rf_rmw(6, 0x03, r);
        self.rf_rmw(12, 0x1F, self.board.power[0][i] as u8);
        self.rf_rmw(13, 0x1F, self.board.power[1][i] as u8);
        self.rf_rmw(1, 0xFC, self.unused_chains());
        self.rf_rmw(23, 0x7F, self.board.freq_offset);
        self.rf_rmw(24, 0x3F, self.filter);
        self.rf_rmw(31, 0x3F, self.filter);
        self.rf_rmw(7, 0, 0x01); // tune
    }

    /// run_rt3572_set_chan
    fn tune_3572(&self, i: usize, ch: u8) {
        let low = ch <= 14;
        let pick = |a: u8, b: u8| if low { a } else { b };
        // the value for 2.4 GHz and for each part of the 5 GHz band
        let by_group = |v: [u8; 4]| v[group(ch)];
        self.bbp_write(25, pick(self.bbp25, 0x09));
        self.bbp_write(26, pick(self.bbp26, 0xFF));
        let (n, r, k) = FREQS[i];
        self.rf_write(2, n);
        self.rf_write(3, k);
        self.rf_rmw(6, 0x0F, r | pick(0x08, 0x04));
        self.rf_rmw(5, 0x0C, pick(0x04, 0x08));
        for (reg, chain) in [(12, 0), (13, 1)] {
            let p = self.board.power[chain][i] as u8;
            self.rf_write(reg, if low { 0x60 | p } else { 0xE0 | (p & 0xC) << 1 | p & 0x3 });
        }
        self.rf_rmw(1, 0xFC, self.unused_chains());
        self.rf_rmw(23, 0x7F, self.board.freq_offset);
        self.rf_write(24, self.filter);
        self.rf_write(31, self.filter);
        let v = self.rf_read(7);
        self.rf_write(7, if low { 0xD8 } else { v & !0xC8 | 0x14 });
        self.rf_write(9, pick(0xC3, 0xC0));
        self.rf_write(10, 0xF1);
        self.rf_write(11, pick(0xB9, 0x00));
        self.rf_write(15, pick(0x53, 0x43));
        self.rf_write(16, pick(0x48 | self.board.mixer_gain_2ghz, 0x78 | self.board.mixer_gain_5ghz));
        self.rf_write(17, 0x23);
        self.rf_write(19, by_group([0x93, 0xB7, 0x74, 0x72]));
        self.rf_write(20, by_group([0xB3, 0xF6, 0xF4, 0xF3]));
        self.rf_write(25, by_group([0x15, 0x3D, 0x01, 0x01]));
        self.rf_write(26, pick(0x85, 0x87));
        self.rf_write(27, pick(0x00, 0x01));
        self.rf_write(29, pick(0x9B, 0x9F));
        self.rmw(GPIO_CTRL, 0x8080, if low { 0x80 } else { 0 });
        self.rf_rmw(7, 0, 0x01); // tune
        busy_wait_us(2000);
    }

    /// run_rt3593_set_chan
    fn tune_3593(&self, i: usize, ch: u8) {
        let low = ch <= 14;
        let pick = |a: u8, b: u8| if low { a } else { b };
        let by_group = |v: [u8; 4]| v[group(ch)];
        self.bbp_write(25, pick(self.bbp25, 0x09));
        self.bbp_write(26, pick(self.bbp26, 0xFF));
        let (n, r, k) = FREQS[i];
        self.rf_write(8, n);
        self.rf_write(9, k & 0x0F);
        self.rf_rmw(11, 0x03, r & 0x03);
        self.rf_rmw(11, 0x4C, pick(0x44, 0x48));
        for (reg, chain) in [(53, 0), (55, 1), (54, 2)] {
            let p = if chain == 2 && self.board.tx < 3 { 0 } else { self.board.power[chain][i] as u8 };
            self.rf_write(reg, if low { p & 0x1F } else { 0x40 | (p & 0x18) << 1 | p & 0x07 });
        }
        self.rf_write(1, if self.board.tx == 3 { 0xFF } else { 0x7F });
        self.adjust_freq_offset();
        self.rf_write(31, pick(0xA0, 0x80));
        self.rf_rmw(30, 0x06, if self.filter & 0x20 != 0 { 0x06 } else { 0 });
        self.rf_rmw(36, 0x80, pick(0x80, 0));
        self.rf_write(34, pick(0x3C, 0x20));
        self.rf_write(12, pick(0x1A, 0x12));
        self.rf_rmw(6, 0xC0, by_group([0x40, 0x80, 0x80, 0x40]));
        self.rf_rmw(30, 0x18, 0x10);
        self.rf_write(10, pick(0xD3, 0xD8));
        self.rf_write(13, pick(0x12, 0x23));
        self.rf_write(51, pick(0x01 | 0x14 | 0x60, 0x01 | 0x10 | 0x40));
        self.rf_rmw(49, 0x1C, pick(0x0C, 0x08));
        self.rf_rmw(50, 0x20, 0);
        self.rf_rmw(57, 0xFC, pick(0x6C, 0x3C));
        self.rf_write(44, pick(0x93, 0x9B));
        self.rf_write(52, pick(0x45, 0x05));
        self.rf_rmw(3, 0x80, pick(0x80, 0xBE)); // calibrate the oscillator
        self.rf_write(39, by_group([0x23, 0x36, 0x32, 0x30]));
        self.rf_write(45, by_group([0xBB, 0xEB, 0xB3, 0x9B]));
        self.bbp_write(105, 0x34);
    }

    /// run_rt5390_set_chan
    fn tune_5390(&self, i: usize, ch: u8) {
        let (n, r, k) = FREQS[i];
        let two = self.chip == 0x5392;
        self.rf_write(8, n);
        self.rf_write(9, k & 0x0F);
        self.rf_rmw(11, 0x03, r & 0x03);
        let power = |chain: usize| (self.board.power[chain][i] as u8 & 0x3F).min(0x27);
        self.rf_rmw(49, 0x3F, power(0));
        if two {
            self.rf_rmw(50, 0x3F, power(1));
        }
        self.rf_rmw(1, 0, if two { 0x3F } else { 0x0F });
        if !two {
            self.rf_rmw(2, 0, 0x80);
            busy_wait_us(10);
            self.rf_rmw(2, 0x80, 0);
        }
        self.adjust_freq_offset();
        match (two, self.rev) {
            (true, 0x0223..) => {
                self.rf_write(23, match ch {
                    0..=4 => 0x0F,
                    5..=7 => 0x0E,
                    _ => 0x0D,
                });
                self.rf_write(59, match ch {
                    0..=4 => 0x0C,
                    5 => 0x0B,
                    6 | 7 => 0x0A,
                    8..=10 => 0x09,
                    _ => 0x08,
                });
            }
            (true, _) => self.rf_write(59, if ch <= 11 { 0x0F } else { 0x0B }),
            (false, 0x0502..) => {
                self.rf_write(55, if ch <= 11 { 0x43 } else { 0x23 });
                self.rf_write(59, match ch {
                    0..=11 => 0x0F,
                    12 => 0x0D,
                    _ => 0x0B,
                });
            }
            (false, _) => {
                self.rf_write(55, 0x44);
                self.rf_write(59, 0x8F);
            }
        }
        self.rf_rmw(3, 0, 0x80); // calibrate the oscillator
    }

    /// run_rt5592_set_chan
    fn tune_5592(&self, i: usize, ch: u8) {
        let low = ch <= 14;
        let table = if self.r32(DEBUG_INDEX) & CRYSTAL_40MHZ != 0 { FREQS_5592_40 } else { FREQS_5592_20 };
        let (n, k, m, r) = table[i];
        self.rmw(LDO_CFG0, 0x1C00_0000, if low { 0 } else { 0x1400_0000 });
        let mode = m.wrapping_sub(8);
        self.rf_write(8, n as u8);
        self.rf_rmw(9, 0x9F, (n >> 8 & 1) as u8 * 0x10 | k & 0x0F | if mode & 4 != 0 { 0x80 } else { 0 });
        self.rf_rmw(11, 0x0F, (mode & 0x3) << 2 | r.wrapping_sub(1) & 0x3);
        if low {
            self.rf_table(RF_5592_2GHZ);
            let v = if ch <= 10 { 0x07 } else { 0x06 };
            self.rf_table(&[(23, v), (59, v), (55, 0x43)]);
        } else {
            self.rf_table(RF_5592_5GHZ);
            for &(first, last, reg, v) in CHANNELS_5592_5GHZ {
                if (first..=last).contains(&ch) {
                    self.rf_write(reg, v);
                }
            }
        }
        let (kind, max) = if low { (0x80, 0x27) } else { (0xC0, 0x2B) };
        for (reg, chain) in [(49, 0), (50, 1)] {
            self.rf_write(reg, kind | (self.board.power[chain][i] as u8 & 0x3F).min(max));
        }
        self.rf_rmw(1, 0, 0x0F | if self.board.tx > 1 { 1 << 5 } else { 0 } | if self.board.rx > 1 { 1 << 4 } else { 0 });
        self.rf_table(&[(6, 0xE4), (30, 0x10), (31, 0x80), (32, 0x80)]);
        self.adjust_freq_offset();
        self.rf_rmw(3, 0, 0x80); // calibrate the oscillator
    }

    /// Baseband, amplifiers and gain for the channel's band (run_select_chan_group).
    fn select_band(&self, ch: u8) {
        let chip = self.chip;
        let g = group(ch);
        let low = g == 0;
        let lna = self.board.lna[g];
        for reg in 62..=64 {
            self.bbp_write(reg, 0x37u8.wrapping_sub(lna));
        }
        if chip < 0x3572 {
            self.bbp_write(86, 0x00);
        }
        if chip == 0x3593 {
            self.bbp_write(77, 0x98);
            self.bbp_write(83, if low { 0x8A } else { 0x9A });
        }
        let gains = |v: [u8; 6]| {
            for (reg, v) in [0x80, 0x81, 0x82, 0x83, 0x85, 0x86].into_iter().zip(v) {
                self.bbp_table(&[(195, reg), (196, v)]);
            }
        };
        match (low, chip) {
            (true, _) if self.board.ext_lna_2ghz => {
                if chip >= 0x5390 {
                    self.bbp_write(75, 0x52);
                } else {
                    self.bbp_table(&[(82, 0x62), (75, 0x46)]);
                }
            }
            (true, 0x5592) => {
                self.bbp_table(&[(79, 0x1C), (80, 0x0E), (81, 0x3A), (82, 0x62)]);
                gains([0xE0, 0x1F, 0x38, 0x32, 0x28, 0x19]);
            }
            (true, 0x5390..) => self.bbp_write(75, 0x50),
            (true, _) => self.bbp_table(&[(82, if chip == 0x3593 { 0x62 } else { 0x84 }), (75, 0x50)]),
            (false, _) => {
                match chip {
                    0x5592 => {
                        self.bbp_table(&[(79, 0x18), (80, 0x08), (81, 0x38), (82, 0x92)]);
                        gains([0xF0, 0x1E, 0x28, 0x20, 0x7F, 0x7F]);
                    }
                    0x3572 => self.bbp_write(82, 0x94),
                    0x3593 => self.bbp_write(82, 0x82),
                    _ => self.bbp_write(82, 0xF2),
                }
                self.bbp_write(75, if self.board.ext_lna_5ghz { 0x46 } else { 0x50 });
            }
        }
        self.rmw(TX_BAND_CFG, 0x6, if low { 1 << 2 } else { 1 << 1 });

        // the amplifiers of the transmitters and receivers there are
        let mut pins: u32 = 1 << 16 | 1 << 18 | 1 << 8 | 1 << 9;
        if chip == 0x3593 {
            pins |= 1 << 29 | 1 << 28;
        }
        if self.board.rx > 1 {
            pins |= 1 << 11 | 1 << 10;
        }
        pins |= if low { 1 << 1 } else { 1 << 0 };
        if self.board.tx > 1 {
            pins |= if low { 1 << 3 } else { 1 << 2 };
        }
        if low && chip == 0x3593 && self.board.tx > 2 {
            pins |= 1 << 25;
        }
        if chip == 0x3572 {
            self.rf_write(8, 0x00);
        }
        self.w32(TX_PIN_CFG, pins);
        match chip {
            0x3572 => self.rf_write(8, 0x80),
            0x5592 => self.bbp_table(&[(195, 0x8D), (196, 0x1A)]),
            0x3593 => self.rmw(GPIO_CTRL, 0x0101_9090, if low { 0x0001_0090 } else { 0x90 }),
            _ => {}
        }

        // initial gain
        let l = lna as u32;
        let gain = match (low, chip) {
            (true, 0x3070..) => 0x1C + l * 2,
            (true, _) => 0x2E + l,
            (false, 0x5592) => 0x24 + l * 2,
            (false, 0x3572 | 0x3593) => 0x22 + l * 5 / 3,
            (false, _) => 0x32 + l * 5 / 3,
        } as u8;
        if chip == 0x3572 {
            // for each receiver
            let v = self.bbp_read(27) & !0x60;
            self.bbp_table(&[(27, v), (66, gain), (27, v | 1 << 5), (66, gain)]);
        } else {
            self.bbp_write(66, gain);
        }
    }

    /// The factory's correction of the transmitters' balance (run_iq_calib).
    fn balance(&self, ch: u8) {
        // gain and phase of the first transmitter, then of the second
        let at: Option<[usize; 4]> = match ch {
            0..=14 => Some([0x130, 0x131, 0x133, 0x134]),
            15..=64 => Some([0x144, 0x145, 0x14A, 0x14B]),
            65..=138 => Some([0x146, 0x147, 0x14C, 0x14D]),
            139..=165 => Some([0x148, 0x149, 0x14E, 0x14F]),
            _ => None,
        };
        let v = at.map_or([0; 4], |at| at.map(|a| self.rom[a]));
        for (reg, v) in [0x2C, 0x2D, 0x4A, 0x4B].into_iter().zip(v) {
            self.bbp_table(&[(158, reg), (159, v)]);
        }
        for (reg, at) in [(0x04, 0x13C), (0x03, 0x13D)] {
            let v = self.rom[at];
            self.bbp_table(&[(158, reg), (159, if v == 0xFF { 0 } else { v })]);
        }
    }

    /// run_set_chan
    fn set_channel(&mut self, ch: u8) {
        let Some(i) = RF_2850.iter().position(|c| c.0 == ch) else { return };
        if ch > 14 && !self.dual_band() {
            return;
        }
        match self.chip {
            0x5592 => self.tune_5592(i, ch),
            0x5390.. => self.tune_5390(i, ch),
            0x3593 => self.tune_3593(i, ch),
            0x3572 => self.tune_3572(i, ch),
            0x3070.. => self.tune_3070(i),
            _ => self.tune_2870(i),
        }
        self.select_band(ch);
        busy_wait_us(1000);
        if self.chip >= 0x5392 {
            self.balance(ch);
        }
        self.channel = ch;
    }

    // ------------------------------------------------------------ start
    /// run_txrx_enable
    fn start_mac(&self) -> Result<(), String> {
        self.w32(MAC_SYS_CTRL, MAC_TX_EN);
        self.dma_idle()?;
        busy_wait_us(50);
        self.set32(WPDMA_GLO_CFG, DMA_ENABLE | DMA_WRITE_BACK);
        // several received frames per USB transfer: up to 2 KiB, or what came in 4 us
        self.w32(USB_DMA_CFG, USB_TX_EN | USB_RX_EN | USB_RX_AGG_EN | 2 << 8 | 128);
        self.w32(RX_FILTER, RX_DROP);
        self.w32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        match self.errors() {
            0 => Ok(()),
            n => Err(format!("{n} register requests failed")),
        }
    }

    fn bring_up(&mut self) -> Result<(), String> {
        if !self.poll32(ASIC_VER_ID, 100, 1000, |v| v != 0 && v != u32::MAX) {
            return Err("the dongle doesn't answer".into());
        }
        let asic = self.r32(ASIC_VER_ID);
        (self.chip, self.rev) = ((asic >> 16) as u16, asic as u16);
        if !matches!(self.chip, 0x2860..=0x2FFF | 0x3070..=0x3FFF | 0x5390..=0x5592) {
            return Err(format!("this isn't a chip of the RT2800 family (it says {asic:#010x})"));
        }
        self.read_rom()?;
        self.parse_rom();
        let b = &self.board;
        crate::klog!(
            "{USB_ID}: chip {:04X} revision {:04X}, radio {:04X} ({}T{}R{}), address {}",
            self.chip,
            self.rev,
            b.radio,
            b.tx,
            b.rx,
            if self.dual_band() { ", 2.4 and 5 GHz" } else { ", 2.4 GHz" },
            crate::net::fmt_mac(b.mac)
        );
        self.load_firmware()?;
        crate::klog!("{USB_ID}: firmware running");
        self.mac_init()?;
        self.check()?;
        crate::klog!("{USB_ID}: MAC configured");
        self.bbp_init()?;
        self.mac_tables();
        if self.chip < 0x3593 {
            self.bbp_table(&self.board.bbp);
        }
        if matches!(self.board.radio, RF_3020 | RF_5370) {
            self.main_antenna();
        }
        for (i, &v) in self.board.led.iter().enumerate() {
            self.mcu(CMD_LED1 + i as u8, v);
        }
        self.check()?;
        crate::klog!("{USB_ID}: baseband programmed (revision {:#04x})", self.bbp_read(0));
        self.radio_init();
        self.set_channel(1);
        self.check()?;
        crate::klog!("{USB_ID}: radio programmed (channel filter {:#04x})", self.filter);
        self.leds(LED_RADIO);
        self.link.rx_start();
        self.start_mac()?;
        self.check()?;
        crate::klog!("{USB_ID}: ready on channel 1");
        Ok(())
    }

    // ------------------------------------------------------------ frames
    /// Management, broadcast and handshake frames go out at 1 Mb/s (6 Mb/s at 5 GHz); data at
    /// 24 Mb/s, stepping down on retries.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 {
            return false;
        }
        let bmc = f[4] & 1 != 0;
        let data = (f[0] >> 2) & 3 == 2 && f[0] >> 4 & 0x4 == 0;
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let slow = !data || bmc || eapol || !self.connected;
        let (rate, ack_us) = match (slow, self.channel > 14) {
            (true, false) => (0, 314),
            (true, true) => (OFDM, 60),
            (false, _) => (OFDM | 4, 60),
        };
        let mut txwi = [0u8; 20];
        txwi[1] = 3; // wait for the channel to be free, with random backoff
        txwi[2..4].copy_from_slice(&rate.to_le_bytes());
        txwi[4] = !bmc as u8; // an acknowledgement is due
        txwi[5] = if data && !bmc && self.connected { STATION_AP } else { STATION_NONE };
        txwi[6..8].copy_from_slice(&(f.len() as u16 & 0xFFF).to_le_bytes());
        let len = if self.chip == 0x5592 { 20 } else { 16 };
        self.send_frame(EP_BEST_EFFORT, mtusb::INFO_WIV | mtusb::INFO_EDCA, &txwi[..len], f, ack_us)
    }

    fn rx_poll(&mut self) {
        let freq = chan_to_freq(self.channel);
        let rxwi = match self.chip {
            0x5592 => 24,
            0x3593 => 20,
            _ => 16,
        };
        let mut got = Vec::new();
        self.receive(|d, status| {
            if d.len() < rxwi || status & RX_CRC_ERROR != 0 {
                return;
            }
            let len = (u16::from_le_bytes([d[2], d[3]]) & 0xFFF) as usize;
            if let Some(f) = mtusb::take_frame(&d[rxwi..], len, status & RX_PADDED != 0) {
                got.push((f, self.signal(&d[8..11]), freq));
            }
        });
        self.frames.extend(got);
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }

    /// Signal strength in dBm at the receiver that hears best. Each reports how much gain it took
    /// (0: it heard nothing).
    fn signal(&self, gain: &[u8]) -> i8 {
        let g = group(self.channel);
        let offsets = if g == 0 { &self.board.rssi_2ghz } else { &self.board.rssi_5ghz };
        gain.iter()
            .zip(offsets)
            .take(self.board.rx as usize)
            .filter(|&(&v, _)| v != 0)
            .map(|(&v, &o)| -12 - o as i32 - self.board.lna[g] as i32 - v as i32)
            .max()
            .unwrap_or(-100)
            .clamp(-120, 0) as i8
    }
}

struct Radio {
    card: Card,
}

impl WifiHw for Radio {
    fn mac(&self) -> [u8; 6] {
        self.card.board.mac
    }
    fn bands(&self) -> Bands {
        Bands { ghz2: true, ghz5: self.card.dual_band() }
    }
    fn set_channel(&mut self, freq: u16) {
        let ch = freq_to_chan(freq);
        if ch != self.card.channel {
            self.card.set_channel(ch);
        }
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
        self.card.set_channel(freq_to_chan(bss.freq));
        self.card.write_mac(MAC_BSSID, &bss.bssid, 0);
    }
    fn associated(&mut self, bss: &crate::wifi::ieee80211::Bss, _aid: u16) {
        let c = &mut self.card;
        let high = bss.freq > 5000;
        let short_slot = high || bss.capability & 1 << 10 != 0;
        c.rmw(BKOFF_SLOT_CFG, 0xFF, if short_slot { 9 } else { 20 });
        let short_preamble = bss.capability & 1 << 5 != 0;
        c.rmw(AUTO_RSP_CFG, 1 << 4, if short_preamble { 1 << 4 } else { 0 });
        c.w32(LEGACY_BASIC_RATE, if high { 0x150 } else { 0x15F });
        c.write_mac(WCID_ENTRY + 8 * STATION_AP as u32, &bss.bssid, 0);
        c.rmw(BCN_TIME_CFG, 0x1F_FFFF, bss.beacon_int.min(4095) as u32 * 16 | TSF_FOLLOW);
        c.connected = true;
        c.leds(LED_RADIO | if high { LED_LINK_5GHZ } else { LED_LINK_2GHZ });
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        c.connected = false;
        c.clr32(BCN_TIME_CFG, TSF_OFF);
        c.write_mac(MAC_BSSID, &[0; 6], 0);
        c.fill(WCID_ENTRY + 8 * STATION_AP as u32, 0, 2);
        c.leds(LED_RADIO);
    }
    fn poll(&mut self) {
        self.card.rx_poll();
    }
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it). Runs outside the
/// USB controller's lock and takes a few seconds: every register access is a USB request.
pub fn start_usb(link: UsbLink, name: &str) -> Result<(), String> {
    crate::klog!(
        "{USB_ID}: {name} ({:04x}:{:04x}), {} bulk OUT endpoint(s), {}",
        link.vid,
        link.pid,
        link.out_endpoints(),
        link.speed_name()
    );
    let t = crate::time::uptime_ms();
    let mut card = Card::new(link);
    if let Err(e) = card.bring_up() {
        crate::klog!("{USB_ID}: start failed: {e}");
        return Err(e);
    }
    crate::klog!("{USB_ID}: started in {} ms", crate::time::uptime_ms() - t);
    crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
    Ok(())
}
