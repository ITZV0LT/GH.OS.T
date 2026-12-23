//! Realtek 802.11ac USB dongles of the first generation: the RTL8811AU / RTL8821AU (one antenna:
//! TP-Link Archer T2U Nano and T2U Plus, Netgear A6100, Edimax EW-7811UTC and most "AC600"
//! sticks) and the RTL8812AU (two antennas: TP-Link Archer T4U v1 and v2, ASUS USB-AC56,
//! Linksys WUSB6300, D-Link DWA-182 C1 and most "AC1200" sticks).
//!
//! Written for GH.OS.T following Linux's rtw88 driver (rtw88xxa.c, rtw8821a.c and rtw8812a.c:
//! Realtek's own, dual BSD/GPL), which served as the reference for the power sequences, the
//! register setup, channel switching and the IQ calibration. The register tables are generated
//! from it (tools/rtwgen); Realtek's firmware (rtw8821a_fw.bin and rtw8812a_fw.bin,
//! redistributable) is built in.
//!
//! These chips are closer to the RTL8188EU than to the RTL8821CU in the parent module: an 8051
//! runs the firmware, which is written through a register window; the driver itself lays out the
//! packet buffer and calibrates the radio. The radio's registers are reached through the
//! baseband's serial interface. Frames go out at legacy rates in 20 MHz channels, like GH.OS.T's
//! other Realtek drivers do it; scanning, joining and encryption are the Wi-Fi layer's work.
//!
//! Untested on real hardware. Each step logs to the boot log, so a try shows how far it got.

use super::super::rtlusb::{RealtekUsb, RxFrame, expand_efuse};
use super::super::xhci::UsbLink;
use super::{PwrCmd, chan_to_freq, channel_group, freq_to_chan, retry_rates, tables8812a, tables8821a};
use crate::time::busy_wait_us;
use crate::wifi::{Bands, WifiHw};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Firmware built into the driver (fetched by tools/firmware, Realtek redistribution licence).
static FW_8821A: &[u8] = include_bytes!("../../../firmware/rtw8821a_fw.bin");
static FW_8812A: &[u8] = include_bytes!("../../../firmware/rtw8812a_fw.bin");

/// Driver id the Wi-Fi layer knows these dongles by.
pub const USB_ID: &str = "rtl88xxau";

/// What differs between the two chips.
struct ChipInfo {
    name: &'static str,
    /// The RTL8812A; otherwise the RTL8821A.
    dual: bool,
    fw: &'static [u8],
    /// Packet buffer pages for frames (the rest are reserved).
    pages: u32,
    /// Pages kept for the high, normal, low and extra queues and a gap, for 2, 3 and 4 bulk OUT
    /// endpoints.
    queue_pages: [[u32; 5]; 3],
    /// Where the efuse map has the MAC address.
    mac_at: usize,
    on: &'static [PwrCmd],
    off: &'static [PwrCmd],
    mac: &'static [u32],
    bb: &'static [u32],
    agc: &'static [u32],
    rf: [&'static [u32]; 2],
}

static C8821A: ChipInfo = ChipInfo {
    name: "RTL8821A",
    dual: false,
    fw: FW_8821A,
    pages: 65536 / 256 - 8,
    queue_pages: [[8, 0, 0, 0, 1], [8, 0, 8, 0, 1], [8, 0, 8, 4, 1]],
    mac_at: 0x107,
    on: tables8821a::PWR_ON_USB,
    off: tables8821a::PWR_OFF_USB,
    mac: tables8821a::MAC,
    bb: tables8821a::BB,
    agc: tables8821a::AGC,
    rf: [tables8821a::RF_A, &[]],
};

static C8812A: ChipInfo = ChipInfo {
    name: "RTL8812A",
    dual: true,
    fw: FW_8812A,
    pages: 131072 / 512 - 9,
    queue_pages: [[16, 0, 0, 0, 1], [16, 0, 16, 0, 1], [16, 0, 16, 0, 1]],
    mac_at: 0xD7,
    on: tables8812a::PWR_ON_USB,
    off: tables8812a::PWR_OFF_USB,
    mac: tables8812a::MAC,
    bb: tables8812a::BB,
    agc: tables8812a::AGC,
    rf: [tables8812a::RF_A, tables8812a::RF_B],
};

/// DMA queue of each traffic class (VO, VI, BE, BK, management, high) with 2, 3 and 4 bulk OUT
/// endpoints: 0 extra, 1 low, 2 normal, 3 high.
const QUEUE_MAP: [[u8; 6]; 3] = [[3, 3, 2, 2, 3, 3], [3, 2, 1, 1, 3, 3], [2, 2, 1, 1, 0, 3]];

// ---------------------------------------------------------------- MAC registers
const SYS_FUNC_EN: u32 = 0x0002;
const APS_FSMCO: u32 = 0x0004;
const SYS_CLKR: u32 = 0x0008;
const RSV_CTRL: u32 = 0x001C;
const RF_CTRL: u32 = 0x001F;
const AFE_CTRL3: u32 = 0x002C;
const LDO_EFUSE_CTRL: u32 = 0x0034;
const ACLK_MON: u32 = 0x003E;
const GPIO_MUXCFG: u32 = 0x0040;
const LED_CFG: u32 = 0x004C;
const WL_BT_PWR_CTRL: u32 = 0x0068;
const SYS_SDIO_CTRL: u32 = 0x0070;
const RF_B_CTRL: u32 = 0x0076;
const LDO_SWR_CTRL: u32 = 0x007C;
const MCUFW_CTRL: u32 = 0x0080;
const HIMR0: u32 = 0x00B0;
const HIMR1: u32 = 0x00B8;
const EFUSE_ACCESS: u32 = 0x00CF;
const SYS_CFG1: u32 = 0x00F0;
const SYS_STATUS1: u32 = 0x00F4;
const CR: u32 = 0x0100;
const PBP: u32 = 0x0104;
const TXDMA_PQ_MAP: u32 = 0x010C;
const TRXFF_BNDY: u32 = 0x0114;
const HMETFR: u32 = 0x01CC;
const HMEBOX0: u32 = 0x01D0;
const LLT_INIT: u32 = 0x01E0;
const HMEBOX0_EX: u32 = 0x01F0;
const RQPN: u32 = 0x0200;
const DWBCN0_CTRL: u32 = 0x0208;
const TXDMA_OFFSET_CHK: u32 = 0x020C;
const RQPN_NPQ: u32 = 0x0214;
const DWBCN1_CTRL: u32 = 0x0228;
const RXDMA_AGG_PG_TH: u32 = 0x0280;
const RXDMA_STATUS: u32 = 0x0288;
const RXDMA_MODE: u32 = 0x0290;
const EARLY_MODE_CONTROL: u32 = 0x02BC;
const TXPKT_EMPTY: u32 = 0x041A;
const FWHW_TXQ_CTRL: u32 = 0x0420;
const HWSEQ_CTRL: u32 = 0x0423;
const BCNQ_BDNY: u32 = 0x0424;
const MGQ_BDNY: u32 = 0x0425;
const SPEC_SIFS: u32 = 0x0428;
const RETRY_LIMIT: u32 = 0x042A;
const RRSR: u32 = 0x0440;
const ARFR0: u32 = 0x0444;
const CCK_CHECK: u32 = 0x0454;
const AMPDU_MAX_TIME: u32 = 0x0456;
const AMPDU_MAX_LENGTH: u32 = 0x0458;
const WMAC_LBK_BF_HD: u32 = 0x045D;
const FAST_EDCA_CTRL: u32 = 0x0460;
const DATA_SC: u32 = 0x0483;
const ARFR2: u32 = 0x048C;
const QUEUE_CTRL: u32 = 0x04C6;
const SINGLE_AMPDU_CTRL: u32 = 0x04C7;
const MAX_AGGR_NUM: u32 = 0x04CA;
const BAR_MODE_CTRL: u32 = 0x04CC;
const TX_RPT_TIME: u32 = 0x04F0;
const EDCA_VO_PARAM: u32 = 0x0500;
const EDCA_VI_PARAM: u32 = 0x0504;
const EDCA_BE_PARAM: u32 = 0x0508;
const EDCA_BK_PARAM: u32 = 0x050C;
const BCNTCFG: u32 = 0x0510;
const PIFS: u32 = 0x0512;
const SIFS: u32 = 0x0514;
const TXPAUSE: u32 = 0x0522;
const TBTT_PROHIBIT: u32 = 0x0540;
const BCN_CTRL: u32 = 0x0550;
const DRVERLYINT: u32 = 0x0558;
const BCNDMATIM: u32 = 0x0559;
const USTIME_TSF: u32 = 0x055C;
const BCN_MAX_ERR: u32 = 0x055D;
const HIQ_NO_LMT_EN: u32 = 0x05A7;
const RCR: u32 = 0x0608;
const RX_PKT_LIMIT: u32 = 0x060C;
const RX_DRVINFO_SZ: u32 = 0x060F;
const MACID: u32 = 0x0610;
const BSSID: u32 = 0x0618;
const MAR: u32 = 0x0620;
const USTIME_EDCA: u32 = 0x0638;
const MAC_SPEC_SIFS: u32 = 0x063A;
const ACKTO: u32 = 0x0640;
const NAV_CTRL: u32 = 0x0650;
const WMAC_TRXPTCL_CTL: u32 = 0x0668;
const SEC_CMD: u32 = 0x0670;
const RXFLTMAP0: u32 = 0x06A0;
const RXFLTMAP1: u32 = 0x06A2;
const RXFLTMAP2: u32 = 0x06A4;
const AID: u32 = 0x06A8;
const GNT_BT: u32 = 0x0765;
const BT_COEX_ENH_INTR_CTRL: u32 = 0x076E;
const BT_STAT_CTRL: u32 = 0x0778;
const BT_TDMA_TIME: u32 = 0x0790;
const USB_MOD: u32 = 0xF008;
const USB3_RXITV: u32 = 0xF050;
const USB_HRPWM: u32 = 0xFE58;

// ---------------------------------------------------------------- baseband registers
// (path A's block is 0xC00-0xCFF, path B's the same at 0xE00-0xEFF)
const RXPSEL: u32 = 0x0808;
const TXPSEL: u32 = 0x080C;
const CCASEL: u32 = 0x082C;
const PDMFTH: u32 = 0x0830;
const BWINDICATION: u32 = 0x0834;
const CCA2ND: u32 = 0x0838;
const L1PKTH: u32 = 0x0848;
const CLKTRK: u32 = 0x0860;
const ADCCLK: u32 = 0x08AC;
const HSSI_READ: u32 = 0x08B0;
const FPGA0_XCD_RF_PARA: u32 = 0x08B4;
const RX_MCS_LIMIT: u32 = 0x08BC;
const ADC160: u32 = 0x08C4;
const ANTSEL_SW: u32 = 0x0900;
const DAC_RSTB: u32 = 0x090C;
const IQK_COM00: u32 = 0x0978;
const IQK_COM32: u32 = 0x097C;
const IQK_COM64: u32 = 0x0980;
const IQK_COM96: u32 = 0x0984;
const CCK_RX: u32 = 0x0A04;
const WIRE3_SW: u32 = 0x0C00;
const RX_IQC_AB: u32 = 0x0C10;
const TXSCALE: u32 = 0x0C1C;
const TXAGC: u32 = 0x0C20;
const TX_PWR_TRAINING: u32 = 0x0C54;
const CK_MONH: u32 = 0x0C5C;
const AFE_PWR1: u32 = 0x0C60;
const AFE_PWR2: u32 = 0x0C64;
const RX_WAIT_CCA: u32 = 0x0C68;
const IQK_TX_TONE: u32 = 0x0C80;
const IQK_RX_TONE: u32 = 0x0C84;
const IQK_TX_PI: u32 = 0x0C88;
const IQK_RX_PI: u32 = 0x0C8C;
const LSSI_WRITE: u32 = 0x0C90;
const TXAGCIDX: u32 = 0x0C94;
const RFE_PINMUX: u32 = 0x0CB0;
const RFE_INV: u32 = 0x0CB4;
const RFECTL: u32 = 0x0CB8;
const IQK_DPD_CFG: u32 = 0x0CC4;
const CFG_PMPD: u32 = 0x0CC8;
const IQC_Y: u32 = 0x0CCC;
const IQC_X: u32 = 0x0CD4;
const INTPO_SET: u32 = 0x0CE8;
const IQK_END: [u32; 2] = [0x0D00, 0x0D40];
/// The radio's serial read results: with the interface in SI and in PI mode, per path.
const RF_READ: [[u32; 2]; 2] = [[0x0D08, 0x0D48], [0x0D04, 0x0D44]];
/// From path A's registers to path B's.
const PATH_B: u32 = 0x200;

// ---------------------------------------------------------------- radio registers
const RF_MASK: u32 = 0xFFFFF;
const RF_DTXLOK: u32 = 0x08;
const RF_CFGCH: u32 = 0x18;
const RF_MODE_TABLE_ADDR: u32 = 0x30;
const RF_MODE_TABLE_DATA0: u32 = 0x31;
const RF_MODE_TABLE_DATA1: u32 = 0x32;
const RF_TXMOD: u32 = 0x58;
const RF_TXA_PREPAD: u32 = 0x65;
const RF_RXBB2: u32 = 0x8F;
const RF_LUTWE: u32 = 0xEF;

/// Receive everything for us, with FCS and PHY status (rtw88's rtw_core_init).
const RCR_VALUE: u32 = 1 << 31 | 1 << 30 | 1 << 29 | 1 << 28 | 1 << 26 | 1 << 20 | 1 << 14 | 1 << 3 | 1 << 2 | 1 << 1;

const QSEL_MGMT: u32 = 18;
const DESC_RATE1M: u32 = 0x00;
const DESC_RATE6M: u32 = 0x04;
const DESC_RATE24M: u32 = 0x08;
const DESC_RATEMCS7: u8 = 0x13;

/// Factory calibration and identity from the efuse.
#[derive(Clone, Default)]
struct Efuse {
    mac: [u8; 6],
    crystal: u8,
    board: u8,
    bt_setting: u8,
    /// How the front end is wired (RTL8812A).
    rfe: u8,
    /// Transmit baseband swing, 2.4 and 5 GHz (2 bits per path).
    swing: [u8; 2],
    /// External amplifiers: 2.4 GHz LNA and PA, 5 GHz LNA and PA.
    ext_lna_2g: bool,
    ext_pa_2g: bool,
    ext_lna_5g: bool,
    ext_pa_5g: bool,
    /// The same as the conditions in the register tables want it: a bit each, and their types
    /// (a byte each).
    amps: u32,
    amp_types: u32,
    /// Shares the radio with Bluetooth.
    btcoex: bool,
    /// Power per path: 18 bytes for 2.4 GHz, 24 for 5 GHz.
    pwr_2g: [[u8; 18]; 2],
    pwr_5g: [[u8; 24]; 2],
}

struct Card {
    chip: &'static ChipInfo,
    io: RealtekUsb,
    /// Chip revision (0 A, 1 B, 2 C...).
    cut: u8,
    /// Antennas in use.
    paths: usize,
    efuse: Efuse,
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

impl Card {
    fn new(chip: &'static ChipInfo, link: UsbLink) -> Card {
        Card {
            chip,
            io: RealtekUsb::new(link, USB_ID),
            cut: 0,
            paths: 1,
            efuse: Efuse::default(),
            h2c_box: 0,
            channel: 0,
            frames: VecDeque::new(),
            connected: false,
        }
    }

    /// Row of the queue tables: by the number of bulk OUT endpoints.
    fn row(&self) -> usize {
        self.link.out_endpoints().clamp(2, 4) - 2
    }

    // ------------------------------------------------------------ radio registers
    fn rf_read(&self, path: usize, addr: u32, mask: u32) -> u32 {
        // the RTL8812A before cut C reads wrong values while it listens for traffic
        let quiet = addr != 0 && self.chip.dual && self.cut != 2;
        if quiet {
            self.set32(CCA2ND, 1 << 3);
        }
        let pi = self.r32_mask(WIRE3_SW + path as u32 * PATH_B, 0x4) as usize;
        self.w32_mask(HSSI_READ, 0xFF, addr & 0xFF);
        if !self.chip.dual || self.cut == 2 {
            busy_wait_us(20);
        }
        let v = self.r32_mask(RF_READ[pi][path], mask);
        if quiet {
            self.clr32(CCA2ND, 1 << 3);
        }
        v
    }

    fn rf_write(&self, path: usize, addr: u32, mask: u32, data: u32) {
        let data = if mask == RF_MASK {
            data
        } else {
            (self.rf_read(path, addr, RF_MASK) & !mask) | (data << mask.trailing_zeros() & mask)
        };
        self.w32(LSSI_WRITE + path as u32 * PATH_B, ((addr & 0xFF) << 20 | data & RF_MASK) & 0x0FFF_FFFF);
        busy_wait_us(13);
    }

    // ------------------------------------------------------------ power
    fn pwr_seq(&self, seq: &[PwrCmd]) -> Result<(), String> {
        let cut_mask = 1u8 << (self.cut + 1).min(7);
        for c in seq.iter().filter(|c| c.cut & cut_mask != 0) {
            let a = c.offset as u32;
            match c.cmd {
                1 => self.w8(a, (self.r8(a) & !c.mask) | (c.value & c.mask)),
                2 => {
                    if !(0..4000).any(|_| {
                        if self.r8(a) & c.mask == c.value & c.mask {
                            return true;
                        }
                        busy_wait_us(50);
                        false
                    }) {
                        return Err(format!("power sequence: register {a:#x} never became {:#x}", c.value));
                    }
                }
                3 => busy_wait_us(if c.value == 0 { c.offset as u64 } else { c.offset as u64 * 1000 }),
                _ => {}
            }
        }
        Ok(())
    }

    fn powered(&self) -> bool {
        self.r8(CR) != 0xEA && self.r8(SYS_STATUS1 + 1) & 1 == 0
    }

    /// Power the MAC on far enough to read the efuse (rtw_mac_power_on).
    fn mac_power_on(&self) -> Result<(), String> {
        let prepare = || {
            self.w8(RSV_CTRL, 0);
            // 3.3 V regulator: linear or switching
            self.w8(LDO_SWR_CTRL, if self.r32(SYS_CFG1) & (1 << 24) != 0 { 0xC3 } else { 0x83 });
        };
        prepare();
        if self.powered() {
            // still on from before (a restart doesn't cut a USB port's power)
            self.pwr_seq(self.chip.off)?;
            prepare();
        }
        self.pwr_seq(self.chip.on)?;
        self.w8(CR, 0xFF);
        busy_wait_us(2000);
        self.w8(HWSEQ_CTRL, 0x7F);
        busy_wait_us(2000);
        self.set8(SYS_CLKR, 1 << 3); // WAKEPAD_EN
        self.clr16(GPIO_MUXCFG, 1 << 12); // EN_SIC
        self.w16(CR, 0x02FF);
        Ok(())
    }

    // ------------------------------------------------------------ efuse
    fn read_efuse(&mut self) -> Result<(), String> {
        // grant access, clock on, the Wi-Fi bank
        self.w8(EFUSE_ACCESS, 0x69);
        self.set16(SYS_FUNC_EN, 1 << 12);
        self.set16(SYS_CLKR, 1 << 5 | 1 << 1);
        self.w32_mask(LDO_EFUSE_CTRL, 0x300, 0);
        let raw = self.efuse_raw(0, 512)?;
        // the RTL8812AU also notes how many antennas it was built with (twice)
        let ants = if self.chip.dual { self.efuse_raw(1018, 2)? } else { Vec::new() };
        self.w8(EFUSE_ACCESS, 0);
        let map = expand_efuse(&raw, 512).ok_or("efuse map is corrupt")?;

        if self.chip.dual {
            let streams = ants.iter().rev().flat_map(|b| [b >> 5, (b >> 1) & 7]).find(|v| *v != 0).unwrap_or(0);
            self.paths = if streams == 1 { 1 } else { 2 };
            self.cut += 1;
        }
        // unprogrammed bytes mean "nothing special"
        let or0 = |v: u8| if v == 0xFF { 0 } else { v };
        let mut e = Efuse {
            crystal: if map[0xB9] == 0xFF { 0x20 } else { map[0xB9] } & 0x3F,
            board: or0(map[0xC1]),
            bt_setting: map[0xC3],
            swing: [or0(map[0xC6]), or0(map[0xC7])],
            ..Default::default()
        };
        e.mac.copy_from_slice(&map[self.chip.mac_at..self.chip.mac_at + 6]);
        let (pa, lna2, lna5) = (or0(map[0xBC]), or0(map[0xBD]), or0(map[0xBF]));
        let has = |v: u8, bits: u8| v & bits == bits;
        let board_bt = e.board & 0xE0 == 0x20;
        e.amps = has(lna2, 1 << 3) as u32 | (has(pa, 1 << 4) as u32) << 1 | (has(lna5, 1 << 3) as u32) << 2 | (has(pa, 1 << 0) as u32) << 3 | (board_bt as u32) << 4;
        if self.chip.dual {
            // each amplifier has a bit per path; both must say so
            let flags = |pa: u8, lna2: u8, lna5: u8| (has(lna2, 0x88), has(pa, 0x30), has(lna5, 0x88), has(pa, 0x03));
            (e.ext_lna_2g, e.ext_pa_2g, e.ext_lna_5g, e.ext_pa_5g) = flags(pa, lna2, lna5);
            // the types and the wiring are worked out from the bytes as they are
            let (lna2, lna5) = (map[0xBD], map[0xBF]);
            let (xl2, xp2, xl5, xp5) = flags(map[0xBC], lna2, lna5);
            let pa_type = |on: bool, v: u8| if on { (v >> 6 & 1) << 2 | (v >> 2 & 1) } else { 0 };
            let lna_type = |on: bool, v: u8| if on { (v >> 4 & 3) << 2 | (v & 3) } else { 0 };
            e.amp_types = u32::from_le_bytes([lna_type(xl2, lna2), pa_type(xp2, lna2), lna_type(xl5, lna5), pa_type(xp5, lna5)]);
            let any = xl2 || xp2 || xl5 || xp5;
            e.rfe = match map[0xCA] {
                0xFF => 0,
                v if v & 0x80 != 0 => match (xl5, xp5, xl2 && xp2) {
                    (false, ..) => 4,
                    (true, false, _) => 2,
                    (true, true, true) => 3,
                    (true, true, false) => 0,
                },
                v if v & 0x3F == 4 && any => 0,
                v => v & 0x3F,
            };
            e.btcoex = board_bt;
        } else {
            (e.ext_lna_2g, e.ext_pa_2g, e.ext_lna_5g, e.ext_pa_5g) = (e.amps & 1 != 0, e.amps & 2 != 0, e.amps & 4 != 0, e.amps & 8 != 0);
            e.btcoex = self.r32(WL_BT_PWR_CTRL) & (1 << 18) != 0;
        }
        for path in 0..2 {
            let a = 0x10 + 42 * path;
            e.pwr_2g[path].copy_from_slice(&map[a..a + 18]);
            e.pwr_5g[path].copy_from_slice(&map[a + 18..a + 42]);
        }
        if e.mac.iter().all(|&b| b == 0xFF) || e.mac.iter().all(|&b| b == 0) || e.mac[0] & 1 != 0 {
            crate::net::rng::fill(&mut e.mac);
            e.mac[0] = (e.mac[0] & 0xFE) | 0x02;
            crate::klog!("{USB_ID}: efuse has no MAC address, using a random one");
        }
        self.efuse = e;
        Ok(())
    }

    // ------------------------------------------------------------ firmware
    fn cpu(&self, on: bool) {
        if on {
            self.set8(RSV_CTRL + 1, 1 << 0);
            self.set8(SYS_FUNC_EN + 1, 1 << 2);
        } else {
            self.clr8(SYS_FUNC_EN + 1, 1 << 2);
            self.clr8(RSV_CTRL + 1, 1 << 0);
        }
    }

    fn download_firmware(&self) -> Result<(), String> {
        self.cpu(false);
        self.cpu(true);
        for _ in 0..10 {
            self.set8(MCUFW_CTRL, 1 << 0); // download on
            if self.r8(MCUFW_CTRL) & 1 != 0 {
                break;
            }
            busy_wait_us(20_000);
        }
        self.clr32(MCUFW_CTRL, 1 << 19);
        self.set8(MCUFW_CTRL, 1 << 2); // report the checksum
        self.write_firmware(&self.chip.fw[32..]);
        let ok = self.poll32(MCUFW_CTRL, 1000, 10, |v| v & (1 << 2) != 0);
        self.clr8(MCUFW_CTRL, 1 << 0);
        if !ok {
            return Err("firmware checksum report never arrived".into());
        }
        // start it, and wait until it says it's ready
        self.w32(MCUFW_CTRL, (self.r32(MCUFW_CTRL) | 1 << 1) & !(1 << 6));
        self.cpu(false);
        self.cpu(true);
        const READY: u32 = 1 << 1 | 1 << 2 | 1 << 6 | 1 << 7;
        if !self.poll32(MCUFW_CTRL, 40, 5_000, |v| v & READY == READY) {
            return Err(format!("firmware didn't start (MCUFW_CTRL {:#010x})", self.r32(MCUFW_CTRL)));
        }
        Ok(())
    }

    /// A short command to the firmware through its mailboxes.
    fn h2c(&mut self, cmd: [u8; 8]) {
        let b = self.h2c_box;
        if !(0..30).any(|_| {
            if self.r8(HMETFR) >> b & 1 == 0 {
                return true;
            }
            busy_wait_us(100);
            false
        }) {
            crate::klog!("{USB_ID}: firmware mailbox {b} busy");
            return;
        }
        self.w32(HMEBOX0_EX + b * 4, u32::from_le_bytes([cmd[4], cmd[5], cmd[6], cmd[7]]));
        self.w32(HMEBOX0 + b * 4, u32::from_le_bytes([cmd[0], cmd[1], cmd[2], cmd[3]]));
        self.h2c_box = (b + 1) % 4;
    }

    // ------------------------------------------------------------ MAC setup (rtw88xxa_power_on)
    /// Undo what an earlier start left running.
    fn hw_reset(&self) {
        if self.r8(MCUFW_CTRL) & (1 << 7) == 0 {
            return;
        }
        // the 8051, with its I/O wrapper off meanwhile
        let wrapper = if self.chip.dual { 1 << 3 } else { 1 << 0 };
        self.clr8(RSV_CTRL, 1 << 1);
        self.clr8(RSV_CTRL + 1, wrapper);
        let v = self.r8(SYS_FUNC_EN + 1);
        self.w8(SYS_FUNC_EN + 1, v & !(1 << 2));
        self.clr8(RSV_CTRL, 1 << 1);
        self.set8(RSV_CTRL + 1, wrapper);
        self.w8(SYS_FUNC_EN + 1, v | 1 << 2);
        self.w8(MCUFW_CTRL, 0);
        // baseband, radio, DMA and MAC
        self.set32(FPGA0_XCD_RF_PARA, 1 << 6);
        self.clr8(SYS_FUNC_EN, 0x03);
        self.w8(RF_CTRL, 0);
        self.w16(CR, 0);
        self.set8(APS_FSMCO + 1, 1 << 1);
        let mut v = self.r8(APS_FSMCO + 1);
        for _ in 0..500 {
            if v & (1 << 1) == 0 {
                break;
            }
            busy_wait_us(10);
            v = self.r8(APS_FSMCO + 1);
        }
        self.w8(APS_FSMCO + 1, v | 1 << 0);
        self.clr8(SYS_FUNC_EN + 1, 1 << 4 | 1 << 7);
        self.set8(SYS_FUNC_EN + 1, 1 << 4 | 1 << 7);
    }

    /// Chain the packet buffer's pages: one list for frames, one ring for the reserved ones.
    fn init_page_list(&self) -> Result<(), String> {
        let last = 255;
        for i in 0..=last {
            let next = match i {
                _ if i + 1 == self.chip.pages => 0xFF,
                _ if i == last => self.chip.pages,
                _ => i + 1,
            };
            self.w32(LLT_INIT, 1 << 30 | i << 8 | next);
            if !self.poll32(LLT_INIT, 20, 1, |v| v >> 30 == 0) {
                return Err(format!("packet buffer page {i} couldn't be linked"));
            }
        }
        Ok(())
    }

    fn mac_init(&self) {
        let c = self.chip;
        self.w8(HMETFR, 0x0F);
        self.load_table(c.mac, |s, a, d| s.w8(a, d as u8));
        // packet buffer pages per queue
        let [hq, nq, lq, exq, gap] = c.queue_pages[self.row()];
        self.w32(RQPN_NPQ, nq | exq << 16);
        self.w32(RQPN, 1 << 31 | hq | lq << 8 | (c.pages - hq - nq - lq - exq - gap) << 16);
        for a in [BCNQ_BDNY, MGQ_BDNY, WMAC_LBK_BF_HD, TRXFF_BNDY, DWBCN0_CTRL + 1] {
            self.w8(a, c.pages as u8);
        }
        // traffic class -> DMA queue (which has its own endpoint)
        let m = QUEUE_MAP[self.row()];
        let map = (0..6).fold(self.r16(TXDMA_PQ_MAP) & 7, |v, i| v | (m[i] as u16) << (4 + 2 * i));
        self.w16(TXDMA_PQ_MAP, map);
        if self.link.out_endpoints() == 4 {
            self.w8(HIQ_NO_LMT_EN, 0xFF);
        }
        self.w16(TRXFF_BNDY + 2, 16128 - 128 - 1); // end of the receive buffer
        if c.dual {
            self.w8(PBP, 3 << 4); // 512-byte TX pages, 64-byte RX pages
        }
        self.w8(RX_DRVINFO_SZ, 4); // PHY status in front of received frames
        self.w32(HIMR0, 0);
        self.w32(HIMR1, 0);
        self.w32_mask(CR, 0x3_0000, 2);
        // frame filters: all management frames, PS-Poll, all data frames, all multicast
        self.w16(RXFLTMAP0, 0xFFFF);
        self.w16(RXFLTMAP1, 0x0400);
        self.w16(RXFLTMAP2, 0xFFFF);
        self.w32(MAR, u32::MAX);
        self.w32(MAR + 4, u32::MAX);
        self.w32_mask(RRSR, 0xF_FFFF, 0xF_FFF1);
        self.w16(RETRY_LIMIT, 0x3030);
        // timing
        self.w16(SPEC_SIFS, 0x100A);
        self.w16(MAC_SPEC_SIFS, 0x100A);
        self.w16(SIFS, 0x100A);
        self.w16(SIFS + 2, 0x100A);
        self.w32(EDCA_BE_PARAM, 0x005E_A42B);
        self.w32(EDCA_BK_PARAM, 0x0000_A44F);
        self.w32(EDCA_VI_PARAM, 0x005E_A324);
        self.w32(EDCA_VO_PARAM, 0x002F_A226);
        self.w8(USTIME_TSF, 0x50);
        self.w8(USTIME_EDCA, 0x50);
        self.set8(FWHW_TXQ_CTRL, 1 << 7);
        self.w8(ACKTO, 0x80);
        // descriptors per USB transfer
        let per_transfer: u8 = if c.dual { 1 } else { 6 };
        self.w32_mask(DWBCN0_CTRL, 0xF0, per_transfer as u32);
        if !c.dual {
            self.w8(DWBCN1_CTRL, per_transfer << 1);
        }
        // beacons
        self.w16(BCN_CTRL, 0x1010 | if self.efuse.btcoex { 1 << 3 } else { 0 });
        self.w32_mask(TBTT_PROHIBIT, 0xF_FFFF, 0x04 | 0x64 << 8);
        self.w8(DRVERLYINT, 0x05);
        self.w8(BCNDMATIM, 0x02);
        self.w16(BCNTCFG, 0x4413);
        self.w8(BCN_MAX_ERR, 0xFF);
        // receive DMA bursts sized for the bus speed
        let burst = match self.link.speed {
            4.. => 0, // USB 3: 1024
            3 => 1,   // USB 2: 512
            _ => 2,   // USB 1: 64
        };
        self.w8(RXDMA_MODE, 3 << 2 | 1 << 1 | burst << 4);
        self.set16(TXDMA_OFFSET_CHK, 1 << 9);
        self.w8(USB3_RXITV, 0x01);
        self.w16(RXDMA_STATUS, 0x7400);
        self.w8(RXDMA_STATUS + 1, 0xF5);
        self.w8(AMPDU_MAX_TIME, if c.dual { 0x70 } else { 0x5E });
        self.w32(AMPDU_MAX_LENGTH, u32::MAX);
        self.w8(USTIME_TSF, 0x50);
        self.w8(USTIME_EDCA, 0x50);
        if self.link.speed >= 4 {
            self.clr8(USB_MOD, 0x18); // no U1/U2 sleep: it disturbs the 2.4 GHz band
        }
        self.set8(SINGLE_AMPDU_CTRL, 1 << 7);
        self.w8(RX_PKT_LIMIT, 0x18);
        self.w8(PIFS, 0);
        self.w16(MAX_AGGR_NUM, 0x1F1F);
        if c.dual {
            self.clr8(FWHW_TXQ_CTRL, 1 << 7);
        } else {
            self.w8(FWHW_TXQ_CTRL, 0x80);
            self.w32(FAST_EDCA_CTRL, 0x0308_7777);
        }
        self.set8(RSV_CTRL, 1 << 5 | 1 << 6); // a bus reset doesn't reset the MAC
        // rate fallback tables
        for (a, v) in [(ARFR0, 0x10), (ARFR0 + 4, 0xFFFF_F000), (ARFR0 + 8, 0x10), (ARFR0 + 12, 0x003F_F000)] {
            self.w32(a, v);
        }
        for (a, v) in [(ARFR2, 0x15), (ARFR2 + 4, 0x003F_F000), (ARFR2 + 8, 0x15), (ARFR2 + 12, 0xFFCF_F000)] {
            self.w32(a, v);
        }
        self.set8(CR, 1 << 6 | 1 << 7); // MAC TX and RX on
    }

    // ------------------------------------------------------------ baseband and radio
    /// Run a register table with Realtek's if / else-if / else conditions
    /// (rtw_parse_tbl_phy_cond with check_positive's rules for these chips).
    fn load_table(&self, t: &[u32], mut write: impl FnMut(&Self, u32, u32)) {
        let cut = if self.cut == 0 { 15 } else { self.cut as u32 };
        let (amps, types) = (self.efuse.amps, self.efuse.amp_types);
        const PKG: u32 = 15;
        const INTF_USB: u32 = 2;
        let matches = |c: u32, c_types: u32| {
            let (c_rfe, c_intf, c_pkg, c_cut) = (c & 0xFF, c >> 8 & 0xF, c >> 12 & 0xF, c >> 24 & 0xF);
            if (c_cut != 0 && c_cut != cut) || (c_pkg != 0 && c_pkg != PKG) || (c_intf != 0 && c_intf != INTF_USB) {
                return false;
            }
            if c_rfe & 0x0F == 0 {
                return true;
            }
            c_rfe & amps == c_rfe && (0..4).all(|i| c_rfe >> i & 1 == 0 || (c_types ^ types) >> (8 * i) & 0xFF == 0)
        };
        let (mut take, mut done) = (true, false);
        let mut cond = (0, 0);
        for pair in t.chunks_exact(2) {
            let (a, d) = (pair[0], pair[1]);
            if a >> 31 != 0 {
                match a >> 28 & 3 {
                    3 => (take, done) = (true, false), // endif
                    2 => take = !done,                 // else
                    _ => cond = (a, d),                // if, else if
                }
            } else if a >> 30 & 1 != 0 {
                take = !done && matches(cond.0, cond.1);
                done |= take;
            } else if take {
                write(self, a, d);
            }
        }
    }

    fn phy_init(&self) {
        // baseband and radio on
        let v = self.r8(SYS_FUNC_EN) | 1 << 2;
        self.w8(SYS_FUNC_EN, v);
        self.w8(SYS_FUNC_EN, v | 0x03);
        self.w8(RF_CTRL, 0x07);
        self.w8(RF_B_CTRL, 0x07);
        self.load_table(self.chip.bb, |s, a, d| match a {
            0xFE => busy_wait_us(50_000),
            0xFD => busy_wait_us(5_000),
            0xFC => busy_wait_us(1_000),
            0xFB => busy_wait_us(50),
            0xFA => busy_wait_us(5),
            0xF9 => busy_wait_us(1),
            _ => s.w32(a, d),
        });
        self.load_table(self.chip.agc, |s, a, d| s.w32(a, d));
        let cap = self.efuse.crystal as u32;
        self.w32_mask(AFE_CTRL3, if self.chip.dual { 0x7FF8_0000 } else { 0x00FF_F000 }, cap | cap << 6);
        for path in 0..self.paths {
            self.load_table(self.chip.rf[path], |s, a, d| match a {
                0xFFE => busy_wait_us(50_000),
                0xFE => busy_wait_us(100),
                _ => s.rf_write(path, a, RF_MASK, d),
            });
        }
        if self.chip.dual && self.paths == 1 {
            // a one-antenna RTL8812A: path B off (rtw8812a_config_1t)
            self.w32_mask(RXPSEL, 0xFF, 0x11);
            self.w32_mask(TXPSEL, 0xFFFF, 0x1111);
            self.w32_mask(CCK_RX, 0x0C00_0000, 0);
            self.w32_mask(RX_MCS_LIMIT, 0xC000_0060, 4);
            self.w32_mask(WIRE3_SW + PATH_B, 0xF, 4);
            self.w32(LSSI_WRITE + PATH_B, 0);
            self.w32(AFE_PWR1 + PATH_B, 0);
            self.w32(AFE_PWR2 + PATH_B, 0);
        }
    }

    // ------------------------------------------------------------ channels
    /// Antenna switch and external amplifiers of the RTL8821A for a band.
    fn rfe_8821a(&self, g2: bool) {
        let (sw, lna) = if g2 { ((7, 7), self.efuse.ext_lna_2g) } else { ((5, 4), false) };
        self.w32_mask(RFE_PINMUX, 0xF000, sw.0);
        self.w32_mask(RFE_PINMUX, 0x00F0, sw.1);
        self.w32_mask(RFE_INV, 1 << 20, lna as u32);
        self.w32_mask(RFE_INV, 1 << 22, 0);
        self.w32_mask(RFE_PINMUX, 0x007, if lna { 2 } else { 7 });
        self.w32_mask(RFE_PINMUX, 0x700, if lna { 2 } else { 7 });
    }

    /// The RTL8812A's front end pins for a band, by how the dongle is wired.
    fn rfe_8812a(&self, g2: bool) {
        const INV: u32 = 0x3FF0_0000;
        const B: u32 = PATH_B;
        let both = |pins: u32, inv: u32| {
            self.w32(RFE_PINMUX, pins);
            self.w32(RFE_PINMUX + B, pins);
            self.w32_mask(RFE_INV, INV, inv);
            self.w32_mask(RFE_INV + B, INV, inv);
        };
        match (self.efuse.rfe, g2) {
            (0 | 2, true) => both(0x7777_7777, 0x000),
            (0, false) => both(0x7733_7717, 0x010),
            (1, _) if self.efuse.btcoex => {
                let pins = if g2 { 0x7777_7777 } else { 0x7733_7717 };
                self.w32_mask(RFE_PINMUX, 0xFF_FFFF, pins & 0xFF_FFFF);
                self.w32(RFE_PINMUX + B, pins);
                self.w32_mask(RFE_INV, 0x33F0_0000, 0);
                self.w32_mask(RFE_INV + B, INV, 0);
            }
            (1, _) => both(if g2 { 0x7777_7777 } else { 0x7733_7717 }, 0x000),
            (2 | 4, false) => both(0x7733_7777, 0x010),
            (3, _) => {
                both(if g2 { 0x5433_7770 } else { 0x5433_7717 }, 0x010);
                self.w32_mask(ANTSEL_SW, 0x303, 1);
            }
            (4, true) => both(0x7777_7777, 0x001),
            (5, _) => {
                self.w8(RFE_PINMUX + 2, if g2 { 0x77 } else { 0x33 });
                self.w32(RFE_PINMUX + B, if g2 { 0x7777_7777 } else { 0x7733_7777 });
                if g2 {
                    self.clr8(RFE_INV + 3, 1 << 0);
                } else {
                    self.set8(RFE_INV + 3, 1 << 0);
                }
                self.w32_mask(RFE_INV + B, INV, if g2 { 0x000 } else { 0x010 });
            }
            (6, _) => {
                let pins = if g2 { 0x0777_2770 } else { 0x0773_7717 };
                self.w32(RFE_PINMUX, pins);
                self.w32(RFE_PINMUX + B, pins);
                self.w32(RFE_INV, 0x77);
                self.w32(RFE_INV + B, 0x77);
            }
            _ => {}
        }
    }

    /// rtw88xxa_switch_band (for 20 MHz channels).
    fn switch_band(&self, g2: bool) {
        let dual = self.chip.dual;
        if !dual && !self.efuse.btcoex {
            // the driver works the antenna switch itself
            self.w32_mask(LED_CFG, 1 << 23, 0);
            self.w32_mask(LED_CFG, 1 << 24, 1);
            self.w32_mask(RFE_INV, 0x0F, 7);
            self.w32_mask(RFE_INV, 0xF0, 7);
            self.w32_mask(RFE_INV, 0x3000_0000, if g2 { 1 } else { 2 });
        }
        if !dual && !g2 {
            self.rfe_8821a(false);
        }
        if !g2 {
            // CCK off, once the packets waiting are out
            self.set8(CCK_CHECK, 1 << 7);
            for _ in 0..50 {
                if self.r16(TXPKT_EMPTY) & 0x30 == 0x30 {
                    break;
                }
                busy_wait_us(50);
            }
        }
        self.set32(RXPSEL, 3 << 28);
        if dual {
            self.w32_mask(BWINDICATION, 0x3, if g2 { 1 } else { 2 });
            self.w32_mask(PDMFTH, 0x3_E000, if g2 { 0x17 } else { 0x15 });
            let one = g2 && self.paths == 1 && !self.efuse.ext_lna_2g;
            self.w32_mask(PDMFTH, 0xE, if one { 2 } else { 4 });
            self.w32_mask(CCASEL, 0x3, if g2 { 0 } else { 1 });
            self.rfe_8812a(g2);
        } else {
            if g2 {
                self.rfe_8821a(true);
            }
            self.w32_mask(TXSCALE, 0xF00, if g2 { 0 } else { 1 });
        }
        self.w32_mask(TXPSEL, 0xF0, if g2 { 1 } else { 0 });
        self.w32_mask(CCK_RX, 0x0F00_0000, if g2 { 1 } else { 0xF });
        // basic rates: 1, 2, 5.5 and 11 (2.4 GHz), 6, 12 and 24 Mb/s
        self.w32_mask(RRSR, 0xF_FFFF, if g2 { 0x15F } else { 0x150 });
        if g2 {
            self.clr8(CCK_CHECK, 1 << 7);
        }
        // transmit swing from the efuse
        let swing = self.efuse.swing[if g2 { 0 } else { 1 }];
        for path in 0..2 {
            let v = [0x200, 0x16A, 0x101, 0x0B6][(swing >> (2 * path) & 3) as usize];
            self.w32_mask(TXSCALE + path as u32 * PATH_B, 0xFFE0_0000, v);
        }
    }

    /// The RTL8812A's ADC clock: 160 MHz on channels 13 and 14, away from the 2480 MHz spur.
    fn fix_spur(&self, ch: u8) {
        if !self.chip.dual {
            return;
        }
        let upper = ch == 13 || ch == 14;
        if self.cut == 2 {
            self.w32_mask(ADCCLK, 0xC00, 2);
            self.w32_mask(ADCCLK, 0x300, if upper { 3 } else { 2 });
            self.w32_mask(ADC160, 1 << 30, upper as u32);
        } else if ch <= 14 {
            self.w32_mask(ADCCLK, 0x300, if upper { 3 } else { 2 });
        }
    }

    /// Tune to a 20 MHz channel (rtw88xxa_set_channel).
    fn set_channel(&mut self, ch: u8) {
        self.channel = ch;
        let g2 = ch <= 14;
        let was_g2 = self.r8(CCK_CHECK) & (1 << 7) == 0;
        if g2 != was_g2 {
            self.switch_band(g2);
        }
        let area = match ch {
            36..=48 => 0x494,
            50..=64 => 0x453,
            100..=116 => 0x452,
            118.. => 0x412,
            _ => 0x96A,
        };
        self.w32_mask(CLKTRK, 0x1FFE_0000, area);
        let band = match ch {
            36..=64 => 0x101,
            100..=140 => 0x301,
            141.. => 0x501,
            _ => 0x000,
        };
        for path in 0..self.paths {
            self.rf_write(path, RF_CFGCH, 0x7_0300, band);
            self.fix_spur(ch);
            self.rf_write(path, RF_CFGCH, 0xFF, ch as u32);
        }
        // 20 MHz
        self.clr16(WMAC_TRXPTCL_CTL, 0x180);
        self.w8(DATA_SC, 0);
        // (the mask's lowest bit is bit 0, so the value goes in as it is)
        self.w32_mask(ADCCLK, 0x0030_03C3, 0x0030_0200);
        self.w32_mask(ADC160, 1 << 30, 0);
        self.w32_mask(L1PKTH, 0x03C0_0000, if self.paths == 2 { 7 } else { 8 });
        self.fix_spur(ch);
        for path in 0..self.paths {
            self.rf_write(path, RF_CFGCH, 0xC00, 3);
        }
        self.set_tx_power(ch);
    }

    /// TX power per rate from the efuse calibration (rtw_phy_get_*_tx_power_index); the rates
    /// GH.OS.T sends at, and the ones the chip's power training uses.
    fn set_tx_power(&self, ch: u8) {
        let group = channel_group(ch);
        let nibble = |b: u8, hi: bool| ((if hi { b } else { b << 4 }) as i8 >> 4) as i32;
        let base = |v: u8| if v == 0xFF { 0x20 } else { v as i32 };
        for path in 0..self.paths {
            let (p2, p5) = (&self.efuse.pwr_2g[path], &self.efuse.pwr_5g[path]);
            let power = |rate: u8| -> u32 {
                let ofdm = rate <= 0x0B;
                let p = if ch > 14 {
                    base(p5[group.min(13)]) + nibble(p5[14], !ofdm)
                } else if rate <= 0x03 {
                    base(p2[group.min(5)])
                } else {
                    base(p2[6 + group.min(4)]) + nibble(p2[11], !ofdm)
                };
                p.clamp(0, 0x3F) as u32
            };
            let regs = path as u32 * PATH_B;
            // 1-11 Mb/s, 6-54 Mb/s, MCS 0-7: four rates per register
            let first = if ch > 14 { 0x04 } else { 0x00 };
            for rate in (first..=DESC_RATEMCS7).step_by(4) {
                let v = (0..4).fold(0, |v, i| v | power(rate + i) << (8 * i));
                self.w32(TXAGC + regs + rate as u32, v);
            }
            let p = power(DESC_RATEMCS7);
            let train = [10, 18, 24].iter().enumerate().fold(0, |v, (i, less)| v | p.saturating_sub(*less).max(2) << (8 * i));
            self.w32_mask(TX_PWR_TRAINING + regs, 0xFF_FFFF, train);
        }
    }

    // ------------------------------------------------------------ IQ calibration
    /// Registers 0xC00-0xCFF and 0xE00-0xEFF come in two sets.
    fn page_c1(&self, on: bool) {
        self.w32_mask(CCASEL, 1 << 31, on as u32);
    }

    fn rf_writes(&self, path: usize, regs: &[(u32, u32)]) {
        for (a, v) in regs {
            self.rf_write(path, *a, RF_MASK, *v);
        }
    }

    /// Correct the imbalance between the radio's I and Q branches for this channel.
    fn calibrate(&self) {
        const MACBB_8821A: &[u32] = &[0x520, 0x550, 0x808, 0xA04, 0x90C, 0xC00, 0x838, 0x82C];
        const MACBB_8812A: &[u32] = &[0x520, 0x550, 0x808, 0xA04, 0x90C, 0xC00, 0xE00, 0x838, 0x82C];
        const AFE_8821A: &[u32] = &[0xC5C, 0xC60, 0xC64, 0xC68];
        const AFE_8812A: &[u32] = &[0xC5C, 0xC60, 0xC64, 0xC68, 0xCB0, 0xCB4, 0xE5C, 0xE60, 0xE64, 0xE68, 0xEB0, 0xEB4];
        const RF: [u32; 3] = [0x65, 0x8F, 0x00];
        let t = crate::time::uptime_ms();
        let dual = self.chip.dual;
        let (macbb, afe) = if dual { (MACBB_8812A, AFE_8812A) } else { (MACBB_8821A, AFE_8821A) };
        let save = |regs: &[u32]| -> Vec<(u32, u32)> { regs.iter().map(|&a| (a, self.r32(a))).collect() };
        let restore = |regs: &[(u32, u32)]| regs.iter().for_each(|&(a, v)| self.w32(a, v));

        self.page_c1(false);
        let macbb = save(macbb);
        let mut rfectl = Vec::new();
        if dual {
            self.page_c1(true);
            rfectl = save(&[RFECTL, RFECTL + PATH_B]);
            self.page_c1(false);
        }
        let afe = save(afe);
        let paths = self.paths;
        let rf: Vec<[u32; 3]> = (0..paths).map(|p| RF.map(|a| self.rf_read(p, a, RF_MASK))).collect();
        // transmitting, receiving and beacons off
        self.w8(TXPAUSE, 0x3F);
        self.w32_mask(BCN_CTRL, 0x0808, 0);
        self.w8(RXPSEL, 0);
        self.w32_mask(CCA2ND, 0xF, 0xC);
        self.w8(CCK_RX + 3, 0x0F);

        let ok = if dual { self.iqk_8812a() } else { self.iqk_8821a() };

        self.page_c1(false);
        for (path, saved) in rf.iter().enumerate() {
            for (a, v) in RF.iter().zip(saved) {
                self.rf_write(path, *a, RF_MASK, *v);
            }
            if dual {
                self.rf_write(path, RF_LUTWE, RF_MASK, 0);
            }
        }
        restore(&afe);
        self.page_c1(true);
        for path in 0..if dual { 2 } else { 1 } {
            let p = path * PATH_B;
            self.w32(IQK_TX_TONE + p, 0);
            self.w32(IQK_RX_TONE + p, 0);
            self.w32(IQK_TX_PI + p, 0);
            self.w32(IQK_RX_PI + p, 0x3C00_0000);
            if dual {
                self.w32_mask(LSSI_WRITE + p, 1 << 7, 1);
                self.w32_mask(IQK_DPD_CFG + p, 1 << 18, 1);
                self.w32_mask(IQK_DPD_CFG + p, 1 << 29, 1);
                self.w32_mask(CFG_PMPD + p, 1 << 29, 1);
            } else {
                self.w32(LSSI_WRITE, 0x80);
                self.w32(TXAGCIDX, 0);
                self.w32(IQK_DPD_CFG, 0x2004_0000);
                self.w32(CFG_PMPD, 0x2000_0000);
                self.w32(RFECTL, 0);
            }
        }
        if dual {
            restore(&rfectl);
        }
        self.page_c1(false);
        restore(&macbb);
        if dual {
            // the gain table differs between the low and the high 5 GHz channels
            match self.channel {
                36..=64 => self.load_table(tables8812a::AGC_DIFF_LB, |s, a, d| s.w32(a, d)),
                100.. => self.load_table(tables8812a::AGC_DIFF_HB, |s, a, d| s.w32(a, d)),
                _ => {}
            }
        }
        crate::klog!("{USB_ID}: calibrated for channel {} in {} ms ({})", self.channel, crate::time::uptime_ms() - t, ok);
    }

    /// Read a result (signed, 11 bits) of the calibration engine.
    fn iqk_result(&self, path: usize, select: u32) -> i32 {
        self.w32(RFECTL + path as u32 * PATH_B, select);
        (self.r32_mask(IQK_END[path], 0x07FF_0000) << 21) as i32 >> 21
    }

    fn iqk_shot(&self) {
        self.w32(IQK_COM64, 0xFA00_0000);
        self.w32(IQK_COM64, 0xF800_0000);
        busy_wait_us(10_000);
    }

    fn iqk_8821a(&self) -> &'static str {
        let g5 = self.channel > 14;
        let pa = self.efuse.ext_pa_5g;
        const TX_RF: [(u32, u32); 5] = [
            (RF_MODE_TABLE_ADDR, 0x20000),
            (RF_MODE_TABLE_DATA0, 0x0003F),
            (RF_MODE_TABLE_DATA1, 0xF3FC3),
            (RF_TXA_PREPAD, 0x931D5),
            (RF_RXBB2, 0x8A001),
        ];
        let common = |com96: u32| {
            self.w32(DAC_RSTB, 0x8000);
            self.w32_mask(TXAGCIDX, 1 << 0, 1);
            self.w32(IQK_COM00, 0x2900_2000);
            self.w32(IQK_COM32, 0xA900_2000);
            self.w32(IQK_COM96, com96);
        };
        let tone = |tx: u32, rx: u32| {
            self.w32(IQK_TX_TONE, tx);
            self.w32(IQK_RX_TONE, rx);
        };
        let (mut tx, mut rx) = (Vec::new(), Vec::new());
        for _ in 0..3 {
            // 1. leakage of the carrier: converters on, the radio's own control off
            self.page_c1(false);
            self.w32(AFE_PWR1, 0x7777_7777);
            self.w32(AFE_PWR2, 0x7777_7777);
            self.w32(RX_WAIT_CCA, 0x1979_1979);
            self.w32_mask(WIRE3_SW, 0xF, 4);
            self.w32_mask(CK_MONH, 0x0700_0000, 7);
            self.rf_write(0, RF_LUTWE, RF_MASK, 0x80002);
            self.rf_write(0, RF_CFGCH, 0xC00, 3);
            self.rf_writes(0, &TX_RF);
            common(0x0046_2910);
            self.page_c1(true);
            self.w32(IQK_TX_PI, if pa { 0x8214_03F7 } else { 0x8214_03F4 });
            self.w32(IQK_RX_PI, if g5 { 0x6816_3E96 } else { 0x2816_3E96 });
            tone(0x1800_8C10, 0x3800_8C10);
            self.w32(RFECTL, 0x0010_0000);
            self.iqk_shot();
            self.w32(RFECTL, 0);
            self.page_c1(false);
            self.rf_write(0, RF_TXMOD, 0x7FE00, self.rf_read(0, RF_DTXLOK, 0xFFC00));

            // 2. the transmitter
            self.rf_write(0, RF_LUTWE, RF_MASK, 0x80000);
            self.rf_writes(0, &TX_RF);
            self.rf_write(0, RF_LUTWE, RF_MASK, 0);
            common(0x0046_A910);
            self.page_c1(true);
            self.w32(IQK_TX_PI, if pa { 0x8214_03F7 } else { 0x8214_03E3 });
            self.w32(IQK_RX_PI, if g5 { 0x4016_3E96 } else { 0x0016_3E96 });
            tone(0x1800_8C10, 0x3800_8C10);
            self.w32(RFECTL, 0x0010_0000);
            self.iqk_shot();
            self.w32(RFECTL, 0);
            let (x, y) = (self.iqk_result(0, 0x0200_0000), self.iqk_result(0, 0x0400_0000));
            tx.push((x, y));

            // 3. the receiver, with the transmitter's correction in place
            self.page_c1(false);
            self.rf_writes(
                0,
                &[
                    (RF_LUTWE, 0x80000),
                    (RF_MODE_TABLE_ADDR, 0x30000),
                    (RF_MODE_TABLE_DATA0, 0x0002F),
                    (RF_MODE_TABLE_DATA1, 0xFFFBB),
                    (RF_RXBB2, 0x88001),
                    (RF_TXA_PREPAD, 0x931D8),
                    (RF_LUTWE, 0),
                ],
            );
            self.w32_mask(IQK_COM00, 0x03FF_8000, x as u32 & 0x7FF);
            self.w32_mask(IQK_COM00, 0x0000_07FF, y as u32 & 0x7FF);
            self.w32_mask(IQK_COM00, 1 << 31, 1);
            self.w32_mask(IQK_COM00, 1 << 31, 0);
            self.w32(DAC_RSTB, 0x8000);
            self.w32(IQK_COM96, 0x0046_A911);
            self.page_c1(true);
            tone(0x3800_8C10, 0x1800_8C10);
            self.w32(IQK_TX_PI, 0x0214_0119);
            self.w32(IQK_RX_PI, 0x2816_0D00);
            self.w32(RFECTL, 0x0010_0000);
            for _ in 0..10 {
                self.iqk_shot();
                self.w32(RFECTL, 0);
                if self.r32(IQK_END[0]) & (1 << 11) == 0 {
                    rx.push((self.iqk_result(0, 0x0600_0000), self.iqk_result(0, 0x0800_0000)));
                    break;
                }
                self.w32_mask(RX_IQC_AB, 0x0000_03FF, 0x100);
                self.w32_mask(RX_IQC_AB, 0x03FF_0000, 0);
            }
        }
        let t = agree(&tx, 3, true, true);
        let (x, y) = t.unwrap_or((0x200, 0));
        self.page_c1(true);
        self.w32(LSSI_WRITE, 0x80);
        self.w32(IQK_DPD_CFG, 0x2004_0000);
        self.w32(CFG_PMPD, 0x2000_0000);
        self.w32_mask(IQC_Y, 0x7FF, y as u32);
        self.w32_mask(IQC_X, 0x7FF, x as u32);
        let r = agree(&rx, 4, true, true);
        if !rx.is_empty() {
            let (x, y) = r.unwrap_or((0x200, 0));
            self.page_c1(false);
            self.w32_mask(RX_IQC_AB, 0x0000_03FF, x as u32 >> 1);
            self.w32_mask(RX_IQC_AB, 0x03FF_0000, y as u32 >> 1 & 0x3FF);
        }
        match (t, r) {
            (Some(_), Some(_)) => "good",
            (Some(_), None) => "receiver gave no steady result",
            _ => "transmitter gave no steady result",
        }
    }

    fn iqk_8812a(&self) -> &'static str {
        const B: u32 = PATH_B;
        let g5 = self.channel > 14;
        let rfe = self.efuse.rfe;
        // a one-antenna stick has nothing on path B
        let paths = self.paths;
        let ready = |path: usize| self.r32(IQK_END[path]) & (1 << 10) != 0;

        // converters on, the radio's own control off
        self.page_c1(false);
        for a in [AFE_PWR1, AFE_PWR2, AFE_PWR1 + B, AFE_PWR2 + B] {
            self.w32(a, 0x7777_7777);
        }
        self.w32(RX_WAIT_CCA, 0x1979_1979);
        self.w32(RX_WAIT_CCA + B, 0x1979_1979);
        self.w32_mask(WIRE3_SW, 0xF, 4);
        self.w32_mask(WIRE3_SW + B, 0xF, 4);
        self.w32_mask(CK_MONH, 0x0700_0000, 7);
        self.w32_mask(CK_MONH + B, 0x0700_0000, 7);
        for path in 0..paths {
            self.rf_writes(
                path,
                &[
                    (RF_LUTWE, 0x80002),
                    (RF_MODE_TABLE_ADDR, 0x20000),
                    (RF_MODE_TABLE_DATA0, 0x3FFFD),
                    (RF_MODE_TABLE_DATA1, 0xFE83F),
                    (RF_TXA_PREPAD, 0x931D5),
                    (RF_RXBB2, 0x8A001),
                ],
            );
        }
        self.w32(DAC_RSTB, 0x8000);
        self.w32_mask(TXAGCIDX, 1 << 0, 1);
        self.w32_mask(TXAGCIDX + B, 1 << 0, 1);
        self.w32(IQK_COM00, 0x2900_2000);
        self.w32(IQK_COM32, 0xA900_2000);
        self.w32(IQK_COM96, 0x0046_2910);
        self.page_c1(true);
        let tx_pi = match (self.efuse.ext_pa_5g, rfe) {
            (true, 1) => 0x8214_03E3,
            (true, _) => 0x8214_03F7,
            (false, _) => 0x8214_03F1,
        };
        let rx_pi = if g5 { 0x6816_3E96 } else { 0x2816_3E96 };
        for p in [0, B] {
            self.w32(IQK_TX_PI + p, tx_pi);
            self.w32(IQK_RX_PI + p, rx_pi);
        }
        if !g5 && rfe == 3 {
            self.w32(IQK_TX_PI, if self.efuse.ext_pa_2g { 0x8214_03E3 } else { 0x8214_03F7 });
        }
        for p in [0, B] {
            self.w32(IQK_TX_TONE + p, 0x1800_8C10);
            self.w32(IQK_RX_TONE + p, 0x3800_8C10);
            self.w32(INTPO_SET + p, 0);
        }

        // the transmitters, both at once, until two runs of each agree
        let mut tx: [Vec<(i32, i32)>; 2] = Default::default();
        let mut tx_ok: [Option<(i32, i32)>; 2] = [None; 2];
        let mut retry = [0; 2];
        'tx: loop {
            self.w32(RFECTL, 0x0010_0000);
            self.w32(RFECTL + B, 0x0010_0000);
            self.iqk_shot();
            self.w32(RFECTL, 0);
            self.w32(RFECTL + B, 0);
            let finished = (0..20).any(|_| {
                if (0..paths).all(|p| tx_ok[p].is_some() || ready(p)) {
                    return true;
                }
                busy_wait_us(1000);
                false
            });
            for p in 0..paths {
                let failed = !finished || self.r32(IQK_END[p]) & (1 << 12) != 0;
                if !failed && tx_ok[p].is_none() {
                    tx[p].push((self.iqk_result(p, 0x0200_0000), self.iqk_result(p, 0x0400_0000)));
                } else {
                    retry[p] += 1;
                    if retry[p] == 10 {
                        break 'tx;
                    }
                }
            }
            for p in 0..paths {
                if tx[p].len() >= 2 {
                    tx_ok[p] = agree(&tx[p], 4, false, false);
                }
            }
            if (0..paths).all(|p| tx_ok[p].is_some()) || (0..paths).any(|p| retry[p] + tx[p].len() >= 10) {
                break;
            }
        }

        // keep the carrier leakage found on the way, then set the radios up for receiving
        self.page_c1(false);
        for path in 0..paths {
            self.rf_write(path, RF_TXMOD, 0x7FE00, self.rf_read(path, RF_DTXLOK, 0xFFC00));
        }
        for path in 0..paths {
            if tx_ok[path].is_some() {
                self.rf_writes(
                    path,
                    &[
                        (RF_LUTWE, 0x80000),
                        (RF_MODE_TABLE_ADDR, 0x30000),
                        (RF_MODE_TABLE_DATA0, 0x3F7FF),
                        (RF_MODE_TABLE_DATA1, 0xFE7BF),
                        (RF_RXBB2, 0x88001),
                        (RF_TXA_PREPAD, 0x931D1),
                        (RF_LUTWE, 0),
                    ],
                );
            }
        }
        self.w32_mask(IQK_COM00, 1 << 31, 1);
        self.w32_mask(IQK_COM00, 1 << 31, 0);
        self.w32(DAC_RSTB, 0x8000);
        self.w32(IQK_COM96, 0x0046_A890);
        for p in [0, B] {
            self.w32(RFE_PINMUX + p, 0x7777_7717);
            self.w32(RFE_INV + p, if rfe == 1 { 0x0000_0077 } else { 0x0200_0077 });
        }
        self.page_c1(true);
        for path in 0..2 {
            if tx_ok[path].is_some() {
                let p = path as u32 * B;
                self.w32(IQK_TX_TONE + p, 0x3800_8C10);
                self.w32(IQK_RX_TONE + p, 0x1800_8C10);
                self.w32(IQK_TX_PI + p, 0x8214_0119);
            }
        }

        // the receivers, one after the other (each with its transmitter's correction in place)
        let mut rx: [Vec<(i32, i32)>; 2] = Default::default();
        let mut rx_ok: [Option<(i32, i32)>; 2] = [None; 2];
        let mut retry = [0; 2];
        'rx: loop {
            for path in 0..2 {
                let Some((x, y)) = tx_ok[path] else { continue };
                let p = path as u32 * B;
                self.page_c1(false);
                self.w32_mask(IQK_COM00, 0x03FF_8000, x as u32 & 0x7FF);
                self.w32_mask(IQK_COM00, 0x0000_07FF, y as u32 & 0x7FF);
                self.page_c1(true);
                let pi = match (rfe, path) {
                    (1, _) => 0x2816_1500,
                    (_, 0) => 0x2816_0CC0,
                    _ => 0x2816_0CA0,
                };
                self.w32(IQK_RX_PI + p, pi);
                self.w32(RFECTL + p, 0x0030_0000);
                self.w32(RFECTL + p, 0x0010_0000);
                busy_wait_us(5000);
                self.w32(IQK_RX_PI + p, 0x3C00_0000);
                self.w32(RFECTL + p, 0);
            }
            let finished = (0..20).any(|_| {
                if (0..2).all(|p| tx_ok[p].is_none() || rx_ok[p].is_some() || ready(p)) {
                    return true;
                }
                busy_wait_us(1000);
                false
            });
            for p in 0..paths {
                let failed = !finished || self.r32(IQK_END[p]) & (1 << 11) != 0;
                if !failed && rx_ok[p].is_none() && tx_ok[p].is_some() {
                    rx[p].push((self.iqk_result(p, 0x0600_0000), self.iqk_result(p, 0x0800_0000)));
                } else {
                    retry[p] += 1;
                    if retry[p] == 10 {
                        break 'rx;
                    }
                }
            }
            for p in 0..2 {
                if rx[p].len() >= 2 {
                    rx_ok[p] = agree(&rx[p], 4, true, false);
                }
            }
            if (0..2).all(|p| rx_ok[p].is_some() || tx_ok[p].is_none()) {
                break;
            }
            if (0..2).any(|p| retry[p] + rx[p].len() >= 10 || rx[p].len() == 3) {
                break;
            }
        }

        // write the corrections
        for path in 0..paths {
            let p = path as u32 * B;
            let (x, y) = tx_ok[path].unwrap_or((0x200, 0));
            self.page_c1(true);
            self.w32_mask(LSSI_WRITE + p, 1 << 7, 1);
            self.w32_mask(IQK_DPD_CFG + p, 1 << 18, 1);
            self.w32_mask(IQK_DPD_CFG + p, 1 << 29, 1);
            self.w32_mask(CFG_PMPD + p, 1 << 29, 1);
            self.w32_mask(IQC_Y + p, 0x7FF, y as u32);
            self.w32_mask(IQC_X + p, 0x7FF, x as u32);
            let (x, y) = rx_ok[path].unwrap_or((0x200, 0));
            let (x, y) = (x as u32 >> 1, y as u32 >> 1);
            // out of range: leave the receiver uncorrected
            let (x, y) = if x >= 0x112 || (0x12..=0x3EE).contains(&y) { (0x100, 0) } else { (x, y) };
            self.page_c1(false);
            self.w32_mask(RX_IQC_AB + p, 0x0000_03FF, x);
            self.w32_mask(RX_IQC_AB + p, 0x03FF_0000, y & 0x3FF);
        }
        if tx_ok[..paths].iter().any(|o| o.is_none()) {
            "a transmitter gave no steady result"
        } else if rx_ok[..paths].iter().any(|o| o.is_none()) {
            "a receiver gave no steady result"
        } else {
            "good"
        }
    }

    // ------------------------------------------------------------ bring-up
    fn bring_up(&mut self) -> Result<(), String> {
        let chip = self.chip;
        let ver = self.r32(SYS_CFG1);
        if ver == u32::MAX {
            return Err("the dongle doesn't answer".into());
        }
        self.cut = (ver >> 12 & 0xF) as u8;
        crate::klog!("{USB_ID}: {} version {ver:#010x} (cut {})", chip.name, self.cut);
        self.mac_power_on()?;
        self.read_efuse()?;
        let e = &self.efuse;
        crate::klog!(
            "{USB_ID}: efuse MAC {} board {:#04x} crystal {:#04x} front end {} amplifiers {:#x}, {} antenna(s){}",
            crate::net::fmt_mac(e.mac),
            e.board,
            e.crystal,
            e.rfe,
            e.amps,
            self.paths,
            if e.btcoex { ", shared with Bluetooth" } else { "" }
        );
        self.pwr_seq(chip.off)?;

        // for real now (rtw88xxa_power_on)
        if chip.dual {
            for a in [RF_CTRL, RF_B_CTRL] {
                self.w8(a, 5);
                self.w8(a, 7);
            }
        }
        self.hw_reset();
        self.pwr_seq(chip.on)?;
        self.w16(CR, 0);
        self.set16(CR, 0x063F); // DMA, protocol, scheduler and security engines
        if !chip.dual && self.r8(SYS_CFG1 + 3) & 1 != 0 {
            self.set8(LDO_SWR_CTRL, 1 << 6);
        }
        self.init_page_list()?;
        self.set32(TXDMA_OFFSET_CHK, 1 << 9);
        self.download_firmware()?;
        crate::klog!("{USB_ID}: firmware running");
        self.mac_init();
        crate::klog!("{USB_ID}: MAC configured");
        self.phy_init();
        self.switch_band(true);
        crate::klog!("{USB_ID}: baseband and radio tables loaded");
        self.w32(SEC_CMD, 1 << 31 | 1 << 30); // no keys in the hardware
        self.w8(HWSEQ_CTRL, 0xFF);
        self.w32(BAR_MODE_CTRL, 0x0201_FFFF);
        self.w8(NAV_CTRL + 2, 0);
        self.clr8(GPIO_MUXCFG, 1 << 5);
        self.clr8(QUEUE_CTRL, 1 << 3);
        self.w8(FWHW_TXQ_CTRL + 1, 0x0F);
        self.w8(EARLY_MODE_CONTROL + 3, 0x01);
        self.w16(TX_RPT_TIME, 0x3DF0);
        self.w8(SYS_SDIO_CTRL, 0);
        self.w8(ACLK_MON, 0);
        self.w8(USB_HRPWM, 0);
        self.set32(FWHW_TXQ_CTRL, 1 << 12);
        if !chip.dual && self.efuse.btcoex {
            self.antenna_to_wifi();
        }
        // one frame per receive transfer
        self.w16(RXDMA_AGG_PG_TH, 1 << 8);
        self.set8(TXDMA_PQ_MAP, 1 << 2);
        self.link.rx_start();

        self.w32(RCR, RCR_VALUE);
        self.write_mac(MACID, &self.efuse.mac);
        self.w32_mask(CR, 0x3_0000, 0); // no link yet
        self.w8(BCN_CTRL, 1 << 3);
        self.set_channel(1);
        match self.errors() {
            0 => crate::klog!("{USB_ID}: ready on channel 1"),
            n => crate::klog!("{USB_ID}: ready on channel 1, though {n} register accesses failed"),
        }
        Ok(())
    }

    /// RTL8821AU with Bluetooth on the same radio: GH.OS.T has no Bluetooth, so Wi-Fi gets the
    /// antenna (rtw8821a_coex_cfg_init, and the Wi-Fi only position of coex_cfg_ant_switch).
    fn antenna_to_wifi(&self) {
        self.w8_mask(BT_TDMA_TIME, 0x3F, 0x5);
        self.w8(BT_COEX_ENH_INTR_CTRL, 1 << 2 | if self.efuse.bt_setting & 1 != 0 { 1 << 3 } else { 0 });
        self.w8(BT_STAT_CTRL, 0x3);
        self.set32(GPIO_MUXCFG, 1 << 5);
        self.clr32(LED_CFG, 1 << 23);
        self.set32(LED_CFG, 1 << 24);
        self.clr8(GNT_BT, 0x18);
        self.w8(RFE_INV, 0x77);
        self.w32_mask(RFE_INV, 0x3000_0000, 0x1);
    }

    // ------------------------------------------------------------ frames
    fn send(&mut self, f: &[u8]) -> bool {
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
        let rate = match (fixed, g2) {
            (true, true) => DESC_RATE1M,
            (true, false) => DESC_RATE6M,
            _ => DESC_RATE24M,
        };
        let mut desc = [0u32; 10];
        desc[0] = f.len() as u32 & 0xFFFF | 40 << 16 | (bmc as u32) << 24 | 1 << 26 | 1 << 31;
        desc[1] = QSEL_MGMT << 8 | retry_rates(fixed, g2) << 16;
        desc[3] = 1 << 8 | if fixed { 1 << 10 } else { 0 };
        desc[4] = rate | 0x1F << 8;
        desc[8] = 1 << 15;
        // the management queue's endpoint: high priority is the first one
        let ep = 3 - QUEUE_MAP[self.row()][4] as usize;
        self.send_frame(if ep < self.link.out_endpoints() { ep } else { 0 }, &desc, f)
    }

    fn rx_poll(&mut self) {
        let freq = chan_to_freq(self.channel);
        let mut got = Vec::new();
        self.receive(|r| {
            let firmware = r.status[2] & (1 << 28) != 0;
            if !firmware && r.data.len() > 4 {
                got.push((r.data[..r.data.len() - 4].to_vec(), self.signal(&r), freq));
            }
        });
        self.frames.extend(got);
        while self.frames.len() > 256 {
            self.frames.pop_front();
        }
    }

    /// Signal strength in dBm from the PHY status (rtw88xxa_query_phy_status).
    fn signal(&self, r: &RxFrame) -> i8 {
        if r.phy.len() < 8 {
            return -60;
        }
        let rate = r.status[3] & 0x7F;
        let dbm = if rate <= 0x03 {
            let (vga, lna) = ((r.phy[5] & 0x1F) as i32, r.phy[5] >> 5);
            if self.chip.dual {
                match lna {
                    7 => -94 + 2 * (27 - vga).max(0),
                    6 => -42 + 2 * (2 - vga),
                    5 => -36 + 2 * (7 - vga),
                    4 => -30 + 2 * (7 - vga),
                    3 => -18 + 2 * (7 - vga),
                    2 => 2 * (5 - vga),
                    1 => 14 - 2 * vga,
                    _ => 20 - 2 * vga,
                }
            } else {
                match lna {
                    0 => 15 - 2 * vga,
                    1 => -1 - 2 * vga,
                    2 => -17 - 2 * vga,
                    4 => -30 - 2 * vga,
                    5 => -38 - 2 * vga,
                    _ => -60,
                }
            }
        } else {
            let (a, b) = ((r.phy[0] & 0x7F) as i32, (r.phy[1] & 0x7F) as i32);
            (if self.paths == 2 { a.max(b) } else { a }) - 110
        };
        dbm.clamp(-120, 0) as i8
    }
}

/// Two calibration runs whose results lie within `limit` of each other: their average
/// (rtw88xxa_iqk_finish). `inner` and `outer` say whether to stop at the first match for a run,
/// and at the first run with a match; otherwise the last one counts.
fn agree(runs: &[(i32, i32)], limit: i32, inner: bool, outer: bool) -> Option<(i32, i32)> {
    let mut found = None;
    for (i, a) in runs.iter().enumerate() {
        for b in &runs[i + 1..] {
            if (a.0 - b.0).abs() < limit && (a.1 - b.1).abs() < limit {
                found = Some(((a.0 + b.0) / 2, (a.1 + b.1) / 2));
                if inner {
                    break;
                }
            }
        }
        if found.is_some() && outer {
            break;
        }
    }
    found
}

struct Radio {
    card: Card,
}

impl WifiHw for Radio {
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
        self.card.calibrate();
    }
    fn associated(&mut self, _bss: &crate::wifi::ieee80211::Bss, aid: u16) {
        self.card.connected = true;
        self.card.w32_mask(CR, 0x3_0000, 2); // managed, linked
        self.card.w32_mask(AID, 0x7FF, aid as u32);
        self.card.h2c([0x01, 0x01, 0, 0, 0, 0, 0, 0]); // media status: station 0 connected
    }
    fn disconnected(&mut self) {
        self.card.connected = false;
        self.card.w32_mask(CR, 0x3_0000, 0);
        self.card.h2c([0x01, 0, 0, 0, 0, 0, 0, 0]);
        self.card.write_mac(BSSID, &[0; 6]);
    }
    fn poll(&mut self) {
        self.card.rx_poll();
    }
}

/// Bring up a dongle the USB driver found (drivers/usbwifi.rs keeps track of it). Runs outside
/// the USB controller's lock and takes a few seconds: every register access is a USB request.
pub fn start_usb(link: UsbLink, name: &str, dual: bool) -> Result<(), String> {
    let chip: &'static ChipInfo = if dual { &C8812A } else { &C8821A };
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
    let mut card = Card::new(chip, link);
    if let Err(e) = card.bring_up() {
        crate::klog!("{USB_ID}: start failed: {e}");
        return Err(e);
    }
    crate::klog!("{USB_ID}: started in {} ms", crate::time::uptime_ms() - t);
    crate::wifi::attach(USB_ID, format!("{name} (USB)"), Box::new(Radio { card }));
    Ok(())
}
