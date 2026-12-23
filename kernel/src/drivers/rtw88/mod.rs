//! Realtek 802.11ac Wi-Fi (the "rtw88" family): the RTL8821CE PCIe card, and USB dongles with
//! the RTL8821CU / RTL8811CU, the RTL8812BU / RTL8822BU (TP-Link Archer T3U, T3U Plus and
//! T4U v3, ASUS USB-AC53/55/58, D-Link DWA-181/182/183, Edimax EW-7822U..., Netgear A6150) or
//! the RTL8814AU (TP-Link Archer T9UH, ASUS USB-AC68, Netgear A7000, Edimax EW-7833UAC...).
//!
//! Written for GH.OS.T following Linux's rtw88 driver (Realtek's own, dual BSD/GPL), which
//! served as the reference for registers, power sequences, the USB transport and the firmware
//! interface. The chips' register tables are generated from it (tools/rtwgen, tables*.rs) and
//! Realtek's firmware (rtw8821c_fw.bin, rtw8822b_fw.bin, rtw8814a_fw.bin, redistributable) is
//! built in.
//!
//! How the chips work:
//! * PCIe: the host talks to the card through DMA rings: a TX ring per hardware queue (each
//!   entry = two buffer descriptors: the 48-byte TX descriptor and the frame) and one RX ring;
//! * USB: every register access is a vendor control request (0x05, the address in wValue).
//!   Frames go out as one bulk transfer each (the TX descriptor, with a checksum, then the
//!   frame) on the endpoint the chip maps that queue to; received frames arrive on the bulk IN
//!   endpoint, each behind a 24-byte status and the PHY status;
//! * firmware is loaded by sending each chunk as a "beacon" into the TX buffer's reserved
//!   pages, then copying it into the CPU's memory with the chip's DDMA engine;
//! * after that the MAC, baseband and radio are programmed from the register tables, and
//!   frames are sent and received directly (scanning and joining are done by GH.OS.T's Wi-Fi
//!   layer; encryption stays in software).
//!
//! Everything is polled; interrupts stay masked. Each step logs to the boot log, so a test on
//! real hardware shows how far bring-up got. The USB dongles are untested on real hardware.
//!
//! The RTL8814AU starts up like these chips, but its baseband and radio are of the older
//! generation: rtl8814a.rs has them. The RTL8821AU and RTL8812AU dongles, older throughout,
//! have their own driver in xxa.rs.

mod rtl8814a;
mod tables8812a;
mod tables8814a;
mod tables8821a;
mod tables8821c;
mod tables8822b;
pub mod xxa;

use super::pci::Device;
use super::xhci::UsbLink;
use super::{Driver, Kind, Manifest};
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

static MANIFEST: Manifest = Manifest {
    id: "rtw88",
    name: "Realtek Wi-Fi 5 (RTL8821CE)",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Realtek RTL8821CE 802.11ac Wi-Fi (common in HP, Lenovo and Acer laptops). Includes Realtek's firmware.",
    essential: false,
};

/// Firmware built into the driver (fetched by tools/firmware, Realtek redistribution licence).
static FW_8821C: &[u8] = include_bytes!("../../../firmware/rtw8821c_fw.bin");
static FW_8822B: &[u8] = include_bytes!("../../../firmware/rtw8822b_fw.bin");
static FW_8814A: &[u8] = include_bytes!("../../../firmware/rtw8814a_fw.bin");

/// Driver id the Wi-Fi layer knows a USB dongle by.
pub const USB_ID: &str = "rtw88u";
/// Vendor request for register access over USB.
const USB_REQ: u8 = 0x05;

/// PCI device IDs (vendor 10EC) handled here.
const IDS: &[u16] = &[0xC821, 0xB821, 0xC820, 0xC82A, 0xC82B];

/// One power-sequence step (see tables8821c.rs).
pub struct PwrCmd {
    pub offset: u16,
    pub cut: u8,
    pub cmd: u8,
    pub mask: u8,
    pub value: u8,
}

/// The chips this driver runs.
#[derive(Clone, Copy, PartialEq)]
enum Model {
    Rtl8821c,
    Rtl8822b,
    Rtl8814a,
}
use Model::*;

/// What differs between them (rtw_chip_info in Linux).
struct ChipInfo {
    name: &'static str,
    model: Model,
    fw: &'static [u8],
    /// Bytes of the TX descriptor in front of a frame.
    tx_desc: usize,
    txff_pages: u16,
    rxff_size: u32,
    sys_func_en: u8,
    efuse_phys: usize,
    efuse_log: usize,
    /// Protected bytes at the end of the efuse, and where USB dongles have their MAC address.
    efuse_protected: usize,
    mac_at_usb: usize,
    /// FIFO pages (high, normal, low, extra, gap) for PCIe, then USB with 2, 3 or 4 bulk OUT
    /// endpoints.
    pages: [[u16; 5]; 4],
    /// DMA queue of each traffic class (VO, VI, BE, BK, management, high) for the same cases:
    /// 0 extra, 1 low, 2 normal, 3 high.
    rqpn: [[u8; 6]; 4],
    paths: u8,
}

static C8821C: ChipInfo = ChipInfo {
    name: "RTL8821C",
    model: Rtl8821c,
    fw: FW_8821C,
    tx_desc: TX_PKT_DESC,
    txff_pages: (65536 / 128) as u16,
    rxff_size: 16384,
    sys_func_en: 0xD8,
    efuse_phys: 512,
    efuse_log: 512,
    efuse_protected: 96,
    mac_at_usb: 0x107,
    pages: [[16, 16, 16, 14, 1], [16, 16, 0, 0, 1], [16, 16, 16, 0, 1], [16, 16, 16, 14, 1]],
    rqpn: [[2, 2, 1, 1, 0, 3], [2, 2, 2, 3, 3, 3], [2, 2, 1, 1, 3, 3], [2, 2, 1, 1, 0, 3]],
    paths: 1,
};

static C8822B: ChipInfo = ChipInfo {
    name: "RTL8822B",
    model: Rtl8822b,
    fw: FW_8822B,
    tx_desc: TX_PKT_DESC,
    txff_pages: (262144 / 128) as u16,
    rxff_size: 24576,
    sys_func_en: 0xDC,
    efuse_phys: 1024,
    efuse_log: 768,
    efuse_protected: 96,
    mac_at_usb: 0x107,
    pages: [[64, 64, 64, 64, 1], [64, 64, 0, 0, 1], [64, 64, 64, 0, 1], [64, 64, 64, 64, 1]],
    rqpn: [[2, 2, 1, 1, 0, 3], [2, 2, 2, 3, 3, 3], [2, 2, 1, 1, 3, 3], [2, 2, 1, 1, 0, 3]],
    paths: 2,
};

/// Four RF paths, of which two transmit and receive on a USB 2 port, three on USB 3.
static C8814A: ChipInfo = ChipInfo {
    name: "RTL8814A",
    model: Rtl8814a,
    fw: FW_8814A,
    tx_desc: 40,
    txff_pages: 2048 - 10,
    rxff_size: 23552,
    sys_func_en: 0xDC,
    efuse_phys: 1024,
    efuse_log: 512,
    efuse_protected: 0,
    mac_at_usb: 0xD8,
    pages: [[32, 32, 32, 32, 0]; 4],
    rqpn: [[3, 2, 1, 1, 3, 3], [3, 3, 2, 2, 3, 3], [3, 2, 1, 1, 3, 3], [3, 2, 1, 1, 3, 3]],
    paths: 4,
};

// ---------------------------------------------------------------- registers
const REG_SYS_FUNC_EN: u32 = 0x0002;
const REG_SYS_PW_CTRL: u32 = 0x0004;
const REG_SYS_CLK_CTRL: u32 = 0x0008;
const REG_RSV_CTRL: u32 = 0x001C;
const REG_RF_CTRL: u32 = 0x001F;
const REG_AFE_CTRL1: u32 = 0x0024;
const REG_AFE_PLL_CTRL: u32 = 0x0028;
const REG_EFUSE_CTRL: u32 = 0x0030;
const REG_LDO_EFUSE_CTRL: u32 = 0x0034;
const REG_GPIO_MUXCFG: u32 = 0x0040;
const REG_LED_CFG: u32 = 0x004C;
const REG_PAD_CTRL1: u32 = 0x0064;
const REG_SYS_SDIO_CTRL: u32 = 0x0070;
const REG_HCI_OPT_CTRL: u32 = 0x0074;
const REG_MCUFW_CTRL: u32 = 0x0080;
const REG_WIFI_BT_INFO: u32 = 0x00AA;
const REG_WLRF1: u32 = 0x00EC;
const REG_SYS_CFG1: u32 = 0x00F0;
const REG_SYS_STATUS1: u32 = 0x00F4;
const REG_CR: u32 = 0x0100;
const REG_TXDMA_PQ_MAP: u32 = 0x010C;
const REG_TRXFF_BNDY: u32 = 0x0114;
const REG_RXFF_BNDY: u32 = 0x011C;
const REG_C2HEVT: u32 = 0x01A0;
const REG_HMETFR: u32 = 0x01CC;
const REG_HMEBOX0: u32 = 0x01D0;
const REG_HMEBOX0_EX: u32 = 0x01F0;
const REG_FIFOPAGE_CTRL_2: u32 = 0x0204;
const REG_AUTO_LLT_V1: u32 = 0x0208;
const REG_TXDMA_OFFSET_CHK: u32 = 0x020C;
const REG_TXDMA_STATUS: u32 = 0x0210;
const REG_RQPN_CTRL_2: u32 = 0x022C;
const REG_FIFOPAGE_INFO_1: u32 = 0x0230;
const REG_FIFOPAGE_INFO_2: u32 = 0x0234;
const REG_FIFOPAGE_INFO_3: u32 = 0x0238;
const REG_FIFOPAGE_INFO_4: u32 = 0x023C;
const REG_FIFOPAGE_INFO_5: u32 = 0x0240;
const REG_H2C_HEAD: u32 = 0x0244;
const REG_H2C_TAIL: u32 = 0x0248;
const REG_H2C_READ_ADDR: u32 = 0x024C;
const REG_H2C_INFO: u32 = 0x0254;
const REG_RXDMA_AGG_PG_TH: u32 = 0x0280;
const REG_RXDMA_MODE: u32 = 0x0290;
const REG_FWHW_TXQ_CTRL: u32 = 0x0420;
const REG_BCNQ_BDNY_V1: u32 = 0x0424;
const REG_CCK_CHECK: u32 = 0x0454;
const REG_AMPDU_MAX_TIME_V1: u32 = 0x0455;
const REG_BCNQ1_BDNY_V1: u32 = 0x0456;
const REG_TX_HANG_CTRL: u32 = 0x045E;
const REG_INIRTS_RATE_SEL: u32 = 0x0480;
const REG_DATA_SC: u32 = 0x0483;
const REG_SW_AMPDU_BURST_MODE_CTRL: u32 = 0x04BC;
const REG_QUEUE_CTRL: u32 = 0x04C6;
const REG_PROT_MODE_CTRL: u32 = 0x04C8;
const REG_BAR_MODE_CTRL: u32 = 0x04CC;
const REG_PRECNT_CTRL: u32 = 0x04E5;
const REG_EDCA_VO_PARAM: u32 = 0x0500;
const REG_EDCA_VI_PARAM: u32 = 0x0504;
const REG_PIFS: u32 = 0x0512;
const REG_SIFS: u32 = 0x0514;
const REG_SLOT: u32 = 0x051B;
const REG_TX_PTCL_CTRL: u32 = 0x0520;
const REG_TXPAUSE: u32 = 0x0522;
const REG_TBTT_PROHIBIT: u32 = 0x0540;
const REG_RD_NAV_NXT: u32 = 0x0544;
const REG_BCN_CTRL: u32 = 0x0550;
const REG_DRVERLYINT: u32 = 0x0558;
const REG_BCNDMATIM: u32 = 0x0559;
const REG_USTIME_TSF: u32 = 0x055C;
const REG_RXTSF_OFFSET_CCK: u32 = 0x055E;
const REG_TIMER0_SRC_SEL: u32 = 0x05B4;
const REG_TCR: u32 = 0x0604;
const REG_RCR: u32 = 0x0608;
const REG_RX_PKT_LIMIT: u32 = 0x060C;
const REG_RX_DRVINFO_SZ: u32 = 0x060F;
const REG_MACID: u32 = 0x0610;
const REG_BSSID: u32 = 0x0618;
const REG_USTIME_EDCA: u32 = 0x0638;
const REG_ACKTO_CCK: u32 = 0x0639;
const REG_WMAC_TRXPTCL_CTL: u32 = 0x0668;
const REG_WMAC_TRXPTCL_CTL_H: u32 = 0x066C;
const REG_AID: u32 = 0x06A8;
const REG_RXFLTMAP0: u32 = 0x06A0;
const REG_RXFLTMAP1: u32 = 0x06A2;
const REG_RXFLTMAP2: u32 = 0x06A4;
const REG_BT_COEX_TABLE0: u32 = 0x06C0;
const REG_BT_COEX_TABLE1: u32 = 0x06C4;
const REG_BT_COEX_BRK_TABLE: u32 = 0x06C8;
const REG_BT_COEX_TABLE_H: u32 = 0x06CC;
const REG_SND_PTCL_CTRL: u32 = 0x0718;
const REG_BT_COEX_V2: u32 = 0x0762;
const REG_BT_STAT_CTRL: u32 = 0x0778;
const REG_BT_TDMA_TIME: u32 = 0x0790;
const REG_WMAC_OPTION_FUNCTION: u32 = 0x07D0;
const REG_RD_CTRL: u32 = 0x0524;
const REG_TXBF_CTRL: u32 = 0x042C;
const REG_NDPA_OPT_CTRL: u32 = 0x045F;
const REG_BBPSF_CTRL: u32 = 0x06DC;
const REG_MU_TX_CTL: u32 = 0x14C0;
const REG_WMAC_MU_BF_OPTION: u32 = 0x167C;
const REG_WMAC_MU_BF_CTL: u32 = 0x1680;
const REG_RXPSEL: u32 = 0x0808;
const REG_RXCCAMSK: u32 = 0x0814;
const REG_CLKTRK: u32 = 0x0860;
const REG_ADCCLK: u32 = 0x08AC;
const REG_ADC160: u32 = 0x08C4;
const REG_CHFIR: u32 = 0x08F0;
const REG_ACBB0: u32 = 0x0948;
const REG_ACBBRXFIR: u32 = 0x094C;
const REG_TXSF2: u32 = 0x0A24;
const REG_TXSF6: u32 = 0x0A28;
const REG_CCK0_FAREPORT: u32 = 0x0A2C;
const REG_ENTXCCK: u32 = 0x0A80;
const REG_ENRXCCA: u32 = 0x0A84;
const REG_TXFILTER: u32 = 0x0AAC;
const REG_TXSCALE_A: u32 = 0x0C1C;
const REG_TXDFIR: u32 = 0x0C20;
const REG_RFE_CTRL8: u32 = 0x0CB4;
const REG_RFECTL: u32 = 0x0CB8;
const REG_ANAPAR_SYS_CTRL: u32 = 0x0000; // REG_SYS_CTRL in rtw8821c.h
const REG_DMEM_CTRL: u32 = 0x1080;
const REG_CPU_DMEM_CON: u32 = 0x1080;
const REG_H2C_PKT_READADDR: u32 = 0x10D0;
const REG_H2C_PKT_WRITEADDR: u32 = 0x10D4;
const REG_FW_DBG7: u32 = 0x10FC;
const REG_CR_EXT: u32 = 0x1100;
const REG_DDMA_CH0SA: u32 = 0x1200;
const REG_DDMA_CH0DA: u32 = 0x1204;
const REG_DDMA_CH0CTRL: u32 = 0x1208;
const REG_H2CQ_CSR: u32 = 0x1330;
const REG_FAST_EDCA_VOVI: u32 = 0x1448;
const REG_FAST_EDCA_BEBK: u32 = 0x144C;
const REG_LTECOEX_CTRL: u32 = 0x1700;
const REG_LTECOEX_WDATA: u32 = 0x1704;
const REG_LTECOEX_RDATA: u32 = 0x1708;
const REG_TXAGC_BASE: u32 = 0x1D00;
const RPWM: u32 = 0x03D9;
const RPWM_USB: u32 = 0xFE58;
const REG_USB3_PHY_ADR: u32 = 0xFF0C;
const REG_USB3_PHY_DAT: u32 = 0xFF0D;

// RTL8822B baseband (rtw8822b.h and reg.h)
const REG_HTSTFWT: u32 = 0x0800;
const REG_TXPSEL: u32 = 0x080C;
const REG_CCASEL: u32 = 0x082C;
const REG_PDMFTH: u32 = 0x0830;
const REG_CCA2ND: u32 = 0x0838;
const REG_L1WT: u32 = 0x083C;
const REG_MRC: u32 = 0x0850;
const REG_CDDTXP: u32 = 0x093C;
const REG_TXPSEL1: u32 = 0x0940;
const REG_ACGG2TBL: u32 = 0x0958;
const REG_EDCCA_POW_MA: u32 = 0x08A0;
const REG_EDCCA_TH: u32 = 0x08A4;
const REG_EDCCA_DECISION: u32 = 0x08DC;
const REG_EDCCA_SOURCE: u32 = 0x0944;
const REG_RFE_CTRL_E: u32 = 0x0974;
const REG_RFESEL_CTRL: u32 = 0x1990;
const REG_ADCINI: u32 = 0x0A04;
const REG_RXDESC: u32 = 0x0A2C;
const REG_AGCTR_A: u32 = 0x0C08;
const REG_RXIGI_A: u32 = 0x0C50;
const REG_TRSW: u32 = 0x0CA0;
const REG_RFESEL0: u32 = 0x0CB0;
const REG_RFESEL8: u32 = 0x0CB4;
const REG_RFEINV: u32 = 0x0CBC;
const REG_AGCTR_B: u32 = 0x0E08;
const REG_RXIGI_B: u32 = 0x0E50;
const REG_ANTWT: u32 = 0x1904;
const RF_LUTWA: u32 = 0x33;
const RF_LUTWD1: u32 = 0x3E;
const RF_LUTWD0: u32 = 0x3F;
const RF_XTALX2: u32 = 0xB8;
const RF_MALSEL: u32 = 0xBE;
const RF_LUTDBG: u32 = 0xDF;
const RF_LUTWE: u32 = 0xEF;

// PCIe interface registers
const PCI_CTRL: u32 = 0x300;
const PCI_RWPTR_CLR: u32 = 0x39C;
const PCI_BCN_WORK: u32 = 0x383;
const PCI_RXBD_DESA: u32 = 0x338;
const PCI_RXBD_NUM: u32 = 0x382;
const PCI_RXBD_IDX: u32 = 0x3B4;
const REG_MDIO_V1: u32 = 0x03F4;
const REG_PCIE_MIX_CFG: u32 = 0x03F8;

// MAC_TRX_ENABLE etc.
const BIT_HCI_TXDMA_EN: u8 = 1 << 0;
const BIT_TXDMA_EN: u8 = 1 << 2;
const MAC_TRX_ENABLE: u8 = 0xFF;
const BIT_H2CQ_FULL: u32 = 1 << 31;
const BIT_LD_RQPN: u32 = 1 << 31;
const BIT_EN_BCN_FUNCTION: u8 = 1 << 3;
const BIT_DIS_TSF_UDT: u8 = 1 << 4;
const BIT_BCN_VALID_V1: u16 = 1 << 15;
const BIT_MCUFWDL_EN: u16 = 1 << 0;
const BIT_FW_DW_RDY: u16 = 1 << 14;
const BIT_CHECK_SUM_OK: u16 = (1 << 4) | (1 << 6);
const BIT_IMEM_DW_OK: u8 = 1 << 3;
const BIT_IMEM_CHKSUM_OK: u8 = 1 << 4;
const BIT_DMEM_DW_OK: u8 = 1 << 5;
const BIT_DMEM_CHKSUM_OK: u8 = 1 << 6;
const FW_READY: u32 = 0xC078;
const FW_READY_MASK: u32 = 0xFFFF & !0x3000;
const BIT_DDMACH0_OWN: u32 = 1 << 31;
const BIT_DDMACH0_CHKSUM_EN: u32 = 1 << 29;
const BIT_DDMACH0_CHKSUM_STS: u32 = 1 << 27;
const BIT_DDMACH0_RESET_CHKSUM_STS: u32 = 1 << 25;
const BIT_DDMACH0_CHKSUM_CONT: u32 = 1 << 24;
const OCPBASE_TXBUF: u32 = 0x1878_0000;
const OCPBASE_DMEM: u32 = 0x0020_0000;

// RCR bits
const BIT_APP_FCS: u32 = 1 << 31;
const BIT_APP_MIC: u32 = 1 << 30;
const BIT_APP_ICV: u32 = 1 << 29;
const BIT_APP_PHYSTS: u32 = 1 << 28;
const BIT_VHT_DACK: u32 = 1 << 26;
const BIT_PKTCTL_DLEN: u32 = 1 << 20;
const BIT_HTC_LOC_CTRL: u32 = 1 << 14;
const BIT_AB: u32 = 1 << 3;
const BIT_AM: u32 = 1 << 2;
const BIT_APM: u32 = 1 << 1;

// chip constants (rtw8821c_hw_spec, rtw8822b_hw_spec)
const TX_PKT_DESC: usize = 48;
const RX_PKT_DESC: usize = 24;
/// Per RF path: the direct-read window and the serial write port.
const RF_BASE: [u32; 4] = [0x2800, 0x2C00, 0x3800, 0x3C00];
const RF_SIPI: [u32; 4] = [0x0C90, 0x0E90, 0x1890, 0x1A90];
const RFREG_MASK: u32 = 0xFFFFF;

// TX queues: (descriptor base, entry count, index register, entries)
const Q_BK: usize = 0;
const Q_BE: usize = 1;
const Q_VI: usize = 2;
const Q_VO: usize = 3;
const Q_MGMT: usize = 4;
const Q_HI0: usize = 5;
const Q_BCN: usize = 6;
const Q_H2C: usize = 7;
const QUEUES: [(u32, u32, u32, u32); 8] = [
    (0x330, 0x38A, 0x3AC, 8),   // BK
    (0x328, 0x388, 0x3A8, 8),   // BE
    (0x320, 0x386, 0x3A4, 8),   // VI
    (0x318, 0x384, 0x3A0, 8),   // VO
    (0x310, 0x380, 0x3B0, 64),  // MGMT: every frame GH.OS.T sends
    (0x340, 0x38C, 0x3B8, 8),   // HI0
    (0x308, 0, 0, 1),           // BCN: reserved pages (firmware download)
    (0x1320, 0x1328, 0x132C, 32), // H2C packets
];
const TX_BUF: usize = 4096 + TX_PKT_DESC;
const RX_ENTRIES: usize = 256;
const RX_BUF: usize = 4096;

const QSEL_BEACON: u32 = 16;
const QSEL_HIGH: u32 = 17;
const QSEL_MGMT: u32 = 18;
const QSEL_H2C: u32 = 19;

const DESC_RATE1M: u32 = 0x00;
const DESC_RATE6M: u32 = 0x04;
const DESC_RATE24M: u32 = 0x08;

fn dma(size: usize, align: usize) -> Result<usize, String> {
    crate::dma::alloc(size, align).map(|p| p as usize).ok_or_else(|| String::from("out of DMA memory"))
}

/// DMA memory, allocated once and kept across driver restarts.
#[derive(Clone, Copy)]
struct Mem {
    tx_bd: [usize; 8],
    tx_buf: [usize; 8],
    rx_bd: usize,
    rx_buf: usize,
}
static MEM: spin::Mutex<Option<Mem>> = spin::Mutex::new(None);

fn mem() -> Result<Mem, String> {
    let mut g = MEM.lock();
    if let Some(m) = *g {
        return Ok(m);
    }
    let mut m = Mem { tx_bd: [0; 8], tx_buf: [0; 8], rx_bd: 0, rx_buf: 0 };
    for (q, &(_, _, _, n)) in QUEUES.iter().enumerate() {
        m.tx_bd[q] = dma(n as usize * 16, 256)?;
        let size = if q == Q_BCN { 8192 } else if q == Q_H2C { 128 } else { TX_BUF };
        m.tx_buf[q] = dma(n as usize * size, 256)?;
    }
    m.rx_bd = dma(RX_ENTRIES * 8, 256)?;
    m.rx_buf = dma(RX_ENTRIES * RX_BUF, 4096)?;
    *g = Some(m);
    Ok(m)
}

fn tx_buf_size(q: usize) -> usize {
    if q == Q_BCN { 8192 } else if q == Q_H2C { 128 } else { TX_BUF }
}

/// Parsed efuse (the chip's factory calibration and identity).
#[derive(Clone, Default)]
struct Efuse {
    mac: [u8; 6],
    rfe_option: u8,
    rf_board_option: u8,
    crystal_cap: u8,
    bt_setting: u8,
    tx_bb_swing_2g: u8,
    tx_bb_swing_5g: u8,
    pkg_type: u8,
    rfe_btg: bool,
    share_ant: bool,
    /// Power tables per path: 2.4 GHz (18 bytes) and 5 GHz (24 bytes).
    pwr_2g: [[u8; 18]; 4],
    pwr_5g: [[u8; 24]; 4],
    /// RTL8814A: how many antennas are wired up.
    antennas: u8,
}

/// Antenna switch facts derived from the RFE type (coexistence with Bluetooth).
#[derive(Clone, Copy, Default)]
struct CoexRfe {
    polarity_inverse: bool,
    switch_exist: bool,
    wlg_at_btg: bool,
}

/// A USB dongle's connection.
struct UsbIo {
    link: UsbLink,
}

struct Card {
    chip: &'static ChipInfo,
    /// Log prefix: the driver id.
    tag: &'static str,
    /// USB dongle (None: PCIe card, `regs` and `mem` in use).
    usb: Option<UsbIo>,
    /// RF paths in use (the 8822B can report only one antenna, the 8814A always runs all four).
    paths: u8,
    /// USB register accesses that failed (logged once).
    io_errors: core::cell::Cell<u32>,
    regs: usize,
    mem: Mem,
    wp: [u32; 8],
    rp: [u32; 8],
    rx_rp: u32,
    cut: u8,
    efuse: Efuse,
    coex: CoexRfe,
    rsvd_boundary: u16,
    h2c_box: u8,
    h2c_seq: u16,
    ch_param: [u32; 3],
    channel: u8,
    rcr: u32,
    frames: VecDeque<(Vec<u8>, i8, u16)>,
    tx_fail: u32,
    connected: bool,
}

impl Card {
    fn new(chip: &'static ChipInfo, usb: Option<UsbIo>, regs: usize, mem: Mem) -> Card {
        Card {
            chip,
            tag: if usb.is_some() { USB_ID } else { MANIFEST.id },
            usb,
            paths: chip.paths,
            io_errors: core::cell::Cell::new(0),
            regs,
            mem,
            wp: [0; 8],
            rp: [0; 8],
            rx_rp: 0,
            cut: 0,
            efuse: Efuse::default(),
            coex: CoexRfe::default(),
            rsvd_boundary: 0,
            h2c_box: 0,
            h2c_seq: 0,
            ch_param: [0; 3],
            channel: 0,
            rcr: 0,
            frames: VecDeque::new(),
            tx_fail: 0,
            connected: false,
        }
    }

    // ------------------------------------------------------------ register access
    /// Read `len` (1, 2 or 4) bytes: MMIO, or a vendor request on USB (all ones if it fails).
    fn rd(&self, a: u32, len: u16) -> u32 {
        match &self.usb {
            None => unsafe {
                let p = self.regs + a as usize;
                match len {
                    1 => (p as *const u8).read_volatile() as u32,
                    2 => (p as *const u16).read_volatile() as u32,
                    _ => (p as *const u32).read_volatile(),
                }
            },
            Some(u) => {
                let v = match u.link.vendor_read(USB_REQ, a as u16, 0, len) {
                    Ok(b) => b.iter().take(len as usize).rev().fold(0, |v, &x| v << 8 | x as u32),
                    Err(e) => {
                        self.io_error(&e);
                        u32::MAX
                    }
                };
                self.usb_reg_sec(u, a, v as u8);
                v
            }
        }
    }
    fn wr(&self, a: u32, v: u32, len: u16) {
        match &self.usb {
            None => unsafe {
                let p = self.regs + a as usize;
                match len {
                    1 => (p as *mut u8).write_volatile(v as u8),
                    2 => (p as *mut u16).write_volatile(v as u16),
                    _ => (p as *mut u32).write_volatile(v),
                }
            },
            Some(u) => {
                if let Err(e) = u.link.vendor_write(USB_REQ, a as u16, 0, &v.to_le_bytes()[..len as usize]) {
                    self.io_error(&e);
                }
                self.usb_reg_sec(u, a, v as u8);
            }
        }
    }
    /// rtw_usb_reg_sec: after an access to the always-on register sections (0x00-0xFF and
    /// 0x1000-0x10FF) the 8821C and 8822B want its first byte written to 0x4E0 as well.
    fn usb_reg_sec(&self, u: &UsbIo, a: u32, b: u8) {
        if self.chip.model != Rtl8814a && (a <= 0xFF || (0x1000..=0x10FF).contains(&a)) {
            let _ = u.link.vendor_write(USB_REQ, 0x4E0, 0, &[b]);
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
    /// The same masked write to path A's and path B's copy of a register (0xC00-0xCFF and
    /// 0xE00-0xEFF have the same layout).
    fn w32s_mask(&self, a: u32, mask: u32, v: u32) {
        self.w32_mask(a, mask, v);
        self.w32_mask(a + 0x200, mask, v);
    }
    /// Index into the chip's FIFO and DMA tables: 0 PCIe, then USB by bulk OUT endpoints.
    fn hci_row(&self) -> usize {
        match &self.usb {
            None => 0,
            Some(u) => u.link.out_endpoints().clamp(2, 4) - 1,
        }
    }
    /// The bulk OUT endpoint (by position) a queue's frames go to (rtw_usb_parse).
    fn usb_ep(&self, qsel: u32) -> usize {
        let m = self.chip.rqpn[self.hci_row()];
        let dma = match qsel {
            QSEL_MGMT => m[4],
            QSEL_BEACON | QSEL_HIGH | QSEL_H2C => m[5],
            0 | 3 => m[2],
            1 | 2 => m[3],
            4 | 5 => m[1],
            _ => m[0],
        };
        let ep = 3 - dma as usize; // high -> 0, normal -> 1, low -> 2, extra -> 3
        let n = self.usb.as_ref().map(|u| u.link.out_endpoints()).unwrap_or(1);
        if ep < n { ep } else { 0 }
    }
    fn set8(&self, a: u32, bits: u8) {
        self.w8(a, self.r8(a) | bits);
    }
    fn clr8(&self, a: u32, bits: u8) {
        self.w8(a, self.r8(a) & !bits);
    }
    fn set32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) | bits);
    }
    fn clr32(&self, a: u32, bits: u32) {
        self.w32(a, self.r32(a) & !bits);
    }
    fn w8_mask(&self, a: u32, mask: u8, v: u8) {
        let s = mask.trailing_zeros();
        self.w8(a, (self.r8(a) & !mask) | ((v << s) & mask));
    }
    fn w32_mask(&self, a: u32, mask: u32, v: u32) {
        if mask == 0xFFFF_FFFF {
            return self.w32(a, v);
        }
        let s = mask.trailing_zeros();
        self.w32(a, (self.r32(a) & !mask) | ((v << s) & mask));
    }
    fn r32_mask(&self, a: u32, mask: u32) -> u32 {
        (self.r32(a) & mask) >> mask.trailing_zeros()
    }
    /// Poll until `(r32(addr) & mask) >> shift == target` (10 ms).
    fn ready(&self, a: u32, mask: u32, target: u32) -> bool {
        for _ in 0..1000 {
            if self.r32_mask(a, mask) == target {
                return true;
            }
            busy_wait_us(10);
        }
        false
    }

    // ------------------------------------------------------------ RF registers
    fn read_rf(&self, addr: u32, mask: u32) -> u32 {
        self.read_rf_p(0, addr, mask)
    }
    fn write_rf(&self, addr: u32, mask: u32, data: u32) {
        self.write_rf_p(0, addr, mask, data)
    }
    fn read_rf_p(&self, path: usize, addr: u32, mask: u32) -> u32 {
        self.r32_mask(RF_BASE[path] + ((addr & 0xFF) << 2), mask & RFREG_MASK)
    }
    fn write_rf_p(&self, path: usize, addr: u32, mask: u32, data: u32) {
        let addr = addr & 0xFF;
        let mask = mask & RFREG_MASK;
        let data = if mask != RFREG_MASK {
            let old = self.read_rf_p(path, addr, RFREG_MASK);
            (old & !mask) | ((data << mask.trailing_zeros()) & mask)
        } else {
            data
        };
        self.w32(RF_SIPI[path], ((addr << 20) | (data & 0xFFFFF)) & 0x0FFF_FFFF);
        busy_wait_us(13);
    }

    // ------------------------------------------------------------ LTE / BT coexistence registers
    fn ltecoex_read(&self, off: u32) -> Option<u32> {
        if !self.ready(REG_LTECOEX_CTRL, 1 << 29, 1) {
            return None;
        }
        self.w32(REG_LTECOEX_CTRL, 0x800F_0000 | off);
        Some(self.r32(REG_LTECOEX_RDATA))
    }
    fn ltecoex_write(&self, off: u32, v: u32) -> bool {
        if !self.ready(REG_LTECOEX_CTRL, 1 << 29, 1) {
            return false;
        }
        self.w32(REG_LTECOEX_WDATA, v);
        self.w32(REG_LTECOEX_CTRL, 0xC00F_0000 | off);
        true
    }
    fn ltecoex_mask(&self, off: u32, mask: u32, v: u32) {
        if let Some(old) = self.ltecoex_read(off) {
            let s = mask.trailing_zeros();
            self.ltecoex_write(off, (old & !mask) | ((v << s) & mask));
        }
    }

    // ------------------------------------------------------------ PCIe DMA rings
    /// Program the ring addresses and reset all indexes (rtw_pci_setup).
    fn hci_setup(&mut self) {
        if self.usb.is_some() {
            return; // nothing to program: USB has no rings
        }
        let t = self.r8(PCI_CTRL + 3);
        self.w8(PCI_CTRL + 3, t | 0xF7);
        for (q, &(desa, num, _, n)) in QUEUES.iter().enumerate() {
            self.wp[q] = 0;
            self.rp[q] = 0;
            if num != 0 {
                self.w16(num, n as u16 & 0xFFF);
            }
            self.w32(desa, self.mem.tx_bd[q] as u32);
            unsafe { core::ptr::write_bytes(self.mem.tx_bd[q] as *mut u8, 0, n as usize * 16) };
        }
        // RX ring: every descriptor points at its buffer
        for i in 0..RX_ENTRIES {
            self.rx_desc_reset(i);
        }
        self.rx_rp = 0;
        self.w16(PCI_RXBD_NUM, RX_ENTRIES as u16 & 0xFFF);
        self.w32(PCI_RXBD_DESA, self.mem.rx_bd as u32);
        self.w32(PCI_RWPTR_CLR, 0xFFFF_FFFF);
        self.set32(REG_H2CQ_CSR, (1 << 16) | (1 << 8));
        // DMA reset and RX tags
        self.set32(PCI_CTRL, (1 << 20) | (1 << 15));
    }

    fn rx_desc_reset(&self, i: usize) {
        let bd = self.mem.rx_bd + i * 8;
        unsafe {
            (bd as *mut u16).write_volatile(RX_BUF as u16);
            ((bd + 2) as *mut u16).write_volatile(0);
            ((bd + 4) as *mut u32).write_volatile((self.mem.rx_buf + i * RX_BUF) as u32);
        }
    }

    /// Free entries the hardware has finished with.
    fn tx_reclaim(&mut self, q: usize) {
        let idx = QUEUES[q].2;
        if idx != 0 {
            self.rp[q] = (self.r32(idx) >> 16) & 0xFFF;
        }
    }

    fn tx_avail(&self, q: usize) -> u32 {
        let (wp, rp, len) = (self.wp[q], self.rp[q], QUEUES[q].3);
        if rp > wp { rp - wp - 1 } else { len - wp + rp - 1 }
    }

    /// Put `desc` + `payload` on queue `q` and start it.
    fn tx_queue(&mut self, q: usize, desc: &[u32; 10], payload: &[u8]) -> bool {
        if let Some(u) = &self.usb {
            // one bulk transfer: descriptor (with its checksum) and frame
            let head = self.chip.tx_desc;
            let mut buf = vec![0u8; head + payload.len()];
            for (i, w) in desc.iter().enumerate() {
                buf[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            // the checksum: XOR of the descriptor's first 16 half-words (with the field at 0)
            let ck = (0..16).fold(0u16, |c, i| c ^ u16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]));
            buf[28..30].copy_from_slice(&ck.to_le_bytes());
            buf[head..].copy_from_slice(payload);
            let ep = self.usb_ep((desc[1] >> 8) & 0x1F);
            return u.link.send(ep, &buf);
        }
        if payload.len() + TX_PKT_DESC > tx_buf_size(q) {
            return false;
        }
        let entry = if q == Q_BCN {
            0
        } else {
            self.tx_reclaim(q);
            if self.tx_avail(q) == 0 {
                return false;
            }
            self.wp[q]
        };
        let buf = self.mem.tx_buf[q] + entry as usize * tx_buf_size(q);
        unsafe {
            core::ptr::write_bytes(buf as *mut u8, 0, TX_PKT_DESC);
            for (i, w) in desc.iter().enumerate() {
                ((buf + i * 4) as *mut u32).write_volatile(*w);
            }
            core::ptr::copy_nonoverlapping(payload.as_ptr(), (buf + TX_PKT_DESC) as *mut u8, payload.len());
        }
        let total = TX_PKT_DESC + payload.len();
        let mut psb = ((total - 1) / 128 + 1) as u16;
        if q == Q_BCN {
            psb |= 1 << 15;
        }
        let bd = self.mem.tx_bd[q] + entry as usize * 16;
        unsafe {
            (bd as *mut u16).write_volatile(TX_PKT_DESC as u16);
            ((bd + 2) as *mut u16).write_volatile(psb);
            ((bd + 4) as *mut u32).write_volatile(buf as u32);
            ((bd + 8) as *mut u16).write_volatile(payload.len() as u16);
            ((bd + 10) as *mut u16).write_volatile(0);
            ((bd + 12) as *mut u32).write_volatile((buf + TX_PKT_DESC) as u32);
        }
        fence(Ordering::SeqCst);
        if q == Q_BCN {
            self.set8(PCI_BCN_WORK, 1 << 4);
        } else {
            self.wp[q] = (self.wp[q] + 1) % QUEUES[q].3;
            self.w16(QUEUES[q].2, self.wp[q] as u16 & 0xFFF);
        }
        true
    }

    /// Receive everything the hardware has written into the RX ring.
    fn rx_poll(&mut self) {
        if self.usb.is_some() {
            // bulk IN transfers: one or more frames each, 8-byte aligned
            for _ in 0..8 {
                let Some(buf) = self.usb.as_ref().and_then(|u| u.link.recv()) else { break };
                let mut pos = 0;
                while pos + RX_PKT_DESC <= buf.len() {
                    let d = &buf[pos..];
                    let w0 = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
                    let len = (w0 & 0x3FFF) as usize;
                    let total = RX_PKT_DESC + ((w0 >> 16) & 0xF) as usize * 8 + ((w0 >> 24) & 3) as usize + len;
                    if len == 0 || total > d.len() {
                        break;
                    }
                    self.rx_one(&d[..total]);
                    pos += (total + 7) & !7;
                }
            }
            return;
        }
        let hw_wp = (self.r32(PCI_RXBD_IDX) >> 16) & 0xFFF;
        let mut n = 0;
        while self.rx_rp != hw_wp && n < RX_ENTRIES {
            let i = self.rx_rp as usize;
            let buf = self.mem.rx_buf + i * RX_BUF;
            let data = unsafe { core::slice::from_raw_parts(buf as *const u8, RX_BUF) };
            self.rx_one(data);
            self.rx_desc_reset(i);
            self.rx_rp = (self.rx_rp + 1) % RX_ENTRIES as u32;
            n += 1;
        }
        if n > 0 {
            fence(Ordering::SeqCst);
            self.w16(PCI_RXBD_IDX, self.rx_rp as u16);
        }
    }

    fn rx_one(&mut self, d: &[u8]) {
        let w = |i: usize| u32::from_le_bytes([d[i * 4], d[i * 4 + 1], d[i * 4 + 2], d[i * 4 + 3]]);
        let (w0, w2) = (w(0), w(2));
        let pkt_len = (w0 & 0x3FFF) as usize;
        let crc_err = w0 & (1 << 14) != 0;
        let icv_err = w0 & (1 << 15) != 0;
        let drv_info = ((w0 >> 16) & 0xF) as usize * 8;
        let shift = ((w0 >> 24) & 3) as usize;
        let phy_status = w0 & (1 << 26) != 0;
        let c2h = w2 & (1 << 28) != 0;
        if c2h || crc_err || icv_err || pkt_len <= 4 {
            return;
        }
        let start = RX_PKT_DESC + drv_info + shift;
        if start + pkt_len > d.len() {
            return;
        }
        let mut signal: i8 = -60;
        if phy_status && drv_info >= 32 {
            let p = &d[RX_PKT_DESC + shift..RX_PKT_DESC + shift + 32];
            signal = if self.chip.model == Rtl8814a { rtl8814a::signal(p, w(3) as u8 & 0x7F) } else { self.rx_power(p) };
        }
        let freq = chan_to_freq(self.channel);
        if self.frames.len() < 256 {
            // the hardware appends the FCS
            self.frames.push_back((d[start..start + pkt_len - 4].to_vec(), signal, freq));
        }
    }

    /// Signal strength from the PHY status (query_phy_status in rtw8821c.c).
    fn rx_power(&self, p: &[u8]) -> i8 {
        let w = |i: usize| u32::from_le_bytes([p[i * 4], p[i * 4 + 1], p[i * 4 + 2], p[i * 4 + 3]]);
        if self.chip.model == Rtl8822b {
            // 8822B: CCK reports path A's power; OFDM both paths'
            let (a, b) = (((w(0) >> 8) & 0xFF) as i32, ((w(0) >> 16) & 0xFF) as i32);
            let pw = if p[0] & 0xF == 0 { a } else { a.max(b) };
            return (pw - 110).clamp(-120, 0) as i8;
        }
        match p[0] & 0xF {
            0 => {
                const LNA0: [i8; 8] = [22, 8, -6, -22, -31, -40, -46, -52];
                const LNA1: [i8; 16] = [10, 6, 2, -2, -6, -10, -14, -17, -20, -24, -28, -31, -34, -37, -40, -44];
                let w3 = w(3);
                let vga = ((w3 >> 8) & 0x1F) as i32;
                let lna = (((w3 >> 23) & 1) << 3 | ((w3 >> 13) & 7)) as usize;
                let gain = if self.efuse.rfe_option == 0 { LNA0.get(lna).copied() } else { LNA1.get(lna).copied() };
                gain.map(|g| (g as i32 - 2 * vga).clamp(-120, 0) as i8).unwrap_or(-120)
            }
            1 => (((w(0) >> 8) & 0xFF) as i32 - 110).clamp(-120, 0) as i8,
            _ => -80,
        }
    }

    // ------------------------------------------------------------ power
    /// The chip's power-on or power-off steps for this host interface.
    fn pwr_table(&self, on: bool) -> &'static [PwrCmd] {
        match (self.chip.model, self.usb.is_some(), on) {
            (Rtl8821c, false, true) => tables8821c::PWR_ON,
            (Rtl8821c, false, false) => tables8821c::PWR_OFF,
            (Rtl8821c, true, true) => tables8821c::PWR_ON_USB,
            (Rtl8821c, true, false) => tables8821c::PWR_OFF_USB,
            (Rtl8822b, false, true) => tables8822b::PWR_ON,
            (Rtl8822b, false, false) => tables8822b::PWR_OFF,
            (Rtl8822b, true, true) => tables8822b::PWR_ON_USB,
            (Rtl8822b, true, false) => tables8822b::PWR_OFF_USB,
            (Rtl8814a, _, true) => tables8814a::PWR_ON_USB,
            (Rtl8814a, _, false) => tables8814a::PWR_OFF_USB,
        }
    }

    fn pwr_seq(&self, seq: &[PwrCmd]) -> Result<(), String> {
        let cut_mask = 1u8 << (self.cut + 1);
        for c in seq {
            if c.cut & cut_mask == 0 {
                continue;
            }
            let off = c.offset as u32;
            match c.cmd {
                1 => self.w8(off, (self.r8(off) & !c.mask) | (c.value & c.mask)),
                2 => {
                    let ok = |me: &Self| (0..20_000).any(|_| {
                        if me.r8(off) & c.mask == c.value & c.mask {
                            return true;
                        }
                        busy_wait_us(50);
                        false
                    });
                    if !ok(self) {
                        if self.usb.is_some() {
                            return Err(format!("power sequence: register {off:#x} never became {:#x}", c.value));
                        }
                        // PCIe: toggle BIT_PFM_WOWL and try once more
                        let v = self.r8(REG_SYS_PW_CTRL);
                        self.w8(REG_SYS_PW_CTRL, v | (1 << 3));
                        self.w8(REG_SYS_PW_CTRL, v & !(1 << 3));
                        if !ok(self) {
                            return Err(format!("power sequence: register {off:#x} never became {:#x}", c.value));
                        }
                    }
                }
                3 => busy_wait_us(if c.value == 0 { c.offset as u64 } else { c.offset as u64 * 1000 }),
                _ => {}
            }
        }
        Ok(())
    }

    fn mac_pre_system_cfg(&self) {
        self.w8(REG_RSV_CTRL, 0);
        if self.usb.is_none() {
            self.set32(REG_HCI_OPT_CTRL, 1 << 8); // USB_SUS_DIS
        }
        self.set32(REG_PAD_CTRL1, (1 << 29) | (1 << 28)); // PAPE / LNAON WL-BT select
        self.clr32(REG_LED_CFG, (1 << 25) | (1 << 26));
        self.set32(REG_GPIO_MUXCFG, 1 << 2); // WLRFE_4_5_EN
        self.clr8(REG_SYS_FUNC_EN, 0x03); // BB off
        self.clr8(REG_RF_CTRL, 0x07); // RF off
        self.clr32(REG_WLRF1, 0x0700_0000);
    }

    fn mac_power_switch(&self, on: bool) -> Result<bool, String> {
        let rpwm_addr = if self.usb.is_some() { RPWM_USB } else { RPWM };
        let rpwm = self.r8(rpwm_addr);
        if self.r16(REG_MCUFW_CTRL) == 0xC078 {
            self.w8(rpwm_addr, (rpwm ^ 0x80) & 0x80);
        }
        // the newer chips also have a flag for it on USB
        let flag = self.usb.is_some() && self.chip.model != Rtl8814a;
        let usb_off = flag && self.r8(REG_SYS_STATUS1 + 1) & 1 != 0;
        let cur = self.r8(REG_CR) != 0xEA && !usb_off;
        if cur == on {
            return Ok(false);
        }
        self.pwr_seq(self.pwr_table(on))?;
        if on && flag {
            self.clr8(REG_SYS_STATUS1 + 1, 1);
        }
        Ok(true)
    }

    fn mac_power_on(&self) -> Result<(), String> {
        self.mac_pre_system_cfg();
        if !self.mac_power_switch(true)? {
            // it was already on (e.g. left on by the firmware): cycle it
            self.mac_power_switch(false)?;
            self.mac_pre_system_cfg();
            self.mac_power_switch(true)?;
        }
        // init system config
        self.set32(REG_CPU_DMEM_CON, (1 << 16) | (1 << 8)); // platform reset off, DDMA on
        self.set8(REG_SYS_FUNC_EN + 1, self.chip.sys_func_en);
        self.w8(REG_CR_EXT + 3, (self.r8(REG_CR_EXT + 3) & 0xF0) | 0x0C);
        let t = self.r32(REG_MCUFW_CTRL);
        if t & (1 << 20) != 0 {
            // boot from flash off: the driver loads the firmware
            self.w32(REG_MCUFW_CTRL, t & !(1 << 20));
            self.clr32(REG_GPIO_MUXCFG, 1 << 19);
        }
        Ok(())
    }

    fn mac_power_off(&self) {
        let _ = self.mac_power_switch(false);
    }

    // ------------------------------------------------------------ firmware
    /// Write `data` into the TX buffer's reserved pages at `page` (through the beacon queue).
    fn write_rsvd_page(&mut self, page: u16, data: &[u8]) -> Result<(), String> {
        let bcn_ctrl = self.r8(REG_BCN_CTRL);
        self.w16(REG_FIFOPAGE_CTRL_2, (page & 0xFFF) | BIT_BCN_VALID_V1);
        let cr1 = self.r8(REG_CR + 1);
        self.w8(REG_CR + 1, cr1 | 0x01); // ENSWBCN
        self.w8(REG_BCN_CTRL, (bcn_ctrl & !BIT_EN_BCN_FUNCTION) | BIT_DIS_TSF_UDT);
        let txq2 = self.usb.is_none().then(|| self.r8(REG_FWHW_TXQ_CTRL + 2));
        if let Some(v) = txq2 {
            self.w8(REG_FWHW_TXQ_CTRL + 2, v & !(1 << 6)); // EN_BCNQ_DL off
        }
        // USB: a transfer that's a whole number of 512-byte packets gets one byte more instead of
        // a zero-length packet (send_firmware_pkt)
        let padded;
        let data = if self.usb.is_some() && (data.len() + TX_PKT_DESC) % 512 == 0 {
            padded = [data, &[0u8][..]].concat();
            &padded[..]
        } else {
            data
        };
        let mut desc = [0u32; 10];
        let bmc = data.len() > 4 && data[4] & 1 != 0;
        desc[0] = (data.len() as u32 & 0xFFFF) | ((self.chip.tx_desc as u32) << 16) | ((bmc as u32) << 24) | (1 << 26) | (1 << 31);
        desc[1] = QSEL_BEACON << 8;
        if self.usb.is_some() {
            desc[0] &= !((1 << 31) | (1 << 24)); // only the size and "last segment"
        } else {
            desc[3] = (1 << 8) | (1 << 10); // USE_RATE, DISDATAFB
            desc[4] = DESC_RATE1M;
            desc[8] = 1 << 15; // EN_HWSEQ
        }
        let ok = self.tx_queue(Q_BCN, &desc, data);
        let valid = ok && self.ready(REG_FIFOPAGE_CTRL_2, BIT_BCN_VALID_V1 as u32, 1);
        self.w16(REG_FIFOPAGE_CTRL_2, self.rsvd_boundary | BIT_BCN_VALID_V1);
        self.w8(REG_BCN_CTRL, bcn_ctrl);
        if let Some(v) = txq2 {
            self.w8(REG_FWHW_TXQ_CTRL + 2, v);
        }
        self.w8(REG_CR + 1, cr1);
        if valid { Ok(()) } else { Err("reserved page write timed out".into()) }
    }

    fn ddma(&self, src: u32, dst: u32, ctrl: u32) -> bool {
        if !self.ready(REG_DDMA_CH0CTRL, BIT_DDMACH0_OWN, 0) {
            return false;
        }
        self.w32(REG_DDMA_CH0SA, src);
        self.w32(REG_DDMA_CH0DA, dst);
        self.w32(REG_DDMA_CH0CTRL, ctrl);
        self.ready(REG_DDMA_CH0CTRL, BIT_DDMACH0_OWN, 0)
    }

    fn fw_section(&mut self, data: &[u8], dst: u32) -> Result<(), String> {
        self.set32(REG_DDMA_CH0CTRL, BIT_DDMACH0_RESET_CHKSUM_STS);
        let mut first = true;
        for (k, chunk) in data.chunks(0x1000).enumerate() {
            self.write_rsvd_page(0, chunk)?;
            let ctrl = BIT_DDMACH0_CHKSUM_EN | BIT_DDMACH0_OWN | (chunk.len() as u32 & 0x3FFFF) | if first { 0 } else { BIT_DDMACH0_CHKSUM_CONT };
            if !self.ddma(OCPBASE_TXBUF + self.chip.tx_desc as u32, dst + k as u32 * 0x1000, ctrl) {
                return Err(format!("firmware DMA to {dst:#x} timed out"));
            }
            first = false;
        }
        let mut ctrl = self.r8(REG_MCUFW_CTRL);
        let imem = dst < OCPBASE_DMEM;
        if self.r32(REG_DDMA_CH0CTRL) & BIT_DDMACH0_CHKSUM_STS != 0 {
            ctrl |= if imem { BIT_IMEM_DW_OK } else { BIT_DMEM_DW_OK };
            ctrl &= !if imem { BIT_IMEM_CHKSUM_OK } else { BIT_DMEM_CHKSUM_OK };
            self.w8(REG_MCUFW_CTRL, ctrl);
            return Err(format!("firmware checksum mismatch at {dst:#x}"));
        }
        ctrl |= if imem { BIT_IMEM_DW_OK | BIT_IMEM_CHKSUM_OK } else { BIT_DMEM_DW_OK | BIT_DMEM_CHKSUM_OK };
        self.w8(REG_MCUFW_CTRL, ctrl);
        Ok(())
    }

    fn download_firmware(&mut self, fw: &[u8]) -> Result<(), String> {
        let le32 = |o: usize| u32::from_le_bytes([fw[o], fw[o + 1], fw[o + 2], fw[o + 3]]);
        let dmem = le32(0x24) as usize + 8;
        let imem = le32(0x30) as usize + 8;
        let emem = if fw[0x18] & 0x10 != 0 { le32(0x34) as usize + 8 } else { 0 };
        if 64 + dmem + imem + emem != fw.len() {
            return Err("firmware file has the wrong size".into());
        }
        let lte = if self.chip.model == Rtl8814a { None } else { self.ltecoex_read(0x38) };
        // CPU off
        self.clr8(REG_SYS_FUNC_EN + 1, 1 << 2);
        self.clr8(REG_RSV_CTRL + 1, 1 << 0);
        // back up the registers the download changes
        let pq1 = self.r8(REG_TXDMA_PQ_MAP + 1);
        self.w8(REG_TXDMA_PQ_MAP + 1, 3 << 6); // HIQ -> high priority
        let cr = self.r8(REG_CR);
        self.w8(REG_CR, BIT_HCI_TXDMA_EN | BIT_TXDMA_EN);
        self.w32(REG_H2CQ_CSR, BIT_H2CQ_FULL);
        let fp1 = self.r16(REG_FIFOPAGE_INFO_1);
        let rqpn2 = self.r32(REG_RQPN_CTRL_2) | BIT_LD_RQPN;
        self.w16(REG_FIFOPAGE_INFO_1, 0x200);
        self.w32(REG_RQPN_CTRL_2, rqpn2);
        let bcn = self.r8(REG_BCN_CTRL);
        self.w8(REG_BCN_CTRL, (bcn & !BIT_EN_BCN_FUNCTION) | BIT_DIS_TSF_UDT);
        // reset the CPU platform
        self.clr8(REG_CPU_DMEM_CON + 2, 1 << 0);
        self.clr8(REG_SYS_CLK_CTRL + 1, 1 << 6);
        self.set8(REG_CPU_DMEM_CON + 2, 1 << 0);
        self.set8(REG_SYS_CLK_CTRL + 1, 1 << 6);
        // download DMEM, IMEM and EMEM
        let v = (self.r16(REG_MCUFW_CTRL) & 0x3800) | BIT_MCUFWDL_EN;
        self.w16(REG_MCUFW_CTRL, v);
        let res = (|| {
            self.fw_section(&fw[64..64 + dmem], le32(0x20) & !(1 << 31))?;
            self.fw_section(&fw[64 + dmem..64 + dmem + imem], le32(0x3C) & !(1 << 31))?;
            if emem > 0 {
                self.fw_section(&fw[64 + dmem + imem..], le32(0x38) & !(1 << 31))?;
            }
            Ok::<(), String>(())
        })();
        if let Err(e) = res {
            self.clr8(REG_MCUFW_CTRL, 1);
            self.set8(REG_SYS_FUNC_EN + 1, 1 << 2);
            return Err(e);
        }
        // restore
        self.w8(REG_TXDMA_PQ_MAP + 1, pq1);
        self.w8(REG_CR, cr);
        self.w32(REG_H2CQ_CSR, BIT_H2CQ_FULL);
        self.w16(REG_FIFOPAGE_INFO_1, fp1);
        self.w32(REG_RQPN_CTRL_2, rqpn2);
        self.w8(REG_BCN_CTRL, bcn);
        // end of download: mark it ready if both checksums passed
        self.w32(REG_TXDMA_STATUS, 1 << 2);
        let c = self.r16(REG_MCUFW_CTRL);
        if c & BIT_CHECK_SUM_OK == BIT_CHECK_SUM_OK {
            self.w16(REG_MCUFW_CTRL, (c | BIT_FW_DW_RDY) & !BIT_MCUFWDL_EN);
        }
        // CPU on
        self.set8(REG_RSV_CTRL + 1, 1 << 0);
        self.set8(REG_SYS_FUNC_EN + 1, 1 << 2);
        if let Some(v) = lte {
            self.ltecoex_write(0x38, v);
        }
        // wait for the firmware to start
        let mut ready = false;
        for _ in 0..50 {
            if self.r32(REG_MCUFW_CTRL) & FW_READY_MASK == FW_READY {
                ready = true;
                break;
            }
            busy_wait_us(1000);
        }
        if !ready {
            let key = self.r32(REG_FW_DBG7) & 0xFFFF_FF00;
            return Err(format!("firmware didn't start (MCUFW_CTRL {:#06x}{})", self.r32(REG_MCUFW_CTRL), if key == 0xFAAA_AA00 { ", invalid key" } else { "" }));
        }
        self.hci_setup();
        self.h2c_box = 0;
        self.h2c_seq = 0;
        if self.usb.is_none() {
            // PCIe 8821C: let the firmware recover the Bluetooth function
            self.h2c_cmd([0xD1, 0x01, 0, 0, 0, 0, 0, 0]);
        }
        Ok(())
    }

    // ------------------------------------------------------------ host to card commands
    /// A short command through the H2C mailboxes.
    fn h2c_cmd(&mut self, cmd: [u8; 8]) -> bool {
        let b = self.h2c_box as u32;
        let mut free = false;
        for _ in 0..30 {
            if (self.r8(REG_HMETFR) >> b) & 1 == 0 {
                free = true;
                break;
            }
            busy_wait_us(100);
        }
        if !free {
            crate::klog!("{}: H2C mailbox {b} busy", self.tag);
            return false;
        }
        self.w32(REG_HMEBOX0_EX + b * 4, u32::from_le_bytes([cmd[4], cmd[5], cmd[6], cmd[7]]));
        self.w32(REG_HMEBOX0 + b * 4, u32::from_le_bytes([cmd[0], cmd[1], cmd[2], cmd[3]]));
        self.h2c_box = (self.h2c_box + 1) % 4;
        true
    }

    /// A 32-byte command packet through the H2C queue.
    fn h2c_pkt(&mut self, sub_id: u16, body: &[u8]) -> bool {
        let mut p = [0u8; 32];
        let w0 = 0x01 | (0xFF << 8) | ((sub_id as u32) << 16);
        p[0..4].copy_from_slice(&w0.to_le_bytes());
        let w1 = (8 + body.len() as u32) | ((self.h2c_seq as u32) << 16);
        p[4..8].copy_from_slice(&w1.to_le_bytes());
        p[8..8 + body.len()].copy_from_slice(body);
        self.h2c_seq = self.h2c_seq.wrapping_add(1);
        let mut desc = [0u32; 10];
        desc[0] = 32;
        desc[1] = QSEL_H2C << 8;
        self.tx_queue(Q_H2C, &desc, &p)
    }

    // ------------------------------------------------------------ efuse
    fn read_efuse(&mut self) -> Result<(), String> {
        let old = self.chip.model == Rtl8814a;
        if old {
            self.efuse_access(true);
        }
        // WiFi efuse bank, 2.5 V LDO off
        self.w32_mask(REG_LDO_EFUSE_CTRL, (1 << 8) | (1 << 9), 0);
        if !old {
            self.clr8(REG_LDO_EFUSE_CTRL + 3, 1 << 7);
        }
        let (phys_size, log_size) = (self.chip.efuse_phys, self.chip.efuse_log);
        let mut phy = vec![0u8; phys_size];
        let mut ctl = self.r32(REG_EFUSE_CTRL);
        for (addr, b) in phy.iter_mut().enumerate() {
            ctl &= !(0xFF | (0x3FF << 8));
            ctl |= (addr as u32 & 0x3FF) << 8;
            self.w32(REG_EFUSE_CTRL, ctl & !(1 << 31));
            let mut n = 0;
            loop {
                busy_wait_us(1);
                ctl = self.r32(REG_EFUSE_CTRL);
                if ctl & (1 << 31) != 0 {
                    break;
                }
                n += 1;
                if n > 100_000 {
                    return Err("efuse read timed out".into());
                }
            }
            *b = ctl as u8;
        }
        if old {
            self.efuse_access(false);
        }
        // physical -> logical map (without the protected bytes at the end)
        let end = phys_size - self.chip.efuse_protected;
        let mut log = vec![0xFFu8; log_size];
        let mut i = 0usize;
        while i + 1 < end {
            let (h1, h2) = (phy[i], phy[i + 1]);
            if h1 == 0xFF || (h1 & 0x1F == 0x0F && h2 == 0xFF) {
                break;
            }
            let (blk, word_en) = if h1 & 0x1F == 0x0F {
                i += 2;
                ((((h2 & 0xF0) >> 1) | ((h1 >> 5) & 7)) as usize, h2 & 0xF)
            } else {
                i += 1;
                (((h1 & 0xF0) >> 4) as usize, h1 & 0xF)
            };
            for k in 0..4 {
                if word_en & (1 << k) != 0 {
                    continue;
                }
                let li = (blk << 3) + (k << 1);
                if i + 1 > end.min(phys_size - 1) || li + 1 >= log_size {
                    return Err("efuse map is corrupt".into());
                }
                log[li] = phy[i];
                log[li + 1] = phy[i + 1];
                i += 2;
            }
        }
        let usb = self.usb.is_some();
        let c21 = self.chip.model == Rtl8821c;
        let e = &mut self.efuse;
        if c21 {
            e.rfe_option = log[0xCA] & 0x1F;
            e.pkg_type = (log[0xCA] >> 5) & 1;
        } else {
            e.rfe_option = log[0xCA];
            e.pkg_type = 0;
        }
        if old {
            if e.rfe_option & 0x80 != 0 {
                e.rfe_option = 1; // not programmed: the usual USB design
            }
            e.antennas = if matches!(log[0xC9], 0xFF | 0xEE) { 3 } else { 2 };
        }
        e.rf_board_option = log[0xC1];
        e.crystal_cap = log[0xB9];
        e.bt_setting = log[0xC3];
        e.tx_bb_swing_2g = log[0xC6];
        e.tx_bb_swing_5g = log[0xC7];
        // the MAC address: PCIe and USB keep it in different places
        let mac_at = if usb { self.chip.mac_at_usb } else { 0xD0 };
        e.mac.copy_from_slice(&log[mac_at..mac_at + 6]);
        e.rfe_btg = c21 && matches!(e.rfe_option, 0x2 | 0x4 | 0x7 | 0xA | 0xC | 0xF);
        // power tables, 42 bytes per path from 0x10 (the 8821C uses path B's 2.4 GHz data on
        // RFE types 2 and 4)
        for path in 0..self.chip.paths.max(2) as usize {
            let a = 0x10 + 42 * path;
            let src2g = if c21 && path == 0 && matches!(e.rfe_option, 2 | 4) { a + 42 } else { a };
            e.pwr_2g[path].copy_from_slice(&log[src2g..src2g + 18]);
            e.pwr_5g[path].copy_from_slice(&log[a + 18..a + 42]);
        }
        // defaults for unprogrammed fields
        if e.crystal_cap == 0xFF {
            e.crystal_cap = if old { 0x20 } else { 0 };
        }
        if e.rf_board_option == 0xFF {
            e.rf_board_option = 0;
        }
        if e.tx_bb_swing_2g == 0xFF {
            e.tx_bb_swing_2g = 0;
        }
        if e.tx_bb_swing_5g == 0xFF {
            e.tx_bb_swing_5g = 0;
        }
        e.share_ant = e.bt_setting & 1 != 0;
        if e.mac.iter().all(|&b| b == 0xFF) || e.mac.iter().all(|&b| b == 0) || e.mac[0] & 1 != 0 {
            let mut m = [0u8; 6];
            crate::net::rng::fill(&mut m);
            m[0] = (m[0] & 0xFE) | 0x02;
            e.mac = m;
            crate::klog!("rtw88: efuse has no MAC address, using a random one");
        }
        Ok(())
    }

    // ------------------------------------------------------------ MAC init (after firmware)
    fn mac_init(&mut self) -> Result<(), String> {
        // TX DMA queue mapping: which DMA queue each traffic class uses (txdma_queue_mapping)
        let row = self.hci_row();
        let m = self.chip.rqpn[row];
        let map = (m[5] as u16) << 14 | (m[4] as u16) << 12 | (m[3] as u16) << 10 | (m[2] as u16) << 8 | (m[1] as u16) << 6 | (m[0] as u16) << 4;
        self.w16(REG_TXDMA_PQ_MAP, map);
        self.w8(REG_CR, 0);
        self.w8(REG_CR, MAC_TRX_ENABLE);
        self.w32(REG_H2CQ_CSR, BIT_H2CQ_FULL);
        if self.usb.is_some() {
            self.set8(REG_TXDMA_PQ_MAP, 1 << 0); // RXDMA_ARBBW_EN
        }
        // FIFO pages of 128 bytes; 52 reserved at the top
        let txff = self.chip.txff_pages;
        let rsvd = 8 + 24 + 8 + 8 + 4;
        let boundary = txff - rsvd;
        self.rsvd_boundary = boundary;
        let h2cq_page = txff - 4 - 8;
        let [hq, nq, lq, exq, gapq] = self.chip.pages[row];
        let pubq = boundary - hq - nq - lq - exq - gapq;
        self.w16(REG_FIFOPAGE_INFO_1, hq);
        self.w16(REG_FIFOPAGE_INFO_2, lq);
        self.w16(REG_FIFOPAGE_INFO_3, nq);
        self.w16(REG_FIFOPAGE_INFO_4, exq);
        self.w16(REG_FIFOPAGE_INFO_5, pubq);
        self.set32(REG_RQPN_CTRL_2, BIT_LD_RQPN);
        self.w16(REG_FIFOPAGE_CTRL_2, boundary);
        self.set8(REG_FWHW_TXQ_CTRL + 2, 1 << 4);
        self.w16(REG_BCNQ_BDNY_V1, boundary);
        self.w16(REG_FIFOPAGE_CTRL_2 + 2, boundary);
        self.w16(REG_BCNQ1_BDNY_V1, boundary);
        self.w32(REG_RXFF_BNDY, self.chip.rxff_size - 256 - 1);
        if self.usb.is_some() {
            // descriptors per USB TX aggregate (usb_tx_agg_desc_num)
            self.w8_mask(REG_AUTO_LLT_V1, 0xF0, 3);
            self.w8(REG_AUTO_LLT_V1 + 3, 3);
            self.set8(REG_TXDMA_OFFSET_CHK + 1, 1 << 1);
        }
        self.set8(REG_AUTO_LLT_V1, 1 << 0);
        if !self.ready(REG_AUTO_LLT_V1, 1, 0) {
            return Err("link list table init timed out".into());
        }
        self.w8(REG_CR + 3, 0);
        // H2C queue in the reserved pages
        let addr = (h2cq_page as u32) << 7;
        let size = 8u32 << 7;
        self.w32(REG_H2C_HEAD, (self.r32(REG_H2C_HEAD) & 0xFFFC_0000) | addr);
        self.w32(REG_H2C_READ_ADDR, (self.r32(REG_H2C_READ_ADDR) & 0xFFFC_0000) | addr);
        self.w32(REG_H2C_TAIL, (self.r32(REG_H2C_TAIL) & 0xFFFC_0000) | (addr + size));
        self.w8(REG_H2C_INFO, (self.r8(REG_H2C_INFO) & 0xFC) | 0x01);
        self.w8(REG_H2C_INFO, (self.r8(REG_H2C_INFO) & 0xFB) | 0x04);
        self.w8(REG_TXDMA_OFFSET_CHK + 1, (self.r8(REG_TXDMA_OFFSET_CHK + 1) & 0x7F) | 0x80);
        let wp = self.r32(REG_H2C_PKT_WRITEADDR) & 0x3FFFF;
        let rp = self.r32(REG_H2C_PKT_READADDR) & 0x3FFFF;
        let free = if wp >= rp { size - (wp - rp) } else { rp - wp };
        if free != size {
            crate::klog!("{}: H2C queue mismatch (free {free} of {size})", self.tag);
        }
        if self.chip.model == Rtl8814a {
            self.mac_init_8814a();
        } else {
            self.mac_init_new();
        }
        // driver info (PHY status) in front of received frames
        self.w8(REG_RX_DRVINFO_SZ, 4);
        self.w8(REG_TRXFF_BNDY + 1, (self.r8(REG_TRXFF_BNDY + 1) & 0xF0) | 0x0F);
        self.set32(REG_RCR, BIT_APP_PHYSTS);
        self.clr32(REG_WMAC_OPTION_FUNCTION + 4, (1 << 8) | (1 << 9));
        if let Some(u) = &self.usb {
            // interface: RX DMA bursts sized for the bus speed (rtw_usb_init_burst_pkt_len)
            let burst = match u.link.speed {
                4.. => 0,  // SuperSpeed: 1024
                3 => 1,    // high speed: 512
                _ => 2,    // full speed: 64
            };
            self.w8(REG_RXDMA_MODE, (3 << 2) | (1 << 1) | (burst << 4));
            self.w16(REG_TXDMA_OFFSET_CHK, self.r16(REG_TXDMA_OFFSET_CHK) | (1 << 9)); // DROP_DATA_EN
            // RX aggregation as Linux leaves it while idle: one frame per transfer
            self.set8(REG_TXDMA_PQ_MAP, 1 << 2); // RXDMA_AGG_EN
            self.clr8(REG_RXDMA_AGG_PG_TH + 3, 1 << 7);
            self.w16(REG_RXDMA_AGG_PG_TH, 1 << 8);
        }
        Ok(())
    }

    /// rtw8821c_mac_init / rtw8822b_mac_init: protocol, EDCA, beacon and WMAC configuration.
    fn mac_init_new(&self) {
        let b = self.chip.model == Rtl8822b;
        if b {
            self.clr8(REG_SW_AMPDU_BURST_MODE_CTRL, 1 << 6); // PRE_TX_CMD
        }
        self.w8(REG_AMPDU_MAX_TIME_V1, 0x70);
        self.set8(REG_TX_HANG_CTRL, 1 << 2);
        if !b {
            let pre = 0x1E4u16 | (1 << 11);
            self.w8(REG_PRECNT_CTRL, pre as u8);
            self.w8(REG_PRECNT_CTRL + 1, (pre >> 8) as u8);
        }
        self.w32(REG_PROT_MODE_CTRL, 0xFF | (0x08 << 8) | (0x20 << 16) | (0x20 << 24));
        self.w16(REG_BAR_MODE_CTRL + 2, 0x01 | (0x08 << 8));
        self.w8(REG_FAST_EDCA_VOVI, 6);
        self.w8(REG_FAST_EDCA_VOVI + 2, 6);
        self.w8(REG_FAST_EDCA_BEBK, 6);
        self.w8(REG_FAST_EDCA_BEBK + 2, 6);
        if !b {
            self.set8(REG_INIRTS_RATE_SEL, 1 << 5);
        }
        self.clr8(REG_TIMER0_SRC_SEL, 0x70);
        self.w16(REG_TXPAUSE, 0);
        self.w8(REG_SLOT, 0x09);
        self.w8(REG_PIFS, 0x19);
        self.w32(REG_SIFS, 0x0A | (0x0E << 8) | (0x10 << 16) | (0x10 << 24));
        self.w16(REG_EDCA_VO_PARAM + 2, 0x186);
        self.w16(REG_EDCA_VI_PARAM + 2, 0x3BC);
        self.w32(REG_RD_NAV_NXT, 0x05 | (0x1B << 16));
        self.w16(REG_RXTSF_OFFSET_CCK, 0x30 | (0x30 << 8));
        self.set8(REG_BCN_CTRL, BIT_EN_BCN_FUNCTION);
        self.w32(REG_TBTT_PROHIBIT, 0x04 | (0x064 << 8));
        self.w8(REG_DRVERLYINT, 0x04);
        self.w8(REG_BCNDMATIM, 0x02);
        self.clr8(REG_TX_PTCL_CTRL + 1, 1 << 4);
        self.w16(REG_RXFLTMAP0, 0xFFFF);
        self.w16(REG_RXFLTMAP1, 0x0FFF);
        self.w16(REG_RXFLTMAP2, 0xFFFF);
        self.w32(REG_RCR, 0xE400_220E);
        self.w8(REG_RX_PKT_LIMIT, (12288 >> 9) as u8);
        self.w8(REG_TCR + 2, 0x30);
        self.w8(REG_TCR + 1, 0x30);
        if !b {
            self.w8(REG_ACKTO_CCK, 0x40);
            self.set8(REG_WMAC_TRXPTCL_CTL_H, 1 << 1);
        }
        self.set8(REG_SND_PTCL_CTRL, 1 << 6);
        self.w32(REG_WMAC_OPTION_FUNCTION + 8, 0xB081_0041);
        self.w8(REG_WMAC_OPTION_FUNCTION + 4, 0x98);
    }

    // ------------------------------------------------------------ PHY
    /// Run a register table with Realtek's if / else-if / else conditions.
    fn load_table(&self, t: &[u32], mut cfg: impl FnMut(&Self, u32, u32)) {
        // conditions this card matches: cut, package, PCIe, RFE type
        let cut = if self.cut == 0 { 15 } else { self.cut as u32 };
        let pkg = if self.efuse.pkg_type == 0 { 15 } else { self.efuse.pkg_type as u32 };
        let rfe = self.efuse.rfe_option as u32;
        let intf = if self.usb.is_some() { 2 } else { 1 };
        let matches = |c: u32| {
            let (c_rfe, c_intf, c_pkg, c_cut) = (c & 0xFF, (c >> 8) & 0xF, (c >> 12) & 0xF, (c >> 24) & 0xF);
            (c_cut == 0 || c_cut == cut) && (c_pkg == 0 || c_pkg == pkg) && (c_intf == 0 || c_intf == intf) && c_rfe == rfe
        };
        let (mut is_matched, mut is_skipped) = (true, false);
        let mut pos = 0u32;
        for pair in t.chunks_exact(2) {
            let (a, d) = (pair[0], pair[1]);
            if a & (1 << 31) != 0 {
                match (a >> 28) & 3 {
                    3 => {
                        is_matched = true;
                        is_skipped = false;
                    }
                    2 => is_matched = !is_skipped,
                    _ => pos = a,
                }
            } else if a & (1 << 30) != 0 {
                if !is_skipped {
                    is_matched = matches(pos);
                    is_skipped = is_matched;
                } else {
                    is_matched = false;
                }
            } else if is_matched {
                cfg(self, a, d);
            }
        }
    }

    fn phy_set_param(&mut self) {
        match self.chip.model {
            Rtl8821c => {}
            Rtl8822b => return self.phy_set_param_8822b(),
            Rtl8814a => return self.phy_set_param_8814a(),
        }
        // power on the baseband and radio
        let mut v = self.r8(REG_SYS_FUNC_EN) | (1 << 6);
        self.w8(REG_SYS_FUNC_EN, v);
        v |= 0x03;
        self.w8(REG_SYS_FUNC_EN, v);
        v &= !0x03;
        self.w8(REG_SYS_FUNC_EN, v);
        v |= 0x03;
        self.w8(REG_SYS_FUNC_EN, v);
        self.w8(REG_RF_CTRL, 0x07);
        busy_wait_us(10);
        self.w8(REG_WLRF1 + 3, 0x07);
        busy_wait_us(10);
        self.clr32(REG_RXPSEL, (1 << 28) | (1 << 29));
        // register tables
        self.load_table(tables8821c::MAC, |c, a, d| c.w8(a, d as u8));
        self.load_table(tables8821c::BB, |c, a, d| match a {
            0xFE => busy_wait_us(50_000),
            0xFD => busy_wait_us(5_000),
            0xFC => busy_wait_us(1_000),
            0xFB => busy_wait_us(50),
            0xFA => busy_wait_us(5),
            0xF9 => busy_wait_us(1),
            _ => c.w32(a, d),
        });
        self.load_table(tables8821c::AGC, |c, a, d| c.w32(a, d));
        if matches!(self.efuse.rfe_option, 2 | 4) {
            self.load_table(tables8821c::AGC_BTG_TYPE2, |c, a, d| c.w32(a, d));
        }
        self.load_table(tables8821c::RF_A, |c, a, d| match a {
            0xFFE => busy_wait_us(50_000),
            0xFE => busy_wait_us(100),
            _ => {
                c.write_rf(a, RFREG_MASK, d);
                busy_wait_us(1);
            }
        });
        // crystal calibration
        let cap = (self.efuse.crystal_cap & 0x3F) as u32;
        self.w32_mask(REG_AFE_CTRL1, 0x7E00_0000, cap);
        self.w32_mask(REG_AFE_PLL_CTRL, 0x7E, cap);
        self.w32_mask(REG_CCK0_FAREPORT, (1 << 18) | (1 << 22), 0);
        self.set32(REG_RXPSEL, (1 << 28) | (1 << 29));
        self.ch_param = [self.r32(REG_TXSF2), self.r32(REG_TXSF6), self.r32(REG_TXFILTER)];
        self.beamforming_off();
    }

    // ------------------------------------------------------------ Bluetooth coexistence
    fn coex_rfe(&mut self) {
        let mut c = CoexRfe { polarity_inverse: false, switch_exist: true, wlg_at_btg: false };
        match self.efuse.rfe_option {
            2 | 10 | 7 | 15 => c.wlg_at_btg = true,
            3 | 11 => c.polarity_inverse = true,
            4 | 12 => {
                c.wlg_at_btg = true;
                c.polarity_inverse = true;
            }
            5 | 13 | 6 | 14 => c.switch_exist = false,
            _ => {}
        }
        self.coex = c;
    }

    /// Antenna switch through the baseband (rtw8821c_coex_cfg_ant_switch, BBSW / PTA cases).
    fn coex_ant_switch(&self, mut pos: u8) {
        if !self.coex.switch_exist {
            return;
        }
        const TO_BT: u8 = 0;
        const TO_WLG: u8 = 1;
        const TO_WLA: u8 = 2;
        const TO_WLG_BT: u8 = 4;
        if self.coex.wlg_at_btg {
            pos = if self.coex.polarity_inverse { TO_WLA } else { TO_WLG_BT };
        }
        let inv = self.coex.polarity_inverse;
        self.clr32(REG_LED_CFG, 1 << 23); // DPDT_SEL_EN off
        self.set32(REG_LED_CFG, 1 << 24); // DPDT_WL_SEL
        self.w8_mask(REG_RFE_CTRL8, 0xFF, 0x77); // DPDT on RFE_ctrl 8 and 9
        let val = match pos {
            TO_WLG_BT if !matches!(self.efuse.rfe_option, 2 | 4) => 0x3,
            TO_WLG_BT | TO_WLG => if inv { 0x1 } else { 0x2 },
            TO_BT | TO_WLA => if inv { 0x2 } else { 0x1 },
            _ => if inv { 0x2 } else { 0x1 },
        };
        self.w32_mask(REG_RFE_CTRL8, 0xF000_0000, val);
        self.set8(0x67, (1 << 5) | (1 << 4)); // control type: not BT
    }

    /// Give the antenna to Wi-Fi (rtw_coex_power_on_setting, then rtw_coex_init_hw_config for
    /// Wi-Fi alone): GH.OS.T has no Bluetooth stack yet.
    fn coex_wifi_only(&mut self) {
        if self.chip.model == Rtl8814a {
            return self.coex_8814a();
        }
        let b = self.chip.model == Rtl8822b;
        if !b {
            self.coex_rfe();
        }
        // power-on setting
        self.set8(REG_SYS_FUNC_EN, 0x03);
        if b {
            self.coex_front_end_8822b();
        }
        let bluetooth = self.r16(REG_WIFI_BT_INFO) & 1 << 1 != 0; // the scoreboard: Bluetooth is on
        self.coex_table();
        self.w8(0xFF1A, 0);
        // gnt debug pins off
        self.clr32(REG_PAD_CTRL1, (1 << 20) | (1 << 24) | (1 << 15));
        self.clr32(REG_GPIO_MUXCFG, 1 << 19);
        self.clr32(REG_SYS_SDIO_CTRL, if b { 1 << 27 } else { (1 << 18) | (1 << 27) });
        // init hw config
        self.h2c_cmd([0x69, 0x0C, 0x01, 0, 0, 0, 0, 0]); // no longer Wi-Fi slots for Bluetooth
        self.set8(REG_BCN_CTRL, BIT_EN_BCN_FUNCTION);
        self.w8_mask(REG_BT_TDMA_TIME, 0x3F, 0x5);
        self.w8(REG_BT_STAT_CTRL, 0x1);
        self.set32(REG_GPIO_MUXCFG, (1 << 5) | (1 << 9)); // PTA
        self.set8(REG_QUEUE_CTRL, 1 << 4);
        self.clr8(REG_QUEUE_CTRL, 1 << 5);
        self.w16(REG_BT_COEX_V2, self.r16(REG_BT_COEX_V2) | (1 << 12));
        // Wi-Fi responses and beacons are high priority
        self.w8_mask(REG_BT_COEX_TABLE_H, 1 << 3, 1);
        self.w8_mask(REG_BT_COEX_TABLE_H, 1 << 4, 1);
        self.w8_mask(REG_BT_COEX_TABLE_H + 3, 1 << 3, 1);
        // grants: BT low, Wi-Fi high, path owned by Wi-Fi
        self.ltecoex_mask(0x38, 0xC000, 1);
        self.ltecoex_mask(0x38, 0x0C00, 1);
        self.ltecoex_mask(0x38, 0x3000, 3);
        self.ltecoex_mask(0x38, 0x0300, 3);
        self.set8(REG_SYS_SDIO_CTRL + 3, 1 << 2);
        // scoreboard: Wi-Fi active and on (and an external front end)
        if b {
            self.coex_ant_switch_8822b();
            self.w16(REG_WIFI_BT_INFO, 0x8003 | self.external_front_end());
        } else {
            self.coex_ant_switch(1);
            self.w16(REG_WIFI_BT_INFO, 0x8003);
        }
        self.coex_table();
        if self.efuse.share_ant {
            self.h2c_cmd([0x60, 0, 0, 0, 0, 0, 0, 0]); // no time slots for Bluetooth
        }
        if bluetooth {
            self.h2c_cmd([0x61, 0x01, 0, 0, 0, 0, 0, 0]); // ask for its state, as Linux does
        }
    }

    /// Priorities between Wi-Fi and Bluetooth when they share an antenna.
    fn coex_table(&self) {
        if self.efuse.share_ant {
            self.w32(REG_BT_COEX_TABLE0, 0x5555_5555);
            self.w32(REG_BT_COEX_TABLE1, 0x5555_5555);
            self.w32(REG_BT_COEX_BRK_TABLE, 0xF0FF_FFFF);
        }
    }

    /// rtw_bf_phy_init and the grouping bitmap: multi-user beamforming at its defaults (off).
    fn beamforming_off(&self) {
        let v = self.r32(REG_MU_TX_CTL);
        self.w32(REG_MU_TX_CTL, (v & !((0xF << 12) | (1 << 7) | 0x3F)) | (1 << 16) | (0xA << 12));
        self.w8(REG_WMAC_MU_BF_OPTION, 0x70);
        self.w16(REG_WMAC_MU_BF_CTL, 0);
        self.set32(REG_TXBF_CTRL, 1 << 30);
        self.w8(REG_NDPA_OPT_CTRL, 0x10);
        self.w32_mask(REG_BBPSF_CTRL, 0x3F << 24, DESC_RATE6M);
        self.w32(0x1C94, 0xAFFF_AFFF);
    }

    // ------------------------------------------------------------ channels
    fn set_channel(&mut self, ch: u8) {
        match self.chip.model {
            Rtl8821c => {}
            Rtl8822b => return self.set_channel_8822b(ch),
            Rtl8814a => return self.set_channel_8814a(ch),
        }
        self.channel = ch;
        let g2 = ch <= 14;
        // baseband
        if g2 {
            self.w32_mask(REG_RXPSEL, 1 << 28, 1);
            self.w32_mask(REG_CCK_CHECK, 1 << 7, 0);
            self.w32_mask(REG_ENTXCCK, 1 << 18, 0);
            self.w32_mask(REG_RXCCAMSK, 0xFC00, 15);
            self.w32_mask(REG_TXSCALE_A, 0xF00, 0);
            self.w32_mask(REG_CLKTRK, 0x1FFE_0000, 0x96A);
            if ch == 14 {
                self.w32(REG_TXSF2, 0x0000_B81C);
                self.w32_mask(REG_TXSF6, 0xFFFF, 0x0000);
                self.w32(REG_TXFILTER, 0x0000_3667);
            } else {
                self.w32(REG_TXSF2, self.ch_param[0]);
                self.w32_mask(REG_TXSF6, 0xFFFF, self.ch_param[1] & 0xFFFF);
                self.w32(REG_TXFILTER, self.ch_param[2]);
            }
        } else {
            self.w32_mask(REG_ENTXCCK, 1 << 18, 1);
            self.w32_mask(REG_CCK_CHECK, 1 << 7, 1);
            self.w32_mask(REG_RXPSEL, 1 << 28, 0);
            self.w32_mask(REG_RXCCAMSK, 0xFC00, 15);
            let scale = match ch {
                36..=64 => 1,
                100..=144 => 2,
                _ => 3,
            };
            self.w32_mask(REG_TXSCALE_A, 0xF00, scale);
            let trk = match ch {
                36..=48 => 0x494,
                52..=64 => 0x453,
                100..=116 => 0x452,
                _ => 0x412,
            };
            self.w32_mask(REG_CLKTRK, 0x1FFE_0000, trk);
        }
        // 20 MHz
        let v = (self.r32(REG_ADCCLK) & 0xFFCF_FC00) | 0x1001_0000;
        self.w32(REG_ADCCLK, v);
        self.w32_mask(REG_ADC160, 1 << 30, 1);
        // baseband swing from the efuse
        let swing = if g2 { self.efuse.tx_bb_swing_2g } else { self.efuse.tx_bb_swing_5g };
        let swing = if swing > 9 { 0 } else { swing };
        self.w32_mask(REG_TXSCALE_A, 0xFFE0_0000, [0x200, 0x16A, 0x101, 0x0B6][(swing / 3) as usize]);
        self.set_channel_mac(g2);
        // radio
        let mut rf18 = self.read_rf(0x18, RFREG_MASK);
        rf18 &= !((1 << 16) | (1 << 9) | (1 << 8) | 0xFF | (1 << 18) | (1 << 17) | (1 << 11) | (1 << 10));
        if !g2 {
            rf18 |= (1 << 16) | (1 << 8);
        }
        rf18 |= ch as u32;
        if (100..=140).contains(&ch) {
            rf18 |= 1 << 17;
        } else if ch > 140 {
            rf18 |= 1 << 18;
        }
        rf18 |= (1 << 11) | (1 << 10); // 20 MHz
        if g2 {
            self.switch_rf_set(if self.efuse.rfe_btg { 0 } else { 1 });
            self.write_rf(0xDF, 1 << 6, 1);
            self.write_rf(0x64, 0xF, 0xF);
        } else {
            self.switch_rf_set(2);
            self.write_rf(0xDF, 1 << 6, 0);
        }
        self.write_rf(0x18, RFREG_MASK, rf18);
        self.write_rf(0xB8, 1 << 19, 0);
        self.write_rf(0xB8, 1 << 19, 1);
        // RX DFIR for 20 MHz
        self.w32_mask(REG_ACBB0, (1 << 29) | (1 << 28), 0x2);
        self.w32_mask(REG_ACBBRXFIR, (1 << 29) | (1 << 28), 0x2);
        self.w32_mask(REG_TXDFIR, 1 << 31, 0x1);
        self.w32_mask(REG_CHFIR, 1 << 31, 0x0);
        self.set_tx_power(ch);
    }

    /// rtw_set_channel_mac (20 MHz).
    fn set_channel_mac(&self, g2: bool) {
        self.w8(REG_DATA_SC, 0);
        self.clr32(REG_WMAC_TRXPTCL_CTL, (1 << 7) | (1 << 8));
        self.clr32(REG_AFE_CTRL1, (1 << 20) | (1 << 21)); // MAC clock: 80 MHz
        self.w8(REG_USTIME_TSF, 80);
        self.w8(REG_USTIME_EDCA, 80);
        if g2 {
            self.clr8(REG_CCK_CHECK, 1 << 7);
        } else {
            self.set8(REG_CCK_CHECK, 1 << 7);
        }
    }

    /// rtw8821c_switch_rf_set: 0 = BTG, 1 = WLG, 2 = WLA.
    fn switch_rf_set(&self, set: u8) {
        self.set32(REG_DMEM_CTRL, 1 << 16);
        self.set32(REG_ANAPAR_SYS_CTRL, 1 << 26);
        let mut reg = self.r32(REG_RFECTL);
        const BTG: u32 = 1 << 16;
        const CTRL: u32 = 1 << 18;
        const WL: u32 = (1 << 20) | (1 << 22);
        const WLG: u32 = 1 << 21;
        const WLA: u32 = 1 << 23;
        match set {
            0 => {
                reg |= BTG;
                reg &= !(CTRL | WL | WLG | WLA);
                self.w32_mask(REG_ENRXCCA, 0xFF_0000, 0x0E);
                self.w32_mask(REG_ENTXCCK, 0xFFFF, 0xFC84);
            }
            1 => {
                reg |= WL | WLG;
                reg &= !(BTG | CTRL | WLA);
                self.w32_mask(REG_ENRXCCA, 0xFF_0000, 0x12);
                self.w32_mask(REG_ENTXCCK, 0xFFFF, 0x7532);
            }
            _ => {
                reg |= WL | WLA;
                reg &= !(BTG | CTRL | WLG);
            }
        }
        self.w32(REG_RFECTL, reg);
    }

    /// TX power of a rate from the efuse calibration (rtw_phy_get_*_tx_power_index).
    fn tx_power(&self, path: usize, ch: u8, rate: u8) -> u8 {
        let group = channel_group(ch);
        let nib = |b: u8, hi: bool| -> i32 {
            let v = if hi { b >> 4 } else { b & 0xF } as i32;
            if v & 0x8 != 0 { v - 16 } else { v }
        };
        let base_or = |v: u8| if v == 0xFF { 0x20 } else { v as i32 };
        let (p2, p5) = (&self.efuse.pwr_2g[path], &self.efuse.pwr_5g[path]);
        let ofdm = (0x04..=0x0B).contains(&rate);
        // rates with two streams (MCS 8-15, VHT with NSS 2) have one more correction
        let two = (0x14..=0x1B).contains(&rate) || (0x36..=0x3F).contains(&rate);
        let more = if !two { 0 } else { nib(if ch > 14 { p5[15] } else { p2[12] }, false) };
        let p = more + if ch > 14 {
            base_or(p5[group.min(13)]) + nib(p5[14], !ofdm)
        } else if rate <= 0x03 {
            base_or(p2[group.min(5)])
        } else {
            base_or(p2[6 + group.min(4)]) + nib(p2[11], !ofdm)
        };
        p.clamp(0, 0x3F) as u8
    }

    fn set_tx_power(&self, ch: u8) {
        for path in 0..self.paths as usize {
            // path A's TX AGC table at 0x1D00, path B's at 0x1D80
            let base = REG_TXAGC_BASE + path as u32 * 0x80;
            let cck = if ch > 14 { 0x04 } else { 0x00 };
            let (mcs, vht) = if self.chip.paths > 1 { (0x1B, 0x3F) } else { (0x13, 0x35) };
            let rates = (cck..=mcs).chain(0x2C..=vht);
            let mut acc = 0u32;
            for rate in rates {
                acc |= (self.tx_power(path, ch, rate) as u32) << ((rate & 3) * 8);
                if rate & 3 == 3 || rate == vht {
                    self.w32(base + (rate & 0xFC) as u32, acc);
                    acc = 0;
                }
            }
        }
    }

    /// IQ calibration, run by the firmware (rtw8821c_do_iqk).
    fn iqk(&mut self) {
        if self.chip.model == Rtl8814a {
            return self.iqk_8814a(); // done by the driver
        }
        if !self.h2c_pkt(0x0E, &[0]) {
            return;
        }
        for _ in 0..if self.chip.model == Rtl8822b { 300 } else { 75 } {
            if self.read_rf(0x08, RFREG_MASK) == 0xABCDE {
                break;
            }
            busy_wait_us(20_000);
        }
        self.write_rf(0x08, RFREG_MASK, 0);
    }

    // ------------------------------------------------------------ bring-up
    fn bring_up(&mut self) -> Result<(), String> {
        let cfg1 = self.r32(REG_SYS_CFG1);
        self.cut = ((cfg1 >> 12) & 0xF) as u8;
        let two = cfg1 & (1 << 27) != 0;
        if self.chip.model == Rtl8822b && !two {
            self.paths = 1;
        }
        let tag = self.tag;
        crate::klog!("{tag}: {} version {cfg1:#010x} (cut {}, {})", self.chip.name, self.cut, if two { "2T2R" } else { "1T1R" });
        // 1. power on, load the firmware, read the efuse
        self.hci_setup();
        self.mac_power_on()?;
        crate::klog!("{tag}: MAC powered on");
        self.w8(REG_C2HEVT, 0xFD); // ask the firmware for its hardware feature report
        self.download_firmware(self.chip.fw)?;
        crate::klog!("{tag}: firmware running");
        self.read_efuse()?;
        crate::klog!(
            "{tag}: efuse MAC {} RFE {} board {:#04x} crystal {:#04x} BT {:#04x}",
            crate::net::fmt_mac(self.efuse.mac),
            self.efuse.rfe_option,
            self.efuse.rf_board_option,
            self.efuse.crystal_cap,
            self.efuse.bt_setting
        );
        // (the 8814A's firmware has no such report)
        if self.chip.model != Rtl8814a && self.r8(REG_C2HEVT) == 0x19 {
            let mut hw = [0u8; 13];
            for (i, b) in hw.iter_mut().enumerate() {
                *b = self.r8(REG_C2HEVT + 2 + i as u32);
            }
            self.w8(REG_C2HEVT, 0);
            let w1 = u32::from_le_bytes([hw[4], hw[5], hw[6], hw[7]]);
            let ants = (w1 >> 21) & 7;
            crate::klog!("{tag}: hardware features: bw {} nss {} antennas {ants}", (w1 >> 16) & 7, (w1 >> 19) & 3);
            if ants == 1 && self.paths > 1 {
                self.paths = 1; // rtw_hw_config_rf_ant_num: a one-antenna build of a 2T2R chip
            }
        }
        let known = match self.chip.model {
            Rtl8821c => matches!(self.efuse.rfe_option, 0 | 2 | 4 | 6),
            Rtl8822b => matches!(self.efuse.rfe_option, 2 | 3 | 5),
            Rtl8814a => matches!(self.efuse.rfe_option, 0 | 1),
        };
        if !known {
            crate::klog!("{tag}: RFE type {} isn't in Realtek's tables; trying the defaults", self.efuse.rfe_option);
        }
        self.mac_power_off();
        if self.usb.is_none() {
            // 2. PCIe PHY parameter (gen1: MDIO register 9 = 0x6380)
            self.mdio_write(0x09, 0x6380);
        }
        if self.usb.is_some() && self.chip.model == Rtl8822b && self.cut == 3 {
            // USB 3 PHY parameter 1 = 0xA841 (usb3_param_8822b)
            self.w8(REG_USB3_PHY_DAT, 0x41);
            self.w8(REG_USB3_PHY_DAT + 1, 0xA8);
            self.w8(REG_USB3_PHY_ADR, 0x01 | (1 << 7));
        }
        // 3. power on for real
        self.hci_setup();
        self.mac_power_on()?;
        self.download_firmware(self.chip.fw)?;
        self.mac_init()?;
        crate::klog!("{tag}: MAC configured");
        self.phy_set_param();
        crate::klog!("{tag}: baseband and radio tables loaded");
        if let Some(u) = &self.usb {
            u.link.rx_start();
        }
        // firmware general info: TX buffer boundary in the reserved pages
        let txbuf = (self.chip.txff_pages - 4 - self.rsvd_boundary) as u8;
        self.h2c_pkt(0x0D, &[0, 0, txbuf, 0]);
        // PHY info: RFE type, RF type (4 = 1T1R, 2 = 2T2R, 0 other), cut, RX and TX antennas
        let (rf_type, ants) = match self.antennas() {
            1 => (4, 0x11),
            2 => (2, 0x33),
            _ => (0, 0x77),
        };
        self.h2c_pkt(0x11, &[self.efuse.rfe_option, rf_type, self.cut, ants, 0, 0, 0, 0]);
        self.coex_wifi_only();
        // receive configuration: broadcast, multicast, frames for us; FCS and PHY status appended
        self.rcr = BIT_APP_FCS | BIT_APP_MIC | BIT_APP_ICV | BIT_PKTCTL_DLEN | BIT_HTC_LOC_CTRL | BIT_APP_PHYSTS | BIT_AB | BIT_AM | BIT_APM | BIT_VHT_DACK;
        self.w32(REG_RCR, self.rcr);
        for (i, b) in self.efuse.mac.iter().enumerate() {
            self.w8(REG_MACID + i as u32, *b);
        }
        self.w32_mask(REG_CR, 0x3_0000, 0); // no link yet
        self.w8(REG_BCN_CTRL, BIT_EN_BCN_FUNCTION);
        self.set_channel(1);
        crate::klog!("{tag}: ready on channel 1");
        Ok(())
    }

    /// Antennas that transmit and receive.
    fn antennas(&self) -> u8 {
        match &self.usb {
            // three only fit through a USB 3 port
            Some(u) if self.chip.model == Rtl8814a => if u.link.speed >= 4 { self.efuse.antennas } else { 2 },
            _ => self.paths,
        }
    }

    fn mdio_write(&self, addr: u8, data: u16) {
        self.w16(REG_MDIO_V1, data);
        self.w8(REG_PCIE_MIX_CFG, addr & 0x1F);
        self.w8(REG_PCIE_MIX_CFG + 3, if addr < 0x20 { 0 } else { 1 });
        self.w32_mask(REG_PCIE_MIX_CFG, 1 << 5, 1);
        for _ in 0..20 {
            if self.r32(REG_PCIE_MIX_CFG) & (1 << 5) == 0 {
                return;
            }
            busy_wait_us(10);
        }
        crate::klog!("{}: MDIO write to {addr:#x} timed out", self.tag);
    }

    // ------------------------------------------------------------ frames
    fn send_frame(&mut self, f: &[u8]) -> bool {
        if f.len() < 10 {
            return false;
        }
        let ftype = (f[0] >> 2) & 3;
        let subtype = f[0] >> 4;
        let bmc = f[4] & 1 != 0;
        let data = ftype == 2 && subtype & 0x4 == 0;
        let g2 = self.channel <= 14;
        // management, broadcast and handshake frames at the basic rate; data at 24 Mb/s,
        // stepping down on retries
        let eapol = data && f.len() > 32 && f.windows(2).skip(24).take(10).any(|w| w == [0x88, 0x8E]);
        let fixed = !data || bmc || eapol || !self.connected;
        let rate = if fixed { if g2 { DESC_RATE1M } else { DESC_RATE6M } } else { DESC_RATE24M };
        let mut desc = [0u32; 10];
        desc[0] = (f.len() as u32 & 0xFFFF) | ((self.chip.tx_desc as u32) << 16) | ((bmc as u32) << 24) | (1 << 26) | (1 << 31);
        desc[1] = (QSEL_MGMT << 8) | (retry_rates(fixed, g2) << 16);
        desc[3] = (1 << 8) | if fixed { 1 << 10 } else { 0 };
        desc[4] = rate;
        desc[8] = 1 << 15;
        let ok = self.tx_queue(Q_MGMT, &desc, f);
        if !ok {
            self.tx_fail += 1;
        }
        ok
    }
}

/// The set of rates the chip may step down to on retries (rtw88's rate ids): 802.11b, g or both.
fn retry_rates(fixed: bool, g2: bool) -> u32 {
    match (g2, fixed) {
        (true, true) => 8,
        (true, false) => 6,
        (false, _) => 7,
    }
}

// ---------------------------------------------------------------- RTL8822B (rtw8822b.c)

/// CCA settings (registers 0x82C, 0x830, 0x838) for 1 or 2 receive paths on 2.4 and 5 GHz.
struct CcaCut {
    reg82c: [u32; 4],
    reg830: [u32; 4],
    reg838: [u32; 4],
}
const CCA_IFEM: CcaCut = CcaCut {
    reg82c: [0x75C9_7010, 0x75C9_7010, 0x75C9_7010, 0x75C9_7010],
    reg830: [0x79A0_EAAA, 0x79A0_EAAC, 0x79A0_EAAA, 0x79A0_EAAA],
    reg838: [0x8776_5541, 0x8774_6341, 0x8776_5541, 0x8774_6341],
};
const CCA_EFEM: CcaCut = CcaCut {
    reg82c: [0x75B8_6010, 0x75B7_6010, 0x75B8_6010, 0x75B7_6010],
    reg830: [0x79A0_EAA8, 0x79A0_EAAC, 0x79A0_EAA8, 0x79A0_EAAA],
    reg838: [0x8776_6451, 0x8776_6431, 0x8776_6451, 0x8776_6431],
};
const CCA_IFEM_EXT: CcaCut = CcaCut {
    reg82c: [0x75DA_8010, 0x75DA_8010, 0x75DA_8010, 0x75DA_8010],
    reg830: [0x79A0_EAAA, 0x97A0_EAAC, 0x79A0_EAAA, 0x79A0_EAAA],
    reg838: [0x8776_5541, 0x8666_6341, 0x8776_5561, 0x8666_6361],
};

/// RF register 0xBE per 5 GHz channel pair (rtw8822b_set_channel_rf).
const LOW_BAND: [u8; 15] = [0x7, 0x6, 0x6, 0x5, 0x0, 0x0, 0x7, 0xFF, 0x6, 0x5, 0x0, 0x0, 0x7, 0x6, 0x6];
const MIDDLE_BAND: [u8; 23] = [0x6, 0x5, 0x0, 0x0, 0x7, 0x6, 0x6, 0xFF, 0x0, 0x0, 0x7, 0x6, 0x6, 0x5, 0x0, 0xFF, 0x7, 0x6, 0x6, 0x5, 0x0, 0x0, 0x7];
const HIGH_BAND: [u8; 15] = [0x5, 0x5, 0x0, 0x7, 0x7, 0x6, 0x5, 0xFF, 0x0, 0x7, 0x7, 0x6, 0x5, 0x5, 0x0];

impl Card {
    /// Paths in use as a bitmap (1 = A, 3 = A and B).
    fn path_mask(&self) -> u32 {
        if self.paths > 1 { 3 } else { 1 }
    }

    /// The RFE type's front-end kind (rtw8822b_rfe_info): 2 is internal 2.4 GHz with an
    /// external 5 GHz front end; 3 and 5 are internal ones (unknown types get those defaults).
    fn efem_5g(&self) -> bool {
        self.efuse.rfe_option == 2
    }

    fn phy_set_param_8822b(&mut self) {
        // power on the baseband and radio domains
        self.set8(REG_SYS_FUNC_EN, 0x03);
        self.set8(REG_RF_CTRL, 0x07);
        self.set32(REG_WLRF1, 0x0700_0000);
        self.clr32(REG_RXPSEL, (1 << 28) | (1 << 29));
        // register tables
        self.load_table(tables8822b::MAC, |c, a, d| c.w8(a, d as u8));
        self.load_table(tables8822b::BB, |c, a, d| match a {
            0xFE => busy_wait_us(50_000),
            0xFD => busy_wait_us(5_000),
            0xFC => busy_wait_us(1_000),
            0xFB => busy_wait_us(50),
            0xFA => busy_wait_us(5),
            0xF9 => busy_wait_us(1),
            _ => c.w32(a, d),
        });
        self.load_table(tables8822b::AGC, |c, a, d| c.w32(a, d));
        for (path, table) in [tables8822b::RF_A, tables8822b::RF_B].into_iter().enumerate().take(self.paths as usize) {
            self.load_table(table, |c, a, d| match a {
                0xFFE => busy_wait_us(50_000),
                0xFE => busy_wait_us(100),
                _ => {
                    c.write_rf_p(path, a, RFREG_MASK, d);
                    busy_wait_us(1);
                }
            });
        }
        // crystal calibration
        let cap = (self.efuse.crystal_cap & 0x3F) as u32;
        self.w32_mask(REG_AFE_CTRL1, 0x7E00_0000, cap);
        self.w32_mask(REG_AFE_PLL_CTRL, 0x7E, cap);
        self.set32(REG_RXPSEL, (1 << 28) | (1 << 29));
        let p = self.path_mask();
        self.config_trx_mode_8822b(p, p);
        self.edcca_8822b();
        // front-end pin mux (rtw8822b_phy_rfe_init)
        self.w32_mask(0x64, (1 << 29) | (1 << 28), 0x3);
        self.w32_mask(0x4C, (1 << 26) | (1 << 25), 0x0);
        self.w32_mask(0x40, 1 << 2, 0x1);
        self.w32_mask(0x1990, 0x3F, 0x30);
        self.w32_mask(0x1990, (1 << 11) | (1 << 10), 0x3);
        self.w32_mask(0x974, 0x3F, 0x3F);
        self.w32_mask(0x974, (1 << 11) | (1 << 10), 0x3);
        self.beamforming_off();
    }

    /// Which paths transmit and receive (rtw8822b_config_trx_mode, one TX stream).
    fn config_trx_mode_8822b(&mut self, tx: u32, rx: u32) {
        self.w32_mask(REG_AGCTR_A, 0xFFFF, if (tx | rx) & 1 != 0 { 0x3231 } else { 0x1111 });
        self.w32_mask(REG_AGCTR_B, 0xFFFF, if (tx | rx) & 2 != 0 { 0x3231 } else { 0x1111 });
        self.w32_mask(REG_CDDTXP, (1 << 19) | (1 << 18), 0x3);
        self.w32_mask(REG_TXPSEL, (1 << 29) | (1 << 28), 0x1);
        self.w32_mask(REG_TXPSEL, 1 << 30, 0x1);
        if tx & 1 != 0 {
            self.w32_mask(REG_CDDTXP, 0xFFF0_0000, 0x001);
            self.w32_mask(REG_ADCINI, 0xF000_0000, 0x8);
        } else if tx & 2 != 0 {
            self.w32_mask(REG_CDDTXP, 0xFFF0_0000, 0x002);
            self.w32_mask(REG_ADCINI, 0xF000_0000, 0x4);
        }
        self.w32_mask(REG_TXPSEL1, 0xFFF0, if tx == 1 || tx == 2 { 0x01 } else { 0x43 });
        self.w32_mask(REG_TXPSEL, 0xFF, (tx << 4) | tx);
        self.w32_mask(REG_RXDESC, 1 << 22, 0);
        self.w32_mask(REG_RXDESC, 1 << 18, 0);
        if rx & 1 != 0 {
            self.w32_mask(REG_ADCINI, 0x0F00_0000, 0x0);
        } else if rx & 2 != 0 {
            self.w32_mask(REG_ADCINI, 0x0F00_0000, 0x5);
        }
        self.w32_mask(REG_RXPSEL, 0xFF, (rx << 4) | rx);
        let one = (rx == 1 || rx == 2) as u32;
        self.w32_mask(REG_ANTWT, 1 << 16, 1 - one);
        self.w32_mask(REG_HTSTFWT, 1 << 28, 1 - one);
        self.w32_mask(REG_MRC, 1 << 23, 1 - one);
        // RF mode table
        let mut ok = false;
        for _ in 0..100 {
            self.write_rf(RF_LUTWE, RFREG_MASK, 0x80000);
            self.write_rf(RF_LUTWA, RFREG_MASK, 0x00001);
            busy_wait_us(2);
            if self.read_rf(0x33, RFREG_MASK) == 0x00001 {
                ok = true;
                break;
            }
        }
        if !ok {
            crate::klog!("{}: writing the RF mode table failed", self.tag);
            return;
        }
        self.write_rf(RF_LUTWE, RFREG_MASK, 0x80000);
        self.write_rf(RF_LUTWA, RFREG_MASK, 0x00001);
        self.write_rf(RF_LUTWD1, RFREG_MASK, 0x00034);
        self.write_rf(RF_LUTWD0, RFREG_MASK, 0x4080C);
        self.write_rf(RF_LUTWE, RFREG_MASK, 0x00000);
        self.write_rf(RF_LUTWE, RFREG_MASK, 0x00000);
        self.toggle_igi_8822b();
        self.set_channel_cca_8822b(1);
        self.set_channel_rfe_8822b(1);
    }

    fn toggle_igi_8822b(&self) {
        let igi = self.r32_mask(REG_RXIGI_A, 0x7F);
        self.w32_mask(REG_RXIGI_A, 0x7F, igi.wrapping_sub(2));
        self.w32_mask(REG_RXIGI_A, 0x7F, igi);
        self.w32_mask(REG_RXIGI_B, 0x7F, igi.wrapping_sub(2));
        self.w32_mask(REG_RXIGI_B, 0x7F, igi);
        let rx = self.path_mask();
        self.w32_mask(REG_RXPSEL, 0xFF, 0);
        self.w32_mask(REG_RXPSEL, 0xFF, rx | (rx << 4));
    }

    /// rtw8822b_set_channel_cca (20 MHz).
    fn set_channel_cca_8822b(&self, ch: u8) {
        let g2 = ch <= 14;
        let one = self.paths == 1;
        let col = match (g2, one) {
            (true, true) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (false, false) => 3,
        };
        let efem = self.efem_5g();
        let cca = if efem { if g2 { &CCA_IFEM } else { &CCA_EFEM } } else { &CCA_IFEM_EXT };
        let (r82c, mut r830, r838) = (cca.reg82c[col], cca.reg830[col], cca.reg838[col]);
        let ifem = !efem || g2;
        if ifem && self.efuse.rfe_option == 5 && col == 3 {
            r830 = 0x79A0_EA28;
        }
        self.w32(REG_CCASEL, r82c);
        self.w32(REG_PDMFTH, r830);
        self.w32(REG_CCA2ND, r838);
        if !ifem && self.cut != 1 {
            self.w32(REG_L1WT, 0x9194_B2B9);
        }
        if (52..=64).contains(&ch) || (100..=144).contains(&ch) {
            self.w32_mask(REG_CCA2ND, 0xF0, 0x4);
        }
    }

    /// The front-end control pins for a band (rtw8822b_set_channel_rfe_efem / _ifem).
    fn set_channel_rfe_8822b(&self, ch: u8) {
        let g2 = ch <= 14;
        let p = self.path_mask();
        let trsw = if p == 3 { 0xA501 } else { 0xA500 };
        if self.efem_5g() {
            if g2 {
                self.w32s_mask(REG_RFESEL0, 0xFF_FFFF, 0x70_5770);
                self.w32s_mask(REG_RFESEL8, 0xFF00, 0x57);
                self.w32s_mask(REG_RFECTL, 1 << 4, 0);
            } else {
                self.w32s_mask(REG_RFESEL0, 0xFF_FFFF, 0x17_7517);
                self.w32s_mask(REG_RFESEL8, 0xFF00, 0x75);
                self.w32s_mask(REG_RFECTL, 1 << 5, 0);
            }
            self.w32s_mask(REG_RFEINV, (1 << 11) | (1 << 10) | 0x3F, 0);
            self.w32s_mask(REG_TRSW, 0xFFFF, trsw);
        } else {
            if g2 {
                self.w32s_mask(REG_RFESEL0, 0xFF_FFFF, 0x74_5774);
                self.w32s_mask(REG_RFESEL8, 0xFF00, 0x57);
            } else {
                self.w32s_mask(REG_RFESEL0, 0xFF_FFFF, 0x47_7547);
                self.w32s_mask(REG_RFESEL8, 0xFF00, 0x75);
            }
            self.w32s_mask(REG_RFEINV, (1 << 11) | (1 << 10) | 0x3F, 0);
            self.w32s_mask(REG_TRSW, 0xFFFF, if g2 { trsw } else { 0xA5A5 });
        }
    }

    fn set_channel_8822b(&mut self, ch: u8) {
        self.channel = ch;
        let g2 = ch <= 14;
        // baseband
        if g2 {
            self.w32_mask(REG_RXPSEL, 1 << 28, 1);
            self.w32_mask(REG_CCK_CHECK, 1 << 7, 0);
            self.w32_mask(REG_ENTXCCK, 1 << 18, 0);
            self.w32_mask(REG_RXCCAMSK, 0xFC00, 15);
            self.w32_mask(REG_ACGG2TBL, 0x1F, 0);
            self.w32_mask(REG_CLKTRK, 0x1FFE_0000, 0x96A);
            if ch == 14 {
                self.w32(REG_TXSF2, 0x0000_6577);
                self.w32_mask(REG_TXSF6, 0xFFFF, 0x0000);
            } else {
                self.w32(REG_TXSF2, 0x384F_6577);
                self.w32_mask(REG_TXSF6, 0xFFFF, 0x1525);
            }
            self.w32_mask(REG_RFEINV, 0x300, 0x2);
        } else {
            self.w32_mask(REG_ENTXCCK, 1 << 18, 1);
            self.w32_mask(REG_CCK_CHECK, 1 << 7, 1);
            self.w32_mask(REG_RXPSEL, 1 << 28, 0);
            self.w32_mask(REG_RXCCAMSK, 0xFC00, 34);
            let gain_table = match ch {
                36..=64 => 1,
                100..=144 => 2,
                _ => 3,
            };
            self.w32_mask(REG_ACGG2TBL, 0x1F, gain_table);
            let trk = match ch {
                36..=48 => 0x494,
                52..=64 => 0x453,
                100..=116 => 0x452,
                _ => 0x412,
            };
            self.w32_mask(REG_CLKTRK, 0x1FFE_0000, trk);
            self.w32_mask(REG_RFEINV, 0x300, 0x1);
        }
        // 20 MHz
        let v = self.r32(REG_ADCCLK) & 0xFFCF_FC00;
        self.w32(REG_ADCCLK, v);
        self.w32_mask(REG_ADC160, 1 << 30, 1);
        self.set_channel_mac(g2);
        // radio
        let mut rf18 = self.read_rf(0x18, RFREG_MASK);
        rf18 &= !((1 << 16) | (1 << 9) | (1 << 8) | 0xFF | (1 << 18) | (1 << 17) | (1 << 11) | (1 << 10));
        if !g2 {
            rf18 |= (1 << 16) | (1 << 8);
        }
        rf18 |= ch as u32;
        if ch > 144 {
            rf18 |= 1 << 18;
        } else if ch >= 80 {
            rf18 |= 1 << 17;
        }
        rf18 |= (1 << 11) | (1 << 10); // 20 MHz
        let be = match ch {
            36..=64 => LOW_BAND[((ch - 36) >> 1) as usize],
            100..=144 => MIDDLE_BAND[((ch - 100) >> 1) as usize],
            149..=177 => HIGH_BAND[((ch - 149) >> 1) as usize],
            _ => 0,
        };
        self.write_rf(RF_MALSEL, (1 << 17) | (1 << 16) | (1 << 15), be as u32);
        self.write_rf(RF_LUTDBG, 1 << 18, (ch == 144) as u32);
        self.write_rf_p(0, 0x18, RFREG_MASK, rf18);
        if self.paths > 1 {
            self.write_rf_p(1, 0x18, RFREG_MASK, rf18);
        }
        self.write_rf(RF_XTALX2, 1 << 19, 0);
        self.write_rf(RF_XTALX2, 1 << 19, 1);
        // RX DFIR for 20 MHz
        self.w32_mask(REG_ACBB0, (1 << 29) | (1 << 28), 0x2);
        self.w32_mask(REG_ACBBRXFIR, (1 << 29) | (1 << 28), 0x2);
        self.w32s_mask(REG_TXDFIR, 1 << 31, 0x1);
        self.toggle_igi_8822b();
        self.set_channel_cca_8822b(ch);
        self.set_channel_rfe_8822b(ch);
        self.set_tx_power(ch);
    }

    /// The scoreboard's flag for boards with an external front end.
    fn external_front_end(&self) -> u16 {
        if matches!(self.efuse.rfe_option, 2 | 4) { 1 << 8 } else { 0 }
    }

    /// The external switch's routing and the LTE side of the arbiter (rtw8822b_coex_cfg_rfe_type).
    fn coex_front_end_8822b(&self) {
        self.w16(REG_WIFI_BT_INFO, 0x8002 | self.external_front_end());
        self.w8(REG_RFE_CTRL_E, 0xFF);
        self.clr8(REG_RFESEL_CTRL + 1, 0x3);
        self.clr8(REG_RFEINV + 2, 1 << 3);
        self.ltecoex_mask(0x38, 1 << 7, 0);
        self.ltecoex_mask(0xA0, 0xFFFF, 0xFFFF);
        self.ltecoex_mask(0xA4, 0xFFFF, 0xFFFF);
    }

    /// Antenna switch to Wi-Fi, set by the baseband (rtw8822b_coex_cfg_ant_switch).
    fn coex_ant_switch_8822b(&self) {
        self.clr8(REG_LED_CFG + 2, 1 << 7); // DPDT_SEL_EN off
        self.set8(REG_LED_CFG + 3, 1 << 0); // DPDT_WL_SEL
        self.w8(REG_RFESEL8, 0x77);
        self.w8_mask(REG_RFEINV + 1, 0x3, 0x2);
    }

    /// Energy detection (EDCCA) must not hold back transmissions (rtw8822b_adaptivity_init).
    fn edcca_8822b(&self) {
        self.w32_mask(REG_EDCCA_TH, 0xFFFF, 0x7F7F);
        self.clr32(REG_TX_PTCL_CTRL, 1 << 15);
        self.set32(REG_RD_CTRL, 1 << 11);
        self.w32_mask(REG_EDCCA_SOURCE, 0x3000_0000, 1);
        self.w32_mask(REG_EDCCA_POW_MA, 0x3, 0);
        self.set32(REG_EDCCA_DECISION, 1 << 5);
    }
}

pub(super) fn chan_to_freq(ch: u8) -> u16 {
    match ch {
        14 => 2484,
        1..=13 => 2407 + ch as u16 * 5,
        _ => 5000 + ch as u16 * 5,
    }
}

pub(super) fn freq_to_chan(f: u16) -> u8 {
    match f {
        2484 => 14,
        2412..=2472 => ((f - 2407) / 5) as u8,
        5000..=5900 => ((f - 5000) / 5) as u8,
        _ => 1,
    }
}

fn channel_group(ch: u8) -> usize {
    match ch {
        1 | 2 | 36..=42 => 0,
        3..=5 | 44..=50 => 1,
        6..=8 | 52..=58 => 2,
        9..=11 | 60..=64 => 3,
        12 | 13 | 100..=106 => 4,
        14 => 5,
        108..=114 => 5,
        116..=122 => 6,
        124..=130 => 7,
        132..=138 => 8,
        140..=144 => 9,
        149..=155 => 10,
        157..=161 => 11,
        165..=171 => 12,
        _ => 13,
    }
}

/// PCIe capability: disable completion timeouts (rtw_pci_phy_cfg does this for the 8821CE).
fn pcie_disable_completion_timeout(d: &Device) {
    let mut ptr = (d.read(0x34) & 0xFC) as u8;
    for _ in 0..48 {
        if ptr < 0x40 {
            return;
        }
        let h = d.read(ptr);
        if h & 0xFF == 0x10 {
            let v = d.read(ptr + 0x28);
            d.write(ptr + 0x28, v | 0x10);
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
        self.card.efuse.mac
    }
    fn bands(&self) -> Bands {
        Bands { ghz2: true, ghz5: true }
    }
    fn set_channel(&mut self, freq: u16) {
        let ch = freq_to_chan(freq);
        if ch != self.card.channel {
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
        self.card.set_channel(ch);
        for (i, b) in bss.bssid.iter().enumerate() {
            self.card.w8(REG_BSSID + i as u32, *b);
        }
        self.card.iqk();
    }
    fn associated(&mut self, _bss: &crate::wifi::ieee80211::Bss, aid: u16) {
        self.card.connected = true;
        self.card.w32_mask(REG_CR, 0x3_0000, 2); // managed, linked
        self.card.w32_mask(REG_AID, 0x7FF, aid as u32 & 0x7FF);
        self.card.h2c_cmd([0x01, 0x01, 0x00, 0, 0, 0, 0, 0]); // media status: macid 0 connected
    }
    fn disconnected(&mut self) {
        self.card.connected = false;
        self.card.w32_mask(REG_CR, 0x3_0000, 0);
        self.card.w32_mask(REG_AID, 0x7FF, 0);
        self.card.h2c_cmd([0x01, 0x00, 0x00, 0, 0, 0, 0, 0]);
        for i in 0..6 {
            self.card.w8(REG_BSSID + i, 0);
        }
    }
    fn poll(&mut self) {
        self.card.rx_poll();
    }
}

#[derive(Default)]
pub struct Rtw88 {
    devices: Vec<Device>,
    running: Option<String>,
}

impl Driver for Rtw88 {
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
        crate::klog!("rtw88: Realtek {:04X} at {}, firmware {} bytes", d.device, d.location(), FW_8821C.len());
        let regs = d.bar(2).or_else(|| d.bar(1)).ok_or("no memory BAR")? as usize;
        d.enable_dma();
        pcie_disable_completion_timeout(&d);
        let mut card = Card::new(&C8821C, None, regs, mem()?);
        card.bring_up().inspect_err(|e| crate::klog!("rtw88: start failed: {e}"))?;
        let name = format!("Realtek RTL8821CE ({})", crate::net::fmt_mac(card.efuse.mac));
        self.running = Some(name);
        crate::wifi::attach(MANIFEST.id, String::from("Realtek RTL8821CE"), Box::new(RealtekRadio { card }));
        Ok(())
    }
    fn stop(&mut self) {
        crate::wifi::detach(MANIFEST.id);
        if self.running.take().is_some() {
            if let Some(d) = self.devices.first() {
                d.disable_dma();
            }
        }
    }
    fn details(&self) -> String {
        self.running.clone().unwrap_or_else(|| format!("{} card(s)", self.devices.len()))
    }
}

// ---------------------------------------------------------------- USB dongles

/// The dongles' chips.
pub enum UsbChip {
    Rtl8821cu,
    Rtl8822bu,
    Rtl8814au,
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it). Runs outside
/// the USB controller's lock and takes several seconds: every register access is a USB request.
pub fn start_usb(link: UsbLink, name: &str, chip: UsbChip) -> Result<(), String> {
    let chip: &'static ChipInfo = match chip {
        UsbChip::Rtl8821cu => &C8821C,
        UsbChip::Rtl8822bu => &C8822B,
        UsbChip::Rtl8814au => &C8814A,
    };
    crate::klog!(
        "{USB_ID}: {name} ({:04x}:{:04x}, {}), {} bulk OUT endpoint(s), {}, firmware {} bytes",
        link.vid,
        link.pid,
        chip.name,
        link.out_endpoints(),
        link.speed_name(),
        chip.fw.len()
    );
    let t = crate::time::uptime_ms();
    let no_rings = Mem { tx_bd: [0; 8], tx_buf: [0; 8], rx_bd: 0, rx_buf: 0 };
    let mut card = Card::new(chip, Some(UsbIo { link }), 0, no_rings);
    match card.bring_up() {
        Ok(()) => {
            crate::klog!("{USB_ID}: started in {} ms", crate::time::uptime_ms() - t);
            crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(RealtekRadio { card }));
            Ok(())
        }
        Err(e) => {
            crate::klog!("{USB_ID}: start failed: {e}");
            Err(e)
        }
    }
}

#[allow(dead_code)]
const _UNUSED: [usize; 6] = [Q_BK, Q_BE, Q_VI, Q_VO, Q_HI0, QSEL_MGMT as usize];
