//! EAPOL-Key: the WPA2/WPA3 4-way handshake and group key handshake (supplicant side).

use super::crypto::{aes_cmac, aes_unwrap, ct_eq, hmac_sha1, kdf_sha256, prf_sha1};
use super::ieee80211::{AKM_8021X, AKM_PSK, Mac};
use alloc::vec::Vec;

const KI_VERSION: u16 = 0x0007;
const KI_PAIRWISE: u16 = 1 << 3;
const KI_INSTALL: u16 = 1 << 6;
const KI_ACK: u16 = 1 << 7;
const KI_MIC: u16 = 1 << 8;
const KI_SECURE: u16 = 1 << 9;
const KI_ENCRYPTED: u16 = 1 << 12;

/// Offsets inside an EAPOL-Key frame (counted from the 802.1X header).
const O_INFO: usize = 5;
const O_REPLAY: usize = 9;
const O_NONCE: usize = 17;
const O_MIC: usize = 81;
const O_DATA_LEN: usize = 97;
const O_DATA: usize = 99;

pub struct Keys {
    pub kck: [u8; 16],
    pub kek: [u8; 16],
    pub tk: [u8; 16],
}

/// What the supplicant learned from a handshake message.
pub enum Outcome {
    /// Reply with this EAPOL frame and keep waiting.
    Reply(Vec<u8>),
    /// Reply, then install these keys (end of the 4-way handshake).
    Installed {
        reply: Vec<u8>,
        gtk: Option<(u8, Vec<u8>)>,
        #[allow(dead_code)] // for verifying protected broadcast management frames (BIP)
        igtk: Option<(u16, Vec<u8>)>,
    },
    /// Group key rekey.
    Group { reply: Vec<u8>, gtk: (u8, Vec<u8>) },
    Ignore,
    Fail(&'static str),
}

pub struct Supplicant {
    pub pmk: Vec<u8>,
    pub akm: u32,
    pub own: Mac,
    pub aa: Mac,
    /// Our RSN element (goes in message 2) and the AP's (must match message 3).
    pub own_rsn: Vec<u8>,
    pub ap_rsn: Vec<u8>,
    snonce: [u8; 32],
    ptk: Option<Keys>,
    tptk: Option<Keys>,
    replay: Option<u64>,
}

impl Supplicant {
    pub fn new(pmk: Vec<u8>, akm: u32, own: Mac, aa: Mac, own_rsn: Vec<u8>, ap_rsn: Vec<u8>) -> Self {
        let mut snonce = [0u8; 32];
        crate::net::rng::fill(&mut snonce);
        Supplicant { pmk, akm, own, aa, own_rsn, ap_rsn, snonce, ptk: None, tptk: None, replay: None }
    }

    pub fn ptk(&self) -> Option<&Keys> {
        self.ptk.as_ref()
    }

    fn derive(&self, anonce: &[u8]) -> Keys {
        let (a1, a2) = if self.own < self.aa { (self.own, self.aa) } else { (self.aa, self.own) };
        let (n1, n2) = if self.snonce[..] < anonce[..] { (&self.snonce[..], anonce) } else { (anonce, &self.snonce[..]) };
        let mut data = Vec::with_capacity(76);
        data.extend_from_slice(&a1);
        data.extend_from_slice(&a2);
        data.extend_from_slice(n1);
        data.extend_from_slice(n2);
        let ptk = if self.akm == AKM_PSK || self.akm == AKM_8021X {
            prf_sha1(&self.pmk, b"Pairwise key expansion", &data, 48)
        } else {
            kdf_sha256(&self.pmk, b"Pairwise key expansion", &data, 384)
        };
        Keys { kck: ptk[..16].try_into().unwrap(), kek: ptk[16..32].try_into().unwrap(), tk: ptk[32..48].try_into().unwrap() }
    }

    fn mic(&self, version: u16, kck: &[u8], frame: &[u8]) -> [u8; 16] {
        match version {
            2 => hmac_sha1(kck, &[frame])[..16].try_into().unwrap(),
            _ => aes_cmac(kck, frame), // 3 (AES-128-CMAC) and 0 (AKM-defined: SAE, PSK-SHA256)
        }
    }

    fn check_mic(&self, version: u16, kck: &[u8], frame: &[u8]) -> bool {
        let mut f = frame.to_vec();
        let got: [u8; 16] = f[O_MIC..O_MIC + 16].try_into().unwrap();
        f[O_MIC..O_MIC + 16].fill(0);
        ct_eq(&self.mic(version, kck, &f), &got)
    }

    /// Build an EAPOL-Key frame from us.
    fn build(&self, version: u16, info: u16, replay: u64, nonce: &[u8; 32], data: &[u8], kck: Option<&[u8]>) -> Vec<u8> {
        let body_len = 95 + data.len();
        let mut f = Vec::with_capacity(4 + body_len);
        f.extend_from_slice(&[2, 3]); // 802.1X-2004, EAPOL-Key
        f.extend_from_slice(&(body_len as u16).to_be_bytes());
        f.push(2); // RSN key descriptor
        f.extend_from_slice(&(info | version).to_be_bytes());
        f.extend_from_slice(&0u16.to_be_bytes()); // key length
        f.extend_from_slice(&replay.to_be_bytes());
        f.extend_from_slice(nonce);
        f.extend_from_slice(&[0; 16 + 8 + 8]); // IV, RSC, reserved
        f.extend_from_slice(&[0; 16]); // MIC
        f.extend_from_slice(&(data.len() as u16).to_be_bytes());
        f.extend_from_slice(data);
        if let Some(k) = kck {
            let m = self.mic(version, k, &f);
            f[O_MIC..O_MIC + 16].copy_from_slice(&m);
        }
        f
    }

    /// Handle an EAPOL-Key frame from the AP (`f` starts at the 802.1X header).
    pub fn handle(&mut self, f: &[u8]) -> Outcome {
        if f.len() < O_DATA || f[1] != 3 || (f[4] != 2 && f[4] != 254) {
            return Outcome::Ignore;
        }
        let info = u16::from_be_bytes([f[O_INFO], f[O_INFO + 1]]);
        let version = info & KI_VERSION;
        let replay = u64::from_be_bytes(f[O_REPLAY..O_REPLAY + 8].try_into().unwrap());
        let data_len = u16::from_be_bytes([f[O_DATA_LEN], f[O_DATA_LEN + 1]]) as usize;
        if f.len() < O_DATA + data_len || info & KI_ACK == 0 {
            return Outcome::Ignore;
        }
        if let Some(r) = self.replay {
            if replay <= r && info & KI_MIC != 0 {
                return Outcome::Ignore; // replayed
            }
        }
        let anonce: [u8; 32] = f[O_NONCE..O_NONCE + 32].try_into().unwrap();
        let data = &f[O_DATA..O_DATA + data_len];

        if info & KI_PAIRWISE != 0 && info & KI_MIC == 0 {
            // ---- message 1: derive a temporary PTK and answer with our nonce + RSN element
            if self.ptk.is_some() {
                crate::net::rng::fill(&mut self.snonce); // rekey: fresh nonce
            }
            let k = self.derive(&anonce);
            let reply = self.build(version, KI_PAIRWISE | KI_MIC, replay, &self.snonce.clone(), &self.own_rsn.clone(), Some(&k.kck));
            self.tptk = Some(k);
            return Outcome::Reply(reply);
        }

        if info & KI_PAIRWISE != 0 {
            // ---- message 3
            let Some(k) = self.tptk.as_ref().or(self.ptk.as_ref()) else { return Outcome::Fail("message 3 before message 1") };
            if !self.check_mic(version, &k.kck, f) {
                return Outcome::Fail("message 3 MIC is wrong");
            }
            let kd = if info & KI_ENCRYPTED != 0 {
                match aes_unwrap(&k.kek, data) {
                    Some(d) => d,
                    None => return Outcome::Fail("can't decrypt key data"),
                }
            } else {
                data.to_vec()
            };
            let (rsn, gtk, igtk) = parse_kdes(&kd);
            if let Some(r) = rsn {
                if r != self.ap_rsn && !self.ap_rsn.is_empty() {
                    return Outcome::Fail("the access point's security settings changed (possible downgrade attack)");
                }
            }
            self.replay = Some(replay);
            let reply = self.build(version, KI_PAIRWISE | KI_MIC | KI_SECURE, replay, &[0; 32], &[], Some(&k.kck));
            if let Some(t) = self.tptk.take() {
                self.ptk = Some(t);
            }
            let _ = info & KI_INSTALL;
            return Outcome::Installed { reply, gtk, igtk };
        }

        // ---- group key message 1
        let Some(k) = self.ptk.as_ref() else { return Outcome::Ignore };
        if info & KI_MIC == 0 || !self.check_mic(version, &k.kck, f) {
            return Outcome::Fail("group key MIC is wrong");
        }
        let Some(kd) = aes_unwrap(&k.kek, data) else { return Outcome::Fail("can't decrypt group key") };
        let (_, gtk, _) = parse_kdes(&kd);
        let Some(gtk) = gtk else { return Outcome::Ignore };
        self.replay = Some(replay);
        let reply = self.build(version, KI_MIC | KI_SECURE, replay, &[0; 32], &[], Some(&k.kck));
        Outcome::Group { reply, gtk }
    }
}

/// Pull the RSN element, GTK and IGTK out of decrypted key data.
fn parse_kdes(kd: &[u8]) -> (Option<Vec<u8>>, Option<(u8, Vec<u8>)>, Option<(u16, Vec<u8>)>) {
    let (mut rsn, mut gtk, mut igtk) = (None, None, None);
    let mut i = 0;
    while i + 2 <= kd.len() {
        let (id, len) = (kd[i], kd[i + 1] as usize);
        if id == 0xDD && len == 0 {
            break; // padding
        }
        if i + 2 + len > kd.len() {
            break;
        }
        let body = &kd[i + 2..i + 2 + len];
        match id {
            0x30 if rsn.is_none() => rsn = Some(kd[i..i + 2 + len].to_vec()),
            0xDD if len >= 4 && body[..3] == [0x00, 0x0F, 0xAC] => match body[3] {
                1 if len >= 6 => gtk = Some((body[4] & 3, body[6..].to_vec())),
                9 if len >= 12 => igtk = Some((u16::from_le_bytes([body[4], body[5]]), body[12..].to_vec())),
                _ => {}
            },
            _ => {}
        }
        i += 2 + len;
    }
    (rsn, gtk, igtk)
}
