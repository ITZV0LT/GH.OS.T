//! USB Wi-Fi adapters: which chip a known dongle has, which driver runs it, and the dongle that
//! is running (GH.OS.T runs one USB Wi-Fi adapter at a time).
//!
//! Dongles are recognized by their USB IDs: they all use vendor protocols, so nothing in their
//! descriptors says what they are. Chips GH.OS.T has no driver for yet are still listed, so the
//! boot log can say what was plugged in ("TP-Link Archer T9UH: RTL8814AU, not supported yet")
//! instead of an anonymous ID.

use super::xhci::UsbLink;
use alloc::format;
use alloc::string::String;

/// Wi-Fi chips found in USB dongles.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Chip {
    Rtl8188eu,
    Rtl8821cu,
    Rtl8822bu,
    Rtl8821au,
    Rtl8812au,
    Rtl8814au,
    Rtl8192eu,
    Rtl8192cu,
    Mt7601u,
    Mt7610u,
    Mt7612u,
    Mt7921au,
    Ar9271,
    Rt2800,
}

impl Chip {
    pub fn label(self) -> &'static str {
        match self {
            Chip::Rtl8188eu => "Realtek RTL8188EU",
            Chip::Rtl8821cu => "Realtek RTL8821CU",
            Chip::Rtl8822bu => "Realtek RTL8812BU/8822BU",
            Chip::Rtl8821au => "Realtek RTL8811AU/8821AU",
            Chip::Rtl8812au => "Realtek RTL8812AU",
            Chip::Rtl8814au => "Realtek RTL8814AU",
            Chip::Rtl8192eu => "Realtek RTL8192EU",
            Chip::Rtl8192cu => "Realtek RTL8188CU/8192CU",
            Chip::Mt7601u => "MediaTek MT7601U",
            Chip::Mt7610u => "MediaTek MT7610U",
            Chip::Mt7612u => "MediaTek MT7612U",
            Chip::Mt7921au => "MediaTek MT7921AU",
            Chip::Ar9271 => "Qualcomm Atheros AR9271",
            Chip::Rt2800 => "Ralink RT2870/RT3070/RT5370",
        }
    }

    /// Whether a GH.OS.T driver runs this chip.
    pub fn supported(self) -> bool {
        matches!(
            self,
            Chip::Rtl8188eu | Chip::Rtl8821cu | Chip::Rtl8822bu | Chip::Rtl8821au | Chip::Rtl8812au | Chip::Rtl8192eu | Chip::Rtl8192cu | Chip::Mt7601u
        )
    }
}

/// (vendor, product, name, chip): the lists of Linux's and FreeBSD's drivers.
const KNOWN: &[(u16, u16, &str, Chip)] = &[
    // RTL8821CU / RTL8811CU (Linux rtw88)
    (0x0BDA, 0x2006, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0x8731, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0x8811, "Realtek RTL8811CU", Chip::Rtl8821cu),
    (0x0BDA, 0xB820, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xB82B, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC80C, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC811, "Realtek RTL8811CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC820, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC821, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC82A, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x0BDA, 0xC82B, "Realtek RTL8821CU", Chip::Rtl8821cu),
    (0x2001, 0x331D, "D-Link (RTL8821CU)", Chip::Rtl8821cu),
    (0x7392, 0xC811, "Edimax (RTL8811CU)", Chip::Rtl8821cu),
    (0x7392, 0xD811, "Edimax (RTL8821CU)", Chip::Rtl8821cu),
    (0x2C4E, 0x0105, "Mercusys (RTL8821CU)", Chip::Rtl8821cu),
    // RTL8812BU / RTL8822BU (Linux rtw88)
    (0x2357, 0x012D, "TP-Link Archer T3U", Chip::Rtl8822bu),
    (0x2357, 0x0138, "TP-Link Archer T3U Plus", Chip::Rtl8822bu),
    (0x2357, 0x0115, "TP-Link Archer T4U v3", Chip::Rtl8822bu),
    (0x2357, 0x012E, "TP-Link Archer (RTL8812BU)", Chip::Rtl8822bu),
    (0x2357, 0x0116, "TP-Link Archer (RTL8812BU)", Chip::Rtl8822bu),
    (0x2357, 0x0117, "TP-Link Archer (RTL8812BU)", Chip::Rtl8822bu),
    (0x0BDA, 0xB812, "Realtek RTL8812BU", Chip::Rtl8822bu),
    (0x0BDA, 0xB82C, "Realtek RTL8822BU", Chip::Rtl8822bu),
    (0x0BDA, 0x2102, "CCNC RTL8812BU", Chip::Rtl8822bu),
    (0x0BDA, 0xB81A, "Realtek RTL8812BU", Chip::Rtl8822bu),
    (0x7392, 0xB822, "Edimax EW-7822ULC", Chip::Rtl8822bu),
    (0x7392, 0xC822, "Edimax EW-7822UTC", Chip::Rtl8822bu),
    (0x7392, 0xD822, "Edimax EW-7822", Chip::Rtl8822bu),
    (0x7392, 0xE822, "Edimax EW-7822", Chip::Rtl8822bu),
    (0x7392, 0xF822, "Edimax EW-7822UAD", Chip::Rtl8822bu),
    (0x0B05, 0x1841, "ASUS USB-AC55 B1", Chip::Rtl8822bu),
    (0x0B05, 0x184C, "ASUS U2", Chip::Rtl8822bu),
    (0x0B05, 0x19AA, "ASUS USB-AC58", Chip::Rtl8822bu),
    (0x0B05, 0x1870, "ASUS (RTL8822BU)", Chip::Rtl8822bu),
    (0x0B05, 0x1874, "ASUS (RTL8822BU)", Chip::Rtl8822bu),
    (0x2001, 0x331E, "D-Link DWA-181", Chip::Rtl8822bu),
    (0x2001, 0x331C, "D-Link DWA-182 D1", Chip::Rtl8822bu),
    (0x2001, 0x331F, "D-Link DWA-183 D", Chip::Rtl8822bu),
    (0x2001, 0x3322, "D-Link DWA-T185", Chip::Rtl8822bu),
    (0x13B1, 0x0043, "Linksys WUSB6400M", Chip::Rtl8822bu),
    (0x13B1, 0x0045, "Linksys WUSB3600 v2", Chip::Rtl8822bu),
    (0x0846, 0x9055, "Netgear A6150", Chip::Rtl8822bu),
    (0x0E66, 0x0025, "Hawking HW12ACU", Chip::Rtl8822bu),
    (0x04CA, 0x8602, "LiteOn RTL8822BU", Chip::Rtl8822bu),
    (0x20F4, 0x808A, "TRENDnet TEW-808UBM", Chip::Rtl8822bu),
    (0x20F4, 0x805A, "TRENDnet TEW-805UBH", Chip::Rtl8822bu),
    (0x056E, 0x4011, "Elecom WDB-867DU3S", Chip::Rtl8822bu),
    (0x2C4E, 0x0107, "Mercusys MA30H", Chip::Rtl8822bu),
    (0x2C4E, 0x010A, "Mercusys MA30N", Chip::Rtl8822bu),
    (0x0411, 0x03D1, "Buffalo WI-U2-866DM", Chip::Rtl8822bu),
    (0x0411, 0x03D0, "Buffalo WI-U3-866DHP", Chip::Rtl8822bu),
    // RTL8811AU / RTL8821AU (Linux rtw88)
    (0x2357, 0x011E, "TP-Link Archer T2U Nano", Chip::Rtl8821au),
    (0x2357, 0x011F, "TP-Link Archer T2U", Chip::Rtl8821au),
    (0x2357, 0x0120, "TP-Link Archer T2U Plus", Chip::Rtl8821au),
    (0x0BDA, 0x0811, "Realtek RTL8811AU", Chip::Rtl8821au),
    (0x0BDA, 0x0820, "Realtek RTL8821AU", Chip::Rtl8821au),
    (0x0BDA, 0x0821, "Realtek RTL8821AU", Chip::Rtl8821au),
    (0x0BDA, 0x0823, "Realtek RTL8821AU", Chip::Rtl8821au),
    (0x0BDA, 0x8822, "Realtek RTL8821AU", Chip::Rtl8821au),
    (0x0BDA, 0xA811, "Realtek RTL8811AU", Chip::Rtl8821au),
    (0x0846, 0x9052, "Netgear A6100", Chip::Rtl8821au),
    (0x2001, 0x3314, "D-Link (RTL8821AU)", Chip::Rtl8821au),
    (0x2001, 0x3318, "D-Link (RTL8821AU)", Chip::Rtl8821au),
    (0x7392, 0xA811, "Edimax (RTL8811AU)", Chip::Rtl8821au),
    (0x7392, 0xA812, "Edimax (RTL8821AU)", Chip::Rtl8821au),
    (0x7392, 0xA813, "Edimax (RTL8821AU)", Chip::Rtl8821au),
    (0x7392, 0xB611, "Edimax (RTL8821AU)", Chip::Rtl8821au),
    (0x0411, 0x0242, "Buffalo (RTL8821AU)", Chip::Rtl8821au),
    (0x0411, 0x029B, "Buffalo (RTL8821AU)", Chip::Rtl8821au),
    (0x04BB, 0x0953, "I-O DATA (RTL8821AU)", Chip::Rtl8821au),
    (0x056E, 0x4007, "Elecom (RTL8821AU)", Chip::Rtl8821au),
    (0x056E, 0x400E, "Elecom (RTL8821AU)", Chip::Rtl8821au),
    (0x056E, 0x400F, "Elecom (RTL8821AU)", Chip::Rtl8821au),
    (0x0E66, 0x0023, "Hawking (RTL8821AU)", Chip::Rtl8821au),
    (0x2019, 0xAB32, "Planex (RTL8821AU)", Chip::Rtl8821au),
    (0x20F4, 0x804B, "TRENDnet (RTL8821AU)", Chip::Rtl8821au),
    (0x3823, 0x6249, "Obihai (RTL8821AU)", Chip::Rtl8821au),
    // RTL8812AU (Linux rtw88)
    (0x2357, 0x0101, "TP-Link Archer T4U", Chip::Rtl8812au),
    (0x2357, 0x0103, "TP-Link Archer T4UH", Chip::Rtl8812au),
    (0x2357, 0x010D, "TP-Link Archer T4U v2", Chip::Rtl8812au),
    (0x2357, 0x010E, "TP-Link Archer T4UH v2", Chip::Rtl8812au),
    (0x2357, 0x010F, "TP-Link Archer T4UHP", Chip::Rtl8812au),
    (0x2357, 0x0122, "TP-Link Archer (RTL8812AU)", Chip::Rtl8812au),
    (0x0BDA, 0x8812, "Realtek RTL8812AU", Chip::Rtl8812au),
    (0x0BDA, 0x881A, "Realtek RTL8812AU", Chip::Rtl8812au),
    (0x0BDA, 0x881B, "Realtek RTL8812AU", Chip::Rtl8812au),
    (0x0BDA, 0x881C, "Realtek RTL8812AU", Chip::Rtl8812au),
    (0x0846, 0x9051, "Netgear A6200 v2", Chip::Rtl8812au),
    (0x0B05, 0x17D2, "ASUS USB-AC56", Chip::Rtl8812au),
    (0x2001, 0x330E, "D-Link (RTL8812AU)", Chip::Rtl8812au),
    (0x2001, 0x3313, "D-Link (RTL8812AU)", Chip::Rtl8812au),
    (0x2001, 0x3315, "D-Link (RTL8812AU)", Chip::Rtl8812au),
    (0x2001, 0x3316, "D-Link (RTL8812AU)", Chip::Rtl8812au),
    (0x7392, 0xA822, "Edimax EW-7822UAC", Chip::Rtl8812au),
    (0x13B1, 0x003F, "Linksys WUSB6300", Chip::Rtl8812au),
    (0x0409, 0x0408, "NEC (RTL8812AU)", Chip::Rtl8812au),
    (0x0411, 0x025D, "Buffalo (RTL8812AU)", Chip::Rtl8812au),
    (0x04BB, 0x0952, "I-O DATA (RTL8812AU)", Chip::Rtl8812au),
    (0x050D, 0x1106, "Belkin (RTL8812AU)", Chip::Rtl8812au),
    (0x050D, 0x1109, "Belkin (RTL8812AU)", Chip::Rtl8812au),
    (0x0586, 0x3426, "ZyXEL (RTL8812AU)", Chip::Rtl8812au),
    (0x0789, 0x016E, "Logitec (RTL8812AU)", Chip::Rtl8812au),
    (0x07B8, 0x8812, "AboCom (RTL8812AU)", Chip::Rtl8812au),
    (0x0DF6, 0x0074, "Sitecom (RTL8812AU)", Chip::Rtl8812au),
    (0x0E66, 0x0022, "Hawking (RTL8812AU)", Chip::Rtl8812au),
    (0x1058, 0x0632, "Western Digital (RTL8812AU)", Chip::Rtl8812au),
    (0x148F, 0x9097, "Amped Wireless (RTL8812AU)", Chip::Rtl8812au),
    (0x1740, 0x0100, "EnGenius (RTL8812AU)", Chip::Rtl8812au),
    (0x2019, 0xAB30, "Planex (RTL8812AU)", Chip::Rtl8812au),
    (0x20F4, 0x805B, "TRENDnet (RTL8812AU)", Chip::Rtl8812au),
    (0x2604, 0x0012, "Tenda (RTL8812AU)", Chip::Rtl8812au),
    // RTL8814AU (not supported yet)
    (0x2357, 0x0106, "TP-Link Archer T9UH", Chip::Rtl8814au),
    (0x0BDA, 0x8813, "Realtek RTL8814AU", Chip::Rtl8814au),
    // RTL8188CU / RTL8192CU (FreeBSD rtwn)
    (0x0BDA, 0x8176, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x8170, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x8177, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817A, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817B, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817C, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817D, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817E, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x018A, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x818A, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x8191, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x8754, "Realtek RTL8188CU", Chip::Rtl8192cu),
    (0x0BDA, 0x817F, "Realtek RTL8188RU", Chip::Rtl8192cu),
    (0x0BDA, 0x317F, "Realtek RTL8188RU", Chip::Rtl8192cu),
    (0x0BDA, 0x8178, "Realtek RTL8192CU", Chip::Rtl8192cu),
    (0x2357, 0x0100, "TP-Link TL-WN8200ND", Chip::Rtl8192cu),
    (0x7392, 0x7811, "Edimax EW-7811Un", Chip::Rtl8192cu),
    (0x7392, 0x7822, "Edimax EW-7822UMn", Chip::Rtl8192cu),
    (0x0B05, 0x17AB, "ASUS USB-N13 B1", Chip::Rtl8192cu),
    (0x0B05, 0x17BA, "ASUS USB-N10 Nano", Chip::Rtl8192cu),
    (0x0846, 0x9041, "Netgear WNA1000M", Chip::Rtl8192cu),
    (0x0846, 0x9021, "Netgear WNA3100M", Chip::Rtl8192cu),
    (0x9846, 0x9041, "Netgear (RTL8188CU)", Chip::Rtl8192cu),
    (0x2001, 0x330D, "D-Link DWA-131 B1", Chip::Rtl8192cu),
    (0x2001, 0x3307, "D-Link (RTL8192CU)", Chip::Rtl8192cu),
    (0x2001, 0x3308, "D-Link (RTL8188CU)", Chip::Rtl8192cu),
    (0x2001, 0x3309, "D-Link (RTL8192CU)", Chip::Rtl8192cu),
    (0x2001, 0x330A, "D-Link (RTL8192CU)", Chip::Rtl8192cu),
    (0x050D, 0x1004, "Belkin F9L1004 v1", Chip::Rtl8192cu),
    (0x050D, 0x1102, "Belkin (RTL8188CU)", Chip::Rtl8192cu),
    (0x050D, 0x2102, "Belkin (RTL8192CU)", Chip::Rtl8192cu),
    (0x050D, 0x2103, "Belkin (RTL8192CU)", Chip::Rtl8192cu),
    (0x20F4, 0x648B, "TRENDnet TEW-648UBM", Chip::Rtl8192cu),
    (0x20F4, 0x624D, "TRENDnet (RTL8192CU)", Chip::Rtl8192cu),
    (0x0586, 0x341F, "ZyXEL (RTL8192CU)", Chip::Rtl8192cu),
    (0x07B8, 0x8188, "AboCom (RTL8188CU)", Chip::Rtl8192cu),
    (0x07B8, 0x8189, "AboCom (RTL8188CU)", Chip::Rtl8192cu),
    (0x07B8, 0x8178, "AboCom (RTL8192CU)", Chip::Rtl8192cu),
    (0x13D3, 0x3357, "AzureWave (RTL8188CU)", Chip::Rtl8192cu),
    (0x13D3, 0x3358, "AzureWave (RTL8188CU)", Chip::Rtl8192cu),
    (0x13D3, 0x3359, "AzureWave (RTL8188CU)", Chip::Rtl8192cu),
    (0x04F2, 0xAFF7, "Chicony (RTL8188CU)", Chip::Rtl8192cu),
    (0x04F2, 0xAFF8, "Chicony (RTL8188CU)", Chip::Rtl8192cu),
    (0x04F2, 0xAFF9, "Chicony (RTL8188CU)", Chip::Rtl8192cu),
    (0x04F2, 0xAFFA, "Chicony (RTL8188CU)", Chip::Rtl8192cu),
    (0x04F2, 0xAFFB, "Chicony (RTL8188CU)", Chip::Rtl8192cu),
    (0x07AA, 0x0056, "Corega (RTL8192CU)", Chip::Rtl8192cu),
    (0x4855, 0x0090, "Feixun (RTL8188CU)", Chip::Rtl8192cu),
    (0x4855, 0x0091, "Feixun (RTL8192CU)", Chip::Rtl8192cu),
    (0x06F8, 0xE033, "Hercules HWNUP-150", Chip::Rtl8192cu),
    (0x0E66, 0x0019, "Hawking (RTL8192CU)", Chip::Rtl8192cu),
    (0x103C, 0x1629, "HP (RTL8188CU)", Chip::Rtl8192cu),
    (0x0EB0, 0x9071, "Novatech (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0xAB2A, "Planex (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0xED17, "Planex (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0x4902, "Planex (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0xAB2E, "Planex (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0x1201, "Planex (RTL8188CU)", Chip::Rtl8192cu),
    (0x2019, 0xAB2B, "Planex (RTL8192CU)", Chip::Rtl8192cu),
    (0x0DF6, 0x0052, "Sitecom (RTL8192CU)", Chip::Rtl8192cu),
    (0x0DF6, 0x005C, "Sitecom (RTL8188CU)", Chip::Rtl8192cu),
    (0x0DF6, 0x0061, "Sitecom (RTL8192CU)", Chip::Rtl8192cu),
    // RTL8192EU (FreeBSD rtwn)
    (0x2357, 0x0107, "TP-Link TL-WN821N v5", Chip::Rtl8192eu),
    (0x2357, 0x0108, "TP-Link TL-WN822N v4", Chip::Rtl8192eu),
    (0x2357, 0x0109, "TP-Link TL-WN823N v2/v3", Chip::Rtl8192eu),
    (0x0BDA, 0x818B, "Realtek RTL8192EU", Chip::Rtl8192eu),
    (0x0BDA, 0x818C, "Realtek RTL8192EU", Chip::Rtl8192eu),
    (0x2001, 0x3319, "D-Link DWA-131 E1", Chip::Rtl8192eu),
    // MT7601U (OpenBSD mtw)
    (0x148F, 0x7601, "MediaTek MT7601U", Chip::Mt7601u),
    (0x148F, 0x760A, "MediaTek MT7601U", Chip::Mt7601u),
    (0x148F, 0x760B, "MediaTek MT7601U", Chip::Mt7601u),
    (0x148F, 0x760C, "MediaTek MT7601U", Chip::Mt7601u),
    (0x148F, 0x760D, "MediaTek MT7601U", Chip::Mt7601u),
    (0x0E8D, 0x760A, "MediaTek MT7601U", Chip::Mt7601u),
    (0x0E8D, 0x760B, "MediaTek MT7601U", Chip::Mt7601u),
    (0x2001, 0x3D04, "D-Link DWA-127 B1", Chip::Mt7601u),
    (0x7392, 0x7710, "Edimax EW-7711UAn v2", Chip::Mt7601u),
    (0x0B05, 0x17D3, "ASUS USB-N10 v2", Chip::Mt7601u),
    (0x13D3, 0x3431, "AzureWave (MT7601U)", Chip::Mt7601u),
    (0x13D3, 0x3434, "AzureWave (MT7601U)", Chip::Mt7601u),
    (0x2717, 0x4106, "Xiaomi (MT7601U)", Chip::Mt7601u),
    // MediaTek (not supported yet)
    (0x2357, 0x0105, "TP-Link Archer T1U", Chip::Mt7610u),
    (0x0E8D, 0x7610, "MediaTek MT7610U", Chip::Mt7610u),
    (0x148F, 0x7610, "MediaTek MT7610U", Chip::Mt7610u),
    (0x0E8D, 0x7612, "MediaTek MT7612U", Chip::Mt7612u),
    (0x0E8D, 0x7632, "MediaTek MT7612U", Chip::Mt7612u),
    (0x0E8D, 0x7961, "MediaTek MT7921AU", Chip::Mt7921au),
    // Atheros and Ralink (not supported yet)
    (0x0CF3, 0x9271, "TP-Link TL-WN722N v1 / TL-WN721N", Chip::Ar9271),
    (0x0CF3, 0x1006, "Atheros AR9271", Chip::Ar9271),
    (0x148F, 0x2770, "Ralink RT2770", Chip::Rt2800),
    (0x148F, 0x2870, "Ralink RT2870", Chip::Rt2800),
    (0x148F, 0x3070, "Ralink RT3070 (TP-Link TL-WN727N v1-v3)", Chip::Rt2800),
    (0x148F, 0x3370, "Ralink RT3370", Chip::Rt2800),
    (0x148F, 0x3572, "Ralink RT3572", Chip::Rt2800),
    (0x148F, 0x5370, "Ralink RT5370 (TP-Link TL-WN727N v4)", Chip::Rt2800),
    (0x148F, 0x5372, "Ralink RT5372", Chip::Rt2800),
];

/// The name and chip of a known dongle.
pub fn lookup(vid: u16, pid: u16) -> Option<(&'static str, Chip)> {
    if let Some(name) = super::rtl8188e::usb_name(vid, pid) {
        return Some((name, Chip::Rtl8188eu));
    }
    KNOWN.iter().find(|k| k.0 == vid && k.1 == pid).map(|k| (k.2, k.3))
}

/// Whether the USB driver should claim this device for a Wi-Fi driver.
pub fn claims(vid: u16, pid: u16) -> bool {
    lookup(vid, pid).is_some_and(|(_, c)| c.supported())
}

/// The running (or failed) dongle, for Settings, Device Manager and the hardware report.
#[derive(Clone)]
pub struct Dongle {
    pub name: String,
    pub vid: u16,
    pub pid: u16,
    pub chip: Chip,
    pub error: Option<String>,
    pub id: u64,
}

impl Dongle {
    /// The id the Wi-Fi layer knows its driver by.
    pub fn driver(&self) -> &'static str {
        match self.chip {
            Chip::Rtl8188eu => super::rtl8188e::USB_ID,
            Chip::Rtl8821au | Chip::Rtl8812au => super::rtw88::xxa::USB_ID,
            Chip::Rtl8192eu | Chip::Rtl8192cu => super::rtl8192::USB_ID,
            Chip::Mt7601u => super::mt7601u::USB_ID,
            _ => super::rtw88::USB_ID,
        }
    }
}

static DONGLE: spin::Mutex<Option<Dongle>> = spin::Mutex::new(None);

pub fn dongle() -> Option<Dongle> {
    DONGLE.lock().clone()
}

/// Bring up a dongle the USB driver found. Runs outside the USB controller's lock and takes a
/// few seconds: every register access is a USB request.
pub fn start(link: UsbLink) {
    let Some((name, chip)) = lookup(link.vid, link.pid) else { return };
    if DONGLE.lock().as_ref().is_some_and(|d| d.error.is_none()) {
        crate::klog!("usb: Wi-Fi adapter {name} ({:04x}:{:04x}) not used: another USB Wi-Fi adapter is running", link.vid, link.pid);
        return;
    }
    *DONGLE.lock() = Some(Dongle { name: name.into(), vid: link.vid, pid: link.pid, chip, error: None, id: link.id() });
    let r = match chip {
        Chip::Rtl8188eu => super::rtl8188e::start_usb(link, name),
        Chip::Rtl8821cu | Chip::Rtl8822bu => super::rtw88::start_usb(link, name, chip == Chip::Rtl8822bu),
        Chip::Rtl8821au | Chip::Rtl8812au => super::rtw88::xxa::start_usb(link, name, chip == Chip::Rtl8812au),
        Chip::Rtl8192eu | Chip::Rtl8192cu => super::rtl8192::start_usb(link, name, chip == Chip::Rtl8192eu),
        Chip::Mt7601u => super::mt7601u::start_usb(link, name),
        _ => Err(format!("{} isn't supported yet", chip.label())),
    };
    if let Err(e) = r {
        if let Some(d) = DONGLE.lock().as_mut() {
            d.error = Some(e);
        }
    }
}

/// A dongle was unplugged (or USB stopped): `id` is its UsbLink::id.
pub fn gone(id: u64) {
    let mut g = DONGLE.lock();
    if let Some(d) = g.as_ref().filter(|d| d.id == id) {
        let driver = d.driver();
        *g = None;
        drop(g);
        crate::wifi::detach(driver);
    }
}
