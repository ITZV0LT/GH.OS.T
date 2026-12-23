//! The RTL8814A's own half of the driver: MAC setup, baseband, radio, channels, transmit power
//! and the IQ calibration (powering it on, loading its firmware and the packet buffer are the
//! same as for the newer chips, see the parent module).
//!
//! Written for GH.OS.T following Linux's rtw8814a.c (Realtek's, dual BSD/GPL), which served as
//! the reference; the register tables (tables8814a.rs) are generated from it.
//!
//! The chip has four radio paths. All of them receive; frames go out on two antennas, or three
//! on a USB 3 port. The baseband is of the RTL8812A's generation: the driver switches bands,
//! sets every rate's power and runs the IQ calibration itself.
//!
//! Untested on real hardware.

use super::*;

// ---------------------------------------------------------------- registers
const SYS_CLKR: u32 = 0x0008;
const RF_CTRLS: [u32; 4] = [0x001F, 0x0020, 0x0021, 0x0076];
const AFE_CTRL3: u32 = 0x002C;
const ACLK_MON: u32 = 0x003E;
const HIMR0: u32 = 0x00B0;
const HIMR1: u32 = 0x00B8;
const EFUSE_ACCESS: u32 = 0x00CF;
/// The baseband's reset bits are in its third byte (REG_SYS_CFG3_8814A + 2).
const BB_RESET: u32 = 0x1002;
const HWSEQ_CTRL: u32 = 0x0423;
const SPEC_SIFS: u32 = 0x0428;
const RETRY_LIMIT: u32 = 0x042A;
const RRSR: u32 = 0x0440;
const MAX_AGGR_NUM: u32 = 0x04CA;
const EDCA_BE_PARAM: u32 = 0x0508;
const EDCA_BK_PARAM: u32 = 0x050C;
const BCNTCFG: u32 = 0x0510;
const BCN_MAX_ERR: u32 = 0x055D;
const MISC_CTRL: u32 = 0x0577;
const MAC_SPEC_SIFS: u32 = 0x063A;
const ACKTO: u32 = 0x0640;
const NAV_CTRL: u32 = 0x0650;
const GNT_BT: u32 = 0x0765;
const USB_MOD: u32 = 0xF008;

// Baseband. Paths A and B have their registers at 0xC00 and 0xE00, C and D at 0x1800 and 0x1A00.
const PATHS: [u32; 4] = [0x0C00, 0x0E00, 0x1800, 0x1A00];
const RX_IQC_AB: u32 = 0x10;
const RX_IQC_CD: u32 = 0x14;
const TXSCALE: u32 = 0x1C;
const CK_MONH: u32 = 0x5C;
const AFE_PWR1: u32 = 0x60;
const TXAGC_IDX: u32 = 0x94;
const PINMUX: [u32; 4] = [0x0CB0, 0x0EB0, 0x18B4, 0x1AB4];
const RFE_INVSEL_D: u32 = 0x1ABC;
const RFE_SELSW0_D: u32 = 0x0FF0_0000;
const RFE_INV0: u32 = 0x0CBC;
const CCK_RPT_FORMAT: u32 = 0x0804;
const TX_TIMING: u32 = 0x0810;
const CSI_MASK_SETTING1: u32 = 0x0874;
const NBI_SETTING: u32 = 0x087C;
const NBI_ENABLE: u32 = 1 << 13;
const CSI_FIX_MASK: [u32; 4] = [0x0880, 0x0884, 0x0898, 0x089C];
const DBGSEL: u32 = 0x08FC;
const DAC_RSTB: u32 = 0x090C;
const PSD: u32 = 0x0910;
const AGC_TABLE: u32 = 0x0958;
const FAS: u32 = 0x09A4;
const CCK_RXSB: u32 = 0x0A00;
const CCK_RX: u32 = 0x0A04;
const CCK_PRECTRL: u32 = 0x0A14;
const CCK_IQ_WEIGHT: u32 = 0x0300;
const CCK_TX_FILTER1: u32 = 0x0A20;
const CCK_TX_FILTER2: u32 = 0x0A24;
const CCK_DEBUG_PORT: u32 = 0x0A28;
const CCK_CCA: u32 = 0x0A70;
const CCK_ANTSEL: u32 = 0x0A74;
const DBGRPT: u32 = 0x0FA0;
const RFE_INIT: u32 = 0x1994;
const TXAGC_TABLE: u32 = 0x1998;
/// The IQ calibration engine: command, page, result, and the TX and RX corrections it found.
const IQK_CMD: u32 = 0x1B00;
const IQK_RESULT: u32 = 0x1B08;
const IQK_TX: u32 = 0x1B38;
const IQK_RX: u32 = 0x1B3C;
const IQK_CTL: u32 = 0x1B80;

// Radio
const RF_AC: u32 = 0x00;
const RF_DTXLOK: u32 = 0x08;
const RF_CFGCH: u32 = 0x18;
const RF_RCK1: u32 = 0x1C;
const RF_GAINTX: u32 = 0x56;
const RF_TXMOD: u32 = 0x58;
const RF_RXBB2: u32 = 0x8F;

const RX_PSEL_RST: u32 = 1 << 28 | 1 << 29;

/// Signal strength from the PHY status in front of a received frame (rtw8814a_query_phy_status).
pub(super) fn signal(p: &[u8], rate: u8) -> i8 {
    let dbm = if rate <= 0x03 {
        let vga = (p[5] & 0x1F) as i32;
        match p[5] >> 5 {
            7 => -38 - 2 * vga,
            5 => -28 - 2 * vga,
            3 => -8 - 2 * vga,
            2 => -1 - 2 * vga,
            _ => 0,
        }
    } else {
        // paths A and C sometimes report far too much: take the second lowest of the four
        let mut gain = [p[0], p[1], p[23], p[24]].map(|g| (g & 0x7F) as i32);
        gain.sort_unstable();
        gain[1] - 110
    };
    dbm.clamp(-120, 0) as i8
}

impl Card {
    /// Allow (or forbid) reading the efuse.
    pub(super) fn efuse_access(&self, on: bool) {
        if on {
            self.w8(EFUSE_ACCESS, 0x69);
            self.w16(REG_SYS_FUNC_EN, self.r16(REG_SYS_FUNC_EN) | 1 << 12);
            self.w16(SYS_CLKR, self.r16(SYS_CLKR) | 1 << 5 | 1 << 1);
        } else {
            self.w8(EFUSE_ACCESS, 0);
        }
    }

    // ------------------------------------------------------------ MAC
    pub(super) fn mac_init_8814a(&self) {
        self.w16(REG_CR, MAC_TRX_ENABLE as u16 | 1 << 9 | 1 << 10);
        self.load_table(tables8814a::MAC, |c, a, d| c.w8(a, d as u8));
        self.w8(REG_AUTO_LLT_V1 + 3, 3 << 1);
        self.w32(HIMR0, 0);
        self.w32(HIMR1, 0);
        self.w32_mask(RRSR, 0xF_FFFF, 0xF_FFFF);
        self.w16(RETRY_LIMIT, 0x3030);
        // frame filters: all management frames, PS-Poll, all data frames
        self.w16(REG_RXFLTMAP0, 0xFFFF);
        self.w16(REG_RXFLTMAP1, 0x0400);
        self.w16(REG_RXFLTMAP2, 0xFFFF);
        self.w8(MAX_AGGR_NUM, 0x36);
        self.w8(MAX_AGGR_NUM + 1, 0x36);
        // timing
        self.w16(SPEC_SIFS, 0x100A);
        self.w16(MAC_SPEC_SIFS, 0x100A);
        self.w16(REG_SIFS, 0x100A);
        self.w16(REG_SIFS + 2, 0x100A);
        self.w32(EDCA_BE_PARAM, 0x005E_A42B);
        self.w32(EDCA_BK_PARAM, 0x0000_A44F);
        self.w32(REG_EDCA_VI_PARAM, 0x005E_A324);
        self.w32(REG_EDCA_VO_PARAM, 0x002F_A226);
        self.set8(REG_FWHW_TXQ_CTRL, 1 << 7);
        self.w8(ACKTO, 0x80);
        self.w16(REG_BCN_CTRL, (BIT_DIS_TSF_UDT as u16) << 8 | BIT_DIS_TSF_UDT as u16);
        self.w32_mask(REG_TBTT_PROHIBIT, 0xF_FFFF, 0x04 | 0x064 << 8);
        self.w8(REG_DRVERLYINT, 0x05);
        self.w8(REG_BCNDMATIM, 0x02);
        self.w16(BCNTCFG, 0x4413);
        self.w8(BCN_MAX_ERR, 0xFF);
        self.w32(REG_FAST_EDCA_VOVI, 0x0807_0807);
        self.w32(REG_FAST_EDCA_BEBK, 0x0807_0807);
        if self.usb.as_ref().is_some_and(|u| u.link.speed >= 4) {
            // USB 3: no U1/U2 sleep (it disturbs 2.4 GHz), and commands must get through
            self.clr8(USB_MOD, 1 << 4 | 1 << 3);
            self.w16(0xF002, 0);
            self.clr8(REG_SW_AMPDU_BURST_MODE_CTRL, 1 << 6);
        }
    }

    // ------------------------------------------------------------ baseband and radio
    fn crystal(&self, cap: u8) {
        self.w32_mask(AFE_CTRL3, 0x07FF_8000, cap as u32 | (cap as u32) << 6);
    }

    pub(super) fn phy_set_param_8814a(&mut self) {
        // power on the baseband and the four radios
        self.set8(REG_SYS_FUNC_EN, 1 << 2);
        self.set8(BB_RESET, 0x03);
        for a in RF_CTRLS {
            self.w8(a, 0x07);
        }
        self.load_table(tables8814a::BB, |c, a, d| match a {
            0xFE => busy_wait_us(50_000),
            0xFD => busy_wait_us(5_000),
            0xFC => busy_wait_us(1_000),
            0xFB => busy_wait_us(50),
            0xFA => busy_wait_us(5),
            0xF9 => busy_wait_us(1),
            _ => c.w32(a, d),
        });
        self.load_table(tables8814a::AGC, |c, a, d| c.w32(a, d));
        self.crystal(self.efuse.crystal_cap & 0x3F);
        // 802.11b frames: sent on path B, received on B
        self.clr32(REG_CCK0_FAREPORT, 1 << 18 | 1 << 22);
        self.w32_mask(CCK_RX, 0xF000_0000, 0x4);
        self.w32_mask(CCK_RX, 0x0F00_0000, 0x5);
        for (path, table) in [tables8814a::RF_A, tables8814a::RF_B, tables8814a::RF_C, tables8814a::RF_D].into_iter().enumerate() {
            self.load_table(table, |c, a, d| match a {
                0xFFE => busy_wait_us(50_000),
                0xFE => busy_wait_us(100),
                _ => {
                    c.write_rf_p(path, a, RFREG_MASK, d);
                    busy_wait_us(1);
                }
            });
        }
        // path A's filter calibration is good for all
        let rck = self.read_rf_p(0, RF_RCK1, RFREG_MASK);
        for path in 1..4 {
            self.write_rf_p(path, RF_RCK1, RFREG_MASK, rck);
        }
        self.set32(REG_RXPSEL, RX_PSEL_RST);
        self.w8(HWSEQ_CTRL, 0xFF);
        self.w32(REG_BAR_MODE_CTRL, 0x0201_FFFF);
        self.w8(MISC_CTRL, 0x03);
        self.w8(NAV_CTRL + 2, 0);
        self.clr8(REG_GPIO_MUXCFG, 1 << 5);
        // 802.11b receiver: no antenna diversity, clear-channel detection on two paths
        self.w32_mask(CCK_RXSB, 1 << 15, 0);
        self.w32_mask(CCK_CCA, 1 << 7, 0);
        self.w32_mask(CCK_ANTSEL, 1 << 8, 0);
        self.w32_mask(CCK_PRECTRL, 1 << 7, 0);
        self.w32_mask(CCK_TX_FILTER1, 0x30, 1);
        self.w32_mask(REG_ENRXCCA, 1 << 28, 1);
        // front-end pins
        match self.efuse.rfe_option {
            1 | 2 => {
                self.w32_mask(RFE_INIT, 0xF, 0xF);
                self.set8(REG_GPIO_MUXCFG + 2, 0xF0);
            }
            0 => {
                self.w32_mask(RFE_INIT, 0xF, 0xF);
                self.set8(REG_GPIO_MUXCFG + 2, 0xC0);
            }
            _ => {}
        }
        self.clr8(REG_QUEUE_CTRL, 1 << 3);
        self.w8(NAV_CTRL + 2, 235);
        self.w8(REG_FWHW_TXQ_CTRL + 1, 0x1F);
        // forget a requested switch between USB 2 and 3
        self.w8(REG_SYS_SDIO_CTRL, 0);
        self.w8(ACLK_MON, 0);
        self.ch_param = [0; 3];
    }

    /// There is no Bluetooth on this chip: the radio is Wi-Fi's.
    pub(super) fn coex_8814a(&mut self) {
        self.set8(REG_SYS_FUNC_EN, 0x03);
        self.clr8(REG_SYS_SDIO_CTRL + 3, 1 << 2); // path C doesn't work with this on
        self.w8(0xFF1A, 0);
        self.h2c_cmd([0x69, 0x0C, 0x01, 0, 0, 0, 0, 0]); // no longer Wi-Fi slots for Bluetooth
        self.set8(REG_BCN_CTRL, BIT_EN_BCN_FUNCTION);
        // responses and beacons are high priority
        self.w8_mask(REG_BT_COEX_TABLE_H, 1 << 3, 1);
        self.w8_mask(REG_BT_COEX_TABLE_H, 1 << 4, 1);
        self.w8_mask(REG_BT_COEX_TABLE_H + 3, 1 << 3, 1);
        self.h2c_cmd([0x61, 0x01, 0, 0, 0, 0, 0, 0]); // ask for Bluetooth's state, as Linux does
    }

    // ------------------------------------------------------------ channels
    pub(super) fn set_channel_8814a(&mut self, ch: u8) {
        self.channel = ch;
        let g2 = ch <= 14;
        let was_g2 = self.r8(REG_CCK_CHECK) & 1 << 7 == 0;
        if g2 != was_g2 {
            self.switch_band(g2);
        }
        // clock tracking, the radios' channel, and the gain table
        let area = match ch {
            36..=48 => 0x494,
            50..=64 => 0x453,
            100..=116 => 0x452,
            118.. => 0x412,
            _ => 0x96A,
        };
        self.w32_mask(REG_CLKTRK, 0x1FFE_0000, area);
        let band = match ch {
            36..=64 => 0x101,
            100..=140 => 0x301,
            141.. => 0x501,
            _ => 0,
        };
        for path in 0..4 {
            self.write_rf_p(path, RF_CFGCH, 0x7_03FF, band << 8 | ch as u32);
        }
        match ch {
            36..=64 => self.w32_mask(AGC_TABLE, 0x1F, 1),
            100..=144 => self.w32_mask(AGC_TABLE, 0x1F, 2),
            149.. => self.w32_mask(AGC_TABLE, 0x1F, 3),
            _ => {}
        }
        // 802.11b transmit filter
        if g2 {
            let (f2, port) = match ch {
                1..=11 => (0x090E_1317, 0x0204),
                12 | 13 => (0x090E_1217, 0x0305),
                _ => (0x0000_0E17, 0),
            };
            self.w32(CCK_TX_FILTER1, 0x1A1B_0030);
            self.w32(CCK_TX_FILTER2, f2);
            self.w32(CCK_DEBUG_PORT, port);
        }
        // 20 MHz
        self.w16(REG_WMAC_TRXPTCL_CTL, self.r16(REG_WMAC_TRXPTCL_CTL) & !0x0180);
        self.w8(REG_DATA_SC, 0);
        self.width_20mhz();
        for path in 0..4 {
            self.write_rf_p(path, RF_CFGCH, 0x0C00, 3);
        }
        self.restart_adc();
        self.avoid_spurs(ch);
        self.set_tx_power_8814a(ch);
    }

    fn width_20mhz(&self) {
        self.w32_mask(REG_ADCCLK, 0x3, 0);
        self.w32_mask(REG_CCASEL, 0xF000, 6);
    }

    /// The front end, receiver and baseband swing for a band.
    fn switch_band(&self, g2: bool) {
        self.clr8(BB_RESET, 1 << 0); // clocks off meanwhile
        let rfe = self.efuse.rfe_option;
        if g2 {
            self.w32_mask(AGC_TABLE, 0x1F, 0);
            let (abc, d, inv) = match rfe {
                2 => (0x7270_7270, Some(0x7770_7770), 0x72),
                1 => (0x7777_7777, Some(0x7777_7777), 0x77),
                _ => (0x7777_7777, None, 0x77),
            };
            self.front_end(abc, d, inv);
            self.w32_mask(REG_TXPSEL, 0xF0, 0x2);
            self.w32_mask(CCK_RX, 0x0F00_0000, 0x5);
            self.w32_mask(REG_RXPSEL, RX_PSEL_RST, 0x3);
            self.w8(REG_CCK_CHECK, 0);
            self.w32_mask(REG_ENTXCCK, 1 << 18, 0);
        } else {
            self.w8(REG_CCK_CHECK, 1 << 7);
            self.w32_mask(REG_ENTXCCK, 1 << 18, 1);
            let (abc, d, inv) = match rfe {
                2 => (0x3717_3717, 0x7717_7717, 0x37),
                1 => (0x3317_3317, 0x7717_7717, 0x33),
                _ => (0x5477_5477, 0x5477_5477, 0x54),
            };
            self.front_end(abc, Some(d), inv);
            self.w32_mask(REG_TXPSEL, 0xF0, 0x0);
            self.w32_mask(CCK_RX, 0x0F00_0000, 0xF);
            self.w32_mask(REG_RXPSEL, RX_PSEL_RST, 0x2);
        }
        let swing = if g2 { self.efuse.tx_bb_swing_2g } else { self.efuse.tx_bb_swing_5g };
        for (path, base) in PATHS.into_iter().enumerate() {
            self.w32_mask(base + TXSCALE, 0xFFE0_0000, [0x200, 0x16A, 0x101, 0x0B6][(swing >> (2 * path) & 3) as usize]);
        }
        self.width_20mhz();
        self.set8(BB_RESET, 1 << 0);
    }

    fn front_end(&self, abc: u32, d: Option<u32>, invert: u32) {
        for a in &PINMUX[..3] {
            self.w32(*a, abc);
        }
        if let Some(d) = d {
            self.w32(PINMUX[3], d);
        }
        self.w32_mask(RFE_INVSEL_D, RFE_SELSW0_D, invert);
    }

    /// The first chip revision's ADC clocks need a restart after a change (rtw8814a_adc_clk).
    fn restart_adc(&self) {
        if self.cut != 0 {
            return;
        }
        let pause = self.r8(REG_TXPAUSE);
        let (dbg, rx) = (self.r32(DBGSEL), self.r32(REG_RXPSEL));
        self.w8(REG_TXPAUSE, 0x3F);
        let iqc = PATHS.map(|p| {
            let v = self.r32(p + RX_IQC_AB);
            self.w32(p + RX_IQC_AB, 0);
            self.w32(p + RX_IQC_CD, 0);
            v
        });
        self.w32_mask(CCK_PRECTRL, CCK_IQ_WEIGHT, 0x3);
        // wait until the MAC is idle
        self.w32(DBGSEL, 0);
        for _ in 0..1000 {
            if self.r32(DBGRPT) & 0x803E_0008 == 0 {
                break;
            }
        }
        let all = |reg: u32, values: &[u32]| {
            for p in PATHS {
                for v in values {
                    self.w32(p + reg, *v);
                }
            }
        };
        self.w8(REG_RXPSEL, 0x11);
        self.w32_mask(DAC_RSTB, 1 << 13, 1);
        self.w8_mask(GNT_BT, 0x06, 3);
        self.w32_mask(CCK_RPT_FORMAT, 1 << 2, 1);
        // power off, clock off
        all(AFE_PWR1, &[0x1580_0002, 0x0180_8003]);
        self.w8_mask(GNT_BT, 0x04, 0);
        self.w32_mask(CCK_RPT_FORMAT, 1 << 2, 0);
        all(CK_MONH, &[0x0D08_0058]);
        // power on, clock off; then clock on
        all(CK_MONH, &[0x0D00_0058]);
        all(AFE_PWR1, &[0x0580_8032]);
        self.w8_mask(GNT_BT, 0x04, 1);
        self.w32_mask(CCK_RPT_FORMAT, 1 << 2, 1);
        // back to normal
        all(AFE_PWR1, &[0x0580_8032]);
        all(AFE_PWR1, &[0x0580_0002, 0x0780_8003]);
        self.w8_mask(GNT_BT, 0x06, 0);
        self.w32_mask(CCK_RPT_FORMAT, 1 << 2, 0);
        self.w32_mask(DAC_RSTB, 1 << 13, 0);
        self.w8(REG_TXPAUSE, pause);
        self.w32(DBGSEL, dbg);
        self.w32(REG_RXPSEL, rx);
        for (p, v) in PATHS.into_iter().zip(iqc) {
            self.w32(p + RX_IQC_AB, v);
            self.w32(p + RX_IQC_CD, 0x0100_0000);
        }
        self.w32_mask(CCK_PRECTRL, CCK_IQ_WEIGHT, 0);
    }

    /// Filter out the interference the chip makes itself (rtw8814a_spur_calibration, 20 MHz).
    fn avoid_spurs(&mut self, ch: u8) {
        const CCA_140: u32 = 0x7543_8170;
        const PD_140: u32 = 0x79A1_8A0A;
        let rfe = self.efuse.rfe_option;
        let notch = ch == 153 && rfe <= 2;
        if notch {
            self.w32_mask(NBI_SETTING, 0x000F_E000, 0x1E >> 1);
            self.w32_mask(CSI_MASK_SETTING1, 1, 1);
            for a in &CSI_FIX_MASK[..3] {
                self.w32(*a, 0);
            }
            self.w32_mask(CSI_FIX_MASK[3], 1 << 16, 1);
        }
        if rfe == 0 {
            // channel 140 wants its own detection thresholds
            if ch == 140 {
                if self.ch_param[0] == 0 {
                    self.ch_param[0] = self.r32(REG_CCASEL);
                }
                if self.ch_param[1] == 0 {
                    self.ch_param[1] = self.r32(REG_PDMFTH);
                }
                self.w32(REG_CCASEL, CCA_140);
                self.w32(REG_PDMFTH, PD_140);
            } else {
                if self.r32(REG_CCASEL) == CCA_140 && self.ch_param[0] != 0 {
                    self.w32(REG_CCASEL, self.ch_param[0]);
                }
                if self.r32(REG_PDMFTH) == PD_140 && self.ch_param[1] != 0 {
                    self.w32(REG_PDMFTH, self.ch_param[1]);
                }
                self.ch_param[0] = self.r32(REG_CCASEL);
                self.ch_param[1] = self.r32(REG_PDMFTH);
            }
        }
        if !notch {
            self.w32_mask(NBI_SETTING, 0x000F_E000, 0xFC >> 1);
            self.w32_mask(CSI_MASK_SETTING1, 1, 0);
            for a in CSI_FIX_MASK {
                self.w32(a, 0);
            }
        }
        // narrow-band interference on 2.4 GHz
        if !matches!(rfe, 0 | 1 | 6 | 7) {
            return;
        }
        let tone = match ch {
            14 => 2480,
            4..=8 => 2440,
            _ => {
                self.w32_mask(NBI_SETTING, NBI_ENABLE, 0);
                return;
            }
        };
        const TONES: [u32; 27] = [
            25, 55, 85, 115, 135, 155, 185, 205, 225, 245, 265, 285, 305, 335, 355, 375, 395, 415, 435, 455, 485, 505, 525, 555, 585, 615, 635,
        ];
        let distance = (2412 + (ch as u32 - 1) * 5).abs_diff(tone) << 5;
        let index = TONES.iter().position(|&t| distance < t).map_or(0, |i| i as u32 + 1);
        self.w32_mask(NBI_SETTING, 0x000F_C000, index);
        self.w32_mask(NBI_SETTING, NBI_ENABLE, 1);
    }

    /// Power of the rates GH.OS.T sends at (802.11a/b/g), on every path.
    fn set_tx_power_8814a(&self, ch: u8) {
        for path in 0..4 {
            for rate in if ch <= 14 { 0x00..=0x0Bu8 } else { 0x04..=0x0B } {
                let power = (self.tx_power(path, ch, rate) + 2).min(0x3F);
                let v = 0x0080_1000 | (power as u32) << 24 | (path as u32) << 8 | rate as u32;
                self.w32(TXAGC_TABLE, v);
                if rate == 0 {
                    self.w32(TXAGC_TABLE, v); // the first write only turns the table on
                }
            }
        }
    }

    // ------------------------------------------------------------ IQ calibration
    /// Measure and correct the radios' IQ imbalance on this channel (rtw8814a_do_iqk). Transmits
    /// test tones inside the chip for a few hundred milliseconds.
    pub(super) fn iqk_8814a(&self) {
        const MAC: [u32; 2] = [0x520, 0x550];
        const BB: [u32; 14] = [0xA14, 0x808, 0x838, 0x90C, 0x810, 0xCB0, 0xEB0, 0x18B4, 0x1AB4, 0x1ABC, 0x9A4, 0x764, 0xCBC, 0x910];
        let mac = MAC.map(|a| self.r32(a));
        let bb = BB.map(|a| self.r32(a));
        self.iqk_afe(true);
        let rf: [u32; 4] = core::array::from_fn(|p| self.read_rf_p(p, RF_AC, RFREG_MASK));
        // stop everything else
        self.w8(REG_TXPAUSE, 0x3F);
        self.clr32(REG_BCN_CTRL, (BIT_EN_BCN_FUNCTION as u32) << 8 | BIT_EN_BCN_FUNCTION as u32);
        self.w8(REG_RXPSEL, 0);
        self.w32_mask(REG_CCA2ND, 0xF, 0xE);
        self.set32(CCK_PRECTRL, CCK_IQ_WEIGHT);
        for a in PINMUX {
            self.w32(a, 0x7777_7777);
        }
        self.w32_mask(RFE_INVSEL_D, RFE_SELSW0_D, 0x77);
        self.w32_mask(PSD, 0x00C0_0000, 0);
        self.w32_mask(RFE_INV0, 0xF, 0);

        let failed = self.iqk_run();
        if failed != 0 {
            crate::klog!("{}: IQ calibration incomplete (paths and directions {failed:#04x})", self.tag);
        }

        self.iqk_reset();
        self.iqk_afe(false);
        for (a, v) in MAC.into_iter().zip(mac).chain(BB.into_iter().zip(bb)) {
            self.w32(a, v);
        }
        for path in 0..4 {
            self.write_rf_p(path, RF_LUTWE, RFREG_MASK, 0);
        }
        for path in 0..4 {
            self.write_rf_p(path, RF_RXBB2, RFREG_MASK, 0x88001);
        }
        for (path, v) in rf.into_iter().enumerate() {
            self.write_rf_p(path, RF_AC, RFREG_MASK, v);
        }
    }

    fn iqk_afe(&self, on: bool) {
        for p in PATHS {
            self.w32(p + AFE_PWR1, if on { 0x0E80_8003 } else { 0x0780_8003 });
        }
        self.w32_mask(DAC_RSTB, 1 << 13, 1);
        self.set8(GNT_BT, 0x06);
        self.clr8(GNT_BT, 0x06);
        self.set32(CCK_RPT_FORMAT, 1 << 2);
        self.clr32(CCK_RPT_FORMAT, 1 << 2);
    }

    fn iqk_reset(&self) {
        self.w32(IQK_CMD, 0xF800_0000);
        self.w32(IQK_CTL, 0x0000_0006);
        self.w32(IQK_CMD, 0xF800_0000);
        self.w32(IQK_CTL, 0x0000_0002);
    }

    /// Give the engine a command and wait for it (`first` µs, then up to `most` µs more).
    fn iqk_command(&self, cmd: u32, first: u64, most: u64) -> bool {
        self.w32(IQK_CMD, cmd);
        busy_wait_us(first);
        for _ in 0..=most / 1000 {
            if self.r32(IQK_CMD) & 1 == 0 {
                return true;
            }
            busy_wait_us(1000);
        }
        false
    }

    /// Calibrate: returns a bit per path that failed (low half transmitting, high half receiving).
    fn iqk_run(&self) -> u8 {
        let g2 = self.channel <= 14;
        let mut failed = 0;
        for path in 0..4 {
            self.write_rf_p(path, RF_TXMOD, 1 << 19, 1);
        }
        for p in PATHS {
            self.w32_mask(p + TXAGC_IDX, 0x0C01, 0x401);
        }
        self.w32(IQK_CMD, if g2 { 0xF800_0EF1 } else { 0xF800_0FF1 });
        busy_wait_us(1000);
        self.w32(TX_TIMING, 0x2010_1063);
        self.w32(DAC_RSTB, 0x0B00_C000);
        // the local oscillator's leak
        for path in 0..4u32 {
            self.w32_mask(FAS, 0x0030_0000, path);
            if !self.iqk_command(0xF800_0001 | 0x10 << path, 1000, 10_000) {
                self.iqk_reset();
                self.write_rf_p(path as usize, RF_DTXLOK, RFREG_MASK, 0x08400);
                continue;
            }
            self.w32(IQK_CMD, 0xF800_0000 | path << 1);
            self.w32(0x1BD4, 0x003F_0001);
            let spread = |v: u32| {
                let mut t = (v + 0x10) & 0x1F;
                for i in 1..5 {
                    t += (t & 1 << (4 - i)) << (i * 2);
                }
                t >> 4
            };
            let i = spread(self.r32_mask(0x1BFC, 0x003E_0000));
            let q = spread(self.r32_mask(0x1BFC, 0x0000_003E));
            self.write_rf_p(path as usize, RF_DTXLOK, 0x07C00, q);
            self.write_rf_p(path as usize, RF_DTXLOK, 0xF8000, i);
        }
        // transmitting
        let mut tx = [None; 4];
        for path in 0..4u32 {
            if self.iqk_shot(path, 3, |_| {}) {
                tx[path as usize] = Some(self.r32(IQK_TX));
            } else {
                failed |= 1 << path;
            }
        }
        // receiving, and putting the results to use
        for path in 0..4u32 {
            let ok = self.iqk_shot(path, 9, |c| {
                if g2 {
                    c.write_rf_p(path as usize, RF_LUTDBG, 1 << 11, 1);
                    c.write_rf_p(path as usize, RF_GAINTX, 0xF_FFFF, 0x51CE1);
                    match path {
                        0 | 1 => c.w32(PINMUX[1], 0x5477_5477),
                        2 => c.w32(PINMUX[2], 0x5477_5477),
                        _ => {
                            c.w32(RFE_INVSEL_D, 0x7540_0000);
                            c.w32(PINMUX[3], 0x7777_7777);
                        }
                    }
                }
            });
            let apply = PATHS[path as usize] + TXAGC_IDX;
            if ok {
                self.w32(IQK_RX, 0x2000_0000);
                self.r32(IQK_RX);
            }
            match tx[path as usize] {
                Some(v) => self.w32(IQK_TX, v),
                None => self.w32_mask(apply, 1 << 0, 0),
            }
            if !ok {
                self.w32_mask(apply, 0x0C00, 0);
                failed |= 0x10 << path;
            }
            if g2 {
                self.write_rf_p(path as usize, RF_LUTDBG, 1 << 11, 0);
            }
        }
        failed
    }

    /// One direction of one path, with up to three more tries; leaves the path's page selected.
    fn iqk_shot(&self, path: u32, kind: u32, before: impl Fn(&Self)) -> bool {
        let mut ok = false;
        for _ in 0..4 {
            self.w32_mask(FAS, 0x0030_0000, path);
            before(self);
            if !self.iqk_command(0xF800_0001 | kind << 8 | 0x10 << path, 10_000, 20_000) {
                self.iqk_reset();
                continue;
            }
            if self.r32(IQK_RESULT) & 1 << 26 == 0 {
                ok = true;
                break;
            }
        }
        self.w32(IQK_CMD, 0xF800_0000 | path << 1);
        ok
    }
}
