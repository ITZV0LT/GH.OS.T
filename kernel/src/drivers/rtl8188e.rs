//! Realtek RTL8188E 802.11n Wi-Fi (2.4 GHz, one antenna) in its two forms: the RTL8188EE PCIe
//! card (common in HP and Lenovo laptops) and the RTL8188EU USB dongle (TP-Link TL-WN722N v2 and
//! TL-WN725N, D-Link DWA-121, Edimax EW-7811Un V2 and many unbranded "150 Mbps" dongles). The
//! chip inside is the same; only the way registers and frames reach it differs.
//!
//! Written for GH.OS.T following FreeBSD's rtwn(4) driver, which served as the reference for the
//! power-on sequences, firmware download, DMA rings, USB transfers, descriptors and calibration.
//! The MAC, BB, AGC and RF register tables below are FreeBSD's
//! (sys/dev/rtwn/rtl8188e/r88e_priv.h), used under its licence:
//!
//!   Copyright (c) 2010 Damien Bergamini <damien.bergamini@free.fr>
//!   Copyright (c) 2014 Kevin Lo <kevlo@FreeBSD.org>
//!   Copyright (c) 2015 Stefan Sperling <stsp@openbsd.org>
//!   Copyright (c) 2015-2019 Andriy Voskoboinyk <avos@FreeBSD.org>
//!   Copyright (c) 2018 Farhan Khan <khanzf@gmail.com>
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
//! Realtek's firmware (rtl8188efw.bin and rtl8188eufw.bin, redistributable) is built in.
//!
//! How the chip works:
//! * the baseband is plain 32-bit registers from 0x800 and the radio is reached through the
//!   baseband's serial interface (LSSI);
//! * PCIe: registers live in BAR 2, and the host talks to the card through DMA rings: one ring of
//!   64-byte TX descriptors per hardware queue (each pointing at its frame) and one RX ring of
//!   32-byte status descriptors pointing at buffers; the OWN bit says who holds an entry;
//! * USB: every register access is a vendor control request (0x05, the address in wValue).
//!   Frames go out as one bulk transfer each: a 32-byte descriptor (with a checksum) followed by
//!   the frame. Received frames arrive on the bulk IN endpoint, each behind a 24-byte status;
//! * the 8051 firmware is written through a 4 KiB window at 0x1000, one page at a time. It only
//!   adds rate adaptation and power saving, so the chip still works if the download fails.
//!
//! GH.OS.T sends every frame on the management queue at a fixed rate (1 Mb/s for management,
//! broadcast and handshake frames, 24 Mb/s for data, stepping down on retries), and the Wi-Fi
//! layer does scanning, joining and encryption in software. Everything is polled; interrupts stay
//! masked. Each step logs to the boot log, so a test on real hardware shows how far bring-up got.

use super::pci::Device;
use super::xhci::UsbLink;
use super::{Driver, Kind, Manifest};
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

static MANIFEST: Manifest = Manifest {
    id: "rtl8188ee",
    name: "Realtek Wi-Fi 4 (RTL8188EE)",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Realtek RTL8188EE 802.11n Wi-Fi, 2.4 GHz (common in HP and Lenovo laptops). Includes Realtek's firmware.",
    essential: false,
};

/// Firmware built into the driver (fetched by tools/firmware, Realtek redistribution licence).
static FW_8188E: &[u8] = include_bytes!("../../firmware/rtl8188efw.bin");
static FW_8188EU: &[u8] = include_bytes!("../../firmware/rtl8188eufw.bin");

/// PCI device IDs (vendor 10EC) handled here.
const IDS: &[u16] = &[0x8179];

/// USB dongles with the RTL8188EU inside (FreeBSD's and Linux's lists).
const USB_IDS: &[(u16, u16, &str)] = &[
    (0x0BDA, 0x8179, "Realtek RTL8188EU"),
    (0x0BDA, 0x0179, "Realtek RTL8188ETV"),
    (0x07B8, 0x8179, "AboCom RTL8188EU"),
    (0x0B05, 0x18F0, "ASUS USB-N10 Nano B1"),
    (0x2001, 0x330F, "D-Link DWA-125 D1"),
    (0x2001, 0x3310, "D-Link DWA-123 D1"),
    (0x2001, 0x3311, "D-Link GO-USB-N150 B1"),
    (0x2001, 0x331B, "D-Link DWA-121 B1"),
    (0x7392, 0xB811, "Edimax EW-7811Un V2"),
    (0x056E, 0x4008, "Elecom WDC-150SU2M"),
    (0x2357, 0x010C, "TP-Link TL-WN722N v2/v3"),
    (0x2357, 0x0111, "TP-Link TL-WN727N v5"),
    (0x2C4E, 0x0102, "Mercusys MW150US"),
    (0x0DF6, 0x0076, "Sitecom N150 v2"),
];

/// The product name if this USB device is an RTL8188EU dongle.
pub fn usb_name(vid: u16, pid: u16) -> Option<&'static str> {
    USB_IDS.iter().find(|d| d.0 == vid && d.1 == pid).map(|d| d.2)
}

/// Driver id the Wi-Fi layer knows a USB dongle by.
pub const USB_ID: &str = "rtl8188eu";

// ---------------------------------------------------------------- MAC registers
const SYS_FUNC_EN: u32 = 0x002;
const APS_FSMCO: u32 = 0x004;
const SYS_CLKR: u32 = 0x008;
const RSV_CTRL: u32 = 0x01C;
const RF_CTRL: u32 = 0x01F;
const LPLDO_CTRL: u32 = 0x023;
const AFE_XTAL_CTRL: u32 = 0x024;
const EFUSE_CTRL: u32 = 0x030;
const GPIO_MUXCFG: u32 = 0x040;
const GPIO_IO_SEL: u32 = 0x042;
const GPIO_IN: u32 = 0x044;
const GPIO_OUT: u32 = 0x045;
const GPIO_IOSEL: u32 = 0x046;
const GPIO_MOD: u32 = 0x047;
const BB_PAD_CTRL: u32 = 0x064;
const AFE_XTAL_CTRL_EXT: u32 = 0x078;
const XCK_OUT_CTRL: u32 = 0x07C;
const MCUFWDL: u32 = 0x080;
const HIMR: u32 = 0x0B0;
const HISR: u32 = 0x0B4;
const HIMRE: u32 = 0x0B8;
const HISRE: u32 = 0x0BC;
const EFUSE_ACCESS: u32 = 0x0CF;
const CR: u32 = 0x100;
const MSR: u32 = 0x102;
const PBP: u32 = 0x104;
const TRXDMA_CTRL: u32 = 0x10C;
const TRXFF_BNDY: u32 = 0x114;
const K32_CTRL: u32 = 0x194;
const MCUTST_1: u32 = 0x1C0;
const LLT_INIT: u32 = 0x1E0;
const RQPN: u32 = 0x200;
const TDECTRL: u32 = 0x208;
const RQPN_NPQ: u32 = 0x214;
const FWHW_TXQ_CTRL: u32 = 0x420;
const HWSEQ_CTRL: u32 = 0x423;
const TXPKTBUF_BCNQ_BDNY: u32 = 0x424;
const TXPKTBUF_MGQ_BDNY: u32 = 0x425;
const SPEC_SIFS: u32 = 0x428;
const RL: u32 = 0x42A;
const DARFRC: u32 = 0x430;
const RARFRC: u32 = 0x438;
const AGGLEN_LMT: u32 = 0x458;
const TXPKTBUF_WMAC_LBK_BF_HD: u32 = 0x45D;
const MACID_NO_LINK: u32 = 0x484;
const BAR_MODE_CTRL: u32 = 0x4CC;
const TX_RPT_CTRL: u32 = 0x4EC;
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
const BWOPMODE: u32 = 0x603;
const TCR: u32 = 0x604;
const RCR: u32 = 0x608;
const RX_DRVINFO_SZ: u32 = 0x60F;
const MACID0: u32 = 0x610;
const BSSID0: u32 = 0x618;
const MAR: u32 = 0x620;
const MAC_SPEC_SIFS: u32 = 0x63A;
const ACKTO: u32 = 0x640;
const NAV_UPPER: u32 = 0x652;
const CAMCMD: u32 = 0x670;
const SECCFG: u32 = 0x680;
const RXFLTMAP0: u32 = 0x6A0;
const RXFLTMAP1: u32 = 0x6A2;
const RXFLTMAP2: u32 = 0x6A4;
const BCN_PSR_RPT: u32 = 0x6A8;
const TXDMA_OFFSET_CHK: u32 = 0x20C;

// USB
const USB_SUSPEND: u32 = 0xFE10;
const USB_HRPWM: u32 = 0xFE58;
/// Vendor control request that reads and writes registers.
const REQ_REGS: u8 = 0x05;
/// Largest register block one control request writes (firmware download).
const USB_FW_BLOCK: usize = 196;
const USB_TXD: usize = 32;
const USB_RXD: usize = 24;
const USB_PUBQ_PAGES: u32 = 142;
const USB_TX_PAGE_COUNT: u32 = 169;

// PCIe DMA
const PCIE_CTRL_REG: u32 = 0x300;
const INT_MIG: u32 = 0x304;
const BCNQ_DESA: u32 = 0x308;
const HQ_DESA: u32 = 0x310;
const MGQ_DESA: u32 = 0x318;
const VOQ_DESA: u32 = 0x320;
const VIQ_DESA: u32 = 0x328;
const BEQ_DESA: u32 = 0x330;
const BKQ_DESA: u32 = 0x338;
const RX_DESA: u32 = 0x340;

// ---------------------------------------------------------------- baseband registers
const FPGA0_RFMOD: u32 = 0x800;
const HSSI_PARAM1: u32 = 0x820;
const HSSI_PARAM2: u32 = 0x824;
const LSSI_PARAM: u32 = 0x840;
const FPGA0_RFIFACEOE0: u32 = 0x860;
const FPGA0_RFIFACEOE1: u32 = 0x864;
const TXAGC_B_CCK11_A_CCK2_11: u32 = 0x86C;
const FPGA0_RFIFACESW0: u32 = 0x870;
const FPGA0_RFIFACESW1: u32 = 0x874;
const LSSI_READBACK: u32 = 0x8A0;
const HSPI_READBACK: u32 = 0x8B8;
const FPGA1_RFMOD: u32 = 0x900;
const CCK0_AFESETTING: u32 = 0xA04;
const CONFIG_ANT0: u32 = 0xB68;
const CONFIG_ANT1: u32 = 0xB6C;
const OFDM0_TRXPATHENA: u32 = 0xC04;
const OFDM0_TRMUXPAR: u32 = 0xC08;
const OFDM0_RXIQIMBALANCE: u32 = 0xC14;
const OFDM0_ECCATHRESHOLD: u32 = 0xC4C;
const OFDM0_AGCCORE1: u32 = 0xC50;
const OFDM0_AGCRSSITABLE: u32 = 0xC78;
const OFDM0_TXIQIMBALANCE: u32 = 0xC80;
const OFDM0_TXAFE: u32 = 0xC94;
const OFDM0_RXIQEXTANTA: u32 = 0xCA0;
const OFDM1_LSTF: u32 = 0xD00;
const TXAGC_RATE18_06: u32 = 0xE00;
const TXAGC_RATE54_24: u32 = 0xE04;
const TXAGC_A_CCK1_MCS32: u32 = 0xE08;
const TXAGC_MCS03_MCS00: u32 = 0xE10;
const TXAGC_MCS07_MCS04: u32 = 0xE14;
const FPGA0_IQK: u32 = 0xE28;
const TX_IQK_TONE: u32 = 0xE30;
const RX_IQK_TONE: u32 = 0xE34;
const TX_IQK_PI: u32 = 0xE38;
const RX_IQK_PI: u32 = 0xE3C;
const TX_IQK: u32 = 0xE40;
const RX_IQK: u32 = 0xE44;
const IQK_AGC_PTS: u32 = 0xE48;
const IQK_AGC_RSP: u32 = 0xE4C;
const TX_POWER_IQK_BEFORE: u32 = 0xE94;
const TX_POWER_IQK_AFTER: u32 = 0xE9C;
const RX_POWER_IQK_BEFORE: u32 = 0xEA4;
const RX_POWER_IQK_AFTER: u32 = 0xEAC;

// ---------------------------------------------------------------- radio registers
const RF_AC: u8 = 0x00;
const RF_CHNLBW: u8 = 0x18;
const RF_RCK_OS: u8 = 0x30;
const RF_TXPA_G0: u8 = 0x31;
const RF_TXPA_G1: u8 = 0x32;
const RF_WE_LUT: u8 = 0xEF;

// bits
const APS_FSMCO_PDN_EN: u32 = 0x10;
const APS_FSMCO_APFM_ONMAC: u32 = 0x100;
const APS_FSMCO_APFM_OFF: u32 = 0x200;
const APS_FSMCO_AFSM_HSUS: u32 = 0x800;
const APS_FSMCO_AFSM_PCIE: u32 = 0x1000;
const APS_FSMCO_APDM_HPDN: u32 = 0x8000;
const APS_FSMCO_SUS_HOST: u32 = 0x20000;
const SYS_FUNC_EN_BBRSTB: u16 = 0x0001;
const SYS_FUNC_EN_BB_GLB_RST: u16 = 0x0002;
const SYS_FUNC_EN_USBA: u16 = 0x0004;
const SYS_FUNC_EN_USBD: u16 = 0x0010;
const SYS_FUNC_EN_DIO_PCIE: u16 = 0x0020;
const SYS_FUNC_EN_PCIEA: u16 = 0x0040;
const SYS_FUNC_EN_PPLL: u16 = 0x0080;
const SYS_FUNC_EN_CPUEN: u16 = 0x0400;
const SYS_FUNC_EN_ELDR: u16 = 0x1000;
const SYS_FUNC_EN_DIO_RF: u16 = 0x2000;
const SYS_CLKR_ANA8M: u16 = 0x0002;
const SYS_CLKR_LOADER_EN: u16 = 0x0020;
const MCUFWDL_EN: u32 = 0x01;
const MCUFWDL_RDY: u32 = 0x02;
const MCUFWDL_CHKSUM_RPT: u32 = 0x04;
const MCUFWDL_WINTINI_RDY: u32 = 0x40;
const MCUFWDL_RAM_DL_SEL: u32 = 0x80;
const MCUFWDL_ROM_DLEN: u32 = 0x80000;
const CR_HCI_TXDMA_EN: u16 = 0x0001;
const CR_HCI_RXDMA_EN: u16 = 0x0002;
const CR_TXDMA_EN: u16 = 0x0004;
const CR_RXDMA_EN: u16 = 0x0008;
const CR_PROTOCOL_EN: u16 = 0x0010;
const CR_SCHEDULE_EN: u16 = 0x0020;
const CR_MACTXEN: u16 = 0x0040;
const CR_MACRXEN: u16 = 0x0080;
const CR_ENSEC: u16 = 0x0200;
const CR_CALTMR_EN: u16 = 0x0400;
const RCR_APM: u32 = 0x02;
const RCR_AM: u32 = 0x04;
const RCR_AB: u32 = 0x08;
const RCR_CBSSID_DATA: u32 = 0x40;
const RCR_HTC_LOC_CTRL: u32 = 0x4000;
const RCR_APP_PHYSTS: u32 = 0x1000_0000;
const RCR_APP_ICV: u32 = 0x2000_0000;
const RCR_APP_MIC: u32 = 0x4000_0000;
const RCR_APPFCS: u32 = 0x8000_0000;
const HSSI_PARAM1_PI: u32 = 0x100;
const HSSI_PARAM2_CCK_HIPWR: u32 = 0x200;
const HSSI_PARAM2_ADDR_LENGTH: u32 = 0x400;
const HSSI_PARAM2_DATA_LENGTH: u32 = 0x800;
const HSSI_PARAM2_READ_ADDR_M: u32 = 0x7F80_0000;
const HSSI_PARAM2_READ_EDGE: u32 = 0x8000_0000;
const RFMOD_40MHZ: u32 = 0x01;
const RFMOD_CCK_EN: u32 = 0x0100_0000;
const RFMOD_OFDM_EN: u32 = 0x0200_0000;
const RF_CHNLBW_LCSTART: u32 = 0x08000;
const TX_QUEUE_AC: u8 = 0x0F;
const TX_QUEUE_MGT: u8 = 0x10;
const TX_QUEUE_HIGH: u8 = 0x20;
const TX_QUEUE_ALL: u8 = 0xFF;
const BCN_CTRL_EN_BCN: u8 = 0x08;
const BCN_CTRL_DIS_TSF_UDT0: u8 = 0x10;
const GPIO_MUXCFG_ENBT: u32 = 0x20;
const GPIO_MUXCFG_ENSIC: u16 = 0x1000;
const MSR_NOLINK: u8 = 0;
const MSR_INFRA: u8 = 2;

// chip constants (r88ee_attach)
const PUBQ_PAGES: u32 = 115;
const HPQ_PAGES: u32 = 41;
const NPQ_PAGES: u32 = 1;
const LPQ_PAGES: u32 = 13;
const TX_PAGE_COUNT: u32 = PUBQ_PAGES + HPQ_PAGES + NPQ_PAGES + LPQ_PAGES;
const TXPKTBUF_COUNT: u32 = 177;
const RX_DMA_SIZE: u16 = 0x2400;
const QMAP: u16 = 0xE771;
const TCR_VALUE: u32 = 0x8200;
const EFUSE_MAX: usize = 256;
const EFUSE_MAP: usize = 512;
const FW_START: u32 = 0x1000;
const FW_PAGE: usize = 4096;
const MACID_BC: u32 = 1;

// DMA rings
const TXD: usize = 64;
const RXD: usize = 32;
/// The descriptor's first 32 bytes go into the chip's packet buffer ahead of the frame.
const TXD_OFFSET: u32 = 32;
const MGT_ENTRIES: usize = 64;
const IDLE_ENTRIES: usize = 2;
const TX_BUF: usize = 4096;
const RX_ENTRIES: usize = 128;
const RX_BUF: usize = 4096;
/// Queues GH.OS.T gives the chip (descriptor address register); all but MGT stay empty.
const RINGS: [u32; 7] = [BKQ_DESA, BEQ_DESA, VIQ_DESA, VOQ_DESA, BCNQ_DESA, MGQ_DESA, HQ_DESA];
const R_MGT: usize = 5;
/// Kick bit in PCIE_CTRL_REG for the management queue.
const POLL_MGT: u16 = 1 << 6;

const QSEL_MGNT: u32 = 0x12;
const RAID_11BG: u32 = 4;
const RIDX_CCK1: u32 = 0;
const RIDX_OFDM24: u32 = 8;

// ---------------------------------------------------------------- tables (FreeBSD r88e_priv.h)
static MAC_INIT: &[(u16, u8)] = &[
    (0x026, 0x41), (0x027, 0x35), (0x040, 0x00), (0x428, 0x0a), (0x429, 0x10), (0x430, 0x00), (0x431, 0x01), (0x432, 0x02),
    (0x433, 0x04), (0x434, 0x05), (0x435, 0x06), (0x436, 0x07), (0x437, 0x08), (0x438, 0x00), (0x439, 0x00), (0x43a, 0x01),
    (0x43b, 0x02), (0x43c, 0x04), (0x43d, 0x05), (0x43e, 0x06), (0x43f, 0x07), (0x440, 0x5d), (0x441, 0x01), (0x442, 0x00),
    (0x444, 0x15), (0x445, 0xf0), (0x446, 0x0f), (0x447, 0x00), (0x458, 0x41), (0x459, 0xa8), (0x45a, 0x72), (0x45b, 0xb9),
    (0x460, 0x66), (0x461, 0x66), (0x480, 0x08), (0x4c8, 0xff), (0x4c9, 0x08), (0x4cc, 0xff), (0x4cd, 0xff), (0x4ce, 0x01),
    (0x4d3, 0x01), (0x500, 0x26), (0x501, 0xa2), (0x502, 0x2f), (0x503, 0x00), (0x504, 0x28), (0x505, 0xa3), (0x506, 0x5e),
    (0x507, 0x00), (0x508, 0x2b), (0x509, 0xa4), (0x50a, 0x5e), (0x50b, 0x00), (0x50c, 0x4f), (0x50d, 0xa4), (0x50e, 0x00),
    (0x50f, 0x00), (0x512, 0x1c), (0x514, 0x0a), (0x516, 0x0a), (0x525, 0x4f), (0x550, 0x10), (0x551, 0x10), (0x559, 0x02),
    (0x55d, 0xff), (0x605, 0x30), (0x608, 0x0e), (0x609, 0x2a), (0x620, 0xff), (0x621, 0xff), (0x622, 0xff), (0x623, 0xff),
    (0x624, 0xff), (0x625, 0xff), (0x626, 0xff), (0x627, 0xff), (0x652, 0x20), (0x63c, 0x0a), (0x63d, 0x0a), (0x63e, 0x0e),
    (0x63f, 0x0e), (0x640, 0x40), (0x66e, 0x05), (0x700, 0x21), (0x701, 0x43), (0x702, 0x65), (0x703, 0x87), (0x708, 0x21),
    (0x709, 0x43), (0x70a, 0x65), (0x70b, 0x87),
];

static BB_REGS: &[u16] = &[
    0x800, 0x804, 0x808, 0x80c, 0x810, 0x814, 0x818, 0x81c, 0x820, 0x824, 0x828, 0x82c, 0x830, 0x834, 0x838, 0x83c,
    0x840, 0x844, 0x848, 0x84c, 0x850, 0x854, 0x858, 0x85c, 0x860, 0x864, 0x868, 0x86c, 0x870, 0x874, 0x878, 0x87c,
    0x880, 0x884, 0x888, 0x88c, 0x890, 0x894, 0x898, 0x89c, 0x900, 0x904, 0x908, 0x90c, 0x910, 0x914, 0xa00, 0xa04,
    0xa08, 0xa0c, 0xa10, 0xa14, 0xa18, 0xa1c, 0xa20, 0xa24, 0xa28, 0xa2c, 0xa70, 0xa74, 0xa78, 0xa7c, 0xa80, 0xb2c,
    0xc00, 0xc04, 0xc08, 0xc0c, 0xc10, 0xc14, 0xc18, 0xc1c, 0xc20, 0xc24, 0xc28, 0xc2c, 0xc30, 0xc34, 0xc38, 0xc3c,
    0xc40, 0xc44, 0xc48, 0xc4c, 0xc50, 0xc54, 0xc58, 0xc5c, 0xc60, 0xc64, 0xc68, 0xc6c, 0xc70, 0xc74, 0xc78, 0xc7c,
    0xc80, 0xc84, 0xc88, 0xc8c, 0xc90, 0xc94, 0xc98, 0xc9c, 0xca0, 0xca4, 0xca8, 0xcac, 0xcb0, 0xcb4, 0xcb8, 0xcbc,
    0xcc0, 0xcc4, 0xcc8, 0xccc, 0xcd0, 0xcd4, 0xcd8, 0xcdc, 0xce0, 0xce4, 0xce8, 0xcec, 0xd00, 0xd04, 0xd08, 0xd0c,
    0xd10, 0xd14, 0xd18, 0xd2c, 0xd30, 0xd34, 0xd38, 0xd3c, 0xd40, 0xd44, 0xd48, 0xd4c, 0xd50, 0xd54, 0xd58, 0xd5c,
    0xd60, 0xd64, 0xd68, 0xd6c, 0xd70, 0xd74, 0xd78, 0xe00, 0xe04, 0xe08, 0xe10, 0xe14, 0xe18, 0xe1c, 0xe28, 0xe30,
    0xe34, 0xe38, 0xe3c, 0xe40, 0xe44, 0xe48, 0xe4c, 0xe50, 0xe54, 0xe58, 0xe5c, 0xe60, 0xe68, 0xe6c, 0xe70, 0xe74,
    0xe78, 0xe7c, 0xe80, 0xe84, 0xe88, 0xe8c, 0xed0, 0xed4, 0xed8, 0xedc, 0xee0, 0xee8, 0xeec, 0xf14, 0xf4c, 0xf00,
];

static BB_VALS: &[u32] = &[
    0x80040000, 0x00000003, 0x0000fc00, 0x0000000a, 0x10001331, 0x020c3d10, 0x02200385, 0x00000000, 0x01000100, 0x00390204,
    0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00010000, 0x00000000, 0x00000000, 0x00000000,
    0x00000000, 0x00000000, 0x569a11a9, 0x01000014, 0x66f60110, 0x061f0649, 0x00000000, 0x27272700, 0x07000760, 0x25004000,
    0x00000808, 0x00000000, 0xb0000c1c, 0x00000001, 0x00000000, 0xccc000c0, 0x00000800, 0xfffffffe, 0x40302010, 0x00706050,
    0x00000000, 0x00000023, 0x00000000, 0x81121111, 0x00000002, 0x00000201, 0x00d047c8, 0x80ff000c, 0x8c838300, 0x2e7f120f,
    0x9500bb78, 0x1114d028, 0x00881117, 0x89140f00, 0x1a1b0000, 0x090e1317, 0x00000204, 0x00d30000, 0x101fbf00, 0x00000007,
    0x00000900, 0x225b0606, 0x218075b1, 0x80000000, 0x48071d40, 0x03a05611, 0x000000e4, 0x6c6c6c6c, 0x08800000, 0x40000100,
    0x08800000, 0x40000100, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x69e9ac47, 0x469652af, 0x49795994, 0x0a97971c,
    0x1f7c403f, 0x000100b7, 0xec020107, 0x007f037f, 0x69553420, 0x43bc0094, 0x00013169, 0x00250492, 0x00000000, 0x7112848b,
    0x47c00bff, 0x00000036, 0x2c7f000d, 0x020610db, 0x0000001f, 0x00b91612, 0x390000e4, 0x20f60000, 0x40000100, 0x20200000,
    0x00091521, 0x00000000, 0x00121820, 0x00007f7f, 0x00000000, 0x000300a0, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
    0x00000000, 0x28000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x64b22427, 0x00766932,
    0x00222222, 0x00000000, 0x37644302, 0x2f97d40c, 0x00000740, 0x00020401, 0x0000907f, 0x20010201, 0xa0633333, 0x3333bc43,
    0x7a8f5b6f, 0xcc979975, 0x00000000, 0x80608000, 0x00000000, 0x00127353, 0x00000000, 0x00000000, 0x00000000, 0x00000000,
    0x6437140a, 0x00000000, 0x00000282, 0x30032064, 0x4653de68, 0x04518a3c, 0x00002101, 0x2a201c16, 0x1812362e, 0x322c2220,
    0x000e3c24, 0x2d2d2d2d, 0x2d2d2d2d, 0x0390272d, 0x2d2d2d2d, 0x2d2d2d2d, 0x2d2d2d2d, 0x2d2d2d2d, 0x00000000, 0x1000dc1f,
    0x10008c1f, 0x02140102, 0x681604c2, 0x01007c00, 0x01004800, 0xfb000000, 0x000028d1, 0x1000dc1f, 0x10008c1f, 0x02140102,
    0x28160d05, 0x00000008, 0x001b25a4, 0x00c00014, 0x00c00014, 0x01000014, 0x01000014, 0x01000014, 0x01000014, 0x00c00014,
    0x01000014, 0x00c00014, 0x00c00014, 0x00c00014, 0x00c00014, 0x00000014, 0x00000014, 0x21555448, 0x01c00014, 0x00000003,
    0x00000000, 0x00000300,
];

static AGC_VALS: &[u32] = &[
    0xfb000001, 0xfb010001, 0xfb020001, 0xfb030001, 0xfb040001, 0xfb050001, 0xfa060001, 0xf9070001, 0xf8080001, 0xf7090001,
    0xf60a0001, 0xf50b0001, 0xf40c0001, 0xf30d0001, 0xf20e0001, 0xf10f0001, 0xf0100001, 0xef110001, 0xee120001, 0xed130001,
    0xec140001, 0xeb150001, 0xea160001, 0xe9170001, 0xe8180001, 0xe7190001, 0xe61a0001, 0xe51b0001, 0xe41c0001, 0xe31d0001,
    0xe21e0001, 0xe11f0001, 0x8a200001, 0x89210001, 0x88220001, 0x87230001, 0x86240001, 0x85250001, 0x84260001, 0x83270001,
    0x82280001, 0x6b290001, 0x6a2a0001, 0x692b0001, 0x682c0001, 0x672d0001, 0x662e0001, 0x652f0001, 0x64300001, 0x63310001,
    0x62320001, 0x61330001, 0x46340001, 0x45350001, 0x44360001, 0x43370001, 0x42380001, 0x41390001, 0x403a0001, 0x403b0001,
    0x403c0001, 0x403d0001, 0x403e0001, 0x403f0001, 0xfb400001, 0xfb410001, 0xfb420001, 0xfb430001, 0xfb440001, 0xfb450001,
    0xfb460001, 0xfb470001, 0xfb480001, 0xfa490001, 0xf94a0001, 0xf84b0001, 0xf74c0001, 0xf64d0001, 0xf54e0001, 0xf44f0001,
    0xf3500001, 0xf2510001, 0xf1520001, 0xf0530001, 0xef540001, 0xee550001, 0xed560001, 0xec570001, 0xeb580001, 0xea590001,
    0xe95a0001, 0xe85b0001, 0xe75c0001, 0xe65d0001, 0xe55e0001, 0xe45f0001, 0xe3600001, 0xe2610001, 0xc3620001, 0xc2630001,
    0xc1640001, 0x8b650001, 0x8a660001, 0x89670001, 0x88680001, 0x87690001, 0x866a0001, 0x856b0001, 0x846c0001, 0x676d0001,
    0x666e0001, 0x656f0001, 0x64700001, 0x63710001, 0x62720001, 0x61730001, 0x60740001, 0x46750001, 0x45760001, 0x44770001,
    0x43780001, 0x42790001, 0x417a0001, 0x407b0001, 0x407c0001, 0x407d0001, 0x407e0001, 0x407f0001,
];

/// Radio table: (register, value). Registers above 0xF8 mean "wait `value` microseconds".
static RF_INIT: &[(u8, u32)] = &[
    (0x00, 0x30000), (0x08, 0x84000), (0x18, 0x00407), (0x19, 0x00012), (0x1e, 0x80009), (0x1f, 0x00880), (0x2f, 0x1a060),
    (0x3f, 0x00000), (0x42, 0x060c0), (0x57, 0xd0000), (0x58, 0xbe180), (0x67, 0x01552), (0x83, 0x00000), (0xb0, 0xff8fc),
    (0xb1, 0x54400), (0xb2, 0xccc19), (0xb4, 0x43003), (0xb6, 0x4953e), (0xb7, 0x1c718), (0xb8, 0x060ff), (0xb9, 0x80001),
    (0xba, 0x40000), (0xbb, 0x00400), (0xbf, 0xc0000), (0xc2, 0x02400), (0xc3, 0x00009), (0xc4, 0x40c91), (0xc5, 0x99999),
    (0xc6, 0x000a3), (0xc7, 0x88820), (0xc8, 0x76c06), (0xc9, 0x00000), (0xca, 0x80000), (0xdf, 0x00180), (0xef, 0x001a0),
    (0x51, 0x6b27d), (0x52, 0x7e49d), (0x53, 0x00073), (0x56, 0x51ff3), (0x35, 0x00086), (0x35, 0x00186), (0x35, 0x00286),
    (0x36, 0x01c25), (0x36, 0x09c25), (0x36, 0x11c25), (0x36, 0x19c25), (0xb6, 0x48538), (0x18, 0x00c07), (0x5a, 0x4bd00),
    (0x19, 0x739d0), (0x34, 0x0adf3), (0x34, 0x09df0), (0x34, 0x08ded), (0x34, 0x07dea), (0x34, 0x06de7), (0x34, 0x054ee),
    (0x34, 0x044eb), (0x34, 0x034e8), (0x34, 0x0246b), (0x34, 0x01468), (0x34, 0x0006d), (0x00, 0x30159), (0x84, 0x68200),
    (0x86, 0x000ce), (0x87, 0x48a00), (0x8e, 0x65540), (0x8f, 0x88000), (0xef, 0x020a0), (0x3b, 0xf02b0), (0x3b, 0xef7b0),
    (0x3b, 0xd4fb0), (0x3b, 0xcf060), (0x3b, 0xb0090), (0x3b, 0xa0080), (0x3b, 0x90080), (0x3b, 0x8f780), (0x3b, 0x722b0),
    (0x3b, 0x6f7b0), (0x3b, 0x54fb0), (0x3b, 0x4f060), (0x3b, 0x30090), (0x3b, 0x20080), (0x3b, 0x10080), (0x3b, 0x0f780),
    (0xef, 0x000a0), (0x00, 0x10159), (0x18, 0x0f407), (0xfe, 0x0c350), (0xfe, 0x0c350), (0x1f, 0x80003), (0xfe, 0x0c350),
    (0xfe, 0x0c350), (0x1e, 0x00001), (0x1f, 0x80000), (0x00, 0x33e60),
];

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

/// DMA memory, allocated once and kept across driver restarts.
#[derive(Clone, Copy)]
struct Mem {
    tx_desc: [usize; 7],
    tx_buf: usize,
    rx_desc: usize,
    rx_buf: usize,
}
static MEM: spin::Mutex<Option<Mem>> = spin::Mutex::new(None);

fn mem() -> Result<Mem, String> {
    let mut g = MEM.lock();
    if let Some(m) = *g {
        return Ok(m);
    }
    let mut m = Mem { tx_desc: [0; 7], tx_buf: 0, rx_desc: 0, rx_buf: 0 };
    for (q, d) in m.tx_desc.iter_mut().enumerate() {
        *d = dma(ring_len(q) * TXD, 256)?;
    }
    m.tx_buf = dma(MGT_ENTRIES * TX_BUF, 4096)?;
    m.rx_desc = dma(RX_ENTRIES * RXD, 256)?;
    m.rx_buf = dma(RX_ENTRIES * RX_BUF, 4096)?;
    *g = Some(m);
    Ok(m)
}

fn ring_len(q: usize) -> usize {
    if q == R_MGT { MGT_ENTRIES } else { IDLE_ENTRIES }
}

impl Mem {
    fn tx_desc(&self, q: usize, i: usize) -> usize {
        self.tx_desc[q] + i * TXD
    }

    fn rx_desc_reset(&self, i: usize) {
        let d = self.rx_desc + i * RXD;
        let eor = if i == RX_ENTRIES - 1 { 1 << 30 } else { 0 };
        unsafe {
            core::ptr::write_bytes(d as *mut u8, 0, RXD);
            ((d + 24) as *mut u32).write_volatile((self.rx_buf + i * RX_BUF) as u32);
            fence(Ordering::SeqCst);
            (d as *mut u32).write_volatile(RX_BUF as u32 | eor | (1 << 31));
        }
    }
}

/// Factory data from the efuse (struct r88e_rom).
#[derive(Clone, Default)]
struct Rom {
    mac: [u8; 6],
    cck_pwr: [u8; 6],
    ht40_pwr: [u8; 5],
    ofdm_diff: i8,
    bw20_diff: i8,
    crystal_cap: u8,
}

fn sign4(v: u8) -> i8 {
    (if v & 0x08 != 0 { v | 0xF0 } else { v }) as i8
}

/// How the chip is reached.
enum Io {
    /// PCIe card: registers in a memory BAR, frames through DMA rings.
    Pci { regs: usize, mem: Mem },
    /// USB dongle: registers through control requests, frames through bulk transfers.
    Usb(UsbLink),
}

struct Card {
    io: Io,
    /// Log prefix: the driver id.
    tag: &'static str,
    tx_cur: usize,
    rx_cur: usize,
    rom: Rom,
    rf_chnlbw: u32,
    cck_hipwr: bool,
    channel: u8,
    fw_loaded: bool,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    tx_fail: u32,
    connected: bool,
    /// USB register accesses that failed (logged once).
    io_errors: core::cell::Cell<u32>,
}

impl Card {
    fn new(io: Io) -> Card {
        let tag = if matches!(io, Io::Usb(_)) { USB_ID } else { MANIFEST.id };
        Card {
            io,
            tag,
            tx_cur: 0,
            rx_cur: 0,
            rom: Rom::default(),
            rf_chnlbw: 0,
            cck_hipwr: false,
            channel: 0,
            fw_loaded: false,
            frames: VecDeque::new(),
            tx_fail: 0,
            connected: false,
            io_errors: core::cell::Cell::new(0),
        }
    }

    fn usb(&self) -> bool {
        matches!(self.io, Io::Usb(_))
    }

    // ------------------------------------------------------------ register access
    /// Read `len` (1, 2 or 4) bytes: MMIO, or a vendor request on USB (all ones if it fails).
    fn rd(&self, a: u32, len: u16) -> u32 {
        match &self.io {
            Io::Pci { regs, .. } => unsafe {
                let p = regs + a as usize;
                match len {
                    1 => (p as *const u8).read_volatile() as u32,
                    2 => (p as *const u16).read_volatile() as u32,
                    _ => (p as *const u32).read_volatile(),
                }
            },
            Io::Usb(u) => match u.vendor_read(REQ_REGS, a as u16, 0, len) {
                Ok(b) => b.iter().take(len as usize).rev().fold(0, |v, &x| v << 8 | x as u32),
                Err(e) => {
                    self.io_error(&e);
                    u32::MAX
                }
            },
        }
    }
    fn wr(&self, a: u32, v: u32, len: u16) {
        match &self.io {
            Io::Pci { regs, .. } => unsafe {
                let p = regs + a as usize;
                match len {
                    1 => (p as *mut u8).write_volatile(v as u8),
                    2 => (p as *mut u16).write_volatile(v as u16),
                    _ => (p as *mut u32).write_volatile(v),
                }
            },
            Io::Usb(u) => {
                if let Err(e) = u.vendor_write(REQ_REGS, a as u16, 0, &v.to_le_bytes()[..len as usize]) {
                    self.io_error(&e);
                }
            }
        }
    }
    fn io_error(&self, e: &str) {
        let n = self.io_errors.get();
        if n == 0 {
            crate::klog!("{}: register access failed: {e}", self.tag);
        }
        self.io_errors.set(n.saturating_add(1));
    }
    fn r8(&self, a: u32) -> u8 {
        self.rd(a, 1) as u8
    }
    fn r16(&self, a: u32) -> u16 {
        self.rd(a, 2) as u16
    }
    fn r32(&self, a: u32) -> u32 {
        self.rd(a, 4)
    }
    fn w8(&self, a: u32, v: u8) {
        self.wr(a, v as u32, 1)
    }
    fn w16(&self, a: u32, v: u16) {
        self.wr(a, v as u32, 2)
    }
    fn w32(&self, a: u32, v: u32) {
        self.wr(a, v, 4)
    }
    fn bits8(&self, a: u32, clr: u8, set: u8) {
        self.w8(a, (self.r8(a) & !clr) | set);
    }
    fn bits16(&self, a: u32, clr: u16, set: u16) {
        self.w16(a, (self.r16(a) & !clr) | set);
    }
    fn bits32(&self, a: u32, clr: u32, set: u32) {
        self.w32(a, (self.r32(a) & !clr) | set);
    }
    /// rtwn_setbits_1_shift: change one byte of a 32-bit register given 32-bit masks.
    fn bits8_shift(&self, a: u32, clr: u32, set: u32, shift: u32) {
        self.bits8(a + shift, (clr >> (shift * 8)) as u8, (set >> (shift * 8)) as u8);
    }
    fn wait32(&self, a: u32, mask: u32, want: u32, tries: u32, step_us: u64) -> bool {
        for _ in 0..tries {
            if self.r32(a) & mask == want {
                return true;
            }
            busy_wait_us(step_us);
        }
        false
    }

    // ------------------------------------------------------------ radio access
    fn rf_write(&self, addr: u8, val: u32) {
        self.w32(LSSI_PARAM, ((addr as u32) << 20 & 0x0FF0_0000) | (val & 0xF_FFFF));
    }
    fn rf_read(&self, addr: u8) -> u32 {
        let reg = self.r32(HSSI_PARAM2);
        self.w32(HSSI_PARAM2, reg & !HSSI_PARAM2_READ_EDGE);
        busy_wait_us(1000);
        self.w32(HSSI_PARAM2, (reg & !HSSI_PARAM2_READ_ADDR_M) | ((addr as u32) << 23) | HSSI_PARAM2_READ_EDGE);
        busy_wait_us(1000);
        self.w32(HSSI_PARAM2, reg | HSSI_PARAM2_READ_EDGE);
        busy_wait_us(1000);
        let v = if self.r32(HSSI_PARAM1) & HSSI_PARAM1_PI != 0 { self.r32(HSPI_READBACK) } else { self.r32(LSSI_READBACK) };
        v & 0xF_FFFF
    }

    // ------------------------------------------------------------ power (r88ee/r88eu_power_on / off)
    fn power_on(&self) -> Result<(), String> {
        if self.usb() { self.power_on_usb() } else { self.power_on_pci() }
    }

    fn power_off(&self) {
        if self.usb() { self.power_off_usb() } else { self.power_off_pci() }
    }

    fn power_on_usb(&self) -> Result<(), String> {
        if !self.wait32(APS_FSMCO, APS_FSMCO_SUS_HOST, APS_FSMCO_SUS_HOST, 5000, 10) {
            return Err("timeout waiting for chip power".into());
        }
        self.bits8(SYS_FUNC_EN, (SYS_FUNC_EN_BBRSTB | SYS_FUNC_EN_BB_GLB_RST) as u8, 0);
        self.bits8(AFE_XTAL_CTRL + 2, 0, 0x80);
        self.bits8_shift(APS_FSMCO, APS_FSMCO_APDM_HPDN, 0, 1);
        self.bits8_shift(APS_FSMCO, APS_FSMCO_AFSM_HSUS | APS_FSMCO_AFSM_PCIE, 0, 1);
        self.bits8_shift(APS_FSMCO, 0, APS_FSMCO_APFM_ONMAC, 1);
        let mut on = false;
        for _ in 0..5000 {
            if self.r16(APS_FSMCO) as u32 & APS_FSMCO_APFM_ONMAC == 0 {
                on = true;
                break;
            }
            busy_wait_us(10);
        }
        if !on {
            return Err("timeout waiting for the MAC to power on".into());
        }
        self.bits8(LPLDO_CTRL, 0x10, 0);
        self.w16(CR, 0);
        self.bits16(CR, 0, CR_HCI_TXDMA_EN | CR_TXDMA_EN | CR_HCI_RXDMA_EN | CR_RXDMA_EN | CR_PROTOCOL_EN | CR_SCHEDULE_EN | CR_CALTMR_EN);
        Ok(())
    }

    fn power_off_usb(&self) {
        self.bits8(TX_RPT_CTRL, 0x03, 0);
        self.w8(CR, 0);
        self.w8(TXPAUSE, TX_QUEUE_ALL);
        for _ in 0..10 {
            if self.r32(SCH_TXCMD) == 0 {
                break;
            }
            busy_wait_us(5000);
        }
        self.bits8(SYS_FUNC_EN, SYS_FUNC_EN_BBRSTB as u8, 0);
        busy_wait_us(1);
        self.w8(CR, (CR_HCI_TXDMA_EN | CR_HCI_RXDMA_EN | CR_TXDMA_EN | CR_RXDMA_EN | CR_PROTOCOL_EN | CR_SCHEDULE_EN) as u8);
        self.bits8_shift(CR, CR_ENSEC as u32, 0, 1);
        self.bits8(DUAL_TSF_RST, 0, 0x20);
        if self.r8(MCUFWDL) as u32 & MCUFWDL_RDY != 0 {
            self.bits16(SYS_FUNC_EN, SYS_FUNC_EN_CPUEN, 0);
        }
        self.w8(MCUFWDL, 0);
        self.bits8(K32_CTRL, 0x01, 0);
        self.w8(RF_CTRL, 0);
        self.bits8(LPLDO_CTRL, 0, 0x10);
        self.bits8_shift(APS_FSMCO, 0, APS_FSMCO_APFM_OFF, 1);
        for _ in 0..10 {
            if self.r16(APS_FSMCO) as u32 & APS_FSMCO_APFM_OFF == 0 {
                break;
            }
            busy_wait_us(5000);
        }
        self.bits8(AFE_XTAL_CTRL + 2, 0, 0x80);
        self.bits8_shift(APS_FSMCO, APS_FSMCO_AFSM_PCIE, APS_FSMCO_AFSM_HSUS, 1);
        self.w8(APS_FSMCO + 3, 0);
        self.bits8(GPIO_MUXCFG + 1, 0x10, 0);
        self.bits8(USB_SUSPEND, 0, 0x10);
        let r = self.r8(RSV_CTRL + 1);
        self.w8(RSV_CTRL + 1, r & !0x08);
        self.w8(RSV_CTRL + 1, r | 0x08);
        self.w8(GPIO_OUT, self.r8(GPIO_IN));
        self.w8(GPIO_IOSEL, 0xFF);
        self.w8(GPIO_IO_SEL, self.r8(GPIO_IO_SEL) << 4);
        self.bits8(GPIO_MOD, 0, 0x0F);
        self.w32(BB_PAD_CTRL, 0x0008_0808);
    }

    fn power_on_pci(&self) -> Result<(), String> {
        self.bits8(XCK_OUT_CTRL, 1, 0);
        self.bits16(APS_FSMCO, APS_FSMCO_APDM_HPDN as u16, 0);
        self.w8(RSV_CTRL, 0);
        if !self.wait32(APS_FSMCO, APS_FSMCO_SUS_HOST, APS_FSMCO_SUS_HOST, 5000, 10) {
            return Err("timeout waiting for chip power".into());
        }
        self.bits8(SYS_FUNC_EN, (SYS_FUNC_EN_BBRSTB | SYS_FUNC_EN_BB_GLB_RST) as u8, 0);
        self.bits8(AFE_XTAL_CTRL + 2, 0, 0x80);
        self.bits8_shift(APS_FSMCO, APS_FSMCO_APDM_HPDN, 0, 1);
        self.bits8_shift(APS_FSMCO, APS_FSMCO_AFSM_HSUS | APS_FSMCO_AFSM_PCIE, 0, 1);
        self.bits8_shift(APS_FSMCO, 0, APS_FSMCO_APFM_ONMAC, 1);
        let mut on = false;
        for _ in 0..5000 {
            if self.r16(APS_FSMCO) as u32 & APS_FSMCO_APFM_ONMAC == 0 {
                on = true;
                break;
            }
            busy_wait_us(10);
        }
        if !on {
            return Err("timeout waiting for the MAC to power on".into());
        }
        self.bits8(PCIE_CTRL_REG + 2, 0, 0x04);
        self.bits8(LPLDO_CTRL, 0x10, 0);
        self.bits8(APS_FSMCO, 0, APS_FSMCO_PDN_EN as u8);
        self.bits8(PCIE_CTRL_REG + 2, 0, 0x04);
        self.bits8(AFE_XTAL_CTRL_EXT + 1, 0, 0x02);
        self.bits8(SYS_CLKR, 0, 0x08);
        self.bits16(GPIO_MUXCFG, GPIO_MUXCFG_ENSIC, 0);
        self.w16(CR, 0);
        self.bits16(CR, 0, CR_HCI_TXDMA_EN | CR_TXDMA_EN | CR_HCI_RXDMA_EN | CR_RXDMA_EN | CR_PROTOCOL_EN | CR_SCHEDULE_EN | CR_CALTMR_EN);
        self.w32(INT_MIG, 0);
        self.w32(MCUTST_1, 0);
        Ok(())
    }

    fn power_off_pci(&self) {
        self.bits8(TX_RPT_CTRL, 0x03, 0);
        self.w8(PCIE_CTRL_REG + 1, 0xFF);
        self.w8(TXPAUSE, TX_QUEUE_ALL);
        for _ in 0..10 {
            if self.r32(SCH_TXCMD) == 0 {
                break;
            }
            busy_wait_us(5000);
        }
        self.bits8(SYS_FUNC_EN, SYS_FUNC_EN_BBRSTB as u8, 0);
        busy_wait_us(1);
        self.w8(CR, (CR_HCI_TXDMA_EN | CR_HCI_RXDMA_EN | CR_TXDMA_EN | CR_RXDMA_EN | CR_PROTOCOL_EN | CR_SCHEDULE_EN) as u8);
        self.bits8_shift(CR, CR_ENSEC as u32, 0, 1);
        self.bits8(DUAL_TSF_RST, 0, 0x20);
        if self.r8(MCUFWDL) as u32 & MCUFWDL_RDY != 0 {
            self.bits16(SYS_FUNC_EN, SYS_FUNC_EN_CPUEN, 0);
        }
        self.w8(MCUFWDL, 0);
        self.bits8(K32_CTRL, 0x01, 0);
        self.w8(RF_CTRL, 0);
        self.bits8(LPLDO_CTRL, 0, 0x10);
        self.bits8_shift(APS_FSMCO, 0, APS_FSMCO_APFM_OFF, 1);
        for _ in 0..10 {
            if self.r16(APS_FSMCO) as u32 & APS_FSMCO_APFM_OFF == 0 {
                break;
            }
            busy_wait_us(5000);
        }
        self.bits8(AFE_XTAL_CTRL + 2, 0, 0x80);
        let r = self.r8(RSV_CTRL + 1);
        self.w8(RSV_CTRL + 1, r & !0x08);
        self.w8(RSV_CTRL + 1, r | 0x08);
        self.w8(GPIO_OUT, self.r8(GPIO_IN));
        self.w8(GPIO_IOSEL, 0xFF);
        self.w8(GPIO_IO_SEL, self.r8(GPIO_IO_SEL) << 4);
        self.bits8(GPIO_MOD, 0, 0x0F);
        self.w32(BB_PAD_CTRL, 0x0008_0808);
    }

    // ------------------------------------------------------------ efuse (rtwn_efuse_read)
    fn efuse_next(&self, addr: &mut usize) -> Result<u8, String> {
        if *addr >= EFUSE_MAX {
            return Err("efuse ended".into());
        }
        let reg = self.r32(EFUSE_CTRL);
        let reg = (reg & !0x3_FF00 & !0x8000_0000) | ((*addr as u32) << 8 & 0x3_FF00);
        self.w32(EFUSE_CTRL, reg);
        for _ in 0..100 {
            let v = self.r32(EFUSE_CTRL);
            if v & 0x8000_0000 != 0 {
                *addr += 1;
                return Ok(v as u8);
            }
            busy_wait_us(10);
        }
        Err(format!("efuse read timeout at {:#x}", *addr))
    }

    fn read_rom(&mut self) -> Result<(), String> {
        self.w8(EFUSE_ACCESS, 0x69);
        let f = self.r16(SYS_FUNC_EN);
        if f & SYS_FUNC_EN_ELDR == 0 {
            self.w16(SYS_FUNC_EN, f | SYS_FUNC_EN_ELDR);
        }
        let c = self.r16(SYS_CLKR);
        if c & (SYS_CLKR_LOADER_EN | SYS_CLKR_ANA8M) != SYS_CLKR_LOADER_EN | SYS_CLKR_ANA8M {
            self.w16(SYS_CLKR, c | SYS_CLKR_LOADER_EN | SYS_CLKR_ANA8M);
        }
        let mut rom = [0xFFu8; EFUSE_MAP];
        let mut addr = 0usize;
        let result = (|| -> Result<(), String> {
            let mut reg = self.efuse_next(&mut addr)?;
            while reg != 0xFF {
                let off;
                if reg & 0x1F == 0x0F {
                    // extended header
                    let lo = reg >> 5;
                    reg = self.efuse_next(&mut addr)?;
                    if reg & 0x0F == 0x0F {
                        continue; // not a valid extension: read this byte as the next header
                    }
                    off = (((reg & 0xF0) >> 1) | lo) as usize;
                } else {
                    off = (reg >> 4) as usize;
                }
                let msk = reg & 0x0F;
                for i in 0..4 {
                    if msk & (1 << i) != 0 {
                        continue;
                    }
                    let a = off * 8 + i * 2;
                    if a + 1 >= EFUSE_MAP {
                        return Err("efuse map overflow".into());
                    }
                    rom[a] = self.efuse_next(&mut addr)?;
                    rom[a + 1] = self.efuse_next(&mut addr)?;
                }
                reg = self.efuse_next(&mut addr)?;
            }
            Ok(())
        })();
        self.w8(EFUSE_ACCESS, 0);
        if let Err(e) = result {
            crate::klog!("{}: efuse: {e} (using what was read)", self.tag);
        }
        // struct r88e_rom: TX power at 0x10, crystal at 0xB9, MAC address at 0xD0 (PCIe) or
        // after the USB IDs at 0xD7
        self.rom.cck_pwr.copy_from_slice(&rom[0x10..0x16]);
        self.rom.ht40_pwr.copy_from_slice(&rom[0x16..0x1B]);
        self.rom.bw20_diff = sign4(rom[0x1B] >> 4);
        self.rom.ofdm_diff = sign4(rom[0x1B] & 0x0F);
        self.rom.crystal_cap = if rom[0xB9] != 0xFF { rom[0xB9] } else { 0x20 };
        let mac = if self.usb() { 0xD7 } else { 0xD0 };
        self.rom.mac.copy_from_slice(&rom[mac..mac + 6]);
        if self.rom.mac == [0xFF; 6] || self.rom.mac == [0; 6] {
            let r = crate::net::rng::u64().to_le_bytes();
            self.rom.mac = [0x02, r[0], r[1], r[2], r[3], r[4]];
            crate::klog!("{}: no MAC address in efuse; using a random one", self.tag);
        }
        Ok(())
    }

    // ------------------------------------------------------------ firmware (rtwn_load_firmware)
    fn fw_reset(&self, restart: bool) {
        let r = self.r16(SYS_FUNC_EN);
        self.w16(SYS_FUNC_EN, r & !SYS_FUNC_EN_CPUEN);
        if restart {
            self.w16(SYS_FUNC_EN, r | SYS_FUNC_EN_CPUEN);
        }
    }

    fn fw_page(&self, page: usize, data: &[u8]) {
        let r = self.r32(MCUFWDL);
        self.w32(MCUFWDL, (r & !0x7_0000) | ((page as u32) << 16 & 0x7_0000));
        let mut off = 0;
        if let Io::Usb(u) = &self.io {
            // rtwn_fw_loadpage: 196-byte blocks, then 4 bytes, then single bytes
            while off < data.len() {
                let left = data.len() - off;
                let n = if left > USB_FW_BLOCK { USB_FW_BLOCK } else if left > 4 { 4 } else { 1 };
                if let Err(e) = u.vendor_write(REQ_REGS, (FW_START as usize + off) as u16, 0, &data[off..off + n]) {
                    self.io_error(&e);
                }
                off += n;
            }
            return;
        }
        while off + 4 <= data.len() {
            self.w32(FW_START + off as u32, u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]));
            off += 4;
        }
        while off < data.len() {
            self.w8(FW_START + off as u32, data[off]);
            off += 1;
        }
    }

    fn download_firmware(&mut self, fw: &[u8]) -> Result<(), String> {
        if fw.len() < 32 {
            return Err("firmware file too short".into());
        }
        let sig = u16::from_le_bytes([fw[0], fw[1]]);
        let body = if sig >> 4 == 0x88E {
            crate::klog!("{}: firmware v{} ({} bytes)", self.tag, u16::from_le_bytes([fw[4], fw[5]]), fw.len());
            &fw[32..]
        } else {
            fw
        };
        if self.r8(MCUFWDL) as u32 & MCUFWDL_RAM_DL_SEL != 0 {
            self.w8(MCUFWDL, 0);
            self.fw_reset(true);
        }
        // enable download, hold the 8051 in reset
        self.bits8(MCUFWDL, 0, MCUFWDL_EN as u8);
        self.bits8_shift(MCUFWDL, MCUFWDL_ROM_DLEN, 0, 2);
        let mut ok = false;
        for _ in 0..3 {
            self.bits8(MCUFWDL, 0, MCUFWDL_CHKSUM_RPT as u8);
            for (page, chunk) in body.chunks(FW_PAGE).enumerate() {
                self.fw_page(page, chunk);
            }
            if self.wait32(MCUFWDL, MCUFWDL_CHKSUM_RPT, MCUFWDL_CHKSUM_RPT, 25, 10_000) {
                ok = true;
                break;
            }
        }
        self.bits8(MCUFWDL, MCUFWDL_EN as u8, 0);
        self.w8(MCUFWDL + 1, 0);
        if !ok {
            return Err("firmware checksum report never arrived".into());
        }
        self.bits32(MCUFWDL, MCUFWDL_WINTINI_RDY, MCUFWDL_RDY);
        self.fw_reset(true);
        if !self.wait32(MCUFWDL, MCUFWDL_WINTINI_RDY, MCUFWDL_WINTINI_RDY, 20, 10_000) {
            return Err("firmware didn't report ready".into());
        }
        Ok(())
    }

    // ------------------------------------------------------------ DMA rings (PCIe)
    fn pci_mem(&self) -> Option<Mem> {
        match &self.io {
            Io::Pci { mem, .. } => Some(*mem),
            Io::Usb(_) => None,
        }
    }

    fn rings_setup(&mut self) {
        let Some(mem) = self.pci_mem() else { return };
        for q in 0..RINGS.len() {
            let n = ring_len(q);
            unsafe { core::ptr::write_bytes(mem.tx_desc[q] as *mut u8, 0, n * TXD) };
            for i in 0..n {
                let next = mem.tx_desc(q, (i + 1) % n) as u32;
                unsafe { ((mem.tx_desc(q, i) + 40) as *mut u32).write_volatile(next) };
            }
        }
        self.tx_cur = 0;
        for i in 0..RX_ENTRIES {
            mem.rx_desc_reset(i);
        }
        self.rx_cur = 0;
        fence(Ordering::SeqCst);
    }

    /// TX pages (all, public, high, normal, low) and the queue-to-DMA map. A USB dongle splits
    /// its pages between the priority queues its bulk OUT endpoints feed (rtwn_usb_setup_queues).
    fn queue_plan(&self) -> (u32, u32, u32, u32, u32, u16) {
        match &self.io {
            Io::Pci { .. } => (TX_PAGE_COUNT, PUBQ_PAGES, HPQ_PAGES, NPQ_PAGES, LPQ_PAGES, QMAP),
            Io::Usb(u) => {
                let ntx = u.out_endpoints().clamp(1, 4);
                let (nq, lq) = (ntx >= 2, ntx >= 3);
                let queues = 1 + nq as u32 + lq as u32;
                let rest = USB_TX_PAGE_COUNT - USB_PUBQ_PAGES;
                let per = rest / queues;
                let qmap = match ntx {
                    1 => 0xFFF0,
                    2 => 0xFAF0,
                    _ => 0xF5B0,
                };
                (USB_TX_PAGE_COUNT, USB_PUBQ_PAGES, per + rest % queues, if nq { per } else { 0 }, if lq { per } else { 0 }, qmap)
            }
        }
    }

    /// rtwn_dma_init: packet buffer split, queue mapping and (PCIe) ring addresses.
    fn dma_init(&mut self) -> Result<(), String> {
        let (pages, pubq, hpq, npq, lpq, qmap) = self.queue_plan();
        // LLT: pages [0, page_count] reserved, the rest form the RX/beacon ring
        let llt = |addr: u32, data: u32| -> bool {
            self.w32(LLT_INIT, (1 << 30) | (addr << 8 & 0xFF00) | (data & 0xFF));
            self.wait32(LLT_INIT, 0xC000_0000, 0, 20, 10)
        };
        let mut ok = true;
        for i in 0..pages {
            ok &= llt(i, i + 1);
        }
        ok &= llt(pages, 0xFF);
        for i in pages + 1..TXPKTBUF_COUNT - 1 {
            ok &= llt(i, i + 1);
        }
        ok &= llt(TXPKTBUF_COUNT - 1, pages + 1);
        if !ok {
            return Err("LLT init timed out".into());
        }
        self.w8(RQPN_NPQ, npq as u8);
        self.w32(RQPN, (pubq << 16) | hpq | (lpq << 8) | 0x8000_0000);
        let bndy = (pages + 1) as u8;
        for r in [TXPKTBUF_BCNQ_BDNY, TXPKTBUF_MGQ_BDNY, TXPKTBUF_WMAC_LBK_BF_HD, TRXFF_BNDY, TDECTRL + 1] {
            self.w8(r, bndy);
        }
        self.w16(TRXDMA_CTRL, qmap);
        if let Some(mem) = self.pci_mem() {
            self.rings_setup();
            self.w32(TCR, TCR_VALUE);
            for (q, &reg) in RINGS.iter().enumerate() {
                self.w32(reg, mem.tx_desc[q] as u32);
            }
            self.w32(RX_DESA, mem.rx_desc as u32);
        }
        self.w16(TRXFF_BNDY + 2, RX_DMA_SIZE - 1);
        self.w8(PBP, 0x11); // 128-byte pages for RX and TX
        Ok(())
    }

    // ------------------------------------------------------------ baseband and radio
    fn bb_init(&mut self) {
        self.bits16(SYS_FUNC_EN, 0, SYS_FUNC_EN_BBRSTB | SYS_FUNC_EN_BB_GLB_RST | SYS_FUNC_EN_DIO_RF);
        self.w8(RF_CTRL, 0x07);
        let host = if self.usb() { SYS_FUNC_EN_USBA | SYS_FUNC_EN_USBD } else { SYS_FUNC_EN_PPLL | SYS_FUNC_EN_PCIEA | SYS_FUNC_EN_DIO_PCIE };
        self.w8(SYS_FUNC_EN, (host | SYS_FUNC_EN_BB_GLB_RST | SYS_FUNC_EN_BBRSTB) as u8);
        for (&r, &v) in BB_REGS.iter().zip(BB_VALS.iter()) {
            self.w32(r as u32, v);
            busy_wait_us(1);
        }
        for &v in AGC_VALS {
            self.w32(OFDM0_AGCRSSITABLE, v);
            busy_wait_us(1);
        }
        self.cck_hipwr = self.r32(HSSI_PARAM2) & HSSI_PARAM2_CCK_HIPWR != 0;
        self.w32(OFDM0_AGCCORE1, 0x6955_3422);
        busy_wait_us(1);
        self.w32(OFDM0_AGCCORE1, 0x6955_3420);
        busy_wait_us(1);
        let cap = (self.rom.crystal_cap & 0x3F) as u32;
        let r = self.r32(AFE_XTAL_CTRL);
        self.w32(AFE_XTAL_CTRL, (r & !0x007F_F800) | (((cap | cap << 6) << 11) & 0x007F_F800));
    }

    fn rf_init(&mut self) {
        let typ = self.r32(FPGA0_RFIFACESW0) & 0x10;
        self.bits32(FPGA0_RFIFACEOE0, 0, 0x10_0000);
        busy_wait_us(1);
        self.bits32(FPGA0_RFIFACEOE0, 0, 0x10);
        busy_wait_us(1);
        self.bits32(HSSI_PARAM2, HSSI_PARAM2_ADDR_LENGTH, 0);
        busy_wait_us(1);
        self.bits32(HSSI_PARAM2, HSSI_PARAM2_DATA_LENGTH, 0);
        busy_wait_us(1);
        for &(r, v) in RF_INIT {
            if r > 0xF8 {
                busy_wait_us(v as u64);
            } else {
                self.rf_write(r, v);
                busy_wait_us(1);
            }
        }
        self.bits32(FPGA0_RFIFACESW0, 0x10, typ);
        self.rf_chnlbw = self.rf_read(RF_CHNLBW);
        self.bits32(FPGA0_RFMOD, 0, RFMOD_CCK_EN);
        self.bits32(FPGA0_RFMOD, 0, RFMOD_OFDM_EN);
    }

    fn set_gain(&self, gain: u32) {
        self.bits32(OFDM0_AGCCORE1, 0x7F, gain);
    }

    /// r88e_get_txpower + r92c_write_txpower for path A.
    fn set_tx_power(&self, ch: u8) {
        let group = match ch {
            0..=2 => 0,
            3..=5 => 1,
            6..=8 => 2,
            9..=11 => 3,
            12 | 13 => 4,
            _ => 5,
        };
        let clamp = |v: i32| v.clamp(0, 0x3F) as u32;
        let cck = self.rom.cck_pwr[group] as i32;
        let ht = if group < 5 { self.rom.ht40_pwr[group] as i32 } else { 0 };
        let ofdm = clamp(ht + self.rom.ofdm_diff as i32);
        let mcs = clamp(ht + self.rom.bw20_diff as i32);
        let cck1 = clamp(cck);
        let cck2 = clamp(cck - 9);
        let r = self.r32(TXAGC_A_CCK1_MCS32);
        self.w32(TXAGC_A_CCK1_MCS32, (r & !0xFF00) | cck1 << 8);
        let r = self.r32(TXAGC_B_CCK11_A_CCK2_11);
        self.w32(TXAGC_B_CCK11_A_CCK2_11, (r & 0xFF) | cck2 << 8 | cck1 << 16 | cck1 << 24);
        let four = |p: u32| p | p << 8 | p << 16 | p << 24;
        self.w32(TXAGC_RATE18_06, four(ofdm));
        self.w32(TXAGC_RATE54_24, four(ofdm));
        self.w32(TXAGC_MCS03_MCS00, four(mcs));
        self.w32(TXAGC_MCS07_MCS04, four(mcs));
    }

    /// r92c_set_chan with r88e_set_bw20 (20 MHz only).
    fn set_channel(&mut self, ch: u8) {
        if !(1..=14).contains(&ch) {
            return;
        }
        self.set_tx_power(ch);
        self.rf_write(RF_CHNLBW, (self.rf_chnlbw & !0x3FF) | ch as u32);
        self.bits8(BWOPMODE, 0, 0x04);
        self.bits32(FPGA0_RFMOD, RFMOD_40MHZ, 0);
        self.bits32(FPGA1_RFMOD, RFMOD_40MHZ, 0);
        self.rf_write(RF_CHNLBW, (self.rf_chnlbw & !0xFFF) | ch as u32 | 0xC00);
        self.channel = ch;
    }

    fn lc_calib(&self) {
        let txmode = self.r8(OFDM1_LSTF + 3);
        let mut rf_ac = 0;
        if txmode & 0x70 != 0 {
            self.w8(OFDM1_LSTF + 3, txmode & !0x70);
            rf_ac = self.rf_read(RF_AC);
            self.rf_write(RF_AC, (rf_ac & !0x7_0000) | (1 << 16));
        } else {
            self.w8(TXPAUSE, TX_QUEUE_ALL);
        }
        let v = self.rf_read(RF_CHNLBW);
        self.rf_write(RF_CHNLBW, v | RF_CHNLBW_LCSTART);
        busy_wait_us(100_000);
        if txmode & 0x70 != 0 {
            self.w8(OFDM1_LSTF + 3, txmode);
            self.rf_write(RF_AC, rf_ac);
        } else {
            self.w8(TXPAUSE, 0);
        }
    }

    // ------------------------------------------------------------ IQ calibration (r88e_calib.c)
    /// One LO + IQ calibration pass: Some(tx, rx) with 0xFF where a direction failed.
    fn iq_chain(&self) -> ([u16; 2], [u16; 2]) {
        let res = |v: u32| ((v >> 16) & 0x3FF) as u16;
        let failed = ([0xFF; 2], [0xFF; 2]);
        self.w32(FPGA0_IQK, 0);
        self.rf_write(RF_WE_LUT, 0x800A0);
        self.rf_write(RF_RCK_OS, 0x30000);
        self.rf_write(RF_TXPA_G0, 0xF);
        self.rf_write(RF_TXPA_G1, 0xF117B);
        self.w32(FPGA0_IQK, 0x8080_0000);
        self.w32(TX_IQK, 0x0100_7C00);
        self.w32(RX_IQK, 0x8100_4800);
        self.w32(TX_IQK_TONE, 0x1000_8C1C);
        self.w32(RX_IQK_TONE, 0x3000_8C1C);
        self.w32(TX_IQK_PI, 0x8216_0804);
        self.w32(RX_IQK_PI, 0x2816_0000);
        self.w32(IQK_AGC_RSP, 0x0046_A911);
        self.w32(IQK_AGC_PTS, 0xF900_0000);
        self.w32(IQK_AGC_PTS, 0xF800_0000);
        busy_wait_us(10_000);
        if self.r32(RX_POWER_IQK_AFTER) & (1 << 28) != 0 {
            return failed;
        }
        let tx = [res(self.r32(TX_POWER_IQK_BEFORE)), res(self.r32(TX_POWER_IQK_AFTER))];
        if tx[0] == 0x142 || tx[1] == 0x042 {
            return failed;
        }
        self.w32(TX_IQK, 0x8000_7C00 | ((tx[0] as u32) << 16) | tx[1] as u32);
        self.w32(FPGA0_IQK, 0);
        self.rf_write(RF_WE_LUT, 0x800A0);
        self.rf_write(RF_RCK_OS, 0x30000);
        self.rf_write(RF_TXPA_G0, 0xF);
        self.rf_write(RF_TXPA_G1, 0xF7FFA);
        self.w32(FPGA0_IQK, 0x8080_0000);
        self.w32(RX_IQK, 0x0100_4800);
        self.w32(TX_IQK_TONE, 0x3000_8C1C);
        self.w32(RX_IQK_TONE, 0x1000_8C1C);
        self.w32(TX_IQK_PI, 0x8216_0C05);
        self.w32(RX_IQK_PI, 0x2816_0C05);
        self.w32(IQK_AGC_RSP, 0x0046_A911);
        self.w32(IQK_AGC_PTS, 0xF900_0000);
        self.w32(IQK_AGC_PTS, 0xF800_0000);
        busy_wait_us(10_000);
        let status = self.r32(RX_POWER_IQK_AFTER);
        if status & (1 << 27) != 0 {
            return (tx, [0xFF; 2]);
        }
        let rx = [res(self.r32(RX_POWER_IQK_BEFORE)), res(status)];
        if rx[0] == 0x132 || rx[1] == 0x036 {
            return (tx, [0xFF; 2]);
        }
        (tx, rx)
    }

    fn iq_calib(&self) {
        const ADDA: [u32; 16] = [0x85C, 0xE6C, 0xE70, 0xE74, 0xE78, 0xE7C, 0xE80, 0xE84, 0xE88, 0xE8C, 0xED0, 0xED4, 0xED8, 0xEDC, 0xEE0, 0xEEC];
        let adda: Vec<u32> = ADDA.iter().map(|&r| self.r32(r)).collect();
        let txpause = self.r8(TXPAUSE);
        let bcn = [self.r8(BCN_CTRL0), self.r8(BCN_CTRL1)];
        let gpio = self.r32(GPIO_MUXCFG);
        let saved: Vec<(u32, u32)> = [CCK0_AFESETTING, OFDM0_TRXPATHENA, OFDM0_TRMUXPAR, FPGA0_RFIFACESW0, FPGA0_RFIFACESW1, FPGA0_RFIFACEOE0, FPGA0_RFIFACEOE1, CONFIG_ANT0, CONFIG_ANT1]
            .iter()
            .map(|&r| (r, self.r32(r)))
            .collect();
        let hssi1 = self.r32(HSSI_PARAM1);
        let mut results: Vec<([u16; 2], [u16; 2])> = Vec::new();
        let mut good = None;
        for n in 0..3 {
            self.w32(ADDA[0], 0x0B1B_25A0);
            for &r in &ADDA[1..] {
                self.w32(r, 0x0BDB_25A0);
            }
            if hssi1 & HSSI_PARAM1_PI == 0 {
                self.w32(HSSI_PARAM1, hssi1 | HSSI_PARAM1_PI);
                self.w32(HSSI_PARAM1 + 8, hssi1 | HSSI_PARAM1_PI);
            }
            self.bits32(CCK0_AFESETTING, 0, 0x0F00_0000);
            self.w32(OFDM0_TRXPATHENA, 0x03A0_5600);
            self.w32(OFDM0_TRMUXPAR, 0x0008_00E4);
            self.w32(FPGA0_RFIFACESW1, 0x2220_4000);
            self.bits32(FPGA0_RFIFACESW0, 0, 0x0400_0400);
            self.bits32(FPGA0_RFIFACEOE0, 0x400, 0);
            self.bits32(FPGA0_RFIFACEOE1, 0x400, 0);
            self.w8(TXPAUSE, TX_QUEUE_AC | TX_QUEUE_MGT | TX_QUEUE_HIGH);
            self.w8(BCN_CTRL0, bcn[0] & !BCN_CTRL_EN_BCN);
            self.w8(BCN_CTRL1, bcn[1] & !BCN_CTRL_EN_BCN);
            self.w8(GPIO_MUXCFG, (gpio & !GPIO_MUXCFG_ENBT) as u8);
            self.w32(CONFIG_ANT0, 0x0F60_0000);
            self.w32(FPGA0_IQK, 0x8080_0000);
            self.w32(TX_IQK, 0x0100_7C00);
            self.w32(RX_IQK, 0x0100_4800);
            let mut r = ([0xFF; 2], [0xFF; 2]);
            for _ in 0..2 {
                r = self.iq_chain();
            }
            for &(reg, v) in &saved {
                self.w32(reg, v);
            }
            self.w32(FPGA0_IQK, 0);
            self.w32(LSSI_PARAM, 0x0003_2ED3);
            if n != 0 {
                if hssi1 & HSSI_PARAM1_PI == 0 {
                    self.w32(HSSI_PARAM1, hssi1);
                    self.w32(HSSI_PARAM1 + 8, hssi1);
                }
                for (i, &reg) in ADDA.iter().enumerate() {
                    self.w32(reg, adda[i]);
                }
                self.w8(TXPAUSE, txpause);
                self.w8(BCN_CTRL0, bcn[0]);
                self.w8(BCN_CTRL1, bcn[1]);
                self.w32(GPIO_MUXCFG, gpio);
            }
            results.push(r);
            if n > 0 {
                let (a, b) = (&results[n - 1], &results[n]);
                let mut tx_ok = false;
                let mut rx_ok = false;
                for i in 0..2 {
                    if a.0[i] == 0xFF || b.0[i] == 0xFF || a.1[i] == 0xFF || b.1[i] == 0xFF {
                        continue;
                    }
                    tx_ok = (a.0[i] as i32 - b.0[i] as i32).abs() <= 5;
                    rx_ok = (a.1[i] as i32 - b.1[i] as i32).abs() <= 5;
                }
                if tx_ok && rx_ok {
                    good = Some(*b);
                    break;
                }
            }
        }
        match good {
            Some((tx, rx)) => {
                self.iq_write(tx, rx);
                crate::klog!("{}: IQ calibration tx {:03x}/{:03x} rx {:03x}/{:03x}", self.tag, tx[0], tx[1], rx[0], rx[1]);
            }
            None => crate::klog!("{}: IQ calibration gave no stable result (using defaults)", self.tag),
        }
    }

    fn iq_write(&self, tx: [u16; 2], rx: [u16; 2]) {
        if tx[0] == 0xFF || tx[1] == 0xFF {
            return;
        }
        let ext = |v: u16| -> u32 { if v & 0x200 != 0 { v as u32 | 0xFFFF_FC00 } else { v as u32 } };
        let val = (self.r32(OFDM0_TXIQIMBALANCE) >> 22) & 0x3FF;
        let x = ext(tx[0]);
        let xv = x.wrapping_mul(val);
        self.bits32(OFDM0_TXIQIMBALANCE, 0x3FF, (xv >> 8) & 0x3FF);
        self.bits32(OFDM0_ECCATHRESHOLD, 0x8000_0000, (xv & 0x80) << 24);
        let y = ext(tx[1]);
        let yv = y.wrapping_mul(val);
        let tx_c = yv >> 8;
        self.bits32(OFDM0_TXAFE, 0xF000_0000, (tx_c & 0x3C0) << 22);
        self.bits32(OFDM0_TXIQIMBALANCE, 0x003F_0000, (tx_c & 0x3F) << 16);
        self.bits32(OFDM0_ECCATHRESHOLD, 0x2000_0000, (yv & 0x80) << 22);
        if rx[0] == 0xFF || rx[1] == 0xFF {
            return;
        }
        self.bits32(OFDM0_RXIQIMBALANCE, 0x3FF, rx[0] as u32 & 0x3FF);
        self.bits32(OFDM0_RXIQIMBALANCE, 0xFC00, (rx[1] as u32 & 0x3F) << 10);
        self.bits32(OFDM0_RXIQEXTANTA, 0xF000_0000, (rx[1] as u32 & 0x3C0) << 22);
    }

    // ------------------------------------------------------------ bring-up (rtwn_init)
    fn bring_up(&mut self) -> Result<(), String> {
        let usb = self.usb();
        self.power_on()?;
        if self.io_errors.get() > 0 {
            return Err("the chip doesn't answer register requests".into());
        }
        crate::klog!("{}: powered on", self.tag);
        self.read_rom()?;
        crate::klog!("{}: MAC address {}", self.tag, crate::net::fmt_mac(self.rom.mac));
        match self.download_firmware(if usb { FW_8188EU } else { FW_8188E }) {
            Ok(()) => {
                self.fw_loaded = true;
                crate::klog!("{}: firmware running", self.tag);
            }
            Err(e) => crate::klog!("{}: firmware: {e} (continuing without it)", self.tag),
        }
        for &(r, v) in MAC_INIT {
            self.w8(r as u32, v);
        }
        self.dma_init()?;
        if usb {
            // drop frames whose descriptor offset doesn't match, rather than sending garbage
            self.bits8_shift(TXDMA_OFFSET_CHK, 0, 0x200, 1);
            crate::klog!("{}: queues ready", self.tag);
        } else {
            crate::klog!("{}: DMA rings ready", self.tag);
        }
        self.w8(RX_DRVINFO_SZ, 4);
        self.w32(HISR, 0xFFFF_FFFF);
        self.w32(HIMR, 0);
        self.w32(HIMRE, 0);
        self.bits8(MSR, 0x0F, MSR_NOLINK);
        let m = self.rom.mac;
        self.w32(MACID0, u32::from_le_bytes([m[0], m[1], m[2], m[3]]));
        self.w16(MACID0 + 4, u16::from_le_bytes([m[4], m[5]]));
        // RX filter: every multicast group (the IP stack filters), management frames except
        // requests meant for access points, no control frames, data only once joining
        self.w32(MAR, 0xFFFF_FFFF);
        self.w32(MAR + 4, 0xFFFF_FFFF);
        self.w16(RXFLTMAP1, 0);
        self.w16(RXFLTMAP2, 0);
        self.w16(RXFLTMAP0, 0x7F7F & !(1 | 1 << 2 | 1 << 4));
        self.w32(RCR, RCR_AM | RCR_AB | RCR_APM | RCR_HTC_LOC_CTRL | RCR_APP_PHYSTS | RCR_APP_ICV | RCR_APP_MIC | RCR_APPFCS | RCR_CBSSID_DATA);
        self.w16(RL, 0x3030);
        // SIFS and contention parameters (r92c_init_edca / r92ce_init_edca)
        let (sifs, sifs_ofdm, vi, vo) = if usb { (0x100A, 0x100A, 0x005E_A324, 0x002F_A226) } else { (0x1010, 0x0E0E, 0x005E_4322, 0x002F_3222) };
        self.w16(SPEC_SIFS, sifs);
        self.w16(MAC_SPEC_SIFS, sifs);
        self.w16(SIFS_CCK, sifs);
        self.w16(SIFS_OFDM, sifs_ofdm);
        self.w32(EDCA_BE_PARAM, 0x005E_A42B);
        self.w32(EDCA_BK_PARAM, 0x0000_A44F);
        self.w32(EDCA_VI_PARAM, vi);
        self.w32(EDCA_VO_PARAM, vo);
        self.bits8(FWHW_TXQ_CTRL, 0, 0x80);
        self.w8(ACKTO, 0x40);
        if usb {
            // up to 6 descriptors per bulk transfer (r92cu_init_tx_agg; GH.OS.T sends one)
            let r = self.r32(TDECTRL);
            self.w32(TDECTRL, (r & !0xF0) | 6 << 4);
        }
        self.w8(BCN_CTRL0, BCN_CTRL_DIS_TSF_UDT0);
        self.w8(BCN_CTRL1, BCN_CTRL_DIS_TSF_UDT0);
        self.w16(TBTT_PROHIBIT, 0x6404);
        self.w8(DRVERLYINT, 0x05);
        self.w8(BCNDMATIM, 0x02);
        self.w16(BCNTCFG, 0x660F);
        if !usb {
            self.w32(AGGLEN_LMT, 0x9999_7631);
            self.w8(AGGR_BREAK_TIME, 0x16);
        }
        self.bits8(CR, 0, (CR_MACTXEN | CR_MACRXEN) as u8);
        self.bb_init();
        self.rf_init();
        crate::klog!("{}: baseband and radio programmed (RF {:05x})", self.tag, self.rf_chnlbw);
        self.set_channel(1);
        self.w32(CAMCMD, 0xC000_0000); // clear the key table
        self.w16(SECCFG, 0); // software encryption
        self.w8(HWSEQ_CTRL, TX_QUEUE_ALL);
        self.w32(BAR_MODE_CTRL, 0x0201_FFFF);
        self.w8(NAV_UPPER, 0);
        self.bits8(GPIO_MUXCFG, GPIO_MUXCFG_ENBT as u8, 0);
        for i in 0..8 {
            self.w8(DARFRC + i, i as u8 + 1);
            self.w8(RARFRC + i, i as u8 + 1);
        }
        // only the broadcast MAC ID may transmit; every frame GH.OS.T sends uses it
        self.w32(MACID_NO_LINK, 0xFFFF_FFFF & !(1 << MACID_BC));
        self.w32(MACID_NO_LINK + 4, 0xFFFF_FFFF);
        self.iq_calib();
        self.lc_calib();
        if usb {
            self.w8(USB_HRPWM, 0);
            if let Io::Usb(u) = &self.io {
                u.rx_start();
            }
        } else {
            self.w8(PCIE_CTRL_REG + 1, 0); // RX DMA on
            self.w32(HISRE, 0xFFFF_FFFF);
        }
        self.w32(HISR, 0xFFFF_FFFF);
        if self.io_errors.get() > 0 {
            return Err(format!("{} register requests failed", self.io_errors.get()));
        }
        crate::klog!("{}: ready", self.tag);
        Ok(())
    }

    // ------------------------------------------------------------ frames
    /// The TX descriptor's first eight words (PCIe and USB share them): length, queue, sequence
    /// number and rate. Management, broadcast and handshake frames go at 1 Mb/s; data at 24 Mb/s,
    /// stepping down on retries.
    fn tx_words(&self, f: &[u8]) -> [u32; 8] {
        let ftype = (f[0] >> 2) & 3;
        let subtype = f[0] >> 4;
        let bmc = f[4] & 1 != 0;
        let data = ftype == 2 && subtype & 0x4 == 0;
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let fixed = !data || bmc || eapol || !self.connected;
        let rate = if fixed { RIDX_CCK1 } else { RIDX_OFDM24 };
        let seq = (u16::from_le_bytes([f[22], f[23]]) >> 4) as u32;
        let mut w = [0u32; 8];
        w[0] = f.len() as u32 | (TXD_OFFSET << 16) | (bmc as u32) << 24 | (1 << 26) | (1 << 27);
        w[1] = MACID_BC | (QSEL_MGNT << 8) | (RAID_11BG << 16);
        w[3] = (seq & 0xFFF) << 16;
        w[4] = 1 << 8; // driver-chosen rate
        w[5] = rate | (0x1F << 8) | if bmc { 0 } else { (1 << 17) | (12 << 18) };
        w
    }

    fn send_frame(&mut self, f: &[u8]) -> bool {
        if f.len() < 24 || f.len() > TX_BUF {
            return false;
        }
        if let Io::Usb(u) = &self.io {
            // descriptor (owned by the chip, with the XOR of its 16-bit words in word 7), frame
            let w = self.tx_words(f);
            let mut pkt = Vec::with_capacity(USB_TXD + f.len());
            for (i, v) in w.iter().enumerate() {
                let v = if i == 0 { v | 1 << 31 } else { *v };
                pkt.extend_from_slice(&v.to_le_bytes());
            }
            let sum = (0..USB_TXD / 2).fold(0u16, |s, i| s ^ u16::from_le_bytes([pkt[i * 2], pkt[i * 2 + 1]]));
            pkt[28..30].copy_from_slice(&sum.to_le_bytes());
            pkt.extend_from_slice(f);
            let ok = u.send(0, &pkt);
            if !ok {
                self.tx_fail += 1;
            }
            return ok;
        }
        let Some(mem) = self.pci_mem() else { return false };
        let d = mem.tx_desc(R_MGT, self.tx_cur);
        let own = unsafe { (d as *const u32).read_volatile() } & (1 << 31) != 0;
        if own {
            self.tx_fail += 1;
            return false; // ring full
        }
        let buf = mem.tx_buf + self.tx_cur * TX_BUF;
        unsafe { core::ptr::copy_nonoverlapping(f.as_ptr(), buf as *mut u8, f.len()) };
        let mut w = [0u32; 10];
        w[..8].copy_from_slice(&self.tx_words(f));
        w[7] = f.len() as u32;
        w[8] = buf as u32;
        w[9] = 0;
        unsafe {
            for (i, v) in w.iter().enumerate().skip(1) {
                ((d + i * 4) as *mut u32).write_volatile(*v);
            }
            fence(Ordering::SeqCst);
            (d as *mut u32).write_volatile(w[0] | (1 << 31));
        }
        fence(Ordering::SeqCst);
        self.tx_cur = (self.tx_cur + 1) % MGT_ENTRIES;
        self.w16(PCIE_CTRL_REG, POLL_MGT);
        true
    }

    fn rx_poll(&mut self) {
        if let Io::Usb(u) = &self.io {
            let mut got = Vec::new();
            for _ in 0..8 {
                match u.recv() {
                    Some(b) => got.push(b),
                    None => break,
                }
            }
            for b in got {
                self.rx_usb(&b);
            }
            return;
        }
        let Some(mem) = self.pci_mem() else { return };
        for _ in 0..RX_ENTRIES {
            let d = mem.rx_desc + self.rx_cur * RXD;
            let w0 = unsafe { (d as *const u32).read_volatile() };
            if w0 & (1 << 31) != 0 {
                break;
            }
            fence(Ordering::SeqCst);
            let w3 = unsafe { ((d + 12) as *const u32).read_volatile() };
            let buf = unsafe { core::slice::from_raw_parts((mem.rx_buf + self.rx_cur * RX_BUF) as *const u8, RX_BUF) };
            self.rx_one(w0, w3, buf);
            mem.rx_desc_reset(self.rx_cur);
            self.rx_cur = (self.rx_cur + 1) % RX_ENTRIES;
        }
        // receive descriptors ran out at some point: the ring is free again, acknowledge it
        let st = self.r32(HISR);
        if st & 0x02 != 0 {
            self.w32(HISR, st);
        }
    }

    /// One bulk IN transfer: frames, each behind a 24-byte status (several, 128-byte aligned,
    /// when the chip aggregates them).
    fn rx_usb(&mut self, b: &[u8]) {
        let mut o = 0;
        while o + USB_RXD <= b.len() {
            let w0 = u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
            let w3 = u32::from_le_bytes(b[o + 12..o + 16].try_into().unwrap());
            let pkt_len = (w0 & 0x3FFF) as usize;
            if pkt_len == 0 {
                break;
            }
            let info = ((w0 >> 16) & 0xF) as usize * 8;
            let shift = ((w0 >> 24) & 3) as usize;
            let total = USB_RXD + info + pkt_len;
            if o + total > b.len() {
                break;
            }
            let end = (o + total + shift).min(b.len());
            self.rx_one(w0, w3, &b[o + USB_RXD..end]);
            o += total.next_multiple_of(128);
        }
    }

    fn rx_one(&mut self, w0: u32, w3: u32, d: &[u8]) {
        let pkt_len = (w0 & 0x3FFF) as usize;
        let crc_err = w0 & (1 << 14) != 0;
        let icv_err = w0 & (1 << 15) != 0;
        let info = ((w0 >> 16) & 0xF) as usize * 8;
        let shift = ((w0 >> 24) & 3) as usize;
        let report = (w3 >> 14) & 3;
        if report != 0 || crc_err || icv_err || pkt_len <= 4 + 10 {
            return; // TX reports / firmware messages, bad frames
        }
        let start = shift + info;
        if start + pkt_len > d.len() {
            return;
        }
        let mut signal: i8 = -60;
        if w0 & (1 << 26) != 0 && info >= 8 {
            let p = &d[shift..shift + info];
            let rate = w3 & 0x3F;
            let cck = w3 & 0x40 == 0 && rate <= 3;
            signal = if cck { self.rssi_cck(p[5]) } else { (((p[4] >> 1) & 0x7F) as i32 - 110).clamp(-120, 0) as i8 };
        }
        if self.frames.len() < 256 {
            // the hardware appends the FCS
            self.frames.push_back((d[start..start + pkt_len - 4].to_vec(), signal, chan_to_freq(self.channel)));
        }
    }

    /// r88e_get_rssi_cck: signal from the CCK AGC report.
    fn rssi_cck(&self, agc: u8) -> i8 {
        let lna = (agc & 0xE0) >> 5;
        let vga = (agc & 0x1F) as i32;
        let mut rssi = 6 - 2 * vga;
        match lna {
            7 => rssi = if vga > 27 { -100 + 6 } else { rssi - 100 + 54 },
            6 => rssi += -48 + 4,
            5 => rssi += -42 + 14,
            4 => rssi += -36 + 14,
            3 => rssi += -24 + 14,
            2 => rssi += -6 + 10 - if self.cck_hipwr { 6 } else { 0 },
            1 => rssi += 8,
            _ => rssi += 14,
        }
        rssi.clamp(-120, 0) as i8
    }
}

fn chan_to_freq(ch: u8) -> u16 {
    if ch == 14 { 2484 } else { 2407 + ch as u16 * 5 }
}

fn freq_to_chan(f: u16) -> u8 {
    match f {
        2484 => 14,
        2412..=2472 => ((f - 2407) / 5) as u8,
        _ => 0,
    }
}

/// Turn off PCIe link power management (ASPM), as rtwn does: these chips lose DMA with it on.
fn pcie_disable_aspm(d: &Device) {
    let mut ptr = (d.read(0x34) & 0xFC) as u8;
    for _ in 0..48 {
        if ptr < 0x40 {
            return;
        }
        let h = d.read(ptr);
        if h & 0xFF == 0x10 {
            let v = d.read(ptr + 0x10);
            d.write(ptr + 0x10, v & !0x3);
            return;
        }
        ptr = ((h >> 8) & 0xFC) as u8;
    }
}

struct RealtekRadio {
    card: Card,
}

impl WifiHw for RealtekRadio {
    fn mac(&self) -> [u8; 6] {
        self.card.rom.mac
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
        self.card.send_frame(frame)
    }
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool {
        if self.card.frames.is_empty() {
            self.card.rx_poll();
        }
        match self.card.frames.pop_front() {
            Some((frame, sig, freq)) => {
                f(&frame, sig, freq);
                true
            }
            None => false,
        }
    }
    fn prepare(&mut self, bss: &crate::wifi::ieee80211::Bss) {
        let ch = freq_to_chan(bss.freq);
        if ch != 0 {
            self.card.set_channel(ch);
        }
        let b = bss.bssid;
        self.card.w32(BSSID0, u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        self.card.w16(BSSID0 + 4, u16::from_le_bytes([b[4], b[5]]));
        self.card.w16(RXFLTMAP2, 0xFFFF); // data frames (the key handshake follows association)
    }
    fn associated(&mut self, _bss: &crate::wifi::ieee80211::Bss, aid: u16) {
        self.card.connected = true;
        self.card.bits8(MSR, 0x03, MSR_INFRA);
        self.card.w16(BCN_PSR_RPT, 0xC000 | (aid & 0x3FFF));
        self.card.w16(BCN_INTERVAL, 100);
        self.card.w8(TXPAUSE, 0);
        self.card.set_gain(0x32);
    }
    fn disconnected(&mut self) {
        self.card.connected = false;
        self.card.bits8(MSR, 0x03, MSR_NOLINK);
        self.card.w16(RXFLTMAP2, 0);
        self.card.w32(BSSID0, 0);
        self.card.w16(BSSID0 + 4, 0);
        self.card.set_gain(0x20);
    }
    fn poll(&mut self) {
        self.card.rx_poll();
    }
}

#[derive(Default)]
pub struct Rtl8188ee {
    devices: Vec<Device>,
    running: Option<String>,
    regs: usize,
}

impl Driver for Rtl8188ee {
    fn manifest(&self) -> &'static Manifest {
        &MANIFEST
    }
    fn probe(&mut self) -> bool {
        self.devices = super::pci::find(|d| d.vendor == 0x10EC && IDS.contains(&d.device));
        !self.devices.is_empty()
    }
    fn handles(&self, d: &super::pci::Device) -> bool {
        d.vendor == 0x10EC && IDS.contains(&d.device)
    }
    fn start(&mut self) -> Result<(), String> {
        let d = self.devices[0].clone();
        crate::klog!("rtl8188ee: Realtek {:04X} at {}, firmware {} bytes", d.device, d.location(), FW_8188E.len());
        let regs = d.bar(2).or_else(|| d.bar(1)).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        pcie_disable_aspm(&d);
        let mut card = Card::new(Io::Pci { regs, mem: mem()? });
        card.bring_up().inspect_err(|e| crate::klog!("rtl8188ee: start failed: {e}"))?;
        let fw = if card.fw_loaded { "" } else { ", no firmware" };
        self.running = Some(format!("Realtek RTL8188EE ({}{fw})", crate::net::fmt_mac(card.rom.mac)));
        self.regs = regs;
        crate::wifi::attach(MANIFEST.id, String::from("Realtek RTL8188EE"), Box::new(RealtekRadio { card }));
        Ok(())
    }
    fn stop(&mut self) {
        crate::wifi::detach(MANIFEST.id);
        if self.running.take().is_some() {
            if let Ok(mem) = mem() {
                Card::new(Io::Pci { regs: self.regs, mem }).power_off();
            }
            if let Some(d) = self.devices.first() {
                d.disable_dma();
            }
        }
    }
    fn details(&self) -> String {
        self.running.clone().unwrap_or_else(|| format!("{} card(s)", self.devices.len()))
    }
}

// ---------------------------------------------------------------- USB dongles (RTL8188EU)

/// The plugged-in dongle, for Settings: name, USB ID, and why it didn't start (if it didn't).
#[derive(Clone)]
pub struct Dongle {
    pub name: String,
    pub vid: u16,
    pub pid: u16,
    pub error: Option<String>,
    /// Which plugging-in of the device (UsbLink::id).
    id: u64,
}

static DONGLE: spin::Mutex<Option<Dongle>> = spin::Mutex::new(None);

pub fn usb_dongle() -> Option<Dongle> {
    DONGLE.lock().clone()
}

/// Bring up a dongle the USB driver found. Runs outside the USB controller's lock and takes a
/// second or two: every register access is a USB request.
pub fn start_usb(link: UsbLink) {
    let name = usb_name(link.vid, link.pid).unwrap_or("Realtek RTL8188EU");
    crate::klog!("{USB_ID}: {name} ({:04x}:{:04x}), {} bulk OUT endpoint(s), firmware {} bytes", link.vid, link.pid, link.out_endpoints(), FW_8188EU.len());
    *DONGLE.lock() = Some(Dongle { name: name.into(), vid: link.vid, pid: link.pid, error: None, id: link.id() });
    let t = crate::time::uptime_ms();
    let mut card = Card::new(Io::Usb(link));
    match card.bring_up() {
        Ok(()) => {
            crate::klog!("{USB_ID}: started in {} ms", crate::time::uptime_ms() - t);
            crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(RealtekRadio { card }));
        }
        Err(e) => {
            crate::klog!("{USB_ID}: start failed: {e}");
            if let Some(d) = DONGLE.lock().as_mut() {
                d.error = Some(e);
            }
        }
    }
}

/// A dongle was unplugged (or USB stopped): `id` is its UsbLink::id.
pub fn usb_gone(id: u64) {
    let mut g = DONGLE.lock();
    if g.as_ref().is_some_and(|d| d.id == id) {
        *g = None;
        drop(g);
        crate::wifi::detach(USB_ID);
    }
}
