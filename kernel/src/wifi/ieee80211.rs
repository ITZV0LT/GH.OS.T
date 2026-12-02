//! IEEE 802.11 frames: parsing what access points send and building what a station sends.
#![allow(dead_code)] // the full set of suites/elements, for drivers and later features

use alloc::string::String;
use alloc::vec::Vec;

pub type Mac = [u8; 6];
pub const BROADCAST: Mac = [0xFF; 6];

// frame control: type/subtype as the first byte of the frame (protocol version 0)
pub const ASSOC_REQ: u8 = 0x00;
pub const ASSOC_RESP: u8 = 0x10;
pub const REASSOC_RESP: u8 = 0x30;
pub const PROBE_REQ: u8 = 0x40;
pub const PROBE_RESP: u8 = 0x50;
pub const BEACON: u8 = 0x80;
pub const DISASSOC: u8 = 0xA0;
pub const AUTH: u8 = 0xB0;
pub const DEAUTH: u8 = 0xC0;
pub const ACTION: u8 = 0xD0;

// flags (second byte)
pub const TO_DS: u8 = 0x01;
pub const FROM_DS: u8 = 0x02;
pub const PROTECTED: u8 = 0x40;

// information elements
pub const IE_SSID: u8 = 0;
pub const IE_RATES: u8 = 1;
pub const IE_DS: u8 = 3;
pub const IE_RSN: u8 = 48;
pub const IE_EXT_RATES: u8 = 50;
pub const IE_EXT: u8 = 255;
pub const IE_VENDOR: u8 = 221;

// cipher / AKM suite selectors (00-0F-AC:n)
pub const CIPHER_CCMP: u32 = 0x000FAC04;
pub const CIPHER_GCMP: u32 = 0x000FAC08;
pub const CIPHER_TKIP: u32 = 0x000FAC02;
pub const CIPHER_BIP_CMAC: u32 = 0x000FAC06;
pub const AKM_8021X: u32 = 0x000FAC01;
pub const AKM_PSK: u32 = 0x000FAC02;
pub const AKM_8021X_SHA256: u32 = 0x000FAC05;
pub const AKM_PSK_SHA256: u32 = 0x000FAC06;
pub const AKM_SAE: u32 = 0x000FAC08;

pub const RSN_CAP_MFPR: u16 = 1 << 6;
pub const RSN_CAP_MFPC: u16 = 1 << 7;

pub fn rd16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

pub fn mac_at(b: &[u8], i: usize) -> Mac {
    let mut m = [0; 6];
    m.copy_from_slice(&b[i..i + 6]);
    m
}

pub fn is_group(m: &Mac) -> bool {
    m[0] & 1 != 0
}

/// Iterate over the information elements in `b`.
pub fn ies(b: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut i = 0;
    core::iter::from_fn(move || {
        if i + 2 > b.len() {
            return None;
        }
        let (id, len) = (b[i], b[i + 1] as usize);
        if i + 2 + len > b.len() {
            return None;
        }
        let r = (id, &b[i + 2..i + 2 + len]);
        i += 2 + len;
        Some(r)
    })
}

/// A parsed RSN element (the network's security configuration).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rsn {
    pub group: u32,
    pub pairwise: Vec<u32>,
    pub akms: Vec<u32>,
    pub caps: u16,
    pub group_mgmt: Option<u32>,
}

impl Rsn {
    pub fn parse(b: &[u8]) -> Option<Rsn> {
        if b.len() < 2 || rd16(b, 0) != 1 {
            return None;
        }
        let suite = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let mut r = Rsn { group: CIPHER_CCMP, pairwise: alloc::vec![CIPHER_CCMP], akms: alloc::vec![AKM_8021X], ..Default::default() };
        let mut i = 2;
        if b.len() >= i + 4 {
            r.group = suite(i);
            i += 4;
        }
        if b.len() >= i + 2 {
            let n = rd16(b, i) as usize;
            i += 2;
            r.pairwise = (0..n).filter(|k| b.len() >= i + k * 4 + 4).map(|k| suite(i + k * 4)).collect();
            i += n * 4;
        }
        if b.len() >= i + 2 {
            let n = rd16(b, i) as usize;
            i += 2;
            r.akms = (0..n).filter(|k| b.len() >= i + k * 4 + 4).map(|k| suite(i + k * 4)).collect();
            i += n * 4;
        }
        if b.len() >= i + 2 {
            r.caps = rd16(b, i);
            i += 2;
        }
        if b.len() >= i + 2 {
            let n = rd16(b, i) as usize; // PMKIDs
            i += 2 + n * 16;
        }
        if b.len() >= i + 4 {
            r.group_mgmt = Some(suite(i));
        }
        Some(r)
    }

    /// The RSN element a station puts in its association request (and EAPOL message 2).
    pub fn element(group: u32, pairwise: u32, akm: u32, caps: u16, pmkid: Option<&[u8; 16]>, group_mgmt: Option<u32>) -> Vec<u8> {
        let mut b = alloc::vec![IE_RSN, 0, 1, 0];
        b.extend_from_slice(&group.to_be_bytes());
        b.extend_from_slice(&[1, 0]);
        b.extend_from_slice(&pairwise.to_be_bytes());
        b.extend_from_slice(&[1, 0]);
        b.extend_from_slice(&akm.to_be_bytes());
        b.extend_from_slice(&caps.to_le_bytes());
        if pmkid.is_some() || group_mgmt.is_some() {
            match pmkid {
                Some(p) => {
                    b.extend_from_slice(&[1, 0]);
                    b.extend_from_slice(p);
                }
                None => b.extend_from_slice(&[0, 0]),
            }
            if let Some(g) = group_mgmt {
                b.extend_from_slice(&g.to_be_bytes());
            }
        }
        b[1] = (b.len() - 2) as u8;
        b
    }
}

/// What kind of security a network uses, as far as joining it is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    Open,
    /// Old WEP / WPA1-TKIP-only networks: shown, but not supported.
    Legacy,
    Wpa2Personal,
    Wpa3Personal,
    /// Accepts both WPA2 and WPA3 passwords.
    Wpa3Transition,
    Enterprise,
}

impl Security {
    pub fn label(self) -> &'static str {
        match self {
            Security::Open => "Open",
            Security::Legacy => "WEP/WPA (unsupported)",
            Security::Wpa2Personal => "WPA2",
            Security::Wpa3Personal => "WPA3",
            Security::Wpa3Transition => "WPA2/WPA3",
            Security::Enterprise => "WPA2/3-Enterprise",
        }
    }
    pub fn needs_password(self) -> bool {
        matches!(self, Security::Wpa2Personal | Security::Wpa3Personal | Security::Wpa3Transition | Security::Enterprise)
    }
}

/// An access point seen while scanning.
#[derive(Clone, Debug)]
pub struct Bss {
    pub bssid: Mac,
    pub ssid: String,
    pub freq: u16,
    pub signal: i8,
    pub capability: u16,
    /// Beacon interval in time units (1.024 ms).
    pub beacon_int: u16,
    pub rates: Vec<u8>,
    pub rsn: Option<Rsn>,
    /// The raw RSN element (must match what the AP repeats in EAPOL message 3).
    pub rsn_ie: Vec<u8>,
    pub wpa1: bool,
    pub seen_ms: u64,
}

impl Bss {
    pub fn security(&self) -> Security {
        match &self.rsn {
            None if self.capability & 0x10 != 0 || self.wpa1 => Security::Legacy,
            None => Security::Open,
            Some(r) => {
                let sae = r.akms.contains(&AKM_SAE);
                let psk = r.akms.contains(&AKM_PSK) || r.akms.contains(&AKM_PSK_SHA256);
                if !r.pairwise.iter().any(|&c| c == CIPHER_CCMP) {
                    Security::Legacy
                } else if sae && psk {
                    Security::Wpa3Transition
                } else if sae {
                    Security::Wpa3Personal
                } else if psk {
                    Security::Wpa2Personal
                } else if r.akms.contains(&AKM_8021X) || r.akms.contains(&AKM_8021X_SHA256) {
                    Security::Enterprise
                } else {
                    Security::Legacy
                }
            }
        }
    }

    /// Signal strength as 0..=4 bars.
    pub fn bars(&self) -> u8 {
        match self.signal {
            s if s >= -55 => 4,
            s if s >= -65 => 3,
            s if s >= -75 => 2,
            s if s >= -85 => 1,
            _ => 0,
        }
    }
}

pub fn channel_of(freq: u16) -> u16 {
    match freq {
        2484 => 14,
        2412..=2472 => (freq - 2407) / 5,
        5000..=5900 => (freq - 5000) / 5,
        5955..=7115 => (freq - 5950) / 5,
        _ => 0,
    }
}

/// Parse a beacon or probe response (`frame` starts at the frame control field).
pub fn parse_bss(frame: &[u8], freq: u16, signal: i8, now: u64) -> Option<Bss> {
    if frame.len() < 36 {
        return None;
    }
    let bssid = mac_at(frame, 16);
    let capability = rd16(frame, 34);
    let beacon_int = rd16(frame, 32);
    let mut b = Bss { bssid, ssid: String::new(), freq, signal, capability, beacon_int, rates: Vec::new(), rsn: None, rsn_ie: Vec::new(), wpa1: false, seen_ms: now };
    for (id, data) in ies(&frame[36..]) {
        match id {
            IE_SSID => b.ssid = String::from_utf8_lossy(data).into_owned(),
            IE_RATES | IE_EXT_RATES => b.rates.extend_from_slice(data),
            IE_DS if !data.is_empty() => {
                // The channel the AP is actually on (2.4 GHz neighbours leak into each other).
                let ch = data[0] as u16;
                b.freq = if freq < 3000 { if ch == 14 { 2484 } else { 2407 + ch * 5 } } else if freq < 5900 { 5000 + ch * 5 } else { freq };
            }
            IE_RSN => {
                b.rsn = Rsn::parse(data);
                b.rsn_ie.clear();
                b.rsn_ie.push(IE_RSN);
                b.rsn_ie.push(data.len() as u8);
                b.rsn_ie.extend_from_slice(data);
            }
            IE_VENDOR if data.len() >= 4 && data[..4] == [0x00, 0x50, 0xF2, 0x01] => b.wpa1 = true,
            _ => {}
        }
    }
    if b.ssid.bytes().all(|c| c == 0) {
        b.ssid.clear(); // hidden network
    }
    Some(b)
}

/// Management frame header.
fn mgmt(sub: u8, da: &Mac, sa: &Mac, bssid: &Mac, seq: u16) -> Vec<u8> {
    let mut f = Vec::with_capacity(128);
    f.extend_from_slice(&[sub, 0, 0x3C, 0x00]); // duration 60 us
    f.extend_from_slice(da);
    f.extend_from_slice(sa);
    f.extend_from_slice(bssid);
    f.extend_from_slice(&(seq << 4).to_le_bytes());
    f
}

const DEFAULT_RATES_24: &[u8] = &[0x82, 0x84, 0x8B, 0x96, 0x0C, 0x12, 0x18, 0x24];
const EXT_RATES_24: &[u8] = &[0x30, 0x48, 0x60, 0x6C];
const DEFAULT_RATES_5: &[u8] = &[0x8C, 0x12, 0x98, 0x24, 0xB0, 0x48, 0x60, 0x6C];

fn push_rates(f: &mut Vec<u8>, freq: u16) {
    let (r, ext): (&[u8], &[u8]) = if freq < 3000 { (DEFAULT_RATES_24, EXT_RATES_24) } else { (DEFAULT_RATES_5, &[]) };
    f.extend_from_slice(&[IE_RATES, r.len() as u8]);
    f.extend_from_slice(r);
    if !ext.is_empty() {
        f.extend_from_slice(&[IE_EXT_RATES, ext.len() as u8]);
        f.extend_from_slice(ext);
    }
}

pub fn probe_request(sa: &Mac, ssid: &str, freq: u16, seq: u16) -> Vec<u8> {
    let mut f = mgmt(PROBE_REQ, &BROADCAST, sa, &BROADCAST, seq);
    f.extend_from_slice(&[IE_SSID, ssid.len() as u8]);
    f.extend_from_slice(ssid.as_bytes());
    push_rates(&mut f, freq);
    f
}

pub fn auth(da: &Mac, sa: &Mac, alg: u16, trans: u16, status: u16, body: &[u8], seq: u16) -> Vec<u8> {
    let mut f = mgmt(AUTH, da, sa, da, seq);
    f.extend_from_slice(&alg.to_le_bytes());
    f.extend_from_slice(&trans.to_le_bytes());
    f.extend_from_slice(&status.to_le_bytes());
    f.extend_from_slice(body);
    f
}

/// Association request. The basic rates must match the AP's, so its own rate list is echoed.
pub fn assoc_request(bss: &Bss, sa: &Mac, rsn_ie: Option<&[u8]>, seq: u16) -> Vec<u8> {
    let mut f = mgmt(ASSOC_REQ, &bss.bssid, sa, &bss.bssid, seq);
    let mut cap: u16 = 0x0001; // ESS
    if bss.capability & 0x0020 != 0 {
        cap |= 0x0020; // short preamble
    }
    if bss.capability & 0x0400 != 0 {
        cap |= 0x0400; // short slot time
    }
    if rsn_ie.is_some() {
        cap |= 0x0010; // privacy
    }
    f.extend_from_slice(&cap.to_le_bytes());
    f.extend_from_slice(&10u16.to_le_bytes()); // listen interval
    f.extend_from_slice(&[IE_SSID, bss.ssid.len() as u8]);
    f.extend_from_slice(bss.ssid.as_bytes());
    if bss.rates.is_empty() {
        push_rates(&mut f, bss.freq);
    } else {
        let (a, b) = bss.rates.split_at(bss.rates.len().min(8));
        f.extend_from_slice(&[IE_RATES, a.len() as u8]);
        f.extend_from_slice(a);
        if !b.is_empty() {
            f.extend_from_slice(&[IE_EXT_RATES, b.len() as u8]);
            f.extend_from_slice(b);
        }
    }
    if let Some(r) = rsn_ie {
        f.extend_from_slice(r);
    }
    f
}

pub fn deauth(da: &Mac, sa: &Mac, reason: u16, seq: u16) -> Vec<u8> {
    let mut f = mgmt(DEAUTH, da, sa, da, seq);
    f.extend_from_slice(&reason.to_le_bytes());
    f
}

/// Data frame to the AP (ToDS) carrying an Ethernet payload with an LLC/SNAP header.
pub fn data_to_ap(bssid: &Mac, sa: &Mac, da: &Mac, ethertype: u16, payload: &[u8], seq: u16) -> Vec<u8> {
    let mut f = Vec::with_capacity(32 + payload.len());
    f.extend_from_slice(&[0x08, TO_DS, 0, 0]);
    f.extend_from_slice(bssid);
    f.extend_from_slice(sa);
    f.extend_from_slice(da);
    f.extend_from_slice(&(seq << 4).to_le_bytes());
    f.extend_from_slice(&[0xAA, 0xAA, 0x03, 0, 0, 0]);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

/// Length of the MAC header of a data frame (with QoS control / 4th address if present).
pub fn data_header_len(f: &[u8]) -> usize {
    let mut n = 24;
    if f[1] & (TO_DS | FROM_DS) == (TO_DS | FROM_DS) {
        n += 6;
    }
    if f[0] & 0x80 != 0 {
        n += 2; // QoS data
    }
    n
}

/// Reason / status codes worth explaining to people.
pub fn status_text(code: u16) -> &'static str {
    match code {
        1 => "the access point refused (unspecified)",
        12 | 17 => "the access point is full or refused the connection",
        13 => "authentication method not supported",
        15 => "authentication was rejected (wrong password?)",
        18 => "data rates not supported",
        30 => "try again later (the access point asked to wait)",
        31 => "protected management frames are required",
        40 | 41 | 42 => "security settings don't match",
        43 | 44 => "the security type isn't supported",
        53 => "invalid PMKID",
        72 => "invalid RSN capabilities",
        76 => "anti-clogging token required",
        77 => "the access point doesn't support this group",
        _ => "the access point refused",
    }
}
