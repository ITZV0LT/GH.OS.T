//! Wi-Fi: the part every wireless card shares. Chip drivers implement [`WifiHw`] (send/receive
//! raw 802.11 frames, tune channels, optionally offload scanning and encryption) and register
//! with [`attach`]. This module does the rest, the way Linux's mac80211 + wpa_supplicant do:
//! scanning, authentication (open / WPA3-SAE), association, the WPA2/WPA3 key handshakes, CCMP
//! encryption and the 802.11 <-> Ethernet data path that the IP stack sees as a normal adapter.

pub mod crypto;
pub mod eapol;
pub mod ieee80211;
pub mod sae;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use ieee80211::*;
use spin::Mutex;

/// Frequencies (MHz) a card can use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Bands {
    pub ghz2: bool,
    pub ghz5: bool,
}

/// A key handed to hardware that encrypts in firmware.
#[allow(dead_code)] // read by chip drivers that offload encryption
pub struct HwKey<'a> {
    pub pairwise: bool,
    pub index: u8,
    pub key: &'a [u8],
    pub cipher: u32,
}

/// What a chip driver provides. Only the first five are required: everything else has a
/// software fallback here, and exists for firmware that wants to be told (Intel, MediaTek,
/// Qualcomm keep per-connection state in firmware).
pub trait WifiHw: Send {
    fn mac(&self) -> [u8; 6];
    fn bands(&self) -> Bands;
    fn set_channel(&mut self, freq: u16);
    /// Transmit one 802.11 frame (header + body, no FCS), already encrypted if needed.
    fn tx(&mut self, frame: &[u8]) -> bool;
    /// Hand the next received frame to `f(frame, signal dBm, freq MHz)`. False if none waiting.
    fn rx(&mut self, f: &mut dyn FnMut(&[u8], i8, u16)) -> bool;
    /// Start a firmware-run scan of all channels (results arrive as beacons / probe responses
    /// through `rx`). Return false to have the Wi-Fi layer scan channel by channel instead.
    fn hw_scan(&mut self, _ssid: &str) -> bool {
        false
    }
    /// True while a firmware scan started by `hw_scan` is running.
    fn scanning(&self) -> bool {
        false
    }
    /// Called before authenticating with an AP (firmware: add MAC/station context, stay on channel).
    fn prepare(&mut self, _bss: &Bss) {}
    /// Association finished (firmware: mark the station associated, set AID).
    fn associated(&mut self, _bss: &Bss, _aid: u16) {}
    fn disconnected(&mut self) {}
    /// Install a key in hardware. Return true if the hardware now encrypts/decrypts with it;
    /// false (the default) keeps encryption in software.
    fn set_key(&mut self, _k: &HwKey) -> bool {
        false
    }
    /// Periodic work (firmware command queues, link monitoring).
    fn poll(&mut self) {}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Scanning,
    Authenticating,
    Associating,
    Handshake,
    Connected,
}

/// A network to join, with its password.
#[derive(Clone, Debug)]
pub struct Profile {
    pub ssid: String,
    pub password: String,
    /// Enterprise sign-in name (empty for personal networks).
    pub identity: String,
    pub auto: bool,
}

struct Link {
    bss: Bss,
    akm: u32,
    mfp: bool,
    started: u64,
    tries: u8,
    aid: u16,
    sae: Option<sae::Sae>,
    sup: Option<eapol::Supplicant>,
    tk: Option<[u8; 16]>,
    hw_tk: bool,
    gtk: Option<(u8, Vec<u8>)>,
    hw_gtk: bool,
    tx_pn: u64,
    rx_pn: u64,
    last_beacon: u64,
}

struct Manager {
    driver: &'static str,
    name: String,
    hw: Box<dyn WifiHw>,
    mac: Mac,
    seq: u16,
    phase: Phase,
    bss: Vec<Bss>,
    scan_channels: Vec<u16>,
    scan_index: usize,
    scan_next: u64,
    last_scan: u64,
    scan_ssid: String,
    /// The card's firmware is doing the scan.
    hw_scanning: bool,
    target: Option<Profile>,
    link: Option<Link>,
    rx_queue: VecDeque<Vec<u8>>,
    known: Vec<Profile>,
    error: Option<String>,
    retry_at: u64,
    /// Bumped whenever something the UI shows changes.
    generation: u64,
}

static WIFI: Mutex<Option<Manager>> = Mutex::new(None);

const SCAN_DWELL_MS: u64 = 45;
const AUTH_TIMEOUT_MS: u64 = 600;
const HANDSHAKE_TIMEOUT_MS: u64 = 5000;
const BEACON_LOSS_MS: u64 = 10_000;
const RESCAN_MS: u64 = 30_000;

fn now() -> u64 {
    crate::time::uptime_ms()
}

fn channels(b: Bands) -> Vec<u16> {
    let mut v = Vec::new();
    if b.ghz2 {
        // the three non-overlapping channels first: most networks are there
        for ch in [1u16, 6, 11, 2, 3, 4, 5, 7, 8, 9, 10, 12, 13] {
            v.push(2407 + ch * 5);
        }
    }
    if b.ghz5 {
        for ch in [36u16, 40, 44, 48, 52, 56, 60, 64, 100, 104, 108, 112, 116, 120, 124, 128, 132, 136, 140, 144, 149, 153, 157, 161, 165] {
            v.push(5000 + ch * 5);
        }
    }
    v
}

impl Manager {
    fn changed(&mut self) {
        self.generation += 1;
    }

    fn next_seq(&mut self) -> u16 {
        self.seq = (self.seq + 1) & 0x0FFF;
        self.seq
    }

    fn fail(&mut self, why: String) {
        crate::klog!("wifi: {why}");
        self.error = Some(why);
        self.drop_link(false);
        self.retry_at = now() + 5000;
        self.changed();
    }

    fn drop_link(&mut self, send_deauth: bool) {
        if let Some(l) = self.link.take() {
            if send_deauth {
                let s = self.next_seq();
                let f = deauth(&l.bss.bssid, &self.mac, 3, s);
                let f = match (l.mfp, l.tk) {
                    (true, Some(tk)) if !l.hw_tk => crypto::ccmp_encrypt(&tk, &f, 24, l.tx_pn + 1, 0),
                    _ => f,
                };
                self.hw.tx(&f);
            }
            self.hw.disconnected();
        }
        self.phase = Phase::Idle;
        self.rx_queue.clear();
    }

    // ------------------------------------------------------------ scanning

    fn start_scan(&mut self, ssid: &str) {
        if self.link.is_some() {
            return;
        }
        self.scan_channels = channels(self.hw.bands());
        self.scan_index = 0;
        self.scan_next = 0;
        self.scan_ssid = ssid.into();
        self.phase = Phase::Scanning;
        self.hw_scanning = self.hw.hw_scan(ssid);
        self.scan_next = now() + 15_000; // firmware scans: give up after 15 s
        if !self.hw_scanning {
            self.scan_next = 0;
        }
        self.changed();
    }

    fn scan_step(&mut self) {
        let t = now();
        if self.hw_scanning {
            if self.hw.scanning() && t < self.scan_next {
                return;
            }
            self.hw_scanning = false;
            self.scan_index = self.scan_channels.len();
            self.scan_next = 0;
        }
        if t < self.scan_next {
            return;
        }
        if self.scan_index >= self.scan_channels.len() {
            self.phase = Phase::Idle;
            self.last_scan = t;
            self.bss.retain(|b| t - b.seen_ms < 120_000);
            self.bss.sort_by(|a, b| b.signal.cmp(&a.signal));
            crate::klog!("wifi: scan done, {} network(s)", self.bss.len());
            self.changed();
            self.after_scan();
            return;
        }
        let freq = self.scan_channels[self.scan_index];
        self.hw.set_channel(freq);
        // DFS channels (52-144) may only be scanned passively
        let passive = (5260..=5720).contains(&freq);
        if !passive {
            let s = self.next_seq();
            let wildcard = probe_request(&self.mac, "", freq, s);
            self.hw.tx(&wildcard);
            if !self.scan_ssid.is_empty() {
                let s = self.next_seq();
                let directed = probe_request(&self.mac, &self.scan_ssid.clone(), freq, s);
                self.hw.tx(&directed);
            }
        }
        self.scan_index += 1;
        self.scan_next = t + if passive { 110 } else { SCAN_DWELL_MS };
    }

    fn after_scan(&mut self) {
        // join the requested network, or a known one
        let want = self.target.clone().or_else(|| {
            self.bss.iter().find_map(|b| self.known.iter().find(|k| k.auto && k.ssid == b.ssid && crate::settings::on("wifi_autoconnect")).cloned())
        });
        let Some(p) = want else { return };
        let best = self.bss.iter().filter(|b| b.ssid == p.ssid && b.security() != Security::Legacy).max_by_key(|b| b.signal as i32 + if b.freq > 5000 { 6 } else { 0 }).cloned();
        match best {
            Some(b) => self.join(b, p),
            None if self.target.is_some() => {
                let ssid = p.ssid.clone();
                self.target = None;
                self.fail(format!("\"{ssid}\" wasn't found"));
            }
            None => {}
        }
    }

    // ------------------------------------------------------------ connecting

    fn join(&mut self, bss: Bss, p: Profile) {
        let sec = bss.security();
        let rsn = bss.rsn.clone().unwrap_or_default();
        let akm = match sec {
            Security::Open => 0,
            Security::Wpa3Personal | Security::Wpa3Transition => AKM_SAE,
            Security::Wpa2Personal if rsn.akms.contains(&AKM_PSK) => AKM_PSK,
            Security::Wpa2Personal => AKM_PSK_SHA256,
            Security::Enterprise => {
                return self.fail("Enterprise (802.1X) networks aren't supported yet".into());
            }
            Security::Legacy => return self.fail("this network uses outdated security (WEP/TKIP)".into()),
        };
        if sec.needs_password() && p.password.len() < 8 && akm != AKM_SAE {
            return self.fail("the password must be at least 8 characters".into());
        }
        let mfp_req = rsn.caps & RSN_CAP_MFPR != 0;
        let mfp = akm == AKM_SAE || akm == AKM_PSK_SHA256 || (rsn.caps & RSN_CAP_MFPC != 0);
        crate::klog!("wifi: joining \"{}\" ({}) on {} MHz, {}, signal {} dBm", bss.ssid, fmt_mac(&bss.bssid), bss.freq, sec.label(), bss.signal);
        self.target = Some(p.clone());
        self.error = None;
        self.hw.set_channel(bss.freq);
        self.hw.prepare(&bss);
        let mut link = Link { bss, akm, mfp, started: now(), tries: 0, aid: 0, sae: None, sup: None, tk: None, hw_tk: false, gtk: None, hw_gtk: false, tx_pn: 0, rx_pn: 0, last_beacon: now() };
        if akm != 0 {
            let caps = if mfp { RSN_CAP_MFPC | if mfp_req || akm == AKM_SAE && link.bss.rsn.as_ref().is_some_and(|r| r.caps & RSN_CAP_MFPR != 0) { RSN_CAP_MFPR } else { 0 } } else { 0 };
            let own_rsn = Rsn::element(rsn.group, CIPHER_CCMP, akm, caps, None, None);
            let pmk = if akm == AKM_SAE { Vec::new() } else { crypto::psk(&p.password, link.bss.ssid.as_bytes()).to_vec() };
            link.sup = Some(eapol::Supplicant::new(pmk, akm, self.mac, link.bss.bssid, own_rsn, link.bss.rsn_ie.clone()));
        }
        if akm == AKM_SAE {
            match sae::Sae::new(&p.password, &self.mac, &link.bss.bssid) {
                Some(s) => link.sae = Some(s),
                None => return self.fail("SAE: couldn't derive the password element".into()),
            }
        }
        self.link = Some(link);
        self.send_auth();
    }

    fn send_auth(&mut self) {
        let s = self.next_seq();
        let Some(l) = self.link.as_mut() else { return };
        l.started = now();
        l.tries += 1;
        let f = match &l.sae {
            Some(sae) => auth(&l.bss.bssid, &self.mac, 3, 1, 0, &sae.commit_body(), s),
            None => auth(&l.bss.bssid, &self.mac, 0, 1, 0, &[], s),
        };
        self.phase = Phase::Authenticating;
        self.hw.tx(&f);
        self.changed();
    }

    fn send_assoc(&mut self) {
        let s = self.next_seq();
        let Some(l) = self.link.as_mut() else { return };
        l.started = now();
        let rsn = l.sup.as_ref().map(|x| x.own_rsn.clone());
        let f = assoc_request(&l.bss, &self.mac, rsn.as_deref(), s);
        self.phase = Phase::Associating;
        self.hw.tx(&f);
        self.changed();
    }

    fn on_auth(&mut self, f: &[u8]) {
        if f.len() < 30 {
            return;
        }
        let (alg, trans, status) = (rd16(f, 24), rd16(f, 26), rd16(f, 28));
        let body = &f[30..];
        let s = self.next_seq();
        let mac = self.mac;
        let Some(l) = self.link.as_mut() else { return };
        if self.phase != Phase::Authenticating || mac_at(f, 16) != l.bss.bssid {
            return;
        }
        if alg == 0 {
            if status != 0 {
                return self.fail(format!("authentication refused: {}", status_text(status)));
            }
            return self.send_assoc();
        }
        if alg != 3 {
            return;
        }
        let Some(sae) = l.sae.as_mut() else { return };
        match (trans, status) {
            (1, 76) => {
                // anti-clogging: repeat the commit with the AP's token
                sae.token = Some(body.get(2..).unwrap_or(&[]).to_vec());
                let f = auth(&l.bss.bssid, &mac, 3, 1, 0, &sae.commit_body(), s);
                self.hw.tx(&f);
            }
            (1, 0) => {
                if let Err(e) = sae.process_commit(body) {
                    return self.fail(format!("WPA3: {e}"));
                }
                let f = auth(&l.bss.bssid, &mac, 3, 2, 0, &sae.confirm_body(), s);
                self.hw.tx(&f);
            }
            (2, 0) => {
                if !sae.verify_confirm(body) {
                    return self.fail("WPA3: the password is wrong".into());
                }
                let pmk = sae.pmk.to_vec();
                if let Some(sup) = l.sup.as_mut() {
                    sup.pmk = pmk;
                }
                self.send_assoc();
            }
            (_, st) => self.fail(format!("WPA3 sign-in refused: {}", status_text(st))),
        }
    }

    fn on_assoc_resp(&mut self, f: &[u8]) {
        if self.phase != Phase::Associating || f.len() < 30 {
            return;
        }
        let Some(l) = self.link.as_mut() else { return };
        if mac_at(f, 16) != l.bss.bssid {
            return;
        }
        let status = rd16(f, 26);
        if status != 0 {
            return self.fail(format!("association refused: {}", status_text(status)));
        }
        l.aid = rd16(f, 28) & 0x3FFF;
        l.started = now();
        let (bss, aid) = (l.bss.clone(), l.aid);
        self.hw.associated(&bss, aid);
        if l.akm == 0 {
            self.connected();
        } else {
            self.phase = Phase::Handshake;
            crate::klog!("wifi: associated (AID {aid}), waiting for the key handshake");
            self.changed();
        }
    }

    fn connected(&mut self) {
        self.phase = Phase::Connected;
        self.error = None;
        let Some(l) = self.link.as_ref() else { return };
        let ssid = l.bss.ssid.clone();
        crate::klog!("wifi: connected to \"{ssid}\"");
        if let Some(p) = self.target.take() {
            if let Some(k) = self.known.iter_mut().find(|k| k.ssid == p.ssid) {
                *k = Profile { auto: k.auto, ..p };
            } else {
                self.known.push(p);
            }
            KNOWN_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
        }
        self.changed();
    }

    // ------------------------------------------------------------ data path

    fn on_eapol(&mut self, payload: &[u8]) {
        let Some(l) = self.link.as_mut() else { return };
        let Some(sup) = l.sup.as_mut() else { return };
        let outcome = sup.handle(payload);
        match outcome {
            eapol::Outcome::Reply(r) => self.send_eapol(&r),
            eapol::Outcome::Installed { reply, gtk, igtk: _ } => {
                self.send_eapol(&reply);
                let Some(l) = self.link.as_mut() else { return };
                let tk = l.sup.as_ref().and_then(|s| s.ptk()).map(|k| k.tk);
                l.tk = tk;
                l.tx_pn = 0;
                l.rx_pn = 0;
                if let Some(tk) = tk {
                    l.hw_tk = self.hw.set_key(&HwKey { pairwise: true, index: 0, key: &tk, cipher: CIPHER_CCMP });
                }
                if let Some((idx, key)) = gtk {
                    let l = self.link.as_mut().unwrap();
                    l.hw_gtk = self.hw.set_key(&HwKey { pairwise: false, index: idx, key: &key, cipher: CIPHER_CCMP });
                    l.gtk = Some((idx, key));
                }
                if self.phase != Phase::Connected {
                    self.connected();
                }
            }
            eapol::Outcome::Group { reply, gtk } => {
                self.send_eapol(&reply);
                let l = self.link.as_mut().unwrap();
                l.hw_gtk = self.hw.set_key(&HwKey { pairwise: false, index: gtk.0, key: &gtk.1, cipher: CIPHER_CCMP });
                l.gtk = Some(gtk);
                crate::klog!("wifi: group key updated");
            }
            eapol::Outcome::Fail(why) => {
                let msg = if why.contains("message 3 MIC") || why.contains("message 1") { "the password is wrong" } else { why };
                self.fail(format!("couldn't connect: {msg}"));
            }
            eapol::Outcome::Ignore => {}
        }
    }

    fn send_eapol(&mut self, frame: &[u8]) {
        let Some(l) = self.link.as_ref() else { return };
        let bssid = l.bss.bssid;
        self.send_data(&bssid, 0x888E, frame);
    }

    /// Send an Ethernet payload to `da` through the AP, encrypting once keys are installed.
    fn send_data(&mut self, da: &Mac, ethertype: u16, payload: &[u8]) -> bool {
        let s = self.next_seq();
        let Some(l) = self.link.as_mut() else { return false };
        let f = data_to_ap(&l.bss.bssid, &self.mac, da, ethertype, payload, s);
        let f = match l.tk {
            Some(tk) if !l.hw_tk => {
                l.tx_pn += 1;
                crypto::ccmp_encrypt(&tk, &f, 24, l.tx_pn, 0)
            }
            Some(_) => {
                let mut f = f;
                f[1] |= PROTECTED; // hardware encrypts
                f
            }
            None => f,
        };
        self.hw.tx(&f)
    }

    fn on_data(&mut self, f: &[u8]) {
        let Some(l) = self.link.as_mut() else { return };
        // only frames from our AP (FromDS)
        if f[1] & (TO_DS | FROM_DS) != FROM_DS || mac_at(f, 10) != l.bss.bssid {
            return;
        }
        if f[0] & 0x40 != 0 {
            return; // null / QoS-null: no payload
        }
        let hl = data_header_len(f);
        let da = mac_at(f, 4);
        let sa = mac_at(f, 16);
        let plain;
        let frame: &[u8] = if f[1] & PROTECTED != 0 {
            let group = is_group(&da);
            let key = if group { l.gtk.as_ref().map(|g| g.1.clone()) } else { l.tk.map(|t| t.to_vec()) };
            let Some(key) = key else { return };
            match crypto::ccmp_decrypt(&key, f, hl) {
                Some((p, pn, _)) => {
                    if !group {
                        if pn <= l.rx_pn && l.rx_pn != 0 {
                            return; // replay
                        }
                        l.rx_pn = pn;
                    }
                    plain = p;
                    &plain
                }
                None => return,
            }
        } else {
            f
        };
        let body = &frame[hl..];
        if body.len() < 8 || body[..3] != [0xAA, 0xAA, 0x03] {
            return;
        }
        let ethertype = u16::from_be_bytes([body[6], body[7]]);
        let payload = &body[8..];
        if ethertype == 0x888E {
            let p = payload.to_vec();
            return self.on_eapol(&p);
        }
        // Until the keys are in place, only EAPOL may pass.
        if l.akm != 0 && (l.tk.is_none() || f[1] & PROTECTED == 0) {
            return;
        }
        let mut eth = Vec::with_capacity(14 + payload.len());
        eth.extend_from_slice(&da);
        eth.extend_from_slice(&sa);
        eth.extend_from_slice(&ethertype.to_be_bytes());
        eth.extend_from_slice(payload);
        if self.rx_queue.len() < 256 {
            self.rx_queue.push_back(eth);
        }
    }

    fn on_mgmt(&mut self, f: &[u8], signal: i8, freq: u16) {
        let sub = f[0] & 0xF0;
        let t = now();
        match sub {
            BEACON | PROBE_RESP => {
                if let Some(b) = parse_bss(f, freq, signal, t) {
                    if let Some(l) = self.link.as_mut() {
                        if b.bssid == l.bss.bssid {
                            l.last_beacon = t;
                            l.bss.signal = b.signal;
                        }
                    }
                    if b.ssid.is_empty() {
                        return;
                    }
                    match self.bss.iter_mut().find(|x| x.bssid == b.bssid) {
                        Some(x) => *x = b,
                        None => {
                            self.bss.push(b);
                            self.changed();
                        }
                    }
                }
            }
            AUTH => {
                if mac_at(f, 4) == self.mac {
                    self.on_auth(f);
                }
            }
            ASSOC_RESP | REASSOC_RESP => {
                if mac_at(f, 4) == self.mac {
                    self.on_assoc_resp(f);
                }
            }
            DEAUTH | DISASSOC => {
                let ours = self.link.as_ref().is_some_and(|l| mac_at(f, 10) == l.bss.bssid);
                if ours && (mac_at(f, 4) == self.mac || is_group(&mac_at(f, 4))) {
                    // with protected management frames, unprotected unicast deauths are ignored
                    let l = self.link.as_ref().unwrap();
                    if l.mfp && l.tk.is_some() && f[1] & PROTECTED == 0 && !is_group(&mac_at(f, 4)) {
                        return;
                    }
                    let reason = if f.len() >= 26 { rd16(f, 24) } else { 0 };
                    let was = self.phase.clone();
                    let msg = if was == Phase::Handshake && (reason == 15 || reason == 2) { "the password is wrong".into() } else { format!("disconnected by the access point (reason {reason})") };
                    self.fail(msg);
                }
            }
            ACTION => self.on_action(f),
            _ => {}
        }
    }

    /// SA Query (MFP): answer the AP's "are you still there?" so it doesn't drop us.
    fn on_action(&mut self, f: &[u8]) {
        let Some(l) = self.link.as_ref() else { return };
        if mac_at(f, 4) != self.mac || mac_at(f, 10) != l.bss.bssid {
            return;
        }
        let plain = if f[1] & PROTECTED != 0 {
            match l.tk.and_then(|tk| crypto::ccmp_decrypt(&tk, f, 24)) {
                Some((p, _, _)) => p,
                None => return,
            }
        } else {
            f.to_vec()
        };
        if plain.len() >= 28 && plain[24] == 8 && plain[25] == 0 {
            let s = self.next_seq();
            let l = self.link.as_mut().unwrap();
            let mut r = alloc::vec![ACTION, 0, 0x3C, 0];
            r.extend_from_slice(&l.bss.bssid);
            r.extend_from_slice(&self.mac);
            r.extend_from_slice(&l.bss.bssid);
            r.extend_from_slice(&(s << 4).to_le_bytes());
            r.extend_from_slice(&[8, 1, plain[26], plain[27]]);
            let r = match l.tk {
                Some(tk) if l.mfp && !l.hw_tk => {
                    l.tx_pn += 1;
                    crypto::ccmp_encrypt(&tk, &r, 24, l.tx_pn, 0)
                }
                _ => r,
            };
            self.hw.tx(&r);
        }
    }

    fn on_frame(&mut self, f: &[u8], signal: i8, freq: u16) {
        if f.len() < 24 {
            return;
        }
        match f[0] & 0x0C {
            0x00 => self.on_mgmt(f, signal, freq),
            0x08 => self.on_data(f),
            _ => {}
        }
    }

    fn timers(&mut self) {
        let t = now();
        match self.phase {
            Phase::Scanning => self.scan_step(),
            Phase::Authenticating | Phase::Associating => {
                let Some(l) = self.link.as_ref() else { return };
                if t - l.started > AUTH_TIMEOUT_MS {
                    if l.tries >= 4 {
                        let ssid = l.bss.ssid.clone();
                        return self.fail(format!("\"{ssid}\" didn't answer"));
                    }
                    self.send_auth();
                }
            }
            Phase::Handshake => {
                if self.link.as_ref().is_some_and(|l| t - l.started > HANDSHAKE_TIMEOUT_MS) {
                    self.fail("the security handshake timed out (wrong password?)".into());
                }
            }
            Phase::Connected => {
                if self.link.as_ref().is_some_and(|l| t - l.last_beacon > BEACON_LOSS_MS) {
                    self.fail("lost the access point's signal".into());
                }
            }
            Phase::Idle => {
                let want_auto = crate::settings::on("wifi_autoconnect") && self.known.iter().any(|k| k.auto);
                if t >= self.retry_at && (self.target.is_some() || want_auto) && (t - self.last_scan > RESCAN_MS || self.last_scan == 0 || self.target.is_some()) {
                    let ssid = self.target.as_ref().map(|p| p.ssid.clone()).unwrap_or_default();
                    self.start_scan(&ssid);
                }
            }
        }
    }
}

fn fmt_mac(m: &Mac) -> String {
    crate::net::fmt_mac(*m)
}

// ---------------------------------------------------------------- the IP stack's view

struct WifiNic {
    mac: Mac,
}

impl crate::net::Nic for WifiNic {
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn link_up(&self) -> bool {
        WIFI.try_lock().map(|g| g.as_ref().is_some_and(|m| m.phase == Phase::Connected)).unwrap_or(true)
    }
    fn send(&mut self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        let mut g = WIFI.lock();
        let Some(m) = g.as_mut() else { return false };
        if m.phase != Phase::Connected {
            return false;
        }
        let da = mac_at(frame, 0);
        let et = u16::from_be_bytes([frame[12], frame[13]]);
        m.send_data(&da, et, &frame[14..])
    }
    fn recv(&mut self, f: &mut dyn FnMut(&[u8])) -> bool {
        let p = WIFI.lock().as_mut().and_then(|m| m.rx_queue.pop_front());
        match p {
            Some(p) => {
                f(&p);
                true
            }
            None => false,
        }
    }
}

// ---------------------------------------------------------------- public API

static KNOWN_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static PENDING_KNOWN: Mutex<Vec<Profile>> = Mutex::new(Vec::new());

/// Adapters set aside when another took over (a USB dongle plugged into a laptop with built-in
/// Wi-Fi). When the active one goes away, the most recent comes back.
static STANDBY: Mutex<Vec<(&'static str, String, Box<dyn WifiHw>)>> = Mutex::new(Vec::new());

/// Called by a chip driver once the card is up. The newest adapter is the one in use; an
/// adapter already running waits on standby.
pub fn attach(driver: &'static str, name: String, hw: Box<dyn WifiHw>) {
    let old = WIFI.lock().take();
    if let Some(mut old) = old {
        old.drop_link(true);
        *PENDING_KNOWN.lock() = core::mem::take(&mut old.known);
        crate::net::detach(old.driver);
        crate::klog!("wifi: {name} takes over from {}", old.name);
        if old.driver != driver {
            STANDBY.lock().push((old.driver, old.name, old.hw));
        }
    }
    let mac = hw.mac();
    let known = core::mem::take(&mut *PENDING_KNOWN.lock());
    crate::klog!("wifi: {name} ready ({})", fmt_mac(&mac));
    *WIFI.lock() = Some(Manager {
        driver,
        name: name.clone(),
        hw,
        mac,
        seq: 0,
        phase: Phase::Idle,
        bss: Vec::new(),
        scan_channels: Vec::new(),
        scan_index: 0,
        scan_next: 0,
        last_scan: 0,
        scan_ssid: String::new(),
        hw_scanning: false,
        target: None,
        link: None,
        rx_queue: VecDeque::new(),
        known,
        error: None,
        retry_at: 0,
        generation: 1,
    });
    crate::net::attach(driver, name, true, Box::new(WifiNic { mac }));
    // first scan right away
    if let Some(m) = WIFI.lock().as_mut() {
        m.start_scan("");
    }
}

pub fn detach(driver: &str) {
    STANDBY.lock().retain(|s| s.0 != driver);
    let mut g = WIFI.lock();
    if g.as_ref().is_some_and(|m| m.driver == driver) {
        if let Some(mut m) = g.take() {
            m.drop_link(true);
            *PENDING_KNOWN.lock() = m.known;
        }
        drop(g);
        crate::net::detach(driver);
        let back = STANDBY.lock().pop();
        if let Some((d, name, hw)) = back {
            crate::klog!("wifi: back to {name}");
            attach(d, name, hw);
        }
    }
}

/// Is this driver's adapter running? Some(true): in use; Some(false): standing by while another
/// adapter is in use.
pub fn driver_state(driver: &str) -> Option<bool> {
    if WIFI.lock().as_ref().is_some_and(|m| m.driver == driver) {
        return Some(true);
    }
    STANDBY.lock().iter().any(|s| s.0 == driver).then_some(false)
}

/// Drive the Wi-Fi state machine (main loop, and while blocking network calls wait).
pub fn poll() {
    let Some(mut g) = WIFI.try_lock() else { return };
    let Some(m) = g.as_mut() else { return };
    m.hw.poll();
    let mut frames: Vec<(Vec<u8>, i8, u16)> = Vec::new();
    for _ in 0..64 {
        if !m.hw.rx(&mut |f, s, fr| frames.push((f.to_vec(), s, fr))) {
            break;
        }
    }
    for (f, s, fr) in frames {
        m.on_frame(&f, s, fr);
    }
    m.timers();
}

#[derive(Clone)]
pub struct Network {
    pub ssid: String,
    pub signal: i8,
    #[allow(dead_code)]
    pub bars: u8,
    pub security: Security,
    pub freq: u16,
    pub known: bool,
    pub connected: bool,
}

#[derive(Clone, Default)]
pub struct Status {
    pub adapter: Option<String>,
    pub phase: Option<Phase>,
    pub ssid: Option<String>,
    pub signal: i8,
    #[allow(dead_code)]
    pub bars: u8,
    pub error: Option<String>,
    pub generation: u64,
}

pub fn status() -> Status {
    let g = WIFI.lock();
    let Some(m) = g.as_ref() else { return Status::default() };
    let ssid = m.link.as_ref().map(|l| l.bss.ssid.clone()).or_else(|| m.target.as_ref().map(|p| p.ssid.clone()));
    let (signal, bars) = m.link.as_ref().map(|l| (l.bss.signal, l.bss.bars())).unwrap_or((0, 0));
    Status { adapter: Some(m.name.clone()), phase: Some(m.phase.clone()), ssid, signal, bars, error: m.error.clone(), generation: m.generation }
}

/// Networks in range, strongest first, one entry per name.
pub fn networks() -> Vec<Network> {
    let g = WIFI.lock();
    let Some(m) = g.as_ref() else { return Vec::new() };
    let cur = m.link.as_ref().filter(|_| m.phase == Phase::Connected).map(|l| l.bss.ssid.clone());
    let mut out: Vec<Network> = Vec::new();
    for b in &m.bss {
        if out.iter().any(|n| n.ssid == b.ssid) {
            continue;
        }
        out.push(Network {
            ssid: b.ssid.clone(),
            signal: b.signal,
            bars: b.bars(),
            security: b.security(),
            freq: b.freq,
            known: m.known.iter().any(|k| k.ssid == b.ssid),
            connected: cur.as_deref() == Some(b.ssid.as_str()),
        });
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.signal.cmp(&a.signal)));
    out
}

pub fn scan() {
    if let Some(m) = WIFI.lock().as_mut() {
        m.start_scan("");
    }
}

/// Join a network. An empty password uses the saved one, if any.
pub fn connect(ssid: &str, password: &str, identity: &str) {
    let mut g = WIFI.lock();
    let Some(m) = g.as_mut() else { return };
    let saved = m.known.iter().find(|k| k.ssid == ssid).cloned();
    let p = match (password.is_empty(), saved) {
        (true, Some(s)) => s,
        _ => Profile { ssid: ssid.into(), password: password.into(), identity: identity.into(), auto: true },
    };
    m.drop_link(true);
    m.error = None;
    m.retry_at = 0;
    match m.bss.iter().filter(|b| b.ssid == ssid).max_by_key(|b| b.signal).cloned() {
        Some(b) if now() - b.seen_ms < 60_000 => m.join(b, p),
        _ => {
            m.target = Some(p);
            m.start_scan(ssid);
        }
    }
}

pub fn disconnect() {
    let mut g = WIFI.lock();
    let Some(m) = g.as_mut() else { return };
    // don't jump straight back on
    if let Some(l) = &m.link {
        let ssid = l.bss.ssid.clone();
        if let Some(k) = m.known.iter_mut().find(|k| k.ssid == ssid) {
            k.auto = false;
            KNOWN_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }
    m.target = None;
    m.drop_link(true);
    m.changed();
}

pub fn forget(ssid: &str) {
    let mut g = WIFI.lock();
    let Some(m) = g.as_mut() else { return };
    m.known.retain(|k| k.ssid != ssid);
    if m.link.as_ref().is_some_and(|l| l.bss.ssid == ssid) {
        m.target = None;
        m.drop_link(true);
    }
    KNOWN_DIRTY.store(true, core::sync::atomic::Ordering::Relaxed);
    m.changed();
}

// ---------------------------------------------------------------- saved networks
// Stored in /system/config/wifi.conf as lines: ssid<TAB>password<TAB>identity<TAB>auto (hex-escaped).

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> String {
    let b: Vec<u8> = (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect();
    String::from_utf8_lossy(&b).into_owned()
}

pub fn load_known(text: &str) {
    let list: Vec<Profile> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut p = l.split('\t');
            Some(Profile { ssid: unhex(p.next()?), password: unhex(p.next()?), identity: unhex(p.next().unwrap_or("")), auto: p.next() != Some("0") })
        })
        .collect();
    match WIFI.lock().as_mut() {
        Some(m) => m.known = list,
        None => *PENDING_KNOWN.lock() = list,
    }
}

/// The saved-networks file, if it changed since the last call.
pub fn take_known_text() -> Option<String> {
    if !KNOWN_DIRTY.swap(false, core::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let g = WIFI.lock();
    let m = g.as_ref()?;
    let mut s = String::from("# GH.OS.T saved Wi-Fi networks (hex): ssid password identity auto\n");
    for k in &m.known {
        s.push_str(&format!("{}\t{}\t{}\t{}\n", hex(&k.ssid), hex(&k.password), hex(&k.identity), k.auto as u8));
    }
    Some(s)
}
