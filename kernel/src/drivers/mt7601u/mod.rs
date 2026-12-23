//! MediaTek's MT7601U, the 2.4 GHz 802.11n chip with one antenna in a great many tiny "150 Mbps"
//! sticks (D-Link DWA-127 B1, Edimax EW-7711UAn v2, ASUS USB-N10 v2, Xiaomi's, and nameless ones).
//!
//! Written for GH.OS.T following OpenBSD's mtw(4) driver and its FreeBSD port, which served as the
//! reference for the firmware download, register setup, calibration and descriptors. They are used
//! under their licence:
//!
//!   Copyright (c) 2008-2010 Damien Bergamini <damien.bergamini@free.fr>
//!   Copyright (c) 2013-2014 Kevin Lo
//!   Copyright (c) 2021 James Hastings
//!   Ported to FreeBSD by Jesper Schmitz Mouridsen jsm@FreeBSD.org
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
//! MediaTek's firmware (mt7601u.bin, redistributable) is built in. It runs on a microcontroller
//! that calibrates the radio on command; the driver does the rest. Frames go out at legacy rates
//! in 20 MHz channels, like in GH.OS.T's other drivers; scanning, joining and encryption are the
//! Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

mod tables;

use super::mtusb::{self, MediatekUsb};
use super::rtl8188e::{chan_to_freq, freq_to_chan};
use super::xhci::UsbLink;
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use tables::*;

/// Firmware built into the driver (fetched by tools/firmware, MediaTek redistribution licence).
static FIRMWARE: &[u8] = include_bytes!("../../../firmware/mt7601u.bin");
/// Its header, and the interrupt vectors behind that.
const FW_HEADER: usize = 32;
const FW_VECTORS: usize = 64;

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "mt7601u";

// ---------------------------------------------------------------- registers
const ASIC_VERSION: u32 = 0x0000;
const CMB_CTRL: u32 = 0x0020;
const EFUSE_CTRL: u32 = 0x0024;
const EFUSE_DATA: [u32; 4] = [0x0028, 0x002C, 0x0030, 0x0034];
const OSC_CTRL: u32 = 0x0038;
const LDO_CFG0: u32 = 0x006C;
const WLAN_CTRL: u32 = 0x0080;
const WPDMA_GLO_CFG: u32 = 0x0208;
const USB_DMA_CFG: u32 = 0x0238;
const US_CYC_CNT: u32 = 0x02A4;
const RF_CSR: u32 = 0x0500;
const FCE_PSE_CTRL: u32 = 0x0800;
const FCE_L2_STUFF: u32 = 0x080C;
const TX_CPU_FCE_BASE: u32 = 0x09A0;
const TX_CPU_FCE_MAX_COUNT: u32 = 0x09A4;
const MCU_FW_IDX: u32 = 0x09A8;
const FCE_PDMA: u32 = 0x09C4;
const FCE_SKIP_FS: u32 = 0x0A6C;
const MAC_VERSION: u32 = 0x1000;
const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_ADDR: u32 = 0x1008;
const MAC_BSSID: u32 = 0x1010;
const BBP_CSR: u32 = 0x101C;
const BKOFF_SLOT_CFG: u32 = 0x1104;
const BCN_TIME_CFG: u32 = 0x1114;
const MAC_STATUS: u32 = 0x1200;
/// Per-rate transmit power, five registers.
const TX_PWR_CFG: u32 = 0x1314;
const TX_BAND_CFG: u32 = 0x132C;
const TXOP_CTRL_CFG: u32 = 0x1340;
const TX_RTS_CFG: u32 = 0x1344;
const LG_FBK_CFG0: u32 = 0x135C;
const LG_FBK_CFG1: u32 = 0x1360;
const TX_ALC_CFG0: u32 = 0x13B0;
const TX_PWR_CFG7: u32 = 0x13D4;
const TX_PWR_CFG9: u32 = 0x13DC;
const RX_FILTER: u32 = 0x1400;
const LEGACY_BASIC_RATE: u32 = 0x1408;
const PROT_AUTO_TX_CFG: u32 = 0x1648;
/// Stations' addresses, 8 bytes each.
const WCID_ENTRY: u32 = 0x1800;
const H2M_MAILBOX: u32 = 0x7010;
const IV_TABLE: u32 = 0xA000;
const WCID_ATTR: u32 = 0xA800;
const SHARED_KEYS: u32 = 0xAC00;
const SHARED_KEY_MODE: u32 = 0xB000;

/// Status of the microcontroller, among the "CFG" registers.
const CFG_MCU_READY: u16 = 0x0230;

const DMA_BUSY: u32 = 1 << 3 | 1 << 1;
const DMA_ENABLE: u32 = 1 << 2 | 1;
const DMA_WRITE_BACK: u32 = 1 << 6;
const USB_TX_EN: u32 = 1 << 23;
const USB_RX_EN: u32 = 1 << 22;
const USB_RX_AGG_EN: u32 = 1 << 21;
/// USB DMA on standby: discard what is received, no transmission, forget what was to be sent.
const USB_CLEAR: u32 = 1 << 25 | 1 << 20 | 1 << 19;
const MAC_RX_EN: u32 = 1 << 3;
const MAC_TX_EN: u32 = 1 << 2;
const RF_KICK: u32 = 1 << 31;
const RF_WRITE: u32 = 1 << 30;
/// Beacon clock: count, raise beacon interrupts, follow the access point's clock.
const TSF_FOLLOW: u32 = 1 << 16 | 1 << 19 | 1 << 17;
const TSF_OFF: u32 = 1 << 20 | 1 << 19 | 1 << 16;
/// Received frames to drop: damaged ones, unicast to others, duplicates, control frames.
const RX_DROP: u32 = 0x1_7F97;

// commands for the microcontroller
const CMD_LED: u8 = 16;
const CMD_POWER: u8 = 20;
const CMD_CALIBRATE: u8 = 31;
const POWER_RADIO_ON: u32 = 0x31;
const CAL_BANDWIDTH: u32 = 6;

// the efuse's contents
const ROM_MAC: usize = 0x04;
const ROM_CRYSTAL: usize = 0x3A;
const ROM_LNA: usize = 0x44;
const ROM_RSSI: usize = 0x46;
const ROM_POWER: usize = 0x52;
const ROM_RATE_POWER: usize = 0xDE;

/// What comes in front of a received frame, and its flags.
const RXWI: usize = 28;
const RX_CRC_ERROR: u32 = 1 << 8;
const RX_PADDED: u32 = 1 << 14;
/// Bulk OUT endpoint for frames (the first one is the microcontroller's).
const EP_BEST_EFFORT: usize = 1;
/// The access point's place in the station table, and what stands for "none".
const STATION_AP: u8 = 1;
const STATION_NONE: u8 = 0xFF;
const OFDM: u16 = 1 << 14;

struct Card {
    io: MediatekUsb,
    /// The efuse's contents: identity and factory calibration.
    rom: [u8; 256],
    mac: [u8; 6],
    /// Gain of the receiver's amplifier, and what its signal readings are off by.
    lna: u8,
    rssi_offset: i32,
    channel: u8,
    /// The filters are calibrated for 20 MHz channels.
    filtered: bool,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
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
            io: MediatekUsb::new(link, USB_ID, false),
            rom: [0xFF; 256],
            mac: [0; 6],
            lna: 0,
            rssi_offset: 0,
            channel: 0,
            filtered: false,
            frames: VecDeque::new(),
            connected: false,
        }
    }

    // ------------------------------------------------------------ radio access
    fn rf_ready(&self) -> bool {
        self.poll32(RF_CSR, 100, 10, |v| v & RF_KICK == 0)
    }
    fn rf_read(&self, bank: u8, reg: u8) -> u8 {
        self.rf_ready();
        self.w32(RF_CSR, RF_KICK | (bank as u32) << 14 | (reg as u32) << 8);
        self.rf_ready();
        self.r32(RF_CSR) as u8
    }
    fn rf_write(&self, bank: u8, reg: u8, v: u8) {
        self.rf_ready();
        self.w32(RF_CSR, RF_KICK | RF_WRITE | (bank as u32) << 14 | (reg as u32) << 8 | v as u32);
    }

    // ------------------------------------------------------------ power and firmware
    /// mtw_wlan_enable
    fn wlan_on(&self) {
        let v = self.r32(WLAN_CTRL) & !0x02 | 0x01;
        self.w32(WLAN_CTRL, v);
        busy_wait_us(2000);
        self.w32(WLAN_CTRL, v | 0x02); // clock
        busy_wait_us(2000);
        self.set32(OSC_CTRL, 1 << 31);
        self.set32(OSC_CTRL, 1 << 30); // calibrate the oscillator
    }

    /// mtw_load_microcode. Returns false if it was running already.
    fn load_firmware(&self) -> Result<bool, String> {
        if self.cfg_read(CFG_MCU_READY) == 1 {
            return Ok(false);
        }
        let (vectors, body) = FIRMWARE[FW_HEADER..].split_at(FW_VECTORS);
        self.w32(FCE_PDMA, 0);
        self.w32(FCE_PSE_CTRL, 0);
        self.w32(USB_DMA_CFG, USB_TX_EN | USB_RX_EN);
        self.w32(FCE_PSE_CTRL, 1);
        self.w32(TX_CPU_FCE_BASE, 0x40_0230);
        self.w32(TX_CPU_FCE_MAX_COUNT, 1);
        self.w32(MCU_FW_IDX, 1);
        self.w32(FCE_PDMA, 0x44);
        self.w32(FCE_SKIP_FS, 3);
        self.write_firmware(FW_VECTORS as u32, body, 0x2000)?;
        if !self.mode(0x12, vectors) {
            return Err("the firmware's interrupt vectors weren't accepted".into());
        }
        for _ in 0..100 {
            busy_wait_us(10_000);
            let v = self.cfg_read(CFG_MCU_READY);
            if v != u32::MAX && v & 1 != 0 {
                return Ok(true);
            }
        }
        Err(format!("the firmware didn't start (status {:#010x})", self.cfg_read(CFG_MCU_READY)))
    }

    /// mtw_read_eeprom
    fn read_rom(&mut self) -> Result<(), String> {
        for at in (0..self.rom.len()).step_by(16) {
            let block = self.efuse_block(EFUSE_CTRL, EFUSE_DATA, at as u16)?;
            self.rom[at..at + 16].copy_from_slice(&block);
        }
        self.mac.copy_from_slice(&self.rom[ROM_MAC..ROM_MAC + 6]);
        mtusb::check_mac(&mut self.mac, USB_ID);
        self.lna = if self.rom[ROM_LNA] == 0xFF { 0 } else { self.rom[ROM_LNA] };
        let offset = self.rom[ROM_RSSI] as i8 as i32;
        self.rssi_offset = if offset.abs() > 10 { 0 } else { offset };
        Ok(())
    }

    // ------------------------------------------------------------ setup
    /// The MAC's part of mtw_init.
    fn mac_init(&self) -> Result<(), String> {
        if !self.poll32(WPDMA_GLO_CFG, 100, 1000, |v| v & DMA_BUSY == 0) {
            return Err("the DMA engine is stuck".into());
        }
        self.w32(WPDMA_GLO_CFG, self.r32(WPDMA_GLO_CFG) & 0xFF0 | DMA_WRITE_BACK);
        // reset MAC and baseband
        self.w32(MAC_SYS_CTRL, 0x3);
        self.w32(USB_DMA_CFG, 0);
        self.w32(MAC_SYS_CTRL, 0);
        for &(a, v) in MAC {
            self.w32(a as u32, v);
        }
        if !self.poll32(MAC_STATUS, 100, 1000, |v| v & 0x3 == 0) {
            return Err("the MAC doesn't come to rest".into());
        }
        self.write_mac(MAC_ADDR, &self.mac, 0xFF);
        self.fill(WCID_ATTR, 1, 256);
        self.w32(PROT_AUTO_TX_CFG, 0x0083_0083);
        self.clr32(FCE_L2_STUFF, 1 << 4);
        self.rmw(TX_RTS_CFG, 0xFF_FF00, 0x1000 << 8); // never announce frames (RTS)
        self.w32(BBP_CSR, 0);
        self.w32(H2M_MAILBOX, 0);
        self.fill(WCID_ENTRY, u32::MAX, 512);
        self.clr32(BCN_TIME_CFG, TSF_OFF);
        self.rmw(US_CYC_CNT, 0xFF, 0x1E);
        // no keys in the hardware
        self.fill(SHARED_KEYS, 0, 256);
        self.fill(IV_TABLE, 0, 256);
        self.fill(SHARED_KEY_MODE, 0, 2);
        self.w32(TXOP_CTRL_CFG, 0x583F);
        for (i, w) in self.rom[ROM_RATE_POWER..ROM_RATE_POWER + 20].chunks_exact(4).enumerate() {
            let v = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            if v != u32::MAX {
                self.w32(TX_PWR_CFG + 4 * i as u32, v);
            }
        }
        self.w32(TX_PWR_CFG7, 0);
        self.w32(TX_PWR_CFG9, 0);
        self.clr32(CMB_CTRL, 1 << 18 | 1 << 14);
        // one rate lower per retry: 54, 48, 36, 24, 18, 12, 9, 6 and 11, 5.5, 2, 1 Mb/s
        self.w32(LG_FBK_CFG0, 0xEDCB_A988);
        self.w32(LG_FBK_CFG1, 0x2100);
        self.w32(LEGACY_BASIC_RATE, 0x17F);
        // empty the USB queues
        self.w32(USB_DMA_CFG, USB_TX_EN | USB_RX_EN | USB_RX_AGG_EN | USB_CLEAR);
        busy_wait_us(50_000);
        self.clr32(USB_DMA_CFG, USB_CLEAR);
        Ok(())
    }

    fn calibrate(&self, what: u32, value: u32) -> Result<(), String> {
        self.command(CMD_CALIBRATE, &[what, value], true)
    }

    /// Start the oscillator's calibration for the frequency set.
    fn vco_calibrate(&self) {
        self.rf_write(0, 4, 0x0A);
        self.rf_write(0, 5, 0x20);
        self.rf_write(0, 4, self.rf_read(0, 4) | 0x80);
        busy_wait_us(2000);
    }

    /// Remove the receiver's DC offset (mt7601_rxdc_cal).
    fn rx_dc_calibrate(&self) {
        let ctrl = self.r32(MAC_SYS_CTRL);
        self.w32(MAC_SYS_CTRL, MAC_RX_EN);
        self.bbp_table(&[(158, 0x8D), (159, 0xFC), (158, 0x8C), (159, 0x4C)]);
        let done = (0..20).any(|_| {
            busy_wait_us(300);
            self.bbp_write(158, 0x8C);
            self.bbp_read(159) == 0x0C
        });
        if !done {
            crate::klog!("{USB_ID}: the receiver's calibration didn't finish (continuing)");
        }
        self.w32(MAC_SYS_CTRL, 0);
        self.bbp_table(&[(158, 0x8D), (159, 0xE0)]);
        self.w32(MAC_SYS_CTRL, ctrl);
    }

    /// Baseband and radio registers, then calibration (mt7601_rf_init, _bbp_init and _rf_setup).
    fn radio_init(&self) -> Result<(), String> {
        self.command(CMD_POWER, &[POWER_RADIO_ON, 0, 0, 0], false)?;
        for (bank, table) in [(0, RF_BANK0), (4, RF_BANK4), (5, RF_BANK5)] {
            for &(reg, v) in table {
                self.rf_write(bank, reg, v);
            }
        }
        let awake = (0..20).any(|_| {
            let v = self.bbp_read(0);
            v != 0 && v != 0xFF
        });
        if !awake {
            return Err("the baseband doesn't answer".into());
        }
        self.bbp_table(&[(3, 0), (105, 0)]);
        self.bbp_table(BBP);
        let crystal = self.rom[ROM_CRYSTAL];
        self.rf_write(0, 12, if crystal == 0xFF { 0 } else { crystal });
        crate::klog!("{USB_ID}: baseband (revision {:#04x}) and radio programmed", self.bbp_read(0));

        self.calibrate(1, 0)?;
        busy_wait_us(100_000);
        self.vco_calibrate();
        self.calibrate(9, 0)?;
        self.rx_dc_calibrate();
        self.calibrate(CAL_BANDWIDTH, 1)?;
        self.calibrate(CAL_BANDWIDTH, 0)?;
        self.calibrate(4, 0)?;
        self.calibrate(5, 0)?;
        self.rmw(LDO_CFG0, 1 << 4, 1 << 2);
        self.calibrate(8, 0)?;
        self.rx_dc_calibrate();
        Ok(())
    }

    /// Baseband settings for 20 MHz channels (mtw_select_chan_group).
    fn select_band(&mut self) {
        self.rmw(TX_BAND_CFG, 0x7, 1 << 2);
        self.bandwidth_20();
        self.bbp_table(&[(69, 0x12), (91, 0x07), (195, 0x23), (196, 0x17), (195, 0x24), (196, 0x06), (195, 0x81), (196, 0x12), (195, 0x83), (196, 0x17)]);
        self.rf_write(5, 8, 0);
        for value in [0x1_0001, 0x1_0000] {
            if let Err(e) = self.calibrate(CAL_BANDWIDTH, value) {
                crate::klog!("{USB_ID}: calibrating for 20 MHz: {e}");
            }
        }
        // initial gain
        self.bbp_table(&[(66, 0x14), (195, 0x87), (196, 0x18)]);
        self.filtered = true;
    }

    fn bandwidth_20(&self) {
        self.bbp_write(4, self.bbp_read(4) & !0x18 | 0x40);
    }

    /// The factory's transmit power for a channel; a low one if it never set any.
    fn power(&self, ch: u8) -> u8 {
        match self.rom[ROM_POWER + ch as usize - 1] {
            p @ 0..=27 => p,
            _ => 5,
        }
    }

    /// mt7601_set_chan
    fn set_channel(&mut self, ch: u8) {
        let Some(&(_, r17, r18, r19, r20)) = CHANNELS.iter().find(|c| c.0 == ch) else { return };
        if !self.filtered {
            self.select_band();
        }
        for (reg, v) in [(17, r17), (18, r18), (19, r19), (20, r20)] {
            self.rf_write(0, reg, v);
        }
        self.rmw(TX_ALC_CFG0, 0x3F3F, self.power(ch) as u32);
        for reg in 62..=64 {
            self.bbp_write(reg, 0x37u8.wrapping_sub(self.lna));
        }
        self.vco_calibrate();
        self.bandwidth_20();
        self.bbp_write(178, 0xFF);
        self.channel = ch;
    }

    /// mtw_txrx_enable
    fn start_mac(&self) -> Result<(), String> {
        self.w32(MAC_SYS_CTRL, MAC_TX_EN);
        if !self.poll32(WPDMA_GLO_CFG, 200, 1000, |v| v & DMA_BUSY == 0) {
            return Err("the DMA engine is busy".into());
        }
        self.set32(WPDMA_GLO_CFG, DMA_ENABLE | DMA_WRITE_BACK);
        // several received frames per USB transfer: up to 2 KiB, or what came in 4 us
        self.w32(USB_DMA_CFG, USB_TX_EN | USB_RX_EN | USB_RX_AGG_EN | 2 << 8 | 128);
        self.w32(RX_FILTER, RX_DROP);
        self.w32(MAC_SYS_CTRL, MAC_RX_EN | MAC_TX_EN);
        Ok(())
    }

    /// `blink`: with traffic; otherwise always on.
    fn led(&self, blink: bool) {
        let _ = self.command(CMD_LED, &[1, if blink { 2 } else { 0 }], false);
    }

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
        let asic = self.r32(ASIC_VERSION);
        if asic >> 16 != 0x7601 {
            return Err(format!("this isn't an MT7601U (chip {asic:#010x})"));
        }
        if self.link.out_endpoints() < 2 || self.link.in_endpoints() < 2 {
            return Err("bulk endpoints are missing".into());
        }
        self.wlan_on();
        let fresh = self.load_firmware()?;
        crate::klog!("{USB_ID}: chip {asic:#010x}, firmware {}", if fresh { "running" } else { "was running already" });
        self.set32(USB_DMA_CFG, USB_TX_EN | USB_RX_EN);
        self.link.rx_start_on(1); // the microcontroller's answers
        if !self.poll32(MAC_VERSION, 100, 1000, |v| v != 0 && v != u32::MAX) {
            return Err("the MAC doesn't answer".into());
        }
        self.read_rom()?;
        self.check()?;
        crate::klog!("{USB_ID}: MAC version {:#010x}, address {}", self.r32(MAC_VERSION), crate::net::fmt_mac(self.mac));
        self.mac_init()?;
        self.check()?;
        crate::klog!("{USB_ID}: MAC configured");
        self.radio_init()?;
        self.check()?;
        crate::klog!("{USB_ID}: radio calibrated");
        self.set_channel(1);
        self.link.rx_start();
        self.start_mac()?;
        self.led(false);
        self.check()?;
        crate::klog!("{USB_ID}: ready on channel 1");
        Ok(())
    }

    // ------------------------------------------------------------ frames
    /// Management, broadcast and handshake frames go out at 1 Mb/s; data at 24 Mb/s, stepping
    /// down on retries.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 {
            return false;
        }
        let bmc = f[4] & 1 != 0;
        let data = (f[0] >> 2) & 3 == 2 && f[0] >> 4 & 0x4 == 0;
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let slow = !data || bmc || eapol || !self.connected;
        let (rate, ack_us) = if slow { (0, 314) } else { (OFDM | 4, 60) };
        let mut txwi = [0u8; 20];
        txwi[1] = 3; // wait for the channel to be free, with random backoff
        txwi[2..4].copy_from_slice(&rate.to_le_bytes());
        txwi[4] = !bmc as u8; // an acknowledgement is due
        txwi[5] = if data && !bmc && self.connected { STATION_AP } else { STATION_NONE };
        txwi[6..8].copy_from_slice(&(f.len() as u16 & 0xFFF).to_le_bytes());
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
            let len = (u16::from_le_bytes([d[6], d[7]]) & 0xFFF) as usize;
            if flags & RX_CRC_ERROR != 0 {
                return;
            }
            if let Some(f) = mtusb::take_frame(&d[RXWI..], len, flags & RX_PADDED != 0) {
                got.push((f, self.signal(d[18]), freq));
            }
        });
        self.frames.extend(got);
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }

    /// Signal strength in dBm from the receiver's gain (mtw_phy_get_rx_signal).
    fn signal(&self, gain: u8) -> i8 {
        let stage = [-2, -2, 15, 33][gain as usize >> 6];
        (8 - stage - (gain & 0x3F) as i32 - self.lna as i32 - self.rssi_offset).clamp(-120, 0) as i8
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
        Bands { ghz2: true, ghz5: false }
    }
    fn set_channel(&mut self, freq: u16) {
        let ch = freq_to_chan(freq);
        if ch != 0 && ch != self.card.channel {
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
        let short_slot = bss.capability & 1 << 10 != 0;
        c.rmw(BKOFF_SLOT_CFG, 0xFF, if short_slot { 9 } else { 20 });
        c.write_mac(WCID_ENTRY + 8 * STATION_AP as u32, &bss.bssid, 0);
        c.rmw(BCN_TIME_CFG, 0x1F_FFFF, bss.beacon_int.min(4095) as u32 * 16 | TSF_FOLLOW);
        c.connected = true;
        c.led(true);
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        c.connected = false;
        c.clr32(BCN_TIME_CFG, TSF_OFF);
        c.write_mac(MAC_BSSID, &[0; 6], 0);
        c.fill(WCID_ENTRY + 8 * STATION_AP as u32, u32::MAX, 2);
        c.led(false);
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
