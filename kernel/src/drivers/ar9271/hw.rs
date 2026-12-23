//! The AR9271's registers: waking it up, its EEPROM, resetting and calibrating the radio, transmit
//! power, channels. Follows OpenBSD's athn(4) (athn.c, ar5008.c, ar9280.c, ar9285.c; notice in
//! mod.rs), for this chip only: 2.4 GHz, 20 MHz channels.

use super::*;

/// The chip's clock in MHz.
const CLOCK: u32 = 44;
/// Hardware transmit queues, and which of them have a special purpose.
const QUEUES: u32 = 8;
const Q_PS_POLL: u32 = 1;
const Q_POWER_SAVE: u32 = 5;
const Q_AFTER_BEACON: u32 = 6;
const Q_BEACON: u32 = 7;
const LED_PIN: u32 = 15;
const GPIO_PINS: u32 = 16;
const KEYS: u32 = 128;
/// Receive (the bit is another one on later chips).
const CR_RXE: u32 = 0x0004;
/// Analog registers need a moment after each write.
const ANALOG: core::ops::RangeInclusive<u32> = 0x7800..=0x78B4;

// where things are in the EEPROM's contents
const ROM_WORDS: u32 = 188;
const ROM_VERSION: usize = 4;
const ROM_FLAGS: usize = 6;
const ROM_MAC: usize = 12;
const ROM_RX_CHAINS: usize = 18;
const ROM_TX_CHAINS: usize = 19;
const ROM_RF_SILENT: usize = 20;
const ROM_TX_GAIN_TYPE: usize = 31;
const ROM_ANT_CHAIN: usize = 52;
const ROM_ANT_COMMON: usize = 56;
const ROM_SWITCH_SETTLING: usize = 61;
const ROM_TXRX_ATTEN: usize = 62;
const ROM_RXTX_MARGIN: usize = 63;
const ROM_ADC_DESIRED: usize = 64;
const ROM_TX_END_XPA_OFF: usize = 67;
const ROM_TX_END_RX_ON: usize = 68;
const ROM_TX_FRAME_XPA_ON: usize = 69;
const ROM_THRESH62: usize = 70;
const ROM_PD_GAINS: usize = 72;
const ROM_IQ_I: usize = 74;
const ROM_IQ_Q: usize = 75;
const ROM_PD_OVERLAP: usize = 76;
const ROM_OB_01: usize = 77;
const ROM_DB1_01: usize = 78;
const ROM_TX_FRAME_DATA: usize = 80;
const ROM_TX_FRAME_PA_ON: usize = 81;
const ROM_BSW_ATTEN: usize = 83;
const ROM_BSW_MARGIN: usize = 84;
const ROM_XATTEN2_DB: usize = 86;
const ROM_XATTEN2_MARGIN: usize = 87;
const ROM_DB2_01: usize = 88;
const ROM_MODAL_VERSION: usize = 89;
const ROM_OB_234: usize = 90;
const ROM_DB1_234: usize = 92;
/// Known interference: five entries of 4 bytes.
const ROM_SPURS: usize = 100;
/// Three frequencies the power detector was measured at, and the measurements (20 bytes each:
/// power and detector reading at 5 points, for two gains).
const ROM_PIERS: usize = 120;
const ROM_PIER_DATA: usize = 123;
// target powers, three entries each: frequency and power per group of rates
const ROM_POWER_CCK: usize = 183;
const ROM_POWER_OFDM: usize = 198;
const ROM_POWER_HT20: usize = 213;

/// Powers are stored in half dB above -5 dBm; the registers take no more than this.
const POWER_OFFSET: i32 = 10;
const POWER_MAX: i32 = 63;
/// Points of the power detector's table.
const PDADCS: usize = 128;

/// Frequency of a channel in the EEPROM's terms.
fn frequency_code(ch: u8) -> i32 {
    chan_to_freq(ch) as i32 - 2300
}

fn interpolate(x: i32, x1: i32, y1: i32, x2: i32, y2: i32) -> i32 {
    if x1 == x2 { y1 } else { y1 + (x - x1) * (y2 - y1) / (x2 - x1) }
}

/// The entries of a table sorted by frequency (0xFF: unused) that `x` lies between.
fn interval(table: &[u8], x: i32) -> (usize, usize) {
    let above = table.iter().position(|&f| f == 0xFF || f as i32 > x).unwrap_or(table.len());
    match above {
        0 => (0, 0),
        n if n == table.len() || table[n] == 0xFF => (n - 1, n - 1),
        n => (n - 1, n),
    }
}

/// One gain's measurements at one frequency: power (half dB) and detector reading, 5 points.
type Curve = ([u8; 5], [u8; 5]);

/// The detector's reading at `power` (ar5008_get_vpd).
fn reading(power: i32, c: &Curve) -> i32 {
    let above = c.0.iter().position(|&p| p as i32 > power).unwrap_or(5);
    let (lo, hi) = match above {
        0 => (0, 0),
        5 => (4, 4),
        n => (n - 1, n),
    };
    interpolate(power, c.0[lo] as i32, c.1[lo] as i32, c.0[hi] as i32, c.1[hi] as i32) & 0xFF
}

/// athn_get_delta_slope: exponent and mantissa.
fn delta_slope(coeff: u32) -> (u32, u32) {
    const SCALE: u32 = 24;
    let exp = 14 + SCALE - coeff.ilog2();
    let man = coeff + (1 << (SCALE - exp - 1));
    (exp - 16, man >> (SCALE - exp))
}

impl Card {
    // ------------------------------------------------------------ EEPROM
    fn rom16(&self, at: usize) -> u16 {
        let b = [self.rom[at], self.rom[at + 1]];
        if self.rom_swapped { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) }
    }
    fn rom32(&self, at: usize) -> u32 {
        let b = [self.rom[at], self.rom[at + 1], self.rom[at + 2], self.rom[at + 3]];
        if self.rom_swapped { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
    }
    fn romv(&self, at: usize) -> u32 {
        self.rom[at] as u32
    }
    pub(super) fn tx_chains(&self) -> u8 {
        self.rom[ROM_TX_CHAINS]
    }

    fn rom_word(&self, i: u32) -> Result<u16, String> {
        self.r32(EEPROM_OFFSET + 4 * i);
        let value = Cell::new(0);
        let done = self.poll32(EEPROM_STATUS_DATA, 100, 10, |v| {
            value.set(v);
            v & (EEPROM_STATUS_DATA_BUSY | EEPROM_STATUS_DATA_PROT_ACCESS) == 0
        });
        if done { Ok(value.get() as u16) } else { Err("the EEPROM can't be read".into()) }
    }

    /// ar5008_read_rom, and the checks of ar5008_attach.
    fn read_rom(&mut self) -> Result<(), String> {
        let magic = self.rom_word(0)?;
        self.rom_swapped = match magic {
            0xA55A => false,
            0x5AA5 => true,
            _ => return Err(format!("the EEPROM's contents are unknown (magic {magic:#06x})")),
        };
        let mut rom = Vec::with_capacity(ROM_WORDS as usize * 2);
        let mut sum = 0;
        for i in 0..ROM_WORDS {
            let mut w = self.rom_word(64 + i)?;
            if self.rom_swapped {
                w = w.swap_bytes();
            }
            sum ^= w;
            rom.extend_from_slice(&w.to_le_bytes());
        }
        self.check()?;
        self.rom = rom;
        if sum != 0xFFFF {
            return Err(format!("the EEPROM's contents are damaged (checksum {sum:#06x})"));
        }
        let version = self.rom16(ROM_VERSION);
        self.rom_minor = version & 0xFFF;
        if version >> 12 != 14 || self.rom_minor == 0 {
            return Err(format!("the EEPROM has the unknown version {}.{}", version >> 12, self.rom_minor));
        }
        if self.rom[ROM_FLAGS] & 2 == 0 {
            return Err("the EEPROM says it has no 2.4 GHz radio".into());
        }
        if self.pd_gains().next().is_none() {
            return Err("the EEPROM has no transmit power calibration".into());
        }
        self.mac.copy_from_slice(&self.rom[ROM_MAC..ROM_MAC + 6]);
        super::super::mtusb::check_mac(&mut self.mac, USB_ID);
        Ok(())
    }

    // ------------------------------------------------------------ power
    fn force_wake(&self) {
        self.w32(RTC_FORCE_WAKE, RTC_FORCE_WAKE_EN | RTC_FORCE_WAKE_ON_INT);
    }
    fn clock_state(&self, v: u32) -> u32 {
        v & RTC_STATUS_MASK
    }

    /// athn_reset_power_on
    fn power_on(&self) -> Result<(), String> {
        self.force_wake();
        self.w32(RC, RC_AHB); // no DMA may be going on
        self.w32(RTC_RESET, 0);
        self.settle(2);
        self.w32(RC, 0);
        self.w32(RTC_RESET, 1);
        if !self.poll32(RTC_STATUS, 200, 50, |v| self.clock_state(v) == RTC_STATUS_ON) {
            return Err("the chip doesn't wake up".into());
        }
        self.warm_reset()
    }

    /// athn_reset
    fn warm_reset(&self) -> Result<(), String> {
        self.force_wake();
        if self.r32(INTR_SYNC_CAUSE) & (INTR_SYNC_LOCAL_TIMEOUT | INTR_SYNC_RADM_CPL_TIMEOUT) != 0 {
            self.w32(INTR_SYNC_ENABLE, 0);
            self.w32(RC, RC_HOSTIF | RC_AHB);
        } else {
            self.w32(RC, RC_AHB);
        }
        self.w32(RTC_RC, RTC_RC_MAC_WARM);
        self.settle(50);
        self.w32(RTC_RC, 0);
        if !self.poll32(RTC_RC, 200, 50, |v| v & (RTC_RC_MAC_WARM | RTC_RC_MAC_COLD) == 0) {
            return Err("the MAC is stuck in its reset".into());
        }
        self.w32(RC, 0);
        self.flush();
        Ok(())
    }

    /// athn_set_power_awake
    pub(super) fn power_awake(&self) -> Result<(), String> {
        if self.clock_state(self.r32(RTC_STATUS)) == RTC_STATUS_SHUTDOWN {
            self.power_on()?;
            self.set_clock();
        }
        self.set32(RTC_FORCE_WAKE, RTC_FORCE_WAKE_EN);
        self.settle(50);
        let awake = (0..200).any(|i| {
            if i > 0 {
                busy_wait_us(50);
                self.set32(RTC_FORCE_WAKE, RTC_FORCE_WAKE_EN);
            }
            self.clock_state(self.r32(RTC_STATUS)) == RTC_STATUS_ON
        });
        if !awake {
            return Err("the chip doesn't wake up".into());
        }
        self.clr32(STA_ID1, STA_ID1_PWR_SAV);
        self.flush();
        Ok(())
    }

    /// athn_init_pll
    fn set_clock(&self) {
        self.w32(RTC_PLL_CONTROL, field_of(RTC_9160_PLL_REFDIV, 5) | field_of(RTC_9160_PLL_DIV, 0x2C));
        self.settle(500);
        self.w32(CLOCK_CONTROL, 0x304); // the processor's clock: 117 MHz
        self.settle(100);
        self.w32(RTC_SLEEP_CLK, RTC_FORCE_DERIVED_CLK);
        self.flush();
    }

    // ------------------------------------------------------------ first setup
    /// athn_attach and what athn_usb_attachhook does after it.
    pub(super) fn attach(&mut self) -> Result<(), String> {
        let id = self.r32(SREV);
        self.check()?;
        let (version, revision) = if id & 0xFF == 0xFF { ((id & SREV_VERSION2) >> 12, (id & SREV_REVISION2) >> 8) } else { ((id & 0xF0) >> 4, id & 7) };
        if version != SREV_VERSION_9271 {
            return Err(format!("this isn't an AR9271 (chip {id:#010x})"));
        }
        crate::klog!("{USB_ID}: chip {id:#010x}, revision {revision}");
        self.old = revision == 0;
        self.power_on()?;
        self.power_awake()?;
        if id & SREV_TYPE2_HOST_MODE != 0 {
            for v in SERDES_USB {
                self.w32(PCIE_SERDES, *v);
            }
            self.w32(PCIE_SERDES2, 0);
        } else {
            for v in SERDES_PCIE {
                self.w32(PCIE_SERDES, *v);
            }
            self.w32(PCIE_SERDES2, 0);
            self.settle(1000);
            self.set32(PCIE_PM_CTRL, PCIE_PM_CTRL_ENA);
            self.w32(WA, WA_DEFAULT);
        }
        self.flush();
        self.read_rom()?;

        // no keys in the hardware (writes must come in pairs)
        for k in 0..KEYS {
            for i in 0..8 {
                self.w32(KEYTABLE + 32 * k + 4 * i, if i == 5 { KEYTABLE_TYPE_CLR } else { 0 });
            }
        }
        self.set32(PHY_CCK_DETECT, PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV);
        // the LED's pin becomes an output
        let mux = GPIO_OUTPUT_MUX + 4 * (LED_PIN / 6);
        self.w32(mux, self.r32(mux) & !(0x1F << (LED_PIN % 6 * 5)));
        self.set32(GPIO_OE_OUT, 3 << (LED_PIN * 2));
        self.led(false);
        self.flush();
        Ok(())
    }

    pub(super) fn led(&self, on: bool) {
        if on {
            self.set32(GPIO_IN_OUT, 1 << LED_PIN);
        } else {
            self.clr32(GPIO_IN_OUT, 1 << LED_PIN);
        }
    }

    /// The radio is switched off with a switch on the dongle, if it has one.
    fn switched_off(&self) -> bool {
        let v = self.rom16(ROM_RF_SILENT);
        if v & 1 == 0 {
            return false;
        }
        let on = self.r32(GPIO_IN_OUT) >> (GPIO_PINS + (v as u32 >> 2 & 7)) & 1 != 0;
        on == (v & 2 != 0)
    }

    // ------------------------------------------------------------ reset
    /// athn_hw_reset: reset the chip and set it up from scratch for channel `ch`.
    pub(super) fn reset(&mut self, ch: u8, first: bool) -> Result<(), String> {
        self.power_awake()?;
        // what survives the reset
        let [antenna, id1, led] = self.read_many([DEF_ANTENNA, STA_ID1, CFG_LED]);
        let antenna = if antenna == 0 { 1 } else { antenna };
        let id1 = id1 & STA_ID1_BASE_RATE_11B;
        let led = led & (CFG_LED_ASSOC_CTL | CFG_LED_MODE_SEL | CFG_LED_BLINK_THRESH_SEL | CFG_LED_BLINK_SLOW);
        self.w32(PHY_ACTIVE, 0);
        if first {
            self.w32(RESET_POWER_DOWN_CONTROL, RADIO_RF_RST);
            self.settle(50);
        }
        self.warm_reset()?;
        self.power_awake()?;
        self.set_clock();
        self.w32(PHY_MODE, PHY_MODE_DYNAMIC);
        self.flush();
        if self.switched_off() {
            return Err("the radio is switched off on the dongle".into());
        }
        if first {
            self.w32(RESET_POWER_DOWN_CONTROL, GATE_MAC_CTL);
            self.settle(50);
        }
        self.set32(GPIO_INPUT_EN_VAL, GPIO_JTAG_DISABLE);
        self.write_tables();
        // keep receiving off until everything is set
        self.set32(DIAG_SW, DIAG_RX_DIS | DIAG_RX_ABORT);
        self.w32(PCU_MISC_MODE2, self.r32(PCU_MISC_MODE2)); // latches the table's value, like the reference
        self.set_phy();
        let (rx, tx) = (self.romv(ROM_RX_CHAINS), self.romv(ROM_TX_CHAINS));
        self.w32(PHY_RX_CHAINMASK, rx);
        self.w32(PHY_CAL_CHAINMASK, rx);
        self.w32(SELFGEN_MASK, tx);
        self.set_power(ch);
        // which parts of a management frame's header encryption covers
        self.fields(AES_MUTE_MASK1, &[(AES_MUTE_MASK1_FC0_MGMT, 0xFF), (AES_MUTE_MASK1_FC1_MGMT, !0x38)]);
        self.set_slope(ch);
        self.avoid_spurs(ch);
        self.apply_rom();

        self.w32(STA_ID0, u32::from_le_bytes([self.mac[0], self.mac[1], self.mac[2], self.mac[3]]));
        self.w32(STA_ID1, u16::from_le_bytes([self.mac[4], self.mac[5]]) as u32 | id1 | STA_ID1_RTS_USE_DEF | STA_ID1_CRPT_MIC_ENABLE);
        self.station_mode();
        self.w32(BSSMSKL, u32::MAX);
        self.w32(BSSMSKU, 0xFFFF);
        self.w32(DEF_ANTENNA, antenna);
        self.w32(BSS_ID0, 0);
        self.w32(BSS_ID1, 0);
        self.w32(ISR, u32::MAX);
        self.w32(RSSI_THR, field_of(RSSI_THR_BM_THR, 7));
        self.set_synthesizer(ch);
        self.set_queues();

        // interrupts (the firmware's processor gets them)
        let mask = IMR_TXDESC | IMR_TXEOL | IMR_RXERR | IMR_RXEOL | IMR_RXORN | IMR_RXMINTR | IMR_RXINTM | IMR_GENTMR | IMR_BCNMISC;
        self.w32(IMR, mask);
        self.set32(IMR_S2, IMR_S2_GTT);
        self.w32(INTR_SYNC_CAUSE, u32::MAX);
        let v = self.rom16(ROM_RF_SILENT) as u32;
        let switch = if v & 1 != 0 { 1 << (18 + (v >> 2 & 7)) } else { 0 };
        self.w32(INTR_SYNC_ENABLE, INTR_SYNC_DEFAULT | switch);
        self.w32(INTR_SYNC_MASK, 0);

        // priorities of traffic
        self.w32(MIC_QOS_CONTROL, 0x100AA);
        self.w32(MIC_QOS_SELECT, 0x3210);
        self.w32(QOS_NO_ACK, field_of(QOS_NO_ACK_TWO_BIT, 2) | field_of(QOS_NO_ACK_BIT_OFF, 5));
        self.w32(TXOP_X, 0xFF);
        for a in [TXOP_0_3, TXOP_4_7, TXOP_8_11, TXOP_12_15] {
            self.w32(a, u32::MAX);
        }
        self.set32(PCU_MISC, PCU_MIC_NEW_LOC_ENA);

        // timing: 10 us between frame and answer, slots of 20 us, 64 us to wait for an answer
        self.w32(D_GBL_IFS_SIFS, (10 - 2) * CLOCK);
        self.w32(D_GBL_IFS_SLOT, 20 * CLOCK);
        self.fields(TIME_OUT, &[(TIME_OUT_ACK, 64 * CLOCK)]);
        self.fields(TIME_OUT, &[(TIME_OUT_CTS, (64 + 48 - 10 - 20) * CLOCK)]);
        self.fields(USEC, &[(USEC_USEC, CLOCK - 1)]);
        self.set32(STA_ID1, STA_ID1_PRESERVE_SEQNUM); // frames are numbered already

        // DMA between the radio and the processor's memory
        self.set32(AHB_MODE, AHB_PREFETCH_RD_EN);
        self.fields(TXCFG, &[(TXCFG_DMASZ, DMASZ_128B), (TXCFG_FTRIG, TXCFG_FTRIG_256B)]);
        self.fields(RXCFG, &[(RXCFG_DMASZ, DMASZ_128B)]);
        self.w32(RXFIFO_CFG, 512);
        self.w32(OBS, 8);
        self.w32(RIMT, field_of(RIMT_FIRST, 2000) | field_of(RIMT_LAST, 500));
        self.w32(TIMT, field_of(TIMT_FIRST, 2000) | field_of(TIMT_LAST, 500));
        self.w32(MIRT, field_of(MIRT_RATE_THRES, 2000));

        // switch the radio on
        let delay = self.synthesizer_delay();
        self.w32(PHY_ACTIVE, PHY_ACTIVE_EN);
        self.settle(100 + delay);
        self.calibrate()?;
        self.w32(CFG_LED, led | CFG_SCLK_32KHZ);
        self.w32(CFG, CFG_SWRB | CFG_SWTB);
        self.flush();
        self.check()
    }

    /// ar5008_hw_init: the tables of register values.
    fn write_tables(&self) {
        let write = |table: &[(u16, u32)]| {
            for &(a, v) in table {
                self.w32(a as u32, v);
                if ANALOG.contains(&(a as u32)) {
                    self.settle(100);
                }
            }
        };
        self.w32(PHY_BASE, 7);
        self.w32(PHY_ADC_SERIAL_CTL, PHY_SEL_EXTERNAL_RADIO);
        self.w32(PHY_ADC_SERIAL_CTL, PHY_SEL_INTERNAL_ADDAC);
        write(INIT_20MHZ);
        for &(a, v) in if self.rom[ROM_TX_GAIN_TYPE] == 1 { TX_GAIN_HIGH_POWER } else { TX_GAIN } {
            self.w32(a as u32, v);
        }
        if self.old {
            self.w32(PHY_BASE + 4 * 68, 0x3000_2311);
            self.w32(PHY_RF_CTL3, 0x0A02_0001);
        }
        write(INIT_COMMON);
        self.flush();
    }

    /// ar5008_set_phy, for 20 MHz channels.
    fn set_phy(&self) {
        let v = self.r32(PHY_TURBO) & PHY_FC_ENABLE_DAC_FIFO;
        self.w32(PHY_TURBO, v | PHY_FC_HT_EN | PHY_FC_SHORT_GI_40 | PHY_FC_SINGLE_HT_LTF1 | PHY_FC_WALSH);
        self.w32(_2040_MODE, 0);
        self.w32(GTXTO, field_of(GTXTO_TIMEOUT_LIMIT, 25));
        self.w32(CST, field_of(CST_TIMEOUT_LIMIT, 15));
        self.flush();
    }

    /// athn_set_opmode
    fn station_mode(&self) {
        self.w32(STA_ID1, self.r32(STA_ID1) & !(STA_ID1_ADHOC | STA_ID1_STA_AP) | STA_ID1_KSRCH_MODE);
    }

    /// athn_init_tx_queues
    fn set_queues(&self) {
        for i in 0..10 {
            self.w32(DQCUMASK + 4 * i, 1 << i);
        }
        for q in 0..QUEUES {
            self.w32(DRETRY_LIMIT + 4 * q, field_of(D_RETRY_LIMIT_STA_SH, 32) | field_of(D_RETRY_LIMIT_STA_LG, 32) | field_of(D_RETRY_LIMIT_FR_SH, 10));
            self.w32(QMISC + 4 * q, Q_MISC_DCU_EARLY_TERM_REQ);
            self.w32(DMISC + 4 * q, field_of(D_MISC_BKOFF_THRESH, 2) | D_MISC_CW_BKOFF_EN | D_MISC_FRAG_WAIT_EN);
        }
        let lockout = field_of(D_MISC_ARB_LOCKOUT_CNTRL, D_MISC_ARB_LOCKOUT_CNTRL_GLOBAL);
        self.set32(QMISC + 4 * Q_BEACON, Q_MISC_FSP_DBA_GATED | Q_MISC_BEACON_USE | Q_MISC_CBR_INCR_DIS1);
        self.set32(DMISC + 4 * Q_BEACON, lockout | D_MISC_BEACON_USE | D_MISC_POST_FR_BKOFF_DIS);
        self.w32(DLCL_IFS + 4 * Q_BEACON, field_of(D_LCL_IFS_AIFS, 1));
        self.set32(QMISC + 4 * Q_AFTER_BEACON, Q_MISC_FSP_DBA_GATED | Q_MISC_CBR_INCR_DIS1 | Q_MISC_CBR_INCR_DIS0);
        self.set32(DMISC + 4 * Q_AFTER_BEACON, lockout);
        self.set32(QMISC + 4 * Q_PS_POLL, Q_MISC_CBR_INCR_DIS1);
        self.set32(DMISC + 4 * Q_POWER_SAVE, D_MISC_POST_FR_BKOFF_DIS);
        self.w32(IMR_S0, 0x00FF_0000);
        self.w32(IMR_S1, 0x00DF_0000);
    }

    // ------------------------------------------------------------ calibration
    /// The factory's settings for this dongle's radio (ar9285_init_from_rom).
    fn apply_rom(&self) {
        self.w32(PHY_SWITCH_COM, self.rom32(ROM_ANT_COMMON));
        self.w32(PHY_SWITCH_CHAIN_0, self.rom32(ROM_ANT_CHAIN));
        self.fields(PHY_TIMING_CTRL4_0, &[(PHY_TIMING_CTRL4_IQCORR_Q_I_COFF, self.romv(ROM_IQ_I)), (PHY_TIMING_CTRL4_IQCORR_Q_Q_COFF, self.romv(ROM_IQ_Q))]);
        let v3 = self.rom_minor >= 3;
        if v3 {
            // the second copy is the other antenna's, on chips that have one
            for a in [PHY_GAIN_2GHZ, PHY_GAIN_2GHZ + 0x1000] {
                self.fields(
                    a,
                    &[
                        (PHY_GAIN_2GHZ_XATTEN1_MARGIN, self.romv(ROM_BSW_MARGIN)),
                        (PHY_GAIN_2GHZ_XATTEN1_DB, self.romv(ROM_BSW_ATTEN)),
                        (PHY_GAIN_2GHZ_XATTEN2_MARGIN, self.romv(ROM_XATTEN2_MARGIN)),
                        (PHY_GAIN_2GHZ_XATTEN2_DB, self.romv(ROM_XATTEN2_DB)),
                    ],
                );
            }
        }
        let atten = if v3 { self.romv(ROM_TXRX_ATTEN) } else { 23 };
        for a in [PHY_RXGAIN, PHY_RXGAIN + 0x1000] {
            self.fields(a, &[(PHY_RXGAIN_TXRX_ATTEN, atten), (PHY_RXGAIN_TXRX_MARGIN, self.romv(ROM_RXTX_MARGIN))]);
        }
        let version = self.rom[ROM_MODAL_VERSION];
        // groups of single bits, stored the same way in both byte orders
        let bits = |at: usize| u16::from_le_bytes([self.rom[at], self.rom[at + 1]]) as u32;
        let (ob_234, db1_234) = (bits(ROM_OB_234), bits(ROM_DB1_234));
        if version >= 3 {
            // antenna diversity
            self.fields(
                PHY_MULTICHAIN_GAIN_CTL,
                &[
                    (PHY_ANT_DIV_CTL_ALL, 0),
                    (PHY_ANT_DIV_CTL, ob_234 >> 12 & 1),
                    (PHY_ANT_DIV_ALT_LNACONF, db1_234 >> 12 & 3),
                    (PHY_ANT_DIV_MAIN_LNACONF, db1_234 >> 14 & 3),
                    (PHY_ANT_DIV_ALT_GAINTB, ob_234 >> 13 & 1),
                    (PHY_ANT_DIV_MAIN_GAINTB, ob_234 >> 14 & 1),
                ],
            );
            if ob_234 >> 15 != 0 {
                self.set32(PHY_CCK_DETECT, PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV);
            } else {
                self.clr32(PHY_CCK_DETECT, PHY_CCK_DETECT_BB_ENABLE_ANT_FAST_DIV);
            }
        }
        // bias of the power amplifier, per kind of modulation
        let (ob, db1) = (self.romv(ROM_OB_01), self.romv(ROM_DB1_01));
        let (cck, psk, qam, db1, db2) = match version {
            0 => (ob, ob, ob, db1, db1),
            1 => (ob & 0xF, ob >> 4, ob >> 4, db1 & 0xF, self.romv(ROM_DB2_01) & 0xF),
            _ => (ob & 0xF, ob >> 4, ob_234 & 0xF, db1 & 0xF, self.romv(ROM_DB2_01) & 0xF),
        };
        self.fields(AN_RF2G3, &[(AN_RF2G3_OB_CCK, cck), (AN_RF2G3_OB_PSK, psk), (AN_RF2G3_OB_QAM, qam), (AN_RF2G3_DB1, db1)]);
        self.settle(100);
        self.fields(AN_RF2G4, &[(AN_RF2G4_DB2, db2)]);
        self.settle(100);

        self.fields(PHY_SETTLING, &[(PHY_SETTLING_SWITCH, self.romv(ROM_SWITCH_SETTLING))]);
        self.fields(PHY_DESIRED_SZ, &[(PHY_DESIRED_SZ_ADC, self.romv(ROM_ADC_DESIRED))]);
        let (off, on) = (self.romv(ROM_TX_END_XPA_OFF), self.romv(ROM_TX_FRAME_XPA_ON));
        self.w32(
            PHY_RF_CTL4,
            field_of(PHY_RF_CTL4_TX_END_XPAA_OFF, off)
                | field_of(PHY_RF_CTL4_TX_END_XPAB_OFF, off)
                | field_of(PHY_RF_CTL4_FRAME_XPAA_ON, on)
                | field_of(PHY_RF_CTL4_FRAME_XPAB_ON, on),
        );
        self.fields(PHY_RF_CTL3, &[(PHY_TX_END_TO_A2_RX_ON, self.romv(ROM_TX_END_RX_ON))]);
        self.fields(PHY_CCA, &[(PHY_CCA_THRESH62, self.romv(ROM_THRESH62))]);
        self.fields(PHY_EXT_CCA0, &[(PHY_EXT_CCA0_THRESH62, self.romv(ROM_THRESH62))]);
        if self.rom_minor >= 2 {
            self.fields(PHY_RF_CTL2, &[(PHY_TX_END_PA_ON, self.romv(ROM_TX_FRAME_PA_ON)), (PHY_TX_END_DATA_START, self.romv(ROM_TX_FRAME_DATA))]);
        }
        self.flush();
    }

    /// athn_init_calib: carrier leakage, power amplifier, noise floor.
    fn calibrate(&self) -> Result<(), String> {
        self.set32(PHY_CL_CAL_CTL, PHY_CL_CAL_ENABLE);
        self.clr32(PHY_ADC_CTL, PHY_ADC_CTL_OFF_PWDADC);
        self.set32(PHY_AGC_CONTROL, PHY_AGC_CONTROL_FLTR_CAL);
        self.set32(PHY_TPCRG1, PHY_TPCRG1_PD_CAL_ENABLE);
        self.set32(PHY_AGC_CONTROL, PHY_AGC_CONTROL_CAL);
        if !self.poll32(PHY_AGC_CONTROL, 500, 100, |v| v & PHY_AGC_CONTROL_CAL == 0) {
            return Err("the radio's calibration doesn't finish".into());
        }
        self.set32(PHY_ADC_CTL, PHY_ADC_CTL_OFF_PWDADC);
        self.clr32(PHY_CL_CAL_CTL, PHY_CL_CAL_ENABLE);
        self.clr32(PHY_AGC_CONTROL, PHY_AGC_CONTROL_FLTR_CAL);
        self.calibrate_amplifier();
        self.set32(PHY_AGC_CONTROL, PHY_AGC_CONTROL_NF);
        self.flush();
        Ok(())
    }

    /// ar9271_pa_calib: find the power amplifier's offset, bit by bit.
    fn calibrate_amplifier(&self) {
        const SAVED: [u32; 7] = [AN_TOP3, AN_RXTXBB1, AN_RF2G1, AN_RF2G2, AN_TOP2, AN_RF2G8, AN_RF2G7];
        const AGC: u32 = PHY_BASE + 4 * 2;
        let saved = self.read_many(SAVED);
        self.clr32(AN_RF2G6, 1);
        self.set32(AGC, 1 << 27);
        self.set32(AN_TOP3, AN_TOP3_PWDDAC);
        self.set32(AN_RXTXBB1, AN_RXTXBB1_PDRXTXBB1 | AN_RXTXBB1_PDV2I | AN_RXTXBB1_PDDACIF);
        self.clr32(AN_RF2G2, AN_RF2G2_OFFCAL);
        self.clr32(AN_RF2G7, AN_RF2G7_PWDDB);
        self.clr32(AN_RF2G1, AN_RF2G1_ENPACAL | AN_RF2G1_PDPADRV1 | AN_RF2G1_PDPADRV2 | AN_RF2G1_PDPAOUT);
        self.fields(AN_RF2G8, &[(AN_RF2G8_PADRVGN2TAB0, 7)]);
        self.fields(AN_RF2G7, &[(AN_RF2G7_PADRVGN2TAB0, 0)]);
        let capacitor = self.r32(AN_RF2G3);
        self.w32(AN_RF2G3, capacitor | AN_RF2G3_CCOMP);
        self.w32(AN_TOP2, AN_TOP2_DEFAULT);
        self.settle(30);

        let mut v = self.r32(AN_RF2G6) & !AN_RF2G6_OFFS_6_0;
        self.w32(AN_RF2G6, v);
        for i in (1..=6).rev() {
            let bit = 1 << (20 + i);
            self.w32(AN_RF2G6, v | bit);
            self.settle(1);
            if self.r32(AN_RF2G9) & AN_RXTXBB1_SPARE9 != 0 {
                v |= bit;
            }
            self.w32(AN_RF2G6, v);
        }
        self.set32(AN_RF2G6, 1);
        self.clr32(AGC, 1 << 27);
        for (a, v) in SAVED.into_iter().zip(saved) {
            self.w32(a, v);
        }
        self.w32(AN_RF2G3, capacitor);
        self.flush();
    }

    // ------------------------------------------------------------ transmit power
    /// The gains the power detector was calibrated at, highest first.
    fn pd_gains(&self) -> impl Iterator<Item = u32> + '_ {
        (0..4).rev().filter(|i| self.rom[ROM_PD_GAINS] >> i & 1 != 0).take(2)
    }

    /// The factory's power for a group of rates at a channel, in half dB (ar5008_get_lg_tpow).
    fn target_powers<const N: usize>(&self, at: usize, ch: u8) -> [i32; N] {
        let x = frequency_code(ch);
        let entry = |i: usize| &self.rom[at + i * (N + 1)..at + (i + 1) * (N + 1)];
        let (lo, hi) = interval(&[entry(0)[0], entry(1)[0], entry(2)[0]], x);
        let (lo, hi) = (entry(lo), entry(hi));
        core::array::from_fn(|i| interpolate(x, lo[0] as i32, lo[i + 1] as i32, hi[0] as i32, hi[i + 1] as i32) & 0xFF)
    }

    /// ar9285_set_txpower
    pub(super) fn set_power(&self, ch: u8) {
        self.set_power_detector(ch);
        let cck: [i32; 4] = self.target_powers(ROM_POWER_CCK, ch);
        let ofdm: [i32; 4] = self.target_powers(ROM_POWER_OFDM, ch);
        let ht: [i32; 8] = self.target_powers(ROM_POWER_HT20, ch);
        // four rates per register, the first one lowest
        let rates = [
            [ofdm[0]; 4],
            ofdm,
            [cck[0], ofdm[0], cck[1], cck[1]],
            [cck[2], cck[2], cck[3], cck[3]],
            [ht[0], ht[1], ht[2], ht[3]],
            [ht[4], ht[5], ht[6], ht[7]],
            [0; 4], // 40 MHz channels: not used
            [0; 4],
            [0; 4],
        ];
        const REGS: [u32; 9] = [
            PHY_POWER_TX_RATE1,
            PHY_POWER_TX_RATE2,
            PHY_POWER_TX_RATE3,
            PHY_POWER_TX_RATE4,
            PHY_POWER_TX_RATE5,
            PHY_POWER_TX_RATE6,
            PHY_POWER_TX_RATE7,
            PHY_POWER_TX_RATE8,
            PHY_POWER_TX_RATE9,
        ];
        for (a, powers) in REGS.into_iter().zip(rates) {
            self.w32(a, u32::from_le_bytes(powers.map(|p| (p + POWER_OFFSET).min(POWER_MAX) as u8)));
        }
        self.flush();
    }

    /// Tell the power control what its detector reads at which power (ar9285_set_power_calib).
    fn set_power_detector(&self, ch: u8) {
        let overlap = if self.rom_minor < 2 { self.r32(PHY_TPCRG5) & PHY_TPCRG5_PD_GAIN_OVERLAP } else { self.romv(ROM_PD_OVERLAP) };
        let mut gains = [0; 2];
        let mut n = 0;
        for g in self.pd_gains() {
            gains[n] = g;
            n += 1;
        }
        self.fields(PHY_TPCRG1, &[(PHY_TPCRG1_NUM_PD_GAIN, n as u32 - 1), (PHY_TPCRG1_PD_GAIN_1, gains[0]), (PHY_TPCRG1_PD_GAIN_2, gains[1])]);
        let (bounds, table) = self.detector_table(ch, n, overlap as i32);
        self.w32(
            PHY_TPCRG5,
            field_of(PHY_TPCRG5_PD_GAIN_OVERLAP, overlap)
                | field_of(PHY_TPCRG5_PD_GAIN_BOUNDARY_1, bounds[0])
                | field_of(PHY_TPCRG5_PD_GAIN_BOUNDARY_2, bounds[1])
                | field_of(PHY_TPCRG5_PD_GAIN_BOUNDARY_3, bounds[2])
                | field_of(PHY_TPCRG5_PD_GAIN_BOUNDARY_4, bounds[3]),
        );
        for (i, w) in table.chunks_exact(4).enumerate() {
            self.w32(PHY_PDADC_TBL_BASE + 4 * i as u32, u32::from_le_bytes([w[0], w[1], w[2], w[3]]));
        }
        self.flush();
    }

    /// The detector's table and the powers it switches gains at (ar5008_get_pdadcs), between the
    /// two frequencies measured next to the channel's.
    fn detector_table(&self, ch: u8, n: usize, overlap: i32) -> ([u32; 4], [u8; PDADCS]) {
        let x = frequency_code(ch);
        let piers = &self.rom[ROM_PIERS..ROM_PIERS + 3];
        let (lo, hi) = interval(piers, x);
        let curve = |pier: usize, gain: usize| -> Curve {
            let at = ROM_PIER_DATA + 20 * pier + 5 * gain;
            (core::array::from_fn(|i| self.rom[at + i]), core::array::from_fn(|i| self.rom[at + 10 + i]))
        };
        let curves: [(Curve, Curve); 2] = core::array::from_fn(|g| (curve(lo, g), curve(hi, g)));
        // range both frequencies were measured in, in half dB
        let min = curves.map(|(l, h)| l.0[0].max(h.0[0]) as i32);
        let max = curves.map(|(l, h)| l.0[4].min(h.0[4]) as i32);

        let mut bounds = [0u32; 4];
        let mut table = [0u8; PDADCS];
        let mut filled = 0;
        for g in 0..n {
            let bound = if g != n - 1 { (max[g] + min[g + 1]) / 2 / 2 } else { max[g] / 2 }.min(POWER_MAX);
            bounds[g] = bound as u32;
            let mut at = if g != 0 { bounds[g - 1] as i32 - min[g] / 2 - overlap + 1 } else { -(min[g] / 2) };
            // the detector's reading per dB from the lowest power on
            let count = ((max[g] - min[g]) / 2 + 1).clamp(1, 64) as usize;
            let read: [i32; 64] = core::array::from_fn(|i| {
                if i >= count {
                    return 0;
                }
                let power = (min[g] + 2 * i as i32) & 0xFF;
                let (l, h) = &curves[g];
                interpolate(x, piers[lo] as i32, reading(power, l), piers[hi] as i32, reading(power, h)) & 0xFF
            });
            let mut push = |v: i32| {
                if filled < PDADCS - 1 {
                    table[filled] = v.clamp(0, 255) as u8;
                    filled += 1;
                }
            };
            let step = if read[1] > read[0] { read[1] - read[0] } else { 1 };
            while at < 0 {
                push(read[0] + at * step);
                at += 1;
            }
            let target = bound + overlap - min[g] / 2;
            let last = target.min(count as i32);
            while at < last {
                push(read[at as usize]);
                at += 1;
            }
            let end = read[count - 1];
            let step = if count > 1 && end > read[count - 2] { end - read[count - 2] } else { 1 };
            while at <= target {
                push(end + (at - last + 1) * step);
                at += 1;
            }
        }
        for g in n..4 {
            bounds[g] = bounds[n - 1];
        }
        let last = table[filled.max(1) - 1];
        table[filled..].fill(last);
        (bounds, table)
    }

    // ------------------------------------------------------------ channels
    /// athn_set_chan and ar9271_load_ani. Nothing may be sent or received meanwhile.
    pub(super) fn tune(&self, ch: u8) -> Result<(), String> {
        let queues: [u32; QUEUES as usize] = core::array::from_fn(|q| QSTS + 4 * q as u32);
        if self.read_many(queues).iter().any(|v| v & Q_STS_PEND_FR_CNT != 0) || self.r32(Q_TXE) & 0xFF != 0 {
            return Err("frames are still being sent".into());
        }
        self.w32(PHY_RFBUS_REQ, PHY_RFBUS_REQ_EN);
        if !self.poll32(PHY_RFBUS_GRANT, 200, 50, |v| v & PHY_RFBUS_GRANT_EN != 0) {
            return Err("the receiver doesn't stop".into());
        }
        self.set_phy();
        self.set_synthesizer(ch);
        self.set_power(ch);
        let delay = self.synthesizer_delay();
        self.settle(100 + delay);
        self.w32(PHY_RFBUS_REQ, 0);
        self.set_slope(ch);
        self.avoid_spurs(ch);
        for (a, v) in [
            (PHY_DESIRED_SZ, 0x6D40_00E2),
            (PHY_AGC_CTL1, 0x3139_605E),
            (PHY_FIND_SIG, 0x7EC8_4D2E),
            (PHY_SFCORR_LOW, 0x0690_3881),
            (PHY_SFCORR, 0x5AC6_40D0),
            (PHY_CCK_DETECT, 0x803E_68C8),
            (PHY_TIMING5, 0xD00A_8007),
            (PHY_SFCORR_EXT, 0x05EE_A6D4),
        ] {
            self.w32(a, v);
        }
        self.flush();
        self.check()
    }

    /// ar5008_synth_delay, in us.
    fn synthesizer_delay(&self) -> u64 {
        ((self.r32(PHY_RX_DELAY) & PHY_RX_DELAY_DELAY) / 10) as u64
    }

    /// ar9280_set_synth
    fn set_synthesizer(&self, ch: u8) {
        let v = self.r32(PHY_SYNTH_CONTROL) & !0x3FFF_FFFF;
        if ch == 14 {
            self.set32(PHY_CCK_TX_CTRL, PHY_CCK_TX_CTRL_JAPAN);
        } else {
            self.clr32(PHY_CCK_TX_CTRL, PHY_CCK_TX_CTRL_JAPAN);
        }
        self.w32(PHY_SYNTH_CONTROL, v | ((chan_to_freq(ch) as u32) << 16) / 15 | BMODE | FRACMODE);
        self.flush();
    }

    /// ar5008_set_delta_slope
    fn set_slope(&self, ch: u8) {
        let coeff = (100 << 24) / chan_to_freq(ch) as u32;
        let (exp, man) = delta_slope(coeff);
        self.fields(PHY_TIMING3, &[(PHY_TIMING3_DSC_EXP, exp), (PHY_TIMING3_DSC_MAN, man)]);
        let (exp, man) = delta_slope(9 * coeff / 10); // short guard interval
        self.fields(PHY_HALFGI, &[(PHY_HALFGI_DSC_EXP, exp), (PHY_HALFGI_DSC_MAN, man)]);
    }

    /// Filter out interference the dongle makes itself, if its EEPROM names any near the channel
    /// (ar9280_spur_mitigate).
    fn avoid_spurs(&self, ch: u8) {
        self.clr32(PHY_FORCE_CLKEN_CCK, PHY_FORCE_CLKEN_CCK_MRC_MUX);
        const NONE: u16 = 0x8000;
        let near = (0..5)
            .map(|i| self.rom16(ROM_SPURS + 4 * i))
            .take_while(|&f| f != NONE)
            .map(|f| (f / 10) as i32 + 2300 - chan_to_freq(ch) as i32)
            .find(|d| d.abs() < 10);
        let Some(spur) = near else { return };
        self.set32(
            PHY_TIMING_CTRL4_0,
            PHY_TIMING_CTRL4_ENABLE_SPUR_RSSI | PHY_TIMING_CTRL4_ENABLE_SPUR_FILTER | PHY_TIMING_CTRL4_ENABLE_CHAN_MASK | PHY_TIMING_CTRL4_ENABLE_PILOT_MASK,
        );
        self.w32(
            PHY_SPUR_REG,
            PHY_SPUR_REG_MASK_RATE_CNTL
                | PHY_SPUR_REG_ENABLE_MASK_PPM
                | PHY_SPUR_REG_MASK_RATE_SELECT
                | PHY_SPUR_REG_ENABLE_VIT_SPUR_RSSI
                | field_of(PHY_SPUR_REG_SPUR_RSSI_THRESH, SPUR_RSSI_THRESH),
        );
        self.w32(
            PHY_TIMING11,
            PHY_TIMING11_USE_SPUR_IN_AGC
                | field_of(PHY_TIMING11_SPUR_FREQ_SD, (spur * 2048 / 44) as u32)
                | field_of(PHY_TIMING11_SPUR_DELTA_PHASE, (spur * 524_288 / 10) as u32),
        );
        self.w32(PHY_SFCORR_EXT, 0);
        self.mask_carriers(spur * 320);
    }

    /// Leave the carriers near `bin` out of decoding (ar5008_set_viterbi_mask). Carriers are 100
    /// apart, up to 6000 on either side of the channel's middle.
    fn mask_carriers(&self, bin: i32) {
        let pilot: [u32; 4] = core::array::from_fn(|i| {
            let first = [-6000, -3000, 100, 3100][i];
            (0..30).filter(|b| (first + 100 * b - bin).abs() < 100).fold(0, |m, b| m | 1 << b)
        });
        for (regs, v) in [[PHY_TIMING7, PHY_TIMING9], [PHY_TIMING8, PHY_TIMING10], [PHY_PILOT_MASK_01_30, PHY_CHANNEL_MASK_01_30], [PHY_PILOT_MASK_31_60, PHY_CHANNEL_MASK_31_60]]
            .into_iter()
            .zip(pilot)
        {
            regs.iter().for_each(|&a| self.w32(a, v));
        }
        // two bits per carrier, 16 carriers per register; the first one listed goes highest
        let mask = |carriers: [i32; 16]| carriers.iter().fold(0u32, |m, &c| m << 2 | (c != 0 && (100 * c - bin).abs() < 75) as u32);
        let below = |first: i32| core::array::from_fn(|i| -(first + i as i32));
        let above = |last: i32| core::array::from_fn(|i| last - i as i32);
        // two of the registers have irregular orders, taken over from the reference
        let irregular = [0, 31, 32, 33, 34, 35, 36, 37, 48, 39, 40, 41, 42, 43, 44, 45].map(|c: i32| -c);
        let doubled = [16, 16, 18, 18, 20, 20, 22, 22, 24, 24, 25, 26, 27, 28, 29, 30].map(|c: i32| -c);
        for (regs, carriers) in [
            ([PHY_BIN_MASK_1, PHY_VIT_MASK2_M_46_61], below(46)),
            ([PHY_BIN_MASK_2, PHY_VIT_MASK2_M_31_45], irregular),
            ([PHY_BIN_MASK_3, PHY_VIT_MASK2_M_16_30], doubled),
            ([PHY_MASK_CTL, PHY_VIT_MASK2_M_00_15], below(0)),
            ([PHY_BIN_MASK2_1, PHY_VIT_MASK2_P_15_01], first_zero(above(16))),
            ([PHY_BIN_MASK2_2, PHY_VIT_MASK2_P_30_16], first_zero(above(31))),
            ([PHY_BIN_MASK2_3, PHY_VIT_MASK2_P_45_31], first_zero(above(46))),
            ([PHY_BIN_MASK2_4, PHY_VIT_MASK2_P_61_46], above(61)),
        ] {
            regs.iter().for_each(|&a| self.w32(a, mask(carriers)));
        }
        self.flush();
    }

    // ------------------------------------------------------------ receiving, joining
    /// athn_rx_start
    pub(super) fn receiver_on(&self) {
        self.w32(CR, CR_RXE);
        self.w32(RX_FILTER, RX_FILTER_UCAST | RX_FILTER_BCAST | RX_FILTER_MCAST | RX_FILTER_COMPR_BAR | RX_FILTER_BEACON);
        self.w32(PHY_ERR, 0);
        self.clr32(RXCFG, RXCFG_ZLFDMA);
        self.w32(BSSMSKL, u32::MAX);
        self.w32(BSSMSKU, 0xFFFF);
        self.station_mode();
        self.w32(MCAST_FIL0, u32::MAX);
        self.w32(MCAST_FIL1, u32::MAX);
        self.w32(FILT_OFDM, 0);
        self.w32(FILT_CCK, 0);
        self.w32(MIBC, 0);
        self.w32(PHY_ERR_MASK_1, PHY_ERR_OFDM_TIMING);
        self.w32(PHY_ERR_MASK_2, PHY_ERR_CCK_TIMING);
        self.w32(PHY_ERR_1, 0);
        self.w32(PHY_ERR_2, 0);
        // encryption is done in software
        self.set32(DIAG_SW, DIAG_ENCRYPT_DIS | DIAG_DECRYPT_DIS);
        self.clr32(DIAG_SW, DIAG_RX_DIS | DIAG_RX_ABORT);
        self.flush();
    }

    pub(super) fn set_bss(&self, bssid: &[u8; 6], aid: u16) {
        self.w32(BSS_ID0, u32::from_le_bytes([bssid[0], bssid[1], bssid[2], bssid[3]]));
        self.w32(BSS_ID1, bssid[4] as u32 | (bssid[5] as u32) << 8 | field_of(BSS_ID1_AID, aid as u32 & 0x3FFF));
        self.flush();
    }

    /// Keep time with the access point, and receive only its beacons (athn_set_sta_timers).
    /// `interval`: between beacons, in units of 1024 us.
    pub(super) fn follow_beacons(&self, interval: u16) {
        const SLOP: u32 = 3;
        let interval = if interval == 0 { 100 } else { interval as u32 };
        let hi = self.r32(TSF_U32);
        let now = (hi << 22 | self.r32(TSF_L32) >> 10).wrapping_add(2);
        let next = now.div_ceil(interval).wrapping_mul(interval);
        self.w32(NEXT_TBTT_TIMER, next.wrapping_mul(1024));
        self.w32(BEACON_PERIOD, interval * 1024);
        self.w32(DMA_BEACON_PERIOD, interval * 1024);
        self.fields(RSSI_THR, &[(RSSI_THR_BM_THR, 10)]);
        self.w32(NEXT_DTIM, next.wrapping_sub(SLOP).wrapping_mul(1024));
        self.w32(NEXT_TIM, next.wrapping_sub(SLOP).wrapping_mul(1024));
        self.w32(SLEEP1, field_of(SLEEP1_CAB_TIMEOUT, 80) | SLEEP1_ASSUME_DTIM);
        self.w32(SLEEP2, field_of(SLEEP2_BEACON_TIMEOUT, 1));
        self.w32(TIM_PERIOD, interval * 1024);
        self.w32(DTIM_PERIOD, interval * 1024);
        self.set32(TIMER_MODE, TBTT_TIMER_EN | TIM_TIMER_EN | DTIM_TIMER_EN);
        self.w32(TSFOOR_THRESHOLD, 0x4240);
        self.w32(RX_FILTER, self.r32(RX_FILTER) & !RX_FILTER_BEACON | RX_FILTER_MYBEACON);
        self.flush();
    }

    /// Receive every network's beacons again.
    pub(super) fn all_beacons(&self) {
        self.w32(RX_FILTER, self.r32(RX_FILTER) & !RX_FILTER_MYBEACON | RX_FILTER_BEACON);
    }
}

/// These registers leave their highest place empty.
fn first_zero(mut c: [i32; 16]) -> [i32; 16] {
    c[0] = 0;
    c
}
