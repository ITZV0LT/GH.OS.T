//! Realtek's 2.4 GHz 802.11n USB dongles with one or two antennas:
//! * the RTL8188CUS, in the tiny "150 Mbps nano" sticks (Edimax EW-7811Un, TP-Link TL-WN725N v1,
//!   ASUS USB-N10 Nano), its high-power version RTL8188RU, and the two-antenna RTL8192CU
//!   (TP-Link TL-WN821N v4 and TL-WN823N v1, D-Link DWA-131 B1, Netgear WNA1000M);
//! * the RTL8192EU (TP-Link TL-WN821N v5, TL-WN822N v4, TL-WN823N v2 and v3, D-Link DWA-131 E1).
//!
//! Written for GH.OS.T following FreeBSD's rtwn(4) driver (sys/dev/rtwn: rtl8192c, rtl8192c/usb,
//! rtl8192e and rtl8192e/usb), which served as the reference for the power sequences, firmware
//! download, packet buffer, radio access, transmit power, calibration and descriptors. It is used
//! under its licences:
//!
//! RTL8188C/8192C, and what the chips share:
//!
//!   Copyright (c) 2010 Damien Bergamini <damien.bergamini@free.fr>
//!   Copyright (c) 2014 Kevin Lo <kevlo@FreeBSD.org>
//!   Copyright (c) 2015 Stefan Sperling <stsp@openbsd.org>
//!   Copyright (c) 2015-2016 Andriy Voskoboinyk <avos@FreeBSD.org>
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
//! RTL8192E:
//!
//!   Copyright (c) 2017 Kevin Lo <kevlo@FreeBSD.org>
//!   All rights reserved.
//!
//!   Redistribution and use in source and binary forms, with or without modification, are
//!   permitted provided that the following conditions are met:
//!   1. Redistributions of source code must retain the above copyright notice, this list of
//!      conditions and the following disclaimer.
//!   2. Redistributions in binary form must reproduce the above copyright notice, this list of
//!      conditions and the following disclaimer in the documentation and/or other materials
//!      provided with the distribution.
//!
//!   THIS SOFTWARE IS PROVIDED BY THE AUTHOR AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR IMPLIED
//!   WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
//!   FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE AUTHOR OR CONTRIBUTORS
//!   BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
//!   (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
//!   DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY,
//!   WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN
//!   ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//!
//! Realtek's firmware (rtl8192cufw_*.bin and rtl8192eu_nic.bin, redistributable) is built in.
//!
//! The chips work like the RTL8188EU (see rtl8188e.rs): an 8051 runs the firmware, the driver
//! lays out the packet buffer and calibrates the radio, and the radio's registers are reached
//! through the baseband's serial interface, one interface per antenna. Frames go out at legacy
//! rates in 20 MHz channels, like GH.OS.T's other Realtek drivers do it; scanning, joining and
//! encryption are the Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

mod tables;

use super::rtl8188e::{chan_to_freq, freq_to_chan, rssi_cck};
use super::rtlusb::{RealtekUsb, RxFrame};
use super::xhci::UsbLink;
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use tables::*;

/// Firmware built into the driver (fetched by tools/firmware, Realtek redistribution licence):
/// for the RTL8188C/8192C made by TSMC, their first revision by UMC and later ones; RTL8192E.
static FW_TSMC: &[u8] = include_bytes!("../../../firmware/rtl8192cufw_TMSC.bin");
static FW_UMC_A: &[u8] = include_bytes!("../../../firmware/rtl8192cufw_A.bin");
static FW_UMC_B: &[u8] = include_bytes!("../../../firmware/rtl8192cufw_B.bin");
static FW_E: &[u8] = include_bytes!("../../../firmware/rtl8192eu_nic.bin");

/// The id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "rtl8192xu";

// ---------------------------------------------------------------- registers
const SYS_ISO_CTRL: u32 = 0x000;
const SYS_FUNC_EN: u32 = 0x002;
const APS_FSMCO: u32 = 0x004;
const SYS_CLKR: u32 = 0x008;
const SPS0_CTRL: u32 = 0x011;
const LDOV12_CTRL: u32 = 0x014;
const RSV_CTRL: u32 = 0x01C;
const RF_CTRL: u32 = 0x01F;
const LDOA15_CTRL: u32 = 0x020;
const LDOV12D_CTRL: u32 = 0x021;
const LDOHCI12_CTRL: u32 = 0x022;
const AFE_XTAL_CTRL: u32 = 0x024;
const AFE_PLL_CTRL: u32 = 0x028;
/// RTL8192E: the crystal's load capacitors.
const AFE_XTAL_CAP: u32 = 0x02C;
const ACLK_MON: u32 = 0x03E;
const GPIO_MUXCFG: u32 = 0x040;
const GPIO_IO_SEL: u32 = 0x042;
const MAC_PINMUX_CFG: u32 = 0x043;
const GPIO_PIN_CTRL: u32 = 0x044;
const GPIO_IOSEL: u32 = 0x046;
const LEDCFG0: u32 = 0x04C;
const LEDCFG2: u32 = 0x04E;
const AFE_PLL_CTRL_EXT: u32 = 0x078;
const LDO_SWR_CTRL: u32 = 0x07C;
const MCUFWDL: u32 = 0x080;
const HIMR_E: u32 = 0x0B0;
const HIMRE_E: u32 = 0x0B8;
const EFUSE_ACCESS: u32 = 0x0CF;
const HPON_FSM: u32 = 0x0EC;
const SYS_CFG: u32 = 0x0F0;
const CR: u32 = 0x100;
const MSR: u32 = 0x102;
const PBP: u32 = 0x104;
const TRXDMA_CTRL: u32 = 0x10C;
const TRXFF_BNDY: u32 = 0x114;
const HIMR: u32 = 0x120;
const HISR: u32 = 0x124;
const HMETFR: u32 = 0x1CC;
const HMEBOX: u32 = 0x1D0;
const LLT_INIT: u32 = 0x1E0;
const RQPN: u32 = 0x200;
const TDECTRL: u32 = 0x208;
const TXDMA_OFFSET_CHK: u32 = 0x20C;
const RQPN_NPQ: u32 = 0x214;
const AUTO_LLT: u32 = 0x224;
const DWBCN1_CTRL: u32 = 0x228;
const RXDMA_AGG_PG_TH: u32 = 0x280;
const RXDMA_PRO: u32 = 0x290;
const FWHW_TXQ_CTRL: u32 = 0x420;
const HWSEQ_CTRL: u32 = 0x423;
const TXPKTBUF_BCNQ_BDNY: u32 = 0x424;
const TXPKTBUF_MGQ_BDNY: u32 = 0x425;
const SPEC_SIFS: u32 = 0x428;
const RETRY_LIMIT: u32 = 0x42A;
const DARFRC: u32 = 0x430;
const RARFRC: u32 = 0x438;
const AGGLEN_LMT: u32 = 0x458;
const TXPKTBUF_WMAC_LBK_BF_HD: u32 = 0x45D;
const DATA_SEC: u32 = 0x483;
const QUEUE_CTRL: u32 = 0x4C6;
const MAX_AGGR_NUM: u32 = 0x4CA;
const BAR_MODE_CTRL: u32 = 0x4CC;
const EDCA_VO_PARAM: u32 = 0x500;
const EDCA_VI_PARAM: u32 = 0x504;
const EDCA_BE_PARAM: u32 = 0x508;
const EDCA_BK_PARAM: u32 = 0x50C;
const BCNTCFG: u32 = 0x510;
const SIFS_CCK: u32 = 0x514;
const SIFS_OFDM: u32 = 0x516;
const AGGR_BREAK_TIME: u32 = 0x51A;
const TXPAUSE: u32 = 0x522;
const TBTT_PROHIBIT: u32 = 0x540;
const BCN_CTRL0: u32 = 0x550;
const BCN_CTRL1: u32 = 0x551;
const DUAL_TSF_RST: u32 = 0x553;
const BCN_INTERVAL: u32 = 0x554;
const DRVERLYINT: u32 = 0x558;
const BCNDMATIM: u32 = 0x559;
const SCH_TXCMD: u32 = 0x5F8;
const APSD_CTRL: u32 = 0x600;
const BWOPMODE: u32 = 0x603;
const RCR: u32 = 0x608;
const RX_DRVINFO_SZ: u32 = 0x60F;
const MACID: u32 = 0x610;
const BSSID: u32 = 0x618;
const MAR: u32 = 0x620;
const MAC_SPEC_SIFS: u32 = 0x63A;
const ACKTO: u32 = 0x640;
const NAV_UPPER: u32 = 0x652;
const WMAC_TRXPTCL_CTL: u32 = 0x668;
const CAMCMD: u32 = 0x670;
const SECCFG: u32 = 0x680;
const RXFLTMAP0: u32 = 0x6A0;
const RXFLTMAP1: u32 = 0x6A2;
const RXFLTMAP2: u32 = 0x6A4;
const BCN_PSR_RPT: u32 = 0x6A8;
const USB_SPECIAL_OPTION: u32 = 0xFE55;
const USB_HRPWM: u32 = 0xFE58;
const USB_DMA_AGG_TO: u32 = 0xFE5B;
const USB_AGG_TO: u32 = 0xFE5C;
const USB_AGG_TH: u32 = 0xFE5D;

// ---------------------------------------------------------------- baseband registers
const FPGA0_RFMOD: u32 = 0x800;
const FPGA0_TXINFO: u32 = 0x804;
/// RTL8192E: bit 17 is off while a radio register is written.
const FPGA0_PSAVE: u32 = 0x818;
const HSSI_PARAM1: u32 = 0x820;
const HSSI_PARAM2: u32 = 0x824;
const LSSI_PARAM: u32 = 0x840;
const FPGA0_RFIFACEOE: u32 = 0x860;
const TXAGC_B_CCK11_A_CCK2_11: u32 = 0x86C;
const FPGA0_RFIFACESW: u32 = 0x870;
const FPGA0_RFPARAM: u32 = 0x878;
const FPGA0_ANAPARAM2: u32 = 0x884;
const LSSI_READBACK: u32 = 0x8A0;
const HSPI_READBACK: u32 = 0x8B8;
const FPGA1_RFMOD: u32 = 0x900;
const FPGA1_TXINFO: u32 = 0x90C;
const CCK0_AFESETTING: u32 = 0xA04;
const CONFIG_ANT: u32 = 0xB68;
const OFDM0_TRXPATHENA: u32 = 0xC04;
const OFDM0_TRMUXPAR: u32 = 0xC08;
const OFDM0_RXIQIMBALANCE: u32 = 0xC14;
const OFDM0_ECCATHRESHOLD: u32 = 0xC4C;
const OFDM0_AGCCORE1: u32 = 0xC50;
const OFDM0_AGCPARAM1: u32 = 0xC70;
const OFDM0_AGCRSSITABLE: u32 = 0xC78;
const OFDM0_TXIQIMBALANCE: u32 = 0xC80;
const OFDM0_TXAFE: u32 = 0xC94;
const OFDM0_RXIQEXTANTA: u32 = 0xCA0;
const OFDM0_TXPSEUDONOISEWGT: u32 = 0xCE4;
const OFDM1_LSTF: u32 = 0xD00;
const TXAGC_A_CCK1_MCS32: u32 = 0xE08;
const TXAGC_B_CCK1_55_MCS32: u32 = 0x838;
/// Transmit power per antenna: OFDM 6-18 and 24-54, then MCS 0-15 (four rates each).
const TXAGC: [[u32; 6]; 2] = [[0xE00, 0xE04, 0xE10, 0xE14, 0xE18, 0xE1C], [0x830, 0x834, 0x83C, 0x848, 0x84C, 0x868]];
const FPGA0_IQK: u32 = 0xE28;
const TX_IQK_TONE: u32 = 0xE30;
const RX_IQK_TONE: u32 = 0xE34;
const TX_IQK_PI: u32 = 0xE38;
const RX_IQK_PI: u32 = 0xE3C;
const TX_IQK: u32 = 0xE40;
const RX_IQK: u32 = 0xE44;
const IQK_AGC_PTS: u32 = 0xE48;
const IQK_AGC_RSP: u32 = 0xE4C;
const IQK_AGC_CONT: u32 = 0xE60;
const TX_POWER_IQK_BEFORE: u32 = 0xE94;
const TX_POWER_IQK_AFTER: u32 = 0xE9C;
const RX_POWER_IQK_BEFORE: u32 = 0xEA4;
const RX_POWER_IQK_AFTER: u32 = 0xEAC;
/// The second antenna's calibration registers lie this much further.
const IQK_CHAIN: u32 = 0x20;

// ---------------------------------------------------------------- radio registers
const RF_AC: u32 = 0x00;
const RF_IPA: u32 = 0x15;
const RF_CHNLBW: u32 = 0x18;
const RF_RX_G1: u32 = 0x1A;
const RF_RX_G2: u32 = 0x1B;

/// DMA, protocol and scheduler engines and the calibration timer.
const CR_ENGINES: u16 = 0x043F;
/// Multicast (the IP stack filters), broadcast and our own frames; data only from the network
/// joined; with FCS and PHY status.
const RCR_VALUE: u32 = 0xF000_404E;
const QSEL_MGMT: u32 = 0x12;
const RIDX_CCK1: u32 = 0;
const RIDX_OFDM24: u32 = 8;
/// Transmit power goes up to this.
const MAX_POWER: i32 = 0x3F;

/// A calibration result for a transmitter or receiver, and what stands for "failed".
type Iq = [u16; 2];
const IQ_FAILED: Iq = [0xFF; 2];

struct Card {
    io: RealtekUsb,
    /// RTL8192EU, as opposed to the RTL8188C and RTL8192C.
    e: bool,
    /// RTL8192C, made by UMC (not TSMC), and the chip's revision.
    dual: bool,
    umc: bool,
    cut: u8,
    /// Transmitters and receivers in use.
    tx_chains: usize,
    rx_chains: usize,
    /// The efuse's contents: identity and factory calibration.
    rom: Vec<u8>,
    mac: [u8; 6],
    /// Which antennas' amplifiers need no bias correction (RTL8188C/8192C).
    pa: u8,
    /// Which chips' versions of the register tables fit (COND_*).
    cond: u8,
    /// Each radio's channel register as the tables leave it.
    rf_chnlbw: [u32; 2],
    cck_hipwr: bool,
    fw_loaded: bool,
    h2c_box: u32,
    channel: u8,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    connected: bool,
}

impl core::ops::Deref for Card {
    type Target = RealtekUsb;
    fn deref(&self) -> &RealtekUsb {
        &self.io
    }
}

/// Signed 4-bit and 10-bit numbers.
fn sign4(v: u8) -> i32 {
    ((v << 4) as i8 >> 4) as i32
}
fn sign10(v: u16) -> i32 {
    (v as i32) << 22 >> 22
}

impl Card {
    fn new(link: UsbLink, e: bool) -> Card {
        Card {
            io: RealtekUsb::new(link, USB_ID),
            e,
            dual: false,
            umc: false,
            cut: 0,
            tx_chains: 2,
            rx_chains: 2,
            rom: Vec::new(),
            mac: [0; 6],
            pa: 0,
            cond: 0,
            rf_chnlbw: [0; 2],
            cck_hipwr: false,
            fw_loaded: false,
            h2c_box: 0,
            channel: 0,
            frames: VecDeque::new(),
            connected: false,
        }
    }

    fn name(&self) -> &'static str {
        match (self.e, self.dual, self.cond) {
            (true, ..) => "RTL8192EU",
            (_, true, _) => "RTL8192CU",
            (_, _, COND_88RU) => "RTL8188RU",
            _ => "RTL8188CUS",
        }
    }

    // ------------------------------------------------------------ radio access
    fn rf_read(&self, chain: usize, reg: u32) -> u32 {
        const EDGE: u32 = 1 << 31;
        let param = HSSI_PARAM2 + 8 * chain as u32;
        let own = self.r32(param);
        let select = own & !0x7F80_0000 | reg << 23;
        if self.e {
            self.w32(param, select & !EDGE);
            busy_wait_us(10);
            self.clr32(HSSI_PARAM2, EDGE);
            busy_wait_us(100);
            self.set32(HSSI_PARAM2, EDGE);
            busy_wait_us(20);
        } else {
            let first = if chain == 0 { own } else { self.r32(HSSI_PARAM2) };
            self.w32(HSSI_PARAM2, first & !EDGE);
            busy_wait_us(10);
            self.w32(param, select | EDGE);
            busy_wait_us(100);
            self.w32(HSSI_PARAM2, first | EDGE);
            busy_wait_us(10);
        }
        let parallel = self.r32(HSSI_PARAM1 + 8 * chain as u32) & 0x100 != 0;
        let result = if parallel { HSPI_READBACK } else { LSSI_READBACK };
        self.r32(result + 4 * chain as u32) & 0xF_FFFF
    }

    fn rf_write(&self, chain: usize, reg: u32, v: u32) {
        let (at, word) = (LSSI_PARAM + 4 * chain as u32, reg << 20 | v & 0xF_FFFF);
        if self.e {
            self.clr32(FPGA0_PSAVE, 1 << 17);
            self.w32(at, word);
            self.set32(FPGA0_PSAVE, 1 << 17);
        } else {
            self.w32(at, word);
        }
    }

    // ------------------------------------------------------------ power
    fn power_on(&self) -> Result<(), String> {
        if self.e { self.power_on_e() } else { self.power_on_c() }
    }

    /// r92cu_power_on
    fn power_on_c(&self) -> Result<(), String> {
        if !self.poll32(APS_FSMCO, 5000, 10, |v| v & 0x02 != 0) {
            return Err("the chip never finished loading its settings".into());
        }
        self.w8(RSV_CTRL, 0); // unlock the power registers
        self.w8(SPS0_CTRL, 0x2B);
        busy_wait_us(100);
        if self.r8(LDOV12D_CTRL) & 1 == 0 {
            self.set8(LDOV12D_CTRL, 1);
            busy_wait_us(100);
            self.clr8(SYS_ISO_CTRL, 0x01);
        }
        self.set8(APS_FSMCO + 1, 0x01); // MAC on
        if !self.poll32(APS_FSMCO, 5000, 10, |v| v & 0x100 == 0) {
            return Err("the MAC didn't power on".into());
        }
        self.w16(APS_FSMCO, 0x0812); // radio, GPIO and LED
        self.clr8(SYS_ISO_CTRL + 1, 0x02);
        self.clr8(APSD_CTRL, 0x40);
        if !self.poll32(APSD_CTRL, 1000, 50, |v| v & 0x80 == 0) {
            return Err("the MAC didn't start".into());
        }
        self.set16(CR, CR_ENGINES);
        self.w8(0xFE10, 0x19);
        Ok(())
    }

    /// r92e_power_on
    fn power_on_e(&self) -> Result<(), String> {
        if self.r32(SYS_CFG) & 1 << 24 != 0 {
            self.w8(LDO_SWR_CTRL, 0xC3);
        } else {
            self.w32(LDOV12_CTRL, self.r32(LDOV12_CTRL) & !0x0010_0000 | 0x0050_0000);
            self.w8(LDO_SWR_CTRL, 0x83);
        }
        // the crystal
        self.clr8(AFE_PLL_CTRL, 0x04);
        self.clr32(AFE_PLL_CTRL_EXT, 0x380);
        self.clr8(AFE_PLL_CTRL, 0x40);
        self.clr32(AFE_PLL_CTRL_EXT, 0x0020_0000);
        // out of suspend
        self.clr8(APS_FSMCO + 1, 0x18);
        self.clr8(APS_FSMCO + 1, 0x9C);
        if !self.poll32(APS_FSMCO, 5000, 10, |v| v & 0x2_0000 != 0) {
            return Err("the chip didn't power up".into());
        }
        self.set8(APS_FSMCO + 2, 0x01);
        self.set8(APS_FSMCO + 1, 0x01); // MAC on
        if !self.poll32(APS_FSMCO, 5000, 10, |v| v & 0x100 == 0) {
            return Err("the MAC didn't power on".into());
        }
        self.w16(CR, 0);
        self.set16(CR, CR_ENGINES);
        Ok(())
    }

    /// Back to the state it is plugged in with, for a chip that an earlier start left running.
    fn power_off(&self) {
        if self.e {
            self.power_off_e();
        } else {
            self.power_off_c();
        }
    }

    /// r92cu_power_off
    fn power_off_c(&self) {
        self.w8(TXPAUSE, 0xFF);
        self.rf_write(0, RF_AC, 0); // radio off
        self.w8(APSD_CTRL, 0x40);
        self.w8(SYS_FUNC_EN, 0x16); // reset the baseband
        self.w8(SYS_FUNC_EN, 0x14);
        if self.r8(MCUFWDL) & 0x02 != 0 {
            self.w8(MCUFWDL, 0);
            self.reset_cpu();
        }
        self.w8(SYS_FUNC_EN + 1, 0x54); // reset the MAC
        self.w8(MCUFWDL, 0);
        self.w16(SYS_CLKR, 0x70A3); // clocks off
        self.w8(AFE_PLL_CTRL, 0x80);
        self.w16(AFE_XTAL_CTRL, 0x880F);
        self.w8(SYS_ISO_CTRL, 0xF9);
        // GPIO pins at rest, LEDs off
        self.w16(GPIO_IOSEL, 0);
        let v = self.r32(GPIO_PIN_CTRL) & !0xFF00;
        self.w32(GPIO_PIN_CTRL, v | v << 8 & 0xFF00 | 0x00FF_0000);
        self.w8(MAC_PINMUX_CFG, 0);
        let v = self.r16(GPIO_IO_SEL) & !0x00F0;
        self.w16(GPIO_IO_SEL, v | (v & 0xF) << 4 | 0x0780);
        self.w16(LEDCFG0, 0x8080);
        self.w16(SYS_CLKR, 0x70A3);
        self.w8(SYS_ISO_CTRL + 1, 0x82);
        self.w8(LDOA15_CTRL, 0x04); // regulators off
        self.clr8(LDOV12D_CTRL, 1);
        self.w8(SPS0_CTRL, 0x23);
        self.w16(APS_FSMCO, 0x4802);
        self.w8(RSV_CTRL, 0x0E);
    }

    /// r92e_power_off
    fn power_off_e(&self) {
        self.w8(CR, 0);
        self.w8(TXPAUSE, 0xFF);
        if !self.poll32(SCH_TXCMD, 5000, 10, |v| v == 0) {
            return;
        }
        self.clr8(SYS_FUNC_EN, 0x01); // baseband off
        self.clr8(SYS_FUNC_EN, 0x02);
        self.w8(CR, 0x03);
        self.clr8(CR + 1, 0x02);
        self.set8(DUAL_TSF_RST, 0x20);
        self.w8(MCUFWDL, 0);
        self.clr8(RSV_CTRL + 1, 0x01);
        self.clr8(SYS_FUNC_EN + 1, 0x04);
        self.set8(RSV_CTRL + 1, 0x01);
        self.w8(RF_CTRL, 0);
        self.clr8(LEDCFG2, 0x80);
        self.set8(APS_FSMCO + 1, 0x02); // MAC off
        if self.poll32(APS_FSMCO, 5000, 10, |v| v & 0x200 == 0) {
            self.w8(APS_FSMCO + 1, self.r8(APS_FSMCO + 1) & !0x10 | 0x08);
        }
    }

    // ------------------------------------------------------------ identity and calibration data
    /// Which chip this is (rtwn_read_chipid).
    fn identify(&mut self) -> Result<(), String> {
        let ver = self.r32(SYS_CFG);
        if ver == u32::MAX {
            return Err("the dongle doesn't answer".into());
        }
        if ver & 1 << 23 != 0 {
            return Err(format!("this is a test chip (version {ver:#010x})"));
        }
        self.cut = (ver >> 12 & 0xF) as u8;
        if !self.e {
            self.umc = ver & 1 << 19 != 0;
            self.dual = ver & 1 << 27 != 0;
            // some RTL8192C were sold with one transmitter
            let half = self.dual && self.r32(HPON_FSM) >> 22 & 3 == 1;
            self.tx_chains = if self.dual && !half { 2 } else { 1 };
            self.rx_chains = if self.dual { 2 } else { 1 };
        }
        crate::klog!("{USB_ID}: chip version {ver:#010x} (cut {})", self.cut);
        Ok(())
    }

    fn read_rom(&mut self) -> Result<(), String> {
        // grant access, efuse loader and its clock on
        self.w8(EFUSE_ACCESS, 0x69);
        self.set16(SYS_FUNC_EN, 0x1000);
        self.set16(SYS_CLKR, 0x22);
        self.rom = if self.e { self.efuse_map(512, 512, true)? } else { self.efuse_map(512, 128, false)? };
        if !self.e {
            self.pa = self.efuse_byte(0x1FA)?;
        }
        self.w8(EFUSE_ACCESS, 0);

        let at = if self.e { 0xD7 } else { 0x16 };
        self.mac.copy_from_slice(&self.rom[at..at + 6]);
        if !self.e {
            self.cond = match (self.dual, self.rom[0x79] >> 5) {
                (false, 1) => COND_88RU,
                (false, 2) => COND_88CE,
                (false, _) => COND_88CU,
                (true, 2) => COND_92CE,
                (true, _) => COND_92CU,
            };
        }
        if self.mac.iter().all(|&b| b == 0xFF) || self.mac.iter().all(|&b| b == 0) || self.mac[0] & 1 != 0 {
            crate::net::rng::fill(&mut self.mac);
            self.mac[0] = (self.mac[0] & 0xFE) | 0x02;
            crate::klog!("{USB_ID}: efuse has no MAC address, using a random one");
        }
        Ok(())
    }

    // ------------------------------------------------------------ firmware
    fn reset_cpu(&self) {
        if self.e {
            self.clr8(RSV_CTRL + 1, 0x01);
            self.clr8(SYS_FUNC_EN + 1, 0x04);
            self.set8(RSV_CTRL + 1, 0x01);
            self.set8(SYS_FUNC_EN + 1, 0x04);
            return;
        }
        // the firmware resets the 8051 itself, if it still can
        self.w8(HMETFR + 3, 0x20);
        let done = (0..100).any(|_| {
            busy_wait_us(50);
            self.r16(SYS_FUNC_EN) & 0x0400 == 0
        });
        if !done {
            self.clr8(SYS_FUNC_EN + 1, 0x04);
        }
    }

    fn firmware(&self) -> &'static [u8] {
        match (self.e, self.umc) {
            (true, _) => FW_E,
            (_, false) => FW_TSMC,
            _ if self.cut != 0 || self.dual => FW_UMC_B,
            _ => FW_UMC_A,
        }
    }

    /// rtwn_load_firmware
    fn download_firmware(&self) -> Result<(), String> {
        let body = &self.firmware()[32..]; // behind its header
        if self.r8(MCUFWDL) & 0x80 != 0 {
            self.w8(MCUFWDL, 0);
            self.reset_cpu();
        }
        if !self.e {
            self.set8(SYS_FUNC_EN + 1, 0x04);
        }
        self.set8(MCUFWDL, 0x01); // download on
        self.clr8(MCUFWDL + 2, 0x08);
        let ok = (0..3).any(|_| {
            self.set8(MCUFWDL, 0x04); // report the checksum
            self.write_firmware(body);
            self.poll32(MCUFWDL, 25, 10_000, |v| v & 0x04 != 0)
        });
        if !ok {
            return Err("firmware checksum report never arrived".into());
        }
        self.clr8(MCUFWDL, 0x01);
        if !self.e {
            self.w8(MCUFWDL + 1, 0);
        }
        self.w32(MCUFWDL, self.r32(MCUFWDL) & !0x40 | 0x02); // start it
        if self.e {
            self.reset_cpu();
        }
        if !self.poll32(MCUFWDL, 20, 10_000, |v| v & 0x40 != 0) {
            return Err(format!("firmware didn't start (MCUFWDL {:#010x})", self.r32(MCUFWDL)));
        }
        Ok(())
    }

    /// A command of up to three bytes for the firmware, through its four mailboxes.
    fn h2c(&mut self, cmd: [u8; 4]) {
        if !self.fw_loaded {
            return;
        }
        let n = self.h2c_box;
        let free = (0..30).any(|_| {
            let empty = self.r8(HMETFR) >> n & 1 == 0;
            if !empty {
                busy_wait_us(1_000);
            }
            empty
        });
        if !free {
            crate::klog!("{USB_ID}: the firmware doesn't take commands");
            return;
        }
        self.w32(HMEBOX + n * 4, u32::from_le_bytes(cmd));
        self.h2c_box = (n + 1) % 4;
    }

    // ------------------------------------------------------------ MAC
    /// Lay out the packet buffer and connect its queues to the bulk endpoints (rtwn_dma_init).
    fn dma_init(&self) -> Result<(), String> {
        // pages for sending, how many of them any queue may use, and the end of the receive buffer
        let (pages, public, rx_end) = if self.e { (243, 222, 0x3CFF) } else { (248, 231, 0x27FF) };
        // each page points to the next: a list for sending, the rest a ring
        if self.e {
            self.set32(AUTO_LLT, 1 << 16);
            if !self.poll32(AUTO_LLT, 1000, 1, |v| v & 1 << 16 == 0) {
                return Err("the packet buffer's page list didn't initialize".into());
            }
        } else {
            for page in 0..256u32 {
                let next = match page {
                    248 => 0xFF,
                    255 => 249,
                    p => p + 1,
                };
                self.w32(LLT_INIT, 1 << 30 | page << 8 | next);
                if !self.poll32(LLT_INIT, 20, 10, |v| v >> 30 == 0) {
                    return Err("the packet buffer's page list can't be written".into());
                }
            }
        }
        let queues = self.link.out_endpoints().clamp(1, 3) as u32;
        let own = pages - public;
        let (normal, low) = (if queues > 1 { own / queues } else { 0 }, if queues > 2 { own / queues } else { 0 });
        let high = own - normal - low;
        self.w8(RQPN_NPQ, normal as u8);
        self.w32(RQPN, 1 << 31 | public << 16 | low << 8 | high);
        for a in [TXPKTBUF_BCNQ_BDNY, TXPKTBUF_MGQ_BDNY, TXPKTBUF_WMAC_LBK_BF_HD, TRXFF_BNDY, TDECTRL + 1] {
            self.w8(a, pages as u8 + 1);
        }
        self.w16(TRXDMA_CTRL, [0xFFF0, 0xFAF0, 0xF5B0][queues as usize - 1]);
        self.w16(TRXFF_BNDY + 2, rx_end);
        if !self.e {
            self.w8(PBP, 0x11); // 128-byte pages
        }
        Ok(())
    }

    /// The rest of the MAC's setup (rtwn_init, up to the baseband).
    fn mac_init(&self) {
        self.set8(TXDMA_OFFSET_CHK + 1, 0x02); // drop frames with a wrong descriptor
        self.w8(RX_DRVINFO_SZ, 4);
        if self.e {
            self.w32(HIMR_E, 0);
            self.w32(HIMRE_E, 0);
        } else {
            self.w32(HISR, 0xFFFF_FFFF);
            self.w32(HIMR, 0xFFFF_FFFF);
        }
        self.w8_mask(MSR, 0x03, 0); // no link yet
        self.write_mac(MACID, &self.mac);
        // RX filter: every multicast group, management frames except requests meant for access
        // points, no control frames, data only once joining
        self.w32(MAR, 0xFFFF_FFFF);
        self.w32(MAR + 4, 0xFFFF_FFFF);
        self.w16(RXFLTMAP1, 0);
        self.w16(RXFLTMAP2, 0);
        self.w16(RXFLTMAP0, 0x7F7F & !(1 | 1 << 2 | 1 << 4));
        self.w32(RCR, RCR_VALUE);
        self.w16(RETRY_LIMIT, 0x3030);
        for a in [SPEC_SIFS, MAC_SPEC_SIFS, SIFS_CCK, SIFS_OFDM] {
            self.w16(a, 0x100A);
        }
        self.w32(EDCA_BE_PARAM, 0x005E_A42B);
        self.w32(EDCA_BK_PARAM, 0x0000_A44F);
        self.w32(EDCA_VI_PARAM, 0x005E_A324);
        self.w32(EDCA_VO_PARAM, 0x002F_A226);
        self.set8(FWHW_TXQ_CTRL, 0x80);
        self.w8(ACKTO, 0x40);
        // descriptors per bulk transfer (GH.OS.T sends one), and received frames per transfer
        self.w32_mask(TDECTRL, 0xF0, if self.e { 3 } else { 6 });
        if self.e {
            self.w8(DWBCN1_CTRL, 6);
            self.w8(RXDMA_PRO, self.r8(RXDMA_PRO) & !0x20 | 0x1E);
            self.w32(RXDMA_AGG_PG_TH, 0x20 << 8 | 3); // 12 KiB: the receive buffers have 16
            self.set8(TRXDMA_CTRL, 0x04);
        } else {
            self.set8(TRXDMA_CTRL, 0x04);
            self.set8(USB_SPECIAL_OPTION, 0x08);
            self.w8(RXDMA_AGG_PG_TH, 48);
            self.w8(USB_DMA_AGG_TO, 4);
            self.w8(USB_AGG_TH, 8);
            self.w8(USB_AGG_TO, 6);
        }
        // beacons: don't follow their clock before joining
        self.w8(BCN_CTRL0, 0x10);
        self.w8(BCN_CTRL1, 0x10);
        self.w16(TBTT_PROHIBIT, 0x6404);
        self.w8(DRVERLYINT, 0x05);
        self.w8(BCNDMATIM, 0x02);
        self.w16(BCNTCFG, 0x660F);
        if !self.e {
            self.w32(AGGLEN_LMT, 0x9999_7631);
            self.w8(AGGR_BREAK_TIME, 0x16);
            self.w16(MAX_AGGR_NUM, 0x0708);
        }
        self.set8(CR, 0xC0); // transmitter and receiver on
    }

    // ------------------------------------------------------------ baseband and radio
    /// Write a register table: of each step, the version for this chip. (FreeBSD waits 1 us
    /// between writes; a USB request takes far longer than that.)
    fn load(&self, table: Steps, mut write: impl FnMut(u32, u32)) {
        for step in table {
            if let Some(alt) = step.iter().find(|a| a.chips == 0 || a.chips & self.cond != 0) {
                for &(reg, v) in alt.set {
                    write(reg as u32, v);
                }
            }
        }
    }

    /// r92cu_init_bb / r92e_init_bb
    fn bb_init(&mut self) {
        if self.e {
            self.set16(SYS_FUNC_EN, 0x0014);
            self.set16(SYS_FUNC_EN, 0x2003);
            self.w8(RF_CTRL, 0x07);
            self.load(BB_E, |a, v| self.w32(a, v));
        } else {
            self.set16(SYS_FUNC_EN, 0x2003);
            self.w16(AFE_PLL_CTRL, 0xDB83);
            self.w8(RF_CTRL, 0x07);
            self.w8(SYS_FUNC_EN, 0x17);
            self.w8(LDOHCI12_CTRL, 0x0F);
            self.w8(0x15, 0xE9);
            self.w8(AFE_XTAL_CTRL + 1, 0x80);
            self.load(BB_C, |a, v| self.w32(a, v));
            if self.dual && self.tx_chains == 1 {
                self.w32_mask(FPGA0_TXINFO, 0x03, 0x2);
                self.w32(FPGA1_TXINFO, self.r32(FPGA1_TXINFO) & !0x30_0033 | 0x20_0022);
                self.w32_mask(CCK0_AFESETTING, 0xFF00_0000, 0x45);
                self.w32_mask(OFDM0_TRXPATHENA, 0xFF, 0x23);
                self.w32_mask(OFDM0_AGCPARAM1, 0x30, 0x1);
                for a in [0xE74, 0xE78, 0xE7C, 0xE80, 0xE88] {
                    self.w32_mask(a, 0x0C00_0000, 0x2);
                }
            }
        }
        let agc = match (self.e, self.cond) {
            (true, _) => AGC_E,
            (_, COND_88RU) => AGC_RU,
            _ => AGC_C,
        };
        for &v in agc {
            self.w32(OFDM0_AGCRSSITABLE, v);
        }
        self.cck_hipwr = self.r32(HSSI_PARAM2) & 0x200 != 0;
        if self.e {
            self.w32(OFDM0_AGCCORE1, 0x0004_0022);
            self.w32(OFDM0_AGCCORE1, 0x0004_0020);
            let cap = if self.rom[0xB9] == 0xFF { 0x20 } else { self.rom[0xB9] as u32 & 0x3F };
            self.w32_mask(AFE_XTAL_CAP, 0x00FF_F000, cap | cap << 6);
            self.w32(AFE_XTAL_CTRL, 0x000F_81FB);
        }
    }

    /// r92c_init_rf / r92e_init_rf
    fn rf_init(&mut self) {
        let table = if self.e { &RF_E } else { &RF_C };
        for chain in 0..self.rx_chains {
            // the driver takes over the radio's control lines while it writes the table
            let line = 0x10 << (16 * chain);
            let owner = self.r32(FPGA0_RFIFACESW) & line;
            let (oe, param) = (FPGA0_RFIFACEOE + 4 * chain as u32, HSSI_PARAM2 + 8 * chain as u32);
            self.set32(oe, 0x10_0000);
            self.set32(oe, 0x10);
            self.clr32(param, 0x400);
            self.clr32(param, 0x800);
            self.load(table[chain], |reg, v| {
                if reg > 0xF8 {
                    busy_wait_us(v as u64);
                } else {
                    self.rf_write(chain, reg, v);
                }
            });
            self.w32(FPGA0_RFIFACESW, self.r32(FPGA0_RFIFACESW) & !line | owner);
            self.rf_chnlbw[chain] = self.rf_read(chain, RF_CHNLBW);
        }
        if !self.e && self.umc && self.cut == 0 && !self.dual {
            self.rf_write(0, RF_RX_G1, 0x30255);
            self.rf_write(0, RF_RX_G2, 0x50A00);
        }
        self.set32(FPGA0_RFMOD, 1 << 24); // CCK and OFDM on
        self.set32(FPGA0_RFMOD, 1 << 25);
    }

    /// Antenna gain, higher when linked than while scanning (RTL8188C/8192C).
    fn set_gain(&self, gain: u32) {
        if !self.e {
            self.w32_mask(OFDM0_AGCCORE1, 0x7F, gain);
            self.w32_mask(OFDM0_AGCCORE1 + 8, 0x7F, gain);
        }
    }

    /// Transmit power of a chain on a channel, per rate: CCK 1-11, OFDM 6-54, MCS 0-15
    /// (r92c_get_txpower).
    fn power_c(&self, chain: usize, ch: u8) -> [i32; 28] {
        let rom = &self.rom;
        if rom[0x5A] == 0xFF {
            return [0x22; 28]; // never calibrated: a moderate level
        }
        let group = match ch {
            0..=3 => 0,
            4..=9 => 1,
            _ => 2,
        };
        let level = |at: usize| rom[at + 3 * chain + group] as i32;
        let nibble = |at: usize| rom[at + group] >> (4 * chain) & 0xF;
        let cck = level(0x5A);
        let mut ht40 = level(0x60);
        if self.tx_chains > 1 {
            ht40 = (ht40 - nibble(0x66) as i32).max(0);
        }
        let ofdm = ht40 + nibble(0x6C) as i32;
        let ht20 = ht40 + sign4(nibble(0x69));
        let table = if self.cond == COND_88RU { &TXAGC_RU[chain] } else { &TXAGC_C[chain] };
        let regulatory = rom[0x79] & 7;
        core::array::from_fn(|rate| {
            let (first, own) = (table[0][rate] as i32, table[group][rate] as i32);
            if rate < 4 {
                return cck + if regulatory == 0 { first } else { 0 };
            }
            let offset = match regulatory {
                1 => own,
                2 => 0,
                3 => first.min(nibble(0x72) as i32),
                _ => first,
            };
            offset + if rate < 12 { ofdm } else { ht20 }
        })
    }

    /// The same for the RTL8192E (r92e_get_txpower).
    fn power_e(&self, chain: usize, ch: u8) -> [i32; 28] {
        let rom = &self.rom[0x10 + 42 * chain..];
        let group = match ch {
            0..=2 => 0,
            3..=5 => 1,
            6..=8 => 2,
            9..=11 => 3,
            _ => 4,
        };
        let level = |v: u8| if v == 0xFF { 0x2D } else { v as i32 };
        let (cck, ht40) = (level(rom[group]), level(rom[6 + group]));
        let (ofdm, ht20) = if rom[11] == 0xFF { (2, 2) } else { (sign4(rom[11] & 0xF), sign4(rom[11] >> 4)) };
        core::array::from_fn(|rate| match rate {
            0..=3 => cck,
            4..=11 => ht40 + ofdm,
            _ => ht40 + ht20,
        })
    }

    /// r92c_write_txpower
    fn set_tx_power(&self, ch: u8) {
        for chain in 0..self.tx_chains {
            let p = if self.e { self.power_e(chain, ch) } else { self.power_c(chain, ch) };
            let p = p.map(|v| v.clamp(0, MAX_POWER) as u8);
            let four = |i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
            if chain == 0 {
                self.w32_mask(TXAGC_A_CCK1_MCS32, 0xFF00, p[0] as u32);
                self.w32_mask(TXAGC_B_CCK11_A_CCK2_11, 0xFFFF_FF00, four(0) >> 8);
            } else {
                self.w32_mask(TXAGC_B_CCK1_55_MCS32, 0xFFFF_FF00, four(0) & 0xFF_FFFF);
                self.w32_mask(TXAGC_B_CCK11_A_CCK2_11, 0xFF, p[3] as u32);
            }
            // rates of the second stream only with a second transmitter
            for (i, &a) in TXAGC[chain].iter().take(if self.tx_chains > 1 { 6 } else { 4 }).enumerate() {
                self.w32(a, four(4 + 4 * i));
            }
        }
    }

    /// r92c_set_chan / r92e_set_chan (20 MHz only).
    fn set_channel(&mut self, ch: u8) {
        if !(1..=14).contains(&ch) {
            return;
        }
        let ch32 = ch as u32;
        if self.e {
            let v = self.rf_chnlbw[0] & !0x3FF | ch32;
            for chain in 0..self.rx_chains {
                self.rf_write(chain, RF_CHNLBW, v);
            }
            self.clr16(WMAC_TRXPTCL_CTL, 0x180);
            self.w8(DATA_SEC, 0);
            self.clr32(FPGA0_RFMOD, 1);
            self.clr32(FPGA1_RFMOD, 1);
            for chain in 0..self.rx_chains {
                self.rf_write(chain, RF_CHNLBW, v | 0xC00);
            }
            self.clr32(OFDM0_TXPSEUDONOISEWGT, 0xC000_0000);
            self.set_tx_power(ch);
            busy_wait_us(10_000); // frames sent right after a switch get lost otherwise
        } else {
            self.set_tx_power(ch);
            for chain in 0..self.rx_chains {
                self.rf_write(chain, RF_CHNLBW, self.rf_chnlbw[chain] & !0x3FF | ch32);
            }
            self.set8(BWOPMODE, 0x04);
            self.clr32(FPGA0_RFMOD, 1);
            self.clr32(FPGA1_RFMOD, 1);
            self.set32(FPGA0_ANAPARAM2, 0x400);
            self.rf_write(0, RF_CHNLBW, self.rf_chnlbw[0] & !0xFFF | ch32 | 0x400);
        }
        self.channel = ch;
    }

    // ------------------------------------------------------------ calibration (r92c_calib.c)
    /// Calibrate a transmitter and its receiver once; the results of each.
    fn iq_shot(&self, chain: usize) -> (Iq, Iq) {
        let at = IQK_CHAIN * chain as u32;
        if chain == 0 {
            self.w32(TX_IQK_TONE, 0x1000_8C1F);
            self.w32(RX_IQK_TONE, 0x1000_8C1F);
            self.w32(TX_IQK_PI, 0x8214_0102);
            if self.tx_chains > 1 {
                self.w32(RX_IQK_PI, 0x2816_0202);
                self.w32(TX_IQK_TONE + IQK_CHAIN, 0x1000_8C22);
                self.w32(RX_IQK_TONE + IQK_CHAIN, 0x1000_8C22);
                self.w32(TX_IQK_PI + IQK_CHAIN, 0x8214_0102);
                self.w32(RX_IQK_PI + IQK_CHAIN, 0x2816_0202);
            } else {
                self.w32(RX_IQK_PI, 0x2816_0502);
            }
            self.w32(IQK_AGC_RSP, 0x0010_28D1);
            self.w32(IQK_AGC_PTS, 0xF900_0000);
            self.w32(IQK_AGC_PTS, 0xF800_0000);
        } else {
            self.w32(IQK_AGC_CONT, 2);
            self.w32(IQK_AGC_CONT, 0);
        }
        busy_wait_us(10_000);
        let result = |a: u32| (self.r32(a + at) >> 16 & 0x3FF) as u16;
        let status = self.r32(RX_POWER_IQK_AFTER);
        if status & 1 << (28 + chain * 3) != 0 {
            return (IQ_FAILED, IQ_FAILED);
        }
        let tx = [result(TX_POWER_IQK_BEFORE), result(TX_POWER_IQK_AFTER)];
        if tx[0] == 0x142 || tx[1] == 0x042 {
            return (IQ_FAILED, IQ_FAILED);
        }
        if status & 1 << (27 + chain * 3) != 0 {
            return (tx, IQ_FAILED);
        }
        let rx = [result(RX_POWER_IQK_BEFORE), result(RX_POWER_IQK_AFTER)];
        if rx[0] == 0x132 || rx[1] == 0x036 {
            return (tx, IQ_FAILED);
        }
        (tx, rx)
    }

    /// Even out the two halves (I and Q) of each transmitter and receiver. Runs until two passes
    /// in a row agree, at most three.
    fn iq_calib(&self) {
        const ADDA: [u32; 16] = [0x85C, 0xE6C, 0xE70, 0xE74, 0xE78, 0xE7C, 0xE80, 0xE84, 0xE88, 0xE8C, 0xED0, 0xED4, 0xED8, 0xEDC, 0xEE0, 0xEEC];
        const KEEP: [u32; 9] = [
            CCK0_AFESETTING,
            OFDM0_TRXPATHENA,
            FPGA0_RFIFACESW,
            FPGA0_RFIFACESW + 4,
            OFDM0_TRMUXPAR,
            FPGA0_RFIFACEOE,
            FPGA0_RFIFACEOE + 4,
            CONFIG_ANT,
            CONFIG_ANT + 4,
        ];
        let two = self.tx_chains > 1;
        let adda = ADDA.map(|a| self.r32(a));
        let keep = KEEP.map(|a| self.r32(a));
        let txpause = self.r8(TXPAUSE);
        let bcn = [self.r8(BCN_CTRL0), self.r8(BCN_CTRL1)];
        let gpio = self.r32(GPIO_MUXCFG);
        let hssi = self.r32(HSSI_PARAM1);
        let mut last: Option<[(Iq, Iq); 2]> = None;
        let mut good = None;
        for pass in 0..3 {
            for (i, &a) in ADDA.iter().enumerate() {
                let v = match (two, i) {
                    (true, _) => 0x04DB_25A4,
                    (false, 0) => 0x0B1B_25A0,
                    (false, _) => 0x0BDB_25A0,
                };
                self.w32(a, v);
            }
            if hssi & 0x100 == 0 {
                self.w32(HSSI_PARAM1, hssi | 0x100);
                self.w32(HSSI_PARAM1 + 8, hssi | 0x100);
            }
            self.set32(CCK0_AFESETTING, 0x0F00_0000);
            self.w32(OFDM0_TRXPATHENA, 0x03A0_5600);
            self.w32(OFDM0_TRMUXPAR, 0x0008_00E4);
            self.w32(FPGA0_RFIFACESW + 4, 0x2220_4000);
            self.set32(FPGA0_RFIFACESW, 0x0400_0400);
            self.clr32(FPGA0_RFIFACEOE, 0x400);
            self.clr32(FPGA0_RFIFACEOE + 4, 0x400);
            if two {
                self.w32(LSSI_PARAM, 0x0001_0000);
                self.w32(LSSI_PARAM + 4, 0x0001_0000);
            }
            self.w8(TXPAUSE, 0x3F);
            self.w8(BCN_CTRL0, bcn[0] & !0x08);
            self.w8(BCN_CTRL1, bcn[1] & !0x08);
            self.w8(GPIO_MUXCFG, gpio as u8 & !0x20);
            self.w32(CONFIG_ANT, 0x0008_0000);
            if two {
                self.w32(CONFIG_ANT + 4, 0x0008_0000);
            }
            self.w32(FPGA0_IQK, 0x8080_0000);
            self.w32(TX_IQK, 0x0100_7C00);
            self.w32(RX_IQK, 0x0100_4800);
            let mut now = [(IQ_FAILED, IQ_FAILED); 2];
            for chain in 0..self.tx_chains {
                if chain > 0 {
                    // the first radio stands by, the second takes its turn
                    self.w32(FPGA0_IQK, 0);
                    self.w32(LSSI_PARAM, 0x0001_0000);
                    self.w32(FPGA0_IQK, 0x8080_0000);
                    for a in ADDA {
                        self.w32(a, 0x0B1B_25A4);
                    }
                }
                self.iq_shot(chain);
                now[chain] = self.iq_shot(chain);
            }
            for (&a, &v) in KEEP.iter().zip(&keep) {
                self.w32(a, v);
            }
            self.w32(FPGA0_IQK, 0);
            for chain in 0..self.tx_chains {
                self.w32(LSSI_PARAM + 4 * chain as u32, 0x0003_2ED3);
            }
            if pass > 0 {
                if hssi & 0x100 == 0 {
                    self.w32(HSSI_PARAM1, hssi);
                    self.w32(HSSI_PARAM1 + 8, hssi);
                }
                for (&a, &v) in ADDA.iter().zip(&adda) {
                    self.w32(a, v);
                }
                self.w8(TXPAUSE, txpause);
                self.w8(BCN_CTRL0, bcn[0]);
                self.w8(BCN_CTRL1, bcn[1]);
                self.w32(GPIO_MUXCFG, gpio);
                self.w32(TX_IQK_TONE, 0x0100_8C00);
                self.w32(RX_IQK_TONE, 0x0100_8C00);
            }
            if last.is_some_and(|last| (0..self.tx_chains).all(|c| agree(&last[c], &now[c]))) {
                good = Some(now);
                break;
            }
            last = Some(now);
        }
        let Some(results) = good else {
            crate::klog!("{USB_ID}: IQ calibration gave no stable result (using defaults)");
            return;
        };
        for (chain, (tx, rx)) in results.into_iter().take(self.tx_chains).enumerate() {
            crate::klog!("{USB_ID}: IQ calibration, antenna {}: tx {:03x}/{:03x} rx {:03x}/{:03x}", chain + 1, tx[0], tx[1], rx[0], rx[1]);
            self.iq_write(chain, tx, rx);
        }
    }

    /// r92c_iq_calib_write_results
    fn iq_write(&self, chain: usize, tx: Iq, rx: Iq) {
        if tx.contains(&0xFF) {
            return;
        }
        let at = 8 * chain as u32;
        let gain = (self.r32(OFDM0_TXIQIMBALANCE + at) >> 22) as i32;
        let (x, y) = (sign10(tx[0]) * gain, sign10(tx[1]) * gain);
        self.w32_mask(OFDM0_TXIQIMBALANCE + at, 0x3FF, (x >> 8) as u32 & 0x3FF);
        self.w32_mask(OFDM0_TXAFE + at, 0xF000_0000, (y >> 14) as u32 & 0xF);
        self.w32_mask(OFDM0_TXIQIMBALANCE + at, 0x003F_0000, (y >> 8) as u32 & 0x3F);
        if chain == 0 {
            // half steps
            self.w32_mask(OFDM0_ECCATHRESHOLD, 0x8000_0000, (x >> 7) as u32 & 1);
            self.w32_mask(OFDM0_ECCATHRESHOLD, 0x2000_0000, (y >> 7) as u32 & 1);
        }
        if rx.contains(&0xFF) {
            return;
        }
        self.w32_mask(OFDM0_RXIQIMBALANCE + at, 0x3FF, rx[0] as u32);
        self.w32_mask(OFDM0_RXIQIMBALANCE + at, 0xFC00, rx[1] as u32 & 0x3F);
        let (rest, mask) = if chain == 0 { (OFDM0_RXIQEXTANTA, 0xF000_0000) } else { (OFDM0_AGCRSSITABLE, 0xF000) };
        self.w32_mask(rest, mask, rx[1] as u32 >> 6);
    }

    /// Calibrate the oscillator (r92c_lc_calib).
    fn lc_calib(&self) {
        let txmode = self.r8(OFDM1_LSTF + 3);
        let mut modes = [0; 2];
        if txmode & 0x70 != 0 {
            self.w8(OFDM1_LSTF + 3, txmode & !0x70); // no continuous transmission, radios standing by
            for chain in 0..self.rx_chains {
                modes[chain] = self.rf_read(chain, RF_AC);
                self.rf_write(chain, RF_AC, modes[chain] & !0x7_0000 | 0x1_0000);
            }
        } else {
            self.w8(TXPAUSE, 0xFF);
        }
        self.rf_write(0, RF_CHNLBW, self.rf_read(0, RF_CHNLBW) | 0x8000);
        busy_wait_us(100_000);
        if txmode & 0x70 != 0 {
            self.w8(OFDM1_LSTF + 3, txmode);
            for chain in 0..self.rx_chains {
                self.rf_write(chain, RF_AC, modes[chain]);
            }
        } else {
            self.w8(TXPAUSE, 0);
        }
    }

    // ------------------------------------------------------------ bring-up (rtwn_init)
    fn bring_up(&mut self) -> Result<(), String> {
        self.identify()?;
        if self.r8(MCUFWDL) & 0x80 != 0 {
            // left running by an earlier start
            self.power_off();
            self.power_on()?;
            self.read_rom()?;
        } else {
            self.read_rom()?;
            self.power_on()?;
        }
        if self.errors() > 0 {
            return Err(format!("{} register requests failed", self.errors()));
        }
        crate::klog!(
            "{USB_ID}: {} with {} transmitter(s) and {} receiver(s), MAC {}, powered on",
            self.name(),
            self.tx_chains,
            self.rx_chains,
            crate::net::fmt_mac(self.mac)
        );
        match self.download_firmware() {
            Ok(()) => {
                self.fw_loaded = true;
                crate::klog!("{USB_ID}: firmware running");
            }
            Err(e) => crate::klog!("{USB_ID}: {e} (continuing without it)"),
        }
        for &(a, v) in if self.e { MAC_E } else { MAC_C } {
            self.w8(a as u32, v);
        }
        self.dma_init()?;
        self.mac_init();
        crate::klog!("{USB_ID}: MAC configured");
        self.bb_init();
        self.rf_init();
        crate::klog!("{USB_ID}: baseband and radio programmed (RF {:05x} {:05x})", self.rf_chnlbw[0], self.rf_chnlbw[1]);
        self.set_channel(1);
        self.w32(CAMCMD, 0xC000_0000); // no keys in the hardware
        self.w16(SECCFG, 0);
        if self.rx_chains == 1 {
            // antenna selection
            self.set8(LEDCFG2, 0x80);
            self.set32(FPGA0_RFPARAM, 0x2000);
            self.clr8(LEDCFG2, 0x80);
        }
        self.w8(HWSEQ_CTRL, 0xFF);
        self.w32(BAR_MODE_CTRL, 0x0201_FFFF);
        self.w8(NAV_UPPER, 0);
        self.clr8(GPIO_MUXCFG, 0x20);
        for i in 0..8 {
            // one rate lower per retry
            self.w8(DARFRC + i, i as u8 + 1);
            self.w8(RARFRC + i, i as u8 + 1);
        }
        if self.e {
            self.clr8(QUEUE_CTRL, 0x08);
            self.w8(ACLK_MON, 0);
            self.w8(USB_HRPWM, 0);
            self.w8(TXPAUSE, 0);
        } else {
            self.iq_calib();
            self.lc_calib();
            // keep USB's noise out
            self.w8(0xFE40, 0xE0);
            self.w8(0xFE41, 0x8D);
            self.w8(0xFE42, 0x80);
            // amplifier bias
            for chain in 0..self.rx_chains {
                if self.pa & 1 << chain == 0 {
                    for v in [0x0F406, 0x4F406, 0x8F406, 0xCF406] {
                        self.rf_write(chain, RF_IPA, v);
                    }
                }
            }
            if self.pa & 0x10 == 0 {
                self.w8_mask(0x16, 0xF0, 0x9);
            }
            self.w8(0x15, 0xE9);
        }
        self.link.rx_start();
        if self.errors() > 0 {
            return Err(format!("{} register requests failed", self.errors()));
        }
        crate::klog!("{USB_ID}: ready on channel 1");
        Ok(())
    }

    // ------------------------------------------------------------ frames
    /// Management, broadcast and handshake frames go out at 1 Mb/s; data at 24 Mb/s, stepping
    /// down on retries. All use the management queue, behind the first bulk endpoint.
    fn send(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 {
            return false;
        }
        let bmc = f[4] & 1 != 0;
        let data = (f[0] >> 2) & 3 == 2 && f[0] >> 4 & 0x4 == 0;
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let fixed = !data || bmc || eapol || !self.connected;
        let seq = (u16::from_le_bytes([f[22], f[23]]) >> 4) as u32;
        // which station it is for (0 the access point, 1 everyone), and the rates it may use
        let (station, retries) = if bmc { (1, 0) } else { (0, 1 << 17 | 12 << 18) };
        let rate = (if fixed { RIDX_CCK1 } else { RIDX_OFDM24 }) | 0x1F << 8 | retries;
        let alone = (data && !bmc) as u32; // not part of an aggregate
        let head = f.len() as u32 | (bmc as u32) << 24 | 1 << 26 | 1 << 27 | 1 << 31;
        if self.e {
            let mut d = [0u32; 10];
            d[0] = head | 40 << 16;
            d[1] = station | QSEL_MGMT << 8 | 6 << 16; // rates of 802.11b/g
            d[2] = alone << 16;
            d[3] = 1 << 8; // the driver picks the rate
            d[4] = rate;
            d[9] = seq << 12;
            self.send_frame(0, &d, f)
        } else {
            let mut d = [0u32; 8];
            d[0] = head | 32 << 16;
            d[1] = station | alone << 6 | QSEL_MGMT << 8 | 4 << 16;
            d[3] = seq << 16;
            d[4] = 1 << 8;
            d[5] = rate;
            self.send_frame(0, &d, f)
        }
    }

    fn rx_poll(&mut self) {
        let freq = chan_to_freq(self.channel);
        let mut got = Vec::new();
        self.receive(if self.e { 8 } else { 128 }, |r| {
            let firmware = self.e && r.status[2] & 1 << 28 != 0;
            if !firmware && r.data.len() > 4 + 10 {
                got.push((r.data[..r.data.len() - 4].to_vec(), self.signal(&r), freq));
            }
        });
        self.frames.extend(got);
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }

    /// Signal strength in dBm from the PHY status.
    fn signal(&self, r: &RxFrame) -> i8 {
        if r.phy.len() < 8 {
            return -60;
        }
        let rate = r.status[3] & if self.e { 0x7F } else { 0x3F };
        let agc = r.phy[5];
        let dbm = if rate > 3 {
            (r.phy[4] >> 1) as i32 - 110
        } else if self.e {
            10 + rssi_cck(agc, self.cck_hipwr)
        } else {
            // r92c_get_rssi_cck
            let (range, gain) = if self.cck_hipwr { (agc >> 5 & 3, (agc & 0x1F) << 1) } else { (agc >> 6, agc & 0x3E) };
            [16, -12, -26, -46][range as usize] - gain as i32
        };
        dbm.clamp(-120, 0) as i8
    }
}

/// Whether two calibration passes of a chain gave (nearly) the same.
fn agree(a: &(Iq, Iq), b: &(Iq, Iq)) -> bool {
    let near = |a: Iq, b: Iq| !a.contains(&0xFF) && !b.contains(&0xFF) && (0..2).all(|i| sign10(a[i]).abs_diff(sign10(b[i])) <= 5);
    near(a.0, b.0) && near(a.1, b.1)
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
        self.card.write_mac(BSSID, &bss.bssid);
        self.card.w16(RXFLTMAP2, 0xFFFF); // data frames (the key handshake follows association)
    }
    fn associated(&mut self, _bss: &crate::wifi::ieee80211::Bss, aid: u16) {
        let c = &mut self.card;
        c.connected = true;
        c.w8_mask(MSR, 0x03, 2);
        c.w16(BCN_PSR_RPT, 0xC000 | (aid & 0x3FFF));
        c.w16(BCN_INTERVAL, 100);
        c.w8(TXPAUSE, 0);
        c.set_gain(0x32);
        // tell the firmware: station 0 is connected / joined a network
        c.h2c(if c.e { [0x01, 0x01, 0, 0] } else { [0x02, 0x01, 0, 0] });
    }
    fn disconnected(&mut self) {
        let c = &mut self.card;
        c.connected = false;
        c.w8_mask(MSR, 0x03, 0);
        c.w16(RXFLTMAP2, 0);
        c.write_mac(BSSID, &[0; 6]);
        c.set_gain(0x20);
        c.h2c(if c.e { [0x01, 0, 0, 0] } else { [0x02, 0, 0, 0] });
    }
    fn poll(&mut self) {
        self.card.rx_poll();
    }
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it): an RTL8192EU
/// (`e`), or an RTL8188CU/8192CU. Runs outside the USB controller's lock and takes a few seconds:
/// every register access is a USB request.
pub fn start_usb(link: UsbLink, name: &str, e: bool) -> Result<(), String> {
    crate::klog!(
        "{USB_ID}: {name} ({:04x}:{:04x}), {} bulk OUT endpoint(s), {}",
        link.vid,
        link.pid,
        link.out_endpoints(),
        link.speed_name()
    );
    let t = crate::time::uptime_ms();
    let mut card = Card::new(link, e);
    if let Err(e) = card.bring_up() {
        crate::klog!("{USB_ID}: start failed: {e}");
        return Err(e);
    }
    crate::klog!("{USB_ID}: started in {} ms", crate::time::uptime_ms() - t);
    crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
    Ok(())
}
