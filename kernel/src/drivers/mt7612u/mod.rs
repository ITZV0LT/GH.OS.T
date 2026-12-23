//! MediaTek's MT7612U (also sold as MT7632U and MT7662U), a dual-band 802.11ac chip with two
//! antennas: Netgear A6210, ASUS USB-AC54 and USB-AC55, Alfa AWUS036ACM, Edimax EW-7722UAC,
//! TP-Link TL-WDN6200, AVM FRITZ!WLAN AC 860, the Xbox wireless adapter.
//!
//! Written for GH.OS.T following Linux's mt76 driver, which served as the reference for the
//! firmware download, register setup, calibration, transmit power and descriptors. The files it
//! follows are under the BSD-3-Clause-Clear licence, whose text is in THIRD-PARTY.md:
//!
//!   Copyright (C) 2016 Felix Fietkau <nbd@nbd.name>
//!   Copyright (C) 2018 Lorenzo Bianconi <lorenzo.bianconi83@gmail.com>
//!   Copyright (C) 2018 Stanislaw Gruszka <stf_xl@wp.pl>
//!
//! MediaTek's firmware (mt7662u.bin and a patch for the chip's ROM, redistributable) is built in.
//! It runs on a microcontroller that sets the channel and calibrates the radio on command; the
//! driver does the rest. Frames go out at legacy rates in 20 MHz channels, like in GH.OS.T's other
//! drivers; scanning, joining and encryption are the Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

mod tables;

use super::mtusb::{self, MediatekUsb};
use super::rtl8188e::{chan_to_freq, freq_to_chan};
use super::xhci::UsbLink;
use crate::time::{busy_wait_us, uptime_ms};
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Firmware built into the driver (fetched by tools/firmware, MediaTek redistribution licence).
static FIRMWARE: &[u8] = include_bytes!("../../../firmware/mt7662u.bin");
static ROM_PATCH: &[u8] = include_bytes!("../../../firmware/mt7662u_rom_patch.bin");
/// Their headers.
const FW_HEADER: usize = 32;
const PATCH_HEADER: usize = 30;
/// Where they go, and how much of them at a time.
const FW_CODE: u32 = 0x8_0000;
const FW_DATA: u32 = 0x11_0000;
const FW_PIECE: usize = 0x3900 - 8;
const PATCH_AT: u32 = 0x9_0000;
const PATCH_PIECE: usize = 2048 - 8;

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "mt7612u";

// ---------------------------------------------------------------- registers
const ASIC_VERSION: u32 = 0x0000;
const COEX_CFG0: u32 = 0x0040;
const WLAN_CTRL: u32 = 0x0080;
const CRYSTAL_CTRL7: u32 = 0x011C;
const WPDMA_GLO_CFG: u32 = 0x0208;
const WMM_AIFSN: u32 = 0x0214;
const WMM_CWMIN: u32 = 0x0218;
const WMM_CWMAX: u32 = 0x021C;
const WMM_TXOP: u32 = 0x0220;
const US_CYC_CFG: u32 = 0x02A4;
const PBF_TX_MAX: u32 = 0x0408;
const PBF_RX_MAX: u32 = 0x040C;
const BCN_OFFSET: u32 = 0x041C;
const RF_BYPASS0: u32 = 0x0504;
const RF_SETTING0: u32 = 0x050C;
const RF_POWER: u32 = 0x0530;
const MCU_CLOCK_CTL: u32 = 0x0708;
const MCU_STATUS: u32 = 0x0730;
const MCU_SEMAPHORE3: u32 = 0x07BC;
const FCE_PSE_CTRL: u32 = 0x0800;
const FCE_L2_STUFF: u32 = 0x080C;
const TX_CPU_FCE_BASE: u32 = 0x09A0;
const TX_CPU_FCE_MAX_COUNT: u32 = 0x09A4;
const FCE_PDMA: u32 = 0x09C4;
const FCE_SKIP_FS: u32 = 0x0A6C;
const MAC_VERSION: u32 = 0x1000;
const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_ADDR: u32 = 0x1008;
const MAC_BSSID: u32 = 0x1010;
const MAX_LEN_CFG: u32 = 0x1018;
const BCN_BYPASS: u32 = 0x108C;
/// Addresses of the access points to listen to, 8 bytes each.
const PEER_BSSID: u32 = 0x1090;
const MAC_ERROR: u32 = 0x10F4;
const XIFS_CFG: u32 = 0x1100;
const BKOFF_SLOT_CFG: u32 = 0x1104;
const CH_TIME_CFG: u32 = 0x110C;
const BCN_TIME_CFG: u32 = 0x1114;
const ED_CCA_TIMER: u32 = 0x1140;
const MAC_STATUS: u32 = 0x1200;
const BB_PA_MODE: u32 = 0x1214;
const RF_PA_MODE: u32 = 0x121C;
const RF_PA_ADJ: u32 = 0x1228;
/// Channel access parameters of the four queues.
const EDCA_CFG: u32 = 0x1300;
/// Per-rate transmit power: registers 0 to 4, and 7 to 9.
const TX_PWR_CFG: u32 = 0x1314;
const TX_PWR_CFG7: u32 = 0x13D4;
const TX_PIN_CFG: u32 = 0x1328;
const TX_BAND_CFG: u32 = 0x132C;
const TX_SW_CFG0: u32 = 0x1330;
const TX_SW_CFG1: u32 = 0x1334;
const TXOP_CTRL_CFG: u32 = 0x1340;
const TX_RTS_CFG: u32 = 0x1344;
const TX_TIMEOUT_CFG: u32 = 0x1348;
const TX_LINK_CFG: u32 = 0x1350;
const PROT_CFG: u32 = 0x1364;
const PROT_CFG6: u32 = 0x13E0;
const TX_GAIN_CORR: u32 = 0x13A0;
const TX_ALC_CFG0: u32 = 0x13B0;
const TX_ALC_CFG1: u32 = 0x13B4;
const TX_ALC_CFG2: u32 = 0x13A8;
const TX_ALC_CFG3: u32 = 0x13AC;
const TX_ALC_CFG4: u32 = 0x13C0;
const RX_FILTER: u32 = 0x1400;
const AUTO_RSP_CFG: u32 = 0x1404;
const EXT_CCA_CFG: u32 = 0x141C;
const TXOP_HLDR_ET: u32 = 0x1608;
const RX_STAT1: u32 = 0x1704;
/// Stations' addresses, 8 bytes each.
const WCID_ADDR: u32 = 0x1800;
const WCID_ATTR: u32 = 0xA800;
const SHARED_KEYS: [u32; 2] = [0xAC00, 0xB400];
const SHARED_KEY_MODE: [u32; 2] = [0xB000, 0xB3F0];

// the baseband's blocks
const fn agc(n: u32) -> u32 {
    0x2300 + 4 * n
}
const fn rxo(n: u32) -> u32 {
    0x2900 + 4 * n
}
const BBP_BANDWIDTH: u32 = 0x2004;
const BBP_RESET: u32 = 0x2010;
const BBP_TSSI: u32 = 0x2088;
const BBP_BUSY: u32 = 0x2130;
const TXO4: u32 = 0x2610;
const TXBE0: u32 = 0x2700;
const TXBE5: u32 = 0x2714;

// among the "CFG" registers
const CFG_RF: u16 = 0x0130;
const CFG_POWER: u16 = 0x0148;
const CFG_CRYSTAL5: u16 = 0x0114;
const CFG_CRYSTAL6: u16 = 0x0118;
const CFG_USB_DMA: u16 = 0x9018;

const WLAN_ON: u32 = 1 << 1 | 1; // with its clock
const WLAN_RESET_RF: u32 = 1 << 2;
const WLAN_FORCE_ANTENNA: u32 = 1 << 5;
const DMA_BUSY: u32 = 1 << 3 | 1 << 1;
const USB_TX_BUSY: u32 = 1 << 31;
const USB_RX_BUSY: u32 = 1 << 30;
const USB_TX_EN: u32 = 1 << 23;
const USB_RX_EN: u32 = 1 << 22;
const USB_RX_AGG_EN: u32 = 1 << 21;
const USB_RX_PAD: u32 = 1 << 18;
const MAC_RX_EN: u32 = 1 << 3;
const MAC_TX_EN: u32 = 1 << 2;
const MAC_RESET: u32 = 1 << 1 | 1;
const ED_CCA_EN: u32 = 1 << 20;
const TX40_BLOCK: u32 = 1 << 1;
/// Received frames to drop: damaged ones, unicast to others, duplicates, control frames.
const RX_DROP: u32 = 0x1_7F97;
/// Chip revisions that differ.
const REV_E3: u8 = 0x22;
const REV_E4: u8 = 0x33;

// commands for the microcontroller
const CMD_FUNCTION: u8 = 1;
const CMD_LOAD_CR: u8 = 2;
const CMD_INIT_GAIN: u8 = 3;
const CMD_POWER: u8 = 20;
const CMD_CHANNEL: u8 = 30;
const CMD_CALIBRATE: u8 = 31;
const POWER_RADIO_ON: u32 = 0x31;
// what it calibrates
const CAL_R: u32 = 1;
const CAL_TEMP_SENSOR: u32 = 2;
const CAL_RX_DC: u32 = 3;
const CAL_RC: u32 = 4;
const CAL_LC: u32 = 6;
const CAL_TX_LEAK: u32 = 7;
const CAL_TX_IQ: u32 = 8;
const CAL_TX_POWER: u32 = 9;
const CAL_TX_POWER_COMP: u32 = 10;
const CAL_TX_LINEARITY: u32 = 11;
const CAL_RX_IQ: u32 = 12;
const CAL_TX_SHAPING: u32 = 15;

// the efuse's contents
const ROM_MAC: usize = 0x04;
const ROM_CONF0: usize = 0x34;
const ROM_CONF1: usize = 0x36;
const ROM_CRYSTAL1: usize = 0x3A;
const ROM_CONF2: usize = 0x42;
const ROM_LNA: usize = 0x44;
const ROM_RSSI_2G: usize = 0x46;
const ROM_RSSI_5G: usize = 0x4A;
const ROM_EXT_PA: usize = 0x54;
const ROM_POWER_2G: [usize; 2] = [0x56, 0x5C];
const ROM_POWER_5G: [usize; 2] = [0x62, 0x80];
const ROM_CRYSTAL2: usize = 0x9E;
/// Per-rate power: 11b, then 11a/g on 2.4 and on 5 GHz, 11n, and 11ac.
const ROM_RATE_CCK: usize = 0xA0;
const ROM_RATE_OFDM: [usize; 2] = [0xA2, 0xB2];
const ROM_RATE_HT: usize = 0xA6;
const ROM_RATE_VHT: usize = 0xBE;
const ROM_TARGET: [usize; 2] = [0xF7, 0xF8];
/// Gain of the amplifiers for received signals: 2.4 GHz, then 5 GHz by group of channels.
const ROM_GAIN_2G: usize = 0xF9;
const ROM_GAIN_5G: usize = 0xFA;
const ROM_BT_RCAL: usize = 0x138;

/// The most the two antennas may send together: 20 dBm, what most channels allow everywhere. In
/// half dBm per antenna.
const POWER_LIMIT: i8 = 20 * 2 - 6;

/// Places in the list of per-rate powers.
const RATES: usize = 30;
const CCK: usize = 0;
const OFDM: usize = 4;
const HT: usize = 12;
const VHT: usize = 28;

/// What comes in front of a received frame, and its flags.
const RXWI: usize = 32;
const RX_CRC_ERROR: u32 = 1 << 8;
const RX_PADDED: u32 = 1 << 14;
/// Bulk OUT endpoint for frames (the first one is the microcontroller's).
const EP_BEST_EFFORT: usize = 1;
/// The access point's place in the station table, and what stands for "none".
const STATION_AP: u8 = 1;
const STATION_NONE: u8 = 0xFF;
/// The access point is known by `PEER_BSSID`, not by the interface's own address.
const PEER_IS_AP: u32 = 1 << 11;
const RATE_OFDM: u16 = 1 << 13;
/// How often gain and transmit power are readjusted.
const TUNE_MS: u64 = 1000;

/// The efuse's fields mark what the factory didn't set with 0 or 0xFF.
fn set(v: u8) -> bool {
    v != 0 && v != 0xFF
}
/// `bits` wide, the topmost bit set for positive numbers.
fn signed(v: u8, bits: u32) -> i8 {
    let size = (v & ((1u32 << (bits - 1)) - 1) as u8) as i8;
    if v >> (bits - 1) & 1 != 0 { size } else { -size }
}
/// Seven bits like that, valid if the eighth is set.
fn signed_opt(v: u8) -> i8 {
    if v & 0x80 != 0 { signed(v, 7) } else { 0 }
}
fn rate_power(v: u8) -> i8 {
    if set(v) { signed_opt(v) } else { 0 }
}

/// Transmit power for a channel by the efuse: the target, and per antenna what sets it.
struct Power {
    target: u8,
    antennas: [AntennaPower; 2],
}
#[derive(Clone, Copy)]
struct AntennaPower {
    slope: u8,
    offset: u8,
    target: i8,
    delta: i8,
}

/// The receiver's gain, which the driver keeps fitting to the signal.
#[derive(Default)]
struct Gain {
    initial: [u8; 2],
    current: [u8; 2],
    adjust: i32,
    /// 2: strong signal, 1: medium, 0: weak; -1: not set since the last channel change.
    level: i32,
}

struct Card {
    io: MediatekUsb,
    asic: u32,
    /// The efuse's contents: identity and factory calibration.
    rom: [u8; 512],
    mac: [u8; 6],
    channel: u8,
    /// Fully calibrated on the channel (scanning doesn't need that).
    tuned: bool,
    /// The joined network's channel.
    home: u8,
    /// What needs to be calibrated only once is.
    radio_ready: bool,
    /// Corrections of the signal readings.
    lna: i8,
    rssi_offset: [i8; 2],
    high_gain: [i8; 2],
    gain: Gain,
    /// Transmit power measurement: calibrated, started, and the amplifier's correction done.
    power_ready: bool,
    power_pending: bool,
    linear: bool,
    /// Average strength of the access point's frames (-dBm, times 1024), and rounds of tuning
    /// since the last one.
    average: u32,
    quiet: u32,
    next_tune: u64,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    bssid: [u8; 6],
    connected: bool,
}

impl core::ops::Deref for Card {
    type Target = MediatekUsb;
    fn deref(&self) -> &MediatekUsb {
        &self.io
    }
}

impl Card {
    fn new(link: UsbLink) -> Card {
        Card {
            io: MediatekUsb::new(link, USB_ID, true),
            asic: 0,
            rom: [0xFF; 512],
            mac: [0; 6],
            channel: 0,
            tuned: false,
            home: 0,
            radio_ready: false,
            lna: 0,
            rssi_offset: [0; 2],
            high_gain: [0; 2],
            gain: Gain::default(),
            power_ready: false,
            power_pending: false,
            linear: false,
            average: 0,
            quiet: 0,
            next_tune: 0,
            frames: VecDeque::new(),
            bssid: [0; 6],
            connected: false,
        }
    }

    fn rev(&self) -> u8 {
        self.asic as u8
    }
    fn is_7612(&self) -> bool {
        self.asic >> 16 == 0x7612
    }
    fn rom16(&self, at: usize) -> u16 {
        u16::from_le_bytes([self.rom[at], self.rom[at + 1]])
    }

    // ------------------------------------------------------------ power and firmware
    /// mt76x2_reset_wlan
    fn wlan_on(&self) {
        let mut v = self.r32(WLAN_CTRL) & !WLAN_FORCE_ANTENNA;
        if v & 1 != 0 {
            self.w32(WLAN_CTRL, v | WLAN_RESET_RF);
            busy_wait_us(20);
            v &= !WLAN_RESET_RF;
        }
        self.w32(WLAN_CTRL, v);
        busy_wait_us(20);
        self.set32(WLAN_CTRL, WLAN_ON);
        busy_wait_us(20);
    }

    /// mt76x2u_power_on
    fn power_on(&self) {
        self.cfg_set(CFG_POWER, 1);
        let up = 1 << 28 | 1 << 13 | 1 << 12;
        let on = (0..100).any(|_| {
            busy_wait_us(10);
            self.cfg_read(CFG_POWER) & up == up
        });
        if !on {
            crate::klog!("{USB_ID}: the radio's power supply doesn't report ready (continuing)");
        }
        self.cfg_clr(CFG_POWER, 0x7F << 16);
        busy_wait_us(10);
        self.cfg_clr(CFG_POWER, 0xF << 24);
        busy_wait_us(10);
        self.cfg_set(CFG_POWER, 0xF << 24);
        self.cfg_clr(CFG_POWER, 0xFFF);
        self.cfg_clr(0x1204, 1 << 3); // converters
        self.cfg_set(0x80, 1);
        self.cfg_clr(0x64, 1 << 18); // baseband out of reset
        for shift in [0, 8] {
            self.cfg_set(CFG_RF, 1 << shift);
            busy_wait_us(10);
            self.cfg_set(CFG_RF, (1 << 1 | 1 << 3 | 1 << 4 | 1 << 5) << shift);
            busy_wait_us(10);
            self.cfg_clr(CFG_RF, (1 << 2) << shift);
            busy_wait_us(10);
            self.power_on_patch();
            self.set32(RF_POWER, 0xF);
        }
    }

    fn power_on_patch(&self) {
        self.cfg_set(CFG_RF, 1 << 16 | 1);
        busy_wait_us(1);
        self.cfg_clr(0x1C, 0xFF);
        self.cfg_set(0x1C, 0x30);
        self.cfg_write(0x14, 0x484F);
        busy_wait_us(1);
        self.cfg_set(CFG_RF, 1 << 17);
        busy_wait_us(150);
        self.cfg_clr(CFG_RF, 1 << 16);
        busy_wait_us(50);
        self.cfg_set(0x14C, 1 << 20 | 1 << 19);
    }

    fn wait_mac(&self) -> Result<(), String> {
        if self.poll32(MAC_VERSION, 500, 5000, |v| v != 0 && v != u32::MAX) { Ok(()) } else { Err("the MAC doesn't answer".into()) }
    }

    /// Let the microcontroller take firmware over USB.
    fn loader_on(&self) {
        self.w32(FCE_PSE_CTRL, 1);
        self.w32(TX_CPU_FCE_BASE, 0x40_0230);
        self.w32(TX_CPU_FCE_MAX_COUNT, 1);
        self.w32(FCE_PDMA, 0x44);
        self.w32(FCE_SKIP_FS, 3);
    }
    fn mcu_reset(&self) {
        self.mode(1, &[]);
        busy_wait_us(5000);
    }
    fn usb_dma_on(&self) {
        self.cfg_write(CFG_USB_DMA, USB_RX_EN | USB_TX_EN | 0x20);
    }

    /// Patch the ROM (mt76x2u_mcu_load_rom_patch). It is shared with the Bluetooth half in the
    /// chips that have one, which may have been first.
    fn patch_rom(&self) -> Result<(), String> {
        let shared = !self.is_7612();
        if shared && !self.poll32(MCU_SEMAPHORE3, 60, 10_000, |v| v & 1 != 0) {
            return Err("the ROM can't be patched, something else is using it".into());
        }
        let (reg, bit) = if self.rev() >= REV_E3 { (MCU_CLOCK_CTL, 1) } else { (MCU_STATUS, 1 << 1) };
        if shared && self.r32(reg) & bit != 0 {
            crate::klog!("{USB_ID}: the ROM is patched already");
            return Ok(());
        }
        self.usb_dma_on();
        self.mcu_reset();
        self.loader_on();
        let r = self.write_firmware(PATCH_AT, &ROM_PATCH[PATCH_HEADER..], PATCH_PIECE).and_then(|_| {
            self.class_mode(0x12, &[0x6F, 0xFC, 0x08, 0x01, 0x20, 0x04, 0x00, 0x00, 0x00, 0x09, 0x00]); // apply
            self.class_mode(0x12, &[0x6F, 0xFC, 0x05, 0x01, 0x07, 0x01, 0x00, 0x04]); // restart
            busy_wait_us(20_000);
            if self.poll32(reg, 10, 10_000, |v| v & bit != 0) { Ok(()) } else { Err("the ROM patch wasn't accepted".into()) }
        });
        if shared {
            self.w32(MCU_SEMAPHORE3, 1);
        }
        r
    }

    /// mt76x2u_mcu_load_firmware
    fn load_firmware(&self) -> Result<(), String> {
        let word = |at: usize| u32::from_le_bytes([FIRMWARE[at], FIRMWARE[at + 1], FIRMWARE[at + 2], FIRMWARE[at + 3]]);
        let (code, data) = FIRMWARE[FW_HEADER..].split_at(word(0) as usize);
        let version = word(8) >> 16;
        self.mcu_reset();
        self.usb_dma_on();
        self.loader_on();
        self.write_firmware(FW_CODE, code, FW_PIECE)?;
        self.write_firmware(FW_DATA + if self.rev() >= REV_E3 { 0x800 } else { 0 }, &data[..word(4) as usize], FW_PIECE)?;
        self.mode(0x12, &[]);
        if !self.poll32(MCU_STATUS, 10, 10_000, |v| v & 1 != 0) {
            return Err(format!("the firmware didn't start (status {:#010x})", self.r32(MCU_STATUS)));
        }
        self.set32(MCU_STATUS, 1 << 1);
        self.w32(FCE_PSE_CTRL, 1);
        crate::klog!("{USB_ID}: firmware {}.{}.{:02} running", version >> 12, version >> 8 & 0xF, version & 0xF);
        Ok(())
    }

    fn read_rom(&mut self) {
        for at in (0..self.rom.len()).step_by(4) {
            let word = self.eeprom32(at as u16);
            self.rom[at..at + 4].copy_from_slice(&word);
        }
        self.mac.copy_from_slice(&self.rom[ROM_MAC..ROM_MAC + 6]);
        mtusb::check_mac(&mut self.mac, USB_ID);
    }

    // ------------------------------------------------------------ setup
    /// The crystal's fine tuning and what goes with it (mt76x2u_mac_fixup_xtal).
    fn crystal_init(&self) {
        let [trim, coarse] = self.rom16(ROM_CRYSTAL2).to_le_bytes();
        let offset = match trim {
            0xFF => 0,
            t if t & 0x80 != 0 => -((t & 0x7F) as i32),
            t => t as i32,
        };
        let coarse = match (coarse, self.rom[ROM_CRYSTAL1]) {
            (c, _) if set(c) => c,
            (_, c) if set(c) => c,
            _ => 0x14,
        };
        let c2 = (coarse & 0x7F) as i32 + offset;
        self.cfg_write(CFG_CRYSTAL5, self.cfg_read(CFG_CRYSTAL5) & !(0x7F << 8) | (c2 as u32 & 0x7F) << 8);
        self.cfg_set(CFG_CRYSTAL6, 0x7F << 8);
        self.w32(RF_BYPASS0, 0x0600_0000);
        self.w32(RF_SETTING0, 0x0880_0000);
        busy_wait_us(5000);
        self.w32(RF_BYPASS0, 0);
        self.rmw(XIFS_CFG, 0xFF << 8, 0xD << 8);
        self.rmw(BKOFF_SLOT_CFG, 0xF << 8, 1 << 8);
        self.clr32(FCE_L2_STUFF, 1 << 4);
        match self.rom16(ROM_CONF2) >> 9 & 3 {
            0 => self.w32(CRYSTAL_CTRL7, 0x5C1F_EE80),
            1 => self.w32(CRYSTAL_CTRL7, 0x5C1F_EED0),
            _ => {}
        }
    }

    /// mt76x2u_mac_reset
    fn mac_reset(&self) {
        self.w32(WPDMA_GLO_CFG, 1 << 5 | 1 << 4);
        self.w32(PBF_TX_MAX, 0xEFEF_3F1F);
        self.w32(PBF_RX_MAX, 0xFEBF);
        for &(a, v) in tables::MAC {
            self.w32(a as u32, v);
        }
        self.w32(TX_LINK_CFG, 0x1020);
        self.w32(AUTO_RSP_CFG, 0x13);
        self.w32(MAX_LEN_CFG, 0x2F00);
        self.w32(WMM_AIFSN, 0x2273);
        self.w32(WMM_CWMIN, 0x2344);
        self.w32(WMM_CWMAX, 0x34AA);
        self.clr32(MAC_SYS_CTRL, MAC_RESET);
        if self.is_7612() {
            self.clr32(COEX_CFG0, 1); // no Bluetooth to share the antennas with
        }
        self.set32(EXT_CCA_CFG, 0xF000);
        self.clr32(TX_ALC_CFG4, 1 << 31);
        self.crystal_init();
    }

    /// Zeros in `len` bytes of the chip's memory.
    fn clear(&self, a: u32, len: u32) {
        for at in (0..len).step_by(64) {
            self.write_block(a + at, &[0; 64][..(len - at).min(64) as usize]);
        }
    }

    /// mt76x2u_init_hardware, from where the firmware runs
    fn mac_init(&self) -> Result<(), String> {
        if !self.poll32(WPDMA_GLO_CFG, 10, 10_000, |v| v & DMA_BUSY == 0) {
            return Err("the DMA engine is stuck".into());
        }
        self.wait_mac()?;
        // one received frame per USB transfer
        self.cfg_write(CFG_USB_DMA, self.cfg_read(CFG_USB_DMA) & !USB_RX_AGG_EN | USB_RX_PAD | USB_RX_EN | USB_TX_EN);
        self.command(CMD_FUNCTION, &[1, 1], false)?; // choice of queues
        self.command(CMD_POWER, &[POWER_RADIO_ON, 0], false)?;
        self.mac_reset();
        self.write_mac(MAC_ADDR, &self.mac, 0xFF);
        self.write_mac(MAC_BSSID, &self.mac, 1 << 5 | 7 << 2 | 3);
        for i in 0..8 {
            self.w32(PEER_BSSID + 8 * i, 0);
            self.rmw(PEER_BSSID + 8 * i + 4, 0xFFFF, 0);
        }
        if !self.poll32(MAC_STATUS, 10, 10_000, |v| v & 0x3 == 0) {
            return Err("the MAC doesn't come to rest".into());
        }
        // no stations and no keys in the hardware
        self.clear(WCID_ATTR, 4 * 256);
        self.clear(WCID_ADDR, 8 * 128);
        for i in 0..2 {
            self.clear(SHARED_KEYS[i], 32 * 4 * 8);
            self.clear(SHARED_KEY_MODE[i], 16);
        }
        // no beacons of our own
        self.clr32(BCN_TIME_CFG, 1 << 20 | 1 << 19 | 1 << 16);
        self.set32(BCN_TIME_CFG, 3 << 17);
        self.w32(BCN_BYPASS, 0xFFFF);
        for (i, v) in [0x4B32_1900, 0x64, 0, 0].into_iter().enumerate() {
            self.w32(BCN_OFFSET + 4 * i as u32, v);
        }
        self.rmw(US_CYC_CFG, 0xFF, 0x1E);
        self.w32(TXOP_CTRL_CFG, 0x583F);
        // the microcontroller sets up radio and baseband by the efuse's description of the board
        let board = 1 << 31 | (self.rom[ROM_CONF0 + 1] as u32) | (self.rom[ROM_CONF1] as u32) << 8;
        self.command(CMD_LOAD_CR, &[2, board], true)?;
        // both antennas
        self.rmw(agc(0), 1 << 4, 1 << 3);
        self.set32(TXBE5, 3);
        self.mac_stop();
        Ok(())
    }

    /// Stop the MAC and wait until its queues are empty (mt76x2u_mac_stop).
    fn mac_stop(&self) {
        let rts = self.r32(TX_RTS_CFG);
        self.w32(TX_RTS_CFG, rts & !0xFF); // no more retries
        self.clr32(TXOP_CTRL_CFG, ED_CCA_EN);
        self.clr32(TXOP_HLDR_ET, TX40_BLOCK);
        let usb_idle = |busy: u32| {
            (0..200).any(|i| {
                busy_wait_us(50);
                self.cfg_read(CFG_USB_DMA) & busy == 0 && i >= 10
            })
        };
        usb_idle(USB_TX_BUSY);
        self.poll32(0x0438, 200, 10, |v| v == 0 && self.r32(0x0A30) & 0xFF == 0 && self.r32(0x0A34) & 0xFF00_FF00 == 0);
        self.clr32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
        if !self.poll32(MAC_STATUS, 200, 10, |v| v & 1 == 0 && self.r32(BBP_BUSY) == 0) {
            for bit in [1 << 1, 1] {
                self.set32(BBP_RESET, bit);
                self.clr32(BBP_RESET, bit);
            }
        }
        self.poll32(0x0430, 200, 1000, |v| v & 0xFF_0000 == 0 && self.r32(0x0A30) == 0 && self.r32(0x0A34) == 0);
        if !self.poll32(MAC_STATUS, 200, 10, |v| v & 2 == 0) {
            crate::klog!("{USB_ID}: the receiver doesn't stop (continuing)");
        }
        usb_idle(USB_RX_BUSY);
        self.w32(TX_RTS_CFG, rts);
    }

    /// The same for a moment only, to change the channel (mt76x2_mac_stop).
    fn mac_pause(&self) {
        self.clr32(TXOP_CTRL_CFG, ED_CCA_EN);
        self.clr32(TXOP_HLDR_ET, TX40_BLOCK);
        self.w32(MAC_SYS_CTRL, 0);
        let rts = self.r32(TX_RTS_CFG);
        self.w32(TX_RTS_CFG, rts & !0xFF);
        self.poll32(MAC_STATUS, 300, 1, |v| v & 3 == 0 && self.r32(BBP_BUSY) == 0);
        self.w32(TX_RTS_CFG, rts);
    }

    /// mt76x02u_mac_start, and what Linux's Wi-Fi layer sets when an adapter is switched on
    fn start_mac(&self) -> Result<(), String> {
        self.w32(MAC_SYS_CTRL, MAC_TX_EN);
        if !self.poll32(WPDMA_GLO_CFG, 200, 1000, |v| v & DMA_BUSY == 0) {
            return Err("the DMA engine is busy".into());
        }
        self.w32(RX_FILTER, RX_DROP);
        self.w32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
        // each queue's longest burst (in 32 us), wait, and range of the random backoff (2^n - 1)
        let mut burst = [0; 2];
        let (mut wait, mut least, mut most) = (0, 0, 0);
        for (q, (txop, aifs, min, max)) in [(0u32, 3u32, 4u32, 10u32), (0, 7, 4, 10), (94, 2, 3, 4), (47, 2, 2, 3)].into_iter().enumerate() {
            self.w32(EDCA_CFG + 4 * q as u32, max << 16 | min << 12 | aifs << 8 | txop);
            burst[q / 2] |= txop << (16 * (q % 2));
            wait |= aifs << (4 * q);
            least |= min << (4 * q);
            most |= max << (4 * q);
        }
        self.w32(WMM_TXOP, burst[0]);
        self.w32(WMM_TXOP + 4, burst[1]);
        self.rmw(WMM_AIFSN, 0xFFFF, wait);
        self.rmw(WMM_CWMIN, 0xFFFF, least);
        self.rmw(WMM_CWMAX, 0xFFFF, most);
        // protection only for frames that ask for it, at 24 Mb/s
        self.clr32(PROT_CFG, 3 << 16);
        self.clr32(PROT_CFG + 4, 3 << 16);
        for (i, rate) in [0x2004, 0x2084, 0x2004, 0x2084].into_iter().enumerate() {
            self.rmw(PROT_CFG + 8 + 4 * i as u32, 0x3_FFFF, rate);
        }
        for (i, rate) in [0x2004, 0x2084, 0x2104].into_iter().enumerate() {
            self.rmw(PROT_CFG6 + 4 * i as u32, 0x3_FFFF, rate);
        }
        self.set_timing(false, false);
        Ok(())
    }

    /// Whether the network allows short preambles and slots.
    fn set_timing(&self, short_preamble: bool, short_slot: bool) {
        self.rmw(AUTO_RSP_CFG, 1 << 4, (short_preamble as u32) << 4);
        let slot = if short_slot { 9 } else { 20 };
        self.rmw(BKOFF_SLOT_CFG, 0xFF, slot);
        let sifs = self.r32(XIFS_CFG) >> 8 & 0xFF;
        self.rmw(TX_TIMEOUT_CFG, 0xFF << 8, (slot + sifs & 0xFF) << 8);
    }

    // ------------------------------------------------------------ what the efuse says
    fn is_5ghz(&self) -> bool {
        self.channel > 14
    }
    /// The board has its own transmit amplifier for this band.
    fn external_pa(&self) -> bool {
        self.rom16(ROM_CONF0) >> if self.is_5ghz() { 9 } else { 8 } & 1 == 0
    }
    /// The same for received signals.
    fn external_lna(&self) -> bool {
        self.rom16(ROM_CONF1) >> if self.is_5ghz() { 3 } else { 2 } & 1 != 0
    }
    /// Transmit power is measured and corrected (rather than corrected by temperature).
    fn measures_power(&self) -> bool {
        let conf = self.rom16(ROM_CONF1);
        let by_temperature = self.rom16(ROM_EXT_PA) & 1 << 15 != 0 && conf & 1 << 1 != 0;
        !by_temperature && conf & 1 << 13 != 0
    }

    /// Which of the efuse's groups of 5 GHz channels this one is in.
    fn group(&self) -> usize {
        match self.channel {
            184..=196 => 0,
            0..=48 => 1,
            49..=64 => 2,
            65..=114 => 3,
            115..=144 => 4,
            _ => 5,
        }
    }

    /// Corrections for received signals; returns what the microcontroller needs of them
    /// (mt76x2_read_rx_gain).
    fn read_rx_gain(&mut self) -> u32 {
        let ch = self.channel;
        let high = self.rom[if self.is_5ghz() { ROM_GAIN_5G + self.group() } else { ROM_GAIN_2G }];
        self.high_gain = if set(high) { [signed(high & 0xF, 4), signed(high >> 4, 4)] } else { [0; 2] };
        let offsets = if self.is_5ghz() { ROM_RSSI_5G } else { ROM_RSSI_2G };
        for i in 0..2 {
            let v = self.rom[offsets + i];
            self.rssi_offset[i] = if set(v) { signed_opt(v) } else { 0 };
        }
        // 2.4 GHz, then the lower, middle and upper part of 5 GHz
        let low = self.rom[ROM_LNA + 1];
        let or_low = |v: u8| if set(v) { v } else { low };
        let gains = [self.rom[ROM_LNA], low, or_low(self.rom[0x49]), or_low(self.rom[0x4D])];
        let lna = match ch {
            _ if self.external_lna() => 0,
            0..=14 => gains[0],
            15..=64 => gains[1],
            65..=128 => gains[2],
            _ => gains[3],
        };
        self.lna = signed(if lna == 0xFF { 0 } else { lna }, 8);
        u32::from_le_bytes(gains)
    }

    /// Power of each rate, relative to the target (mt76x2_get_rate_power).
    fn rate_powers(&self) -> [i8; RATES] {
        let mut t = [0; RATES];
        let mut pairs = |at: usize, rom: usize, n: usize| {
            for i in 0..n {
                t[at + 2 * i..at + 2 * i + 2].fill(rate_power(self.rom[rom + i]));
            }
        };
        pairs(CCK, ROM_RATE_CCK, 2);
        pairs(OFDM, ROM_RATE_OFDM[self.is_5ghz() as usize], 4);
        pairs(HT, ROM_RATE_HT, 8);
        // only the 5 GHz half of this field is in it; for 2.4 GHz the reference takes nothing
        if self.is_5ghz() {
            pairs(VHT, ROM_RATE_VHT + 1, 1);
        }
        t
    }

    /// mt76x2_get_power_info
    fn power_info(&self) -> Power {
        let ch = self.channel;
        let antennas = [0, 1].map(|i| {
            let (at, delta) = if self.is_5ghz() {
                let upper = matches!(ch, 192.. | 44..=51 | 58..=97 | 106..=115 | 130..=148 | 157..=183);
                (ROM_POWER_5G[i] + 5 * self.group(), if upper { 4 } else { 3 })
            } else {
                (ROM_POWER_2G[i], if ch < 6 { 3 } else if ch < 11 { 4 } else { 5 })
            };
            let d = &self.rom[at..];
            AntennaPower { slope: d[0], offset: d[1], target: d[2] as i8, delta: signed_opt(d[delta]) }
        });
        let mut target = self.rom[ROM_TARGET[self.is_5ghz() as usize]];
        if self.measures_power() || !set(target) {
            target = antennas[0].target as u8;
        }
        Power { target, antennas }
    }

    // ------------------------------------------------------------ channel
    /// Amplifier settings for the band (mt76x2_phy_set_txpower_regs, mt76x2_configure_tx_delay).
    fn set_amplifiers(&self) {
        let pa = self.external_pa();
        let (alc, adjust, mode, correction, alc4) = match (self.is_5ghz(), pa) {
            (false, true) => ([0x3516_0A00, 0x3516_0A06], [0xEC00; 2], [0x0100_55FF, 0x0055_0055], [0x3C3C_023C; 2], 0x1818),
            (false, false) => ([0x3516_0A00, 0x3516_0A06], [0xF400_0200, 0xFA00_0200], [0x0100_55FF, 0x0055_0055], [0x0F3C_3C3C; 2], 0x0606),
            (true, true) => ([0x2F0F_0400, 0x2F0F_0476], [0x0400_0000; 2], [0xFFFF, 0x00FF_00FF], [0x363C_023C; 2], 0x1818),
            (true, false) => ([0x1B0F_0400, 0x1B0F_0476], [0; 2], [0xFFFF, 0x00FF_00FF], [0x383C_023C, 0x2428_2E28], 0),
        };
        let pair = |a: u32, [first, second]: [u32; 2]| {
            self.w32(a, first);
            self.w32(a + 4, second);
        };
        self.w32(TX_ALC_CFG2, alc[0]);
        self.w32(TX_ALC_CFG3, alc[1]);
        pair(RF_PA_ADJ, adjust);
        pair(BB_PA_MODE, mode);
        pair(RF_PA_MODE, mode);
        pair(TX_GAIN_CORR, correction);
        self.w32(TX_ALC_CFG4, alc4);
        self.w32(TX_SW_CFG0, if pa { 0x0010_1101 } else { 0x0010_1001 });
        self.w32(TX_SW_CFG1, if pa { 0x0001_1414 } else { 0x0002_1414 });
        self.rmw(XIFS_CFG, 0xFF << 8, 15 << 8);
    }

    /// Transmit power: a base for each antenna and what each rate adds to it
    /// (mt76x2_phy_set_txpower).
    fn set_power(&self) {
        let p = self.power_info();
        let mut t = self.rate_powers().map(|r| r.wrapping_add(p.target as i8).min(POWER_LIMIT));
        let mut base = t.iter().filter(|&&r| r != 0).min().map_or(0, |&r| r as i32);
        let delta = base - p.target as i32;
        let mut start = p.antennas.map(|a| a.target as i32 + a.delta as i32 + delta);
        let gain = start[0].min(start[1]);
        if gain < 0 {
            base -= gain;
            start = start.map(|s| s - gain);
        } else if gain > 0x2F {
            base -= gain - 0x2F;
            start = [0x2F; 2];
        }
        for r in &mut t {
            *r = (*r as i32 - base) as i8;
        }
        let word = |v: [i8; 4]| u32::from_le_bytes(v.map(|r| r as u8 & 0x3F));
        self.rmw(TX_ALC_CFG0, 0x3F, start[0] as u32 & 0x3F);
        self.rmw(TX_ALC_CFG0, 0x3F00, (start[1] as u32 & 0x3F) << 8);
        let (ofdm, ht, vht) = (&t[OFDM..], &t[HT..], &t[VHT..]);
        for (i, v) in [
            [t[0], t[2], ofdm[0], ofdm[2]],
            [ofdm[4], ofdm[6], ht[0], ht[2]],
            [ht[4], ht[6], ht[8], ht[10]],
            [ht[12], ht[14], ht[0], ht[2]],
            [ht[4], ht[6], 0, 0],
        ]
        .into_iter()
        .enumerate()
        {
            self.w32(TX_PWR_CFG + 4 * i as u32, word(v));
        }
        for (i, v) in [[ofdm[7], vht[0], ht[7], vht[1]], [ht[14], 0, vht[0], vht[1]], [ht[7], 0, vht[0], vht[1]]].into_iter().enumerate() {
            self.w32(TX_PWR_CFG7 + 4 * i as u32, word(v));
        }
    }

    fn calibrate(&self, what: u32, value: u32) -> Result<(), String> {
        self.command(CMD_CALIBRATE, &[what, value], true)
    }

    /// Radar has priority on this channel: nothing may be sent before an access point is heard,
    /// and calibration would.
    fn is_dfs(&self) -> bool {
        (52..=144).contains(&self.channel)
    }

    /// mt76x2u_phy_set_channel. While `scanning`, only what is needed to hear and be heard.
    fn tune_radio(&mut self, scanning: bool) -> Result<(), String> {
        let ch = self.channel as u32;
        let mcu_gain = self.read_rx_gain();
        self.set_amplifiers();
        self.set_power();
        self.rmw(TX_BAND_CFG, 0x7, if self.is_5ghz() { 1 << 1 } else { 1 << 2 });
        // 20 MHz
        self.clr32(BBP_BANDWIDTH, 3 << 3);
        self.rmw(agc(0), 7 << 12 | 3 << 8, 1 << 12);
        self.clr32(TXBE0, 3);
        self.rmw(EXT_CCA_CFG, 0xFFF, 0x1E4);
        // both antennas; the second time with "the extension channel", which there is none of
        self.command(CMD_CHANNEL, &[(scanning as u32) << 8 | ch, 0x202], true)?;
        busy_wait_us(5000);
        self.command(CMD_CHANNEL, &[(scanning as u32) << 8 | ch, 0xE0 << 16 | 0x202], true)?;
        self.command(CMD_INIT_GAIN, &[1 << 31 | ch, mcu_gain], true)?;
        if self.rev() >= REV_E3 {
            self.set32(rxo(13), 1 << 10);
        }
        if !self.radio_ready && self.rom[ROM_BT_RCAL] != 0xFF {
            self.calibrate(CAL_R, 0)?;
        }
        self.calibrate(CAL_RX_DC, ch)?;
        if !self.radio_ready {
            self.calibrate(CAL_RC, 0)?;
        }
        self.radio_ready = true;
        self.w32(agc(61), 0xFF64_A4E2);
        self.w32(agc(7), 0x0808_1010);
        self.w32(agc(11), 0x0000_0404);
        self.w32(agc(2), 0x0000_7070);
        self.w32(TXOP_CTRL_CFG, 0x0410_1B3F);
        self.set32(TXO4, 1 << 25);
        self.set32(rxo(13), 1 << 8);
        if scanning {
            return Ok(());
        }

        let five = self.is_5ghz() as u32;
        if !self.is_dfs() {
            if self.is_5ghz() {
                self.calibrate(CAL_LC, 0)?;
            }
            for (what, value) in [(CAL_TX_LEAK, five), (CAL_TX_IQ, five), (CAL_RX_IQ, five), (CAL_TEMP_SENSOR, 0), (CAL_TX_SHAPING, 0)] {
                self.calibrate(what, value)?;
            }
            self.correct_gain();
            self.sensing_init();
        }
        let gain = |reg| (self.r32(agc(reg)) >> 8 & 0x7F) as u8;
        let initial = [gain(8), gain(9)];
        self.gain = Gain { initial, current: initial, level: -1, ..self.gain };
        if self.measures_power() {
            self.rmw(TX_ALC_CFG1, 0x3F, 0x38);
            self.rmw(TX_ALC_CFG2, 0x3F, 0x38);
            if !self.is_dfs() {
                self.calibrate(CAL_TX_POWER, five | (self.external_pa() as u32) << 8)?;
                self.power_ready = true;
            }
        }
        self.tuned = true;
        Ok(())
    }

    /// The efuse's correction of the gain the microcontroller set (mt76x2_apply_gain_adj).
    fn correct_gain(&self) {
        for i in 0..2 {
            let (reg, offset) = (agc(4 + i as u32), self.high_gain[i]);
            let gain = (self.r32(reg) >> 16 & 0x3F) as i32 - offset as i32 / 2;
            self.rmw(reg, 0x3F << 16, (gain as u32 & 0x3F) << 16);
        }
        for i in 0..2 {
            let (reg, offset) = (agc(8 + i as u32), self.high_gain[i]);
            let gain = (self.r32(reg) >> 8 & 0x7F) as i32 + offset as i32;
            self.rmw(reg, 0x7F << 8, (gain as u32 & 0x7F) << 8);
        }
    }

    /// Judge by received frames, not by energy, whether the channel is free (mt76x02_edcca_init).
    fn sensing_init(&self) {
        self.set32(TX_LINK_CFG, 1 << 12);
        self.clr32(TXOP_CTRL_CFG, ED_CCA_EN);
        self.w32(agc(2), 0x0000_7070);
        self.set32(TXOP_HLDR_ET, TX40_BLOCK);
        self.set32(MAC_SYS_CTRL, MAC_TX_EN);
        self.set32(AUTO_RSP_CFG, 1);
        self.set32(TX_PIN_CFG, 1 << 18 | 1 << 16 | 0xF << 8 | 0xF);
        self.r32(ED_CCA_TIMER);
    }

    /// Change the channel (mt76x2u_set_channel).
    fn tune(&mut self, ch: u8, scanning: bool) {
        if ch == 0 || ch == self.channel && (self.tuned || scanning) {
            return;
        }
        self.rx_poll(); // what came in on the old one
        self.mac_pause();
        self.channel = ch;
        self.tuned = false;
        if let Err(e) = self.tune_radio(scanning) {
            crate::klog!("{USB_ID}: channel {ch}: {e}");
        }
        self.w32(CH_TIME_CFG, 0x15F);
        self.w32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
        self.next_tune = uptime_ms() + TUNE_MS;
    }

    // ------------------------------------------------------------ keeping it tuned
    /// Correct the transmit power by what was measured (mt76x2_phy_tssi_compensate): one round
    /// starts the measurement, the next uses it.
    fn compensate_power(&mut self) -> Result<(), String> {
        if !self.power_ready {
            return Ok(());
        }
        if !self.power_pending {
            self.command(CMD_CALIBRATE, &[CAL_TX_POWER_COMP, 1 << 8, 0], true)?;
            self.power_pending = true;
            return Ok(());
        }
        if self.r32(BBP_TSSI) & 1 << 4 != 0 {
            return Ok(());
        }
        self.power_pending = false;
        let [a, b] = self.power_info().antennas;
        let external = self.external_pa();
        self.command(CMD_CALIBRATE, &[CAL_TX_POWER_COMP, 2 << 8 | external as u32, u32::from_le_bytes([a.slope, b.slope, a.offset, b.offset])], true)?;
        if !external && !self.linear {
            busy_wait_us(10_000);
            self.calibrate(CAL_TX_LINEARITY, self.channel as u32)?;
            self.linear = true;
        }
        Ok(())
    }

    /// Fit the receiver's gain to the signal (mt76x2_phy_update_channel_gain).
    fn update_gain(&mut self) {
        let average = if self.average < 1024 || self.quiet >= 5 { -75 } else { -((self.average >> 10) as i32) };
        self.quiet += 1;
        let level = (average > -68) as i32 + (average > -82) as i32;
        let changed = self.gain.level < 0 || (self.gain.level ^ level) & 2 != 0;
        self.gain.level = level;
        if !changed {
            if self.adjust_gain() {
                self.write_gain();
            }
            return;
        }
        self.w32(rxo(14), 0x0056_0423);
        let strong = level == 2;
        let step = if self.external_lna() { 10 } else { 14 };
        let (agc35, agc37) = match (self.is_5ghz(), strong) {
            (false, _) => (0x1111_1516, 0x2121_262C),
            (true, true) => (0x0808_0808, 0x0808_0808),
            (true, false) => (0x1111_1116, 0x2121_262C),
        };
        self.w32(rxo(18), if strong { 0xF000_A990 } else { 0xF000_A991 });
        self.w32(agc(35), agc35);
        self.w32(agc(37), agc37);
        self.gain.adjust = if strong { 0 } else { step };
        self.gain.current = self.gain.initial.map(|g| g.wrapping_sub(if strong { step as u8 } else { 0 }));
        self.write_gain();
        self.r32(RX_STAT1); // start counting false alarms anew
    }

    /// Lower the gain when noise is taken for signals too often (mt76x02_phy_adjust_vga_gain).
    fn adjust_gain(&mut self) -> bool {
        let limit = if self.gain.level > 0 { 16 } else { 4 };
        let false_alarms = self.r32(RX_STAT1) & 0xFFFF;
        let a = &mut self.gain.adjust;
        if false_alarms > 800 && *a < limit {
            *a += 2;
        } else if false_alarms < 10 && *a > 0 || *a >= limit && false_alarms < 500 {
            *a -= 2;
        } else {
            return false;
        }
        true
    }

    /// mt76x2_phy_set_gain_val
    fn write_gain(&self) {
        let v = if self.external_lna() && !self.is_5ghz() { 0x0F36_00F8 } else { 0x1836_00F8 };
        for (i, g) in self.gain.current.into_iter().enumerate() {
            let g = g.wrapping_sub(self.gain.adjust as u8);
            self.w32(agc(8 + i as u32), v | (g as u32 & 0x7F) << 8);
        }
    }

    /// Restart the MAC if it got stuck (mt76x02_check_mac_err).
    fn check_mac(&self) {
        let v = self.r32(MAC_ERROR);
        if v == u32::MAX || v & 1 << 29 == 0 || v & (1 << 7 | 1 << 5) == 0 {
            return;
        }
        crate::klog!("{USB_ID}: the MAC is stuck ({v:#010x}), restarting it");
        self.w32(MAC_SYS_CTRL, 0);
        if self.poll32(MAC_STATUS, 10, 10_000, |v| v & 3 == 0) {
            self.set32(MAC_SYS_CTRL, 1);
            busy_wait_us(10);
        }
        self.w32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
    }

    /// Once a second while on a network's channel.
    fn keep_tuned(&mut self) {
        let now = uptime_ms();
        if !self.tuned || now < self.next_tune {
            return;
        }
        self.next_tune = now + TUNE_MS;
        self.check_mac();
        if let Err(e) = self.compensate_power() {
            crate::klog!("{USB_ID}: adjusting the transmit power: {e}");
        }
        self.update_gain();
    }

    // ------------------------------------------------------------ start
    fn check(&self) -> Result<(), String> {
        match self.errors() {
            0 => Ok(()),
            n => Err(format!("{n} register requests failed")),
        }
    }

    fn bring_up(&mut self) -> Result<(), String> {
        if !self.poll32(ASIC_VERSION, 100, 1000, |v| v != 0 && v != u32::MAX) {
            return Err("the dongle doesn't answer".into());
        }
        self.asic = self.r32(ASIC_VERSION);
        if !matches!(self.asic >> 16, 0x7612 | 0x7632 | 0x7662 | 0x7602) {
            return Err(format!("this isn't an MT7612U (chip {:#010x})", self.asic));
        }
        if self.link.out_endpoints() < 2 || self.link.in_endpoints() < 2 {
            return Err("bulk endpoints are missing".into());
        }
        self.read_rom();
        self.check()?;
        crate::klog!("{USB_ID}: chip {:#010x}, address {}", self.asic, crate::net::fmt_mac(self.mac));
        self.wlan_on();
        self.power_on();
        self.wait_mac()?;
        self.check()?;
        crate::klog!("{USB_ID}: powered on, MAC version {:#010x}", self.r32(MAC_VERSION));
        self.patch_rom()?;
        self.check()?;
        self.load_firmware()?;
        self.link.rx_start_on(1); // the microcontroller's answers
        self.mac_init()?;
        self.check()?;
        crate::klog!("{USB_ID}: MAC, baseband and radio programmed");
        self.link.rx_start();
        self.start_mac()?;
        self.tune(if self.bands().ghz2 { 1 } else { 36 }, true);
        self.check()?;
        crate::klog!("{USB_ID}: ready on channel {}", self.channel);
        Ok(())
    }

    fn bands(&self) -> Bands {
        match self.rom16(ROM_CONF0) >> 12 & 3 {
            1 => Bands { ghz2: true, ghz5: false },
            2 => Bands { ghz2: false, ghz5: true },
            _ => Bands { ghz2: true, ghz5: true },
        }
    }

    // ------------------------------------------------------------ frames
    /// Management, broadcast and handshake frames go out at 1 Mb/s (6 on 5 GHz); data at 24 Mb/s,
    /// stepping down on retries.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 {
            return false;
        }
        let bmc = f[4] & 1 != 0;
        let data = (f[0] >> 2) & 3 == 2 && f[0] >> 4 & 0x4 == 0;
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let slow = !data || bmc || eapol || !self.connected;
        let (rate, ack_us) = match (slow, self.is_5ghz()) {
            (true, false) => (0, 314),
            (true, true) => (RATE_OFDM, 60),
            (false, _) => (RATE_OFDM | 4, 60),
        };
        let mut txwi = [0u8; 20];
        txwi[2..4].copy_from_slice(&rate.to_le_bytes());
        txwi[4] = !bmc as u8; // an acknowledgement is due
        txwi[5] = if !bmc && f[4..10] == self.bssid { STATION_AP } else { STATION_NONE };
        txwi[6..8].copy_from_slice(&(f.len() as u16).to_le_bytes());
        // which antennas send what
        txwi[17] = match self.rev() {
            REV_E4.. => 0x13,
            REV_E3.. => 0x93,
            _ => 0,
        };
        self.send_frame(EP_BEST_EFFORT, mtusb::INFO_80211 | mtusb::INFO_WIV | mtusb::INFO_EDCA, &txwi, f, ack_us)
    }

    fn rx_poll(&mut self) {
        let freq = chan_to_freq(self.channel);
        let mut got = Vec::new();
        self.receive(|d, _| {
            if d.len() < RXWI {
                return;
            }
            let flags = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
            let len = (u16::from_le_bytes([d[6], d[7]]) & 0x3FFF) as usize;
            if flags & RX_CRC_ERROR != 0 {
                return;
            }
            if let Some(f) = mtusb::take_frame(&d[RXWI..], len, flags & RX_PADDED != 0) {
                got.push((f, self.signal([d[12] as i8, d[13] as i8]), freq));
            }
        });
        for (f, signal, _) in &got {
            if self.connected && f.len() >= 16 && f[10..16] == self.bssid {
                let v = (-(*signal as i32)).max(0) as u32 * 1024;
                self.average = if self.average == 0 { v } else { (self.average * 7 + v) / 8 };
                self.quiet = 0;
            }
        }
        self.frames.extend(got);
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }

    /// Signal strength in dBm from both antennas' readings (mt76x02_mac_get_rssi, mt76_rx_signal).
    fn signal(&self, rssi: [i8; 2]) -> i8 {
        let mut signal = -128i32;
        for (r, offset) in rssi.into_iter().zip(self.rssi_offset) {
            let v = r.wrapping_add(offset).wrapping_sub(self.lna) as i32;
            if v > 0 {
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

impl WifiHw for Radio {
    fn mac(&self) -> [u8; 6] {
        self.card.mac
    }
    fn bands(&self) -> Bands {
        self.card.bands()
    }
    fn set_channel(&mut self, freq: u16) {
        let ch = freq_to_chan(freq);
        self.card.tune(ch, ch != self.card.home);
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
        let c = &mut self.card;
        c.home = freq_to_chan(bss.freq);
        c.tune(c.home, false);
        c.bssid = bss.bssid;
        c.w32(WCID_ATTR + 4 * STATION_AP as u32, PEER_IS_AP);
        c.write_mac(WCID_ADDR + 8 * STATION_AP as u32, &bss.bssid, 0);
        let b = bss.bssid;
        c.w32(PEER_BSSID, u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        c.rmw(PEER_BSSID + 4, 0xFFFF, u16::from_le_bytes([b[4], b[5]]) as u32);
    }
    fn associated(&mut self, bss: &crate::wifi::ieee80211::Bss, _aid: u16) {
        let c = &mut self.card;
        c.set_timing(bss.capability & 1 << 5 != 0, bss.capability & 1 << 10 != 0 || bss.freq > 5000);
        c.rmw(BCN_TIME_CFG, 0xFFFF, bss.beacon_int.min(4095) as u32 * 16);
        c.average = 0;
        c.gain.level = -1;
        c.connected = true;
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        c.connected = false;
        c.home = 0;
        c.bssid = [0; 6];
        c.set_timing(false, false);
        c.w32(PEER_BSSID, 0);
        c.rmw(PEER_BSSID + 4, 0xFFFF, 0);
        c.w32(WCID_ATTR + 4 * STATION_AP as u32, 0);
        c.clear(WCID_ADDR + 8 * STATION_AP as u32, 8);
    }
    fn poll(&mut self) {
        self.card.rx_poll();
        self.card.keep_tuned();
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
    let t = uptime_ms();
    let mut card = Card::new(link);
    if let Err(e) = card.bring_up() {
        crate::klog!("{USB_ID}: start failed: {e}");
        return Err(e);
    }
    crate::klog!("{USB_ID}: started in {} ms", uptime_ms() - t);
    crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
    Ok(())
}
