//! Wi-Fi cryptography: passphrase -> PSK, key derivation (PRF/KDF), EAPOL MICs, AES key unwrap
//! and CCMP (AES-CCM) frame protection.

use aes::Aes128;
use alloc::vec::Vec;
use ccm::aead::{AeadInPlace, KeyInit};
use ccm::consts::{U13, U8};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::Sha256;

type Ccmp = ccm::Ccm<Aes128, U8, U13>;

/// WPA2-Personal: PMK = PBKDF2-HMAC-SHA1(passphrase, ssid, 4096, 32).
/// 64 hex digits are taken as the raw PSK.
pub fn psk(passphrase: &str, ssid: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    if passphrase.len() == 64 && passphrase.bytes().all(|c| c.is_ascii_hexdigit()) {
        for i in 0..32 {
            out[i] = u8::from_str_radix(&passphrase[i * 2..i * 2 + 2], 16).unwrap_or(0);
        }
        return out;
    }
    pbkdf2::pbkdf2_hmac::<Sha1>(passphrase.as_bytes(), ssid, 4096, &mut out);
    out
}

pub fn hmac_sha1(key: &[u8], parts: &[&[u8]]) -> [u8; 20] {
    let mut m = <Hmac<Sha1> as Mac>::new_from_slice(key).unwrap();
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// IEEE 802.11 PRF (HMAC-SHA1), used by WPA2-PSK (AKM 2).
pub fn prf_sha1(key: &[u8], label: &[u8], data: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 20);
    let mut i = 0u8;
    while out.len() < len {
        out.extend_from_slice(&hmac_sha1(key, &[label, &[0], data, &[i]]));
        i += 1;
    }
    out.truncate(len);
    out
}

/// IEEE 802.11 KDF (HMAC-SHA256 counter mode), used by SHA-256 AKMs, SAE and FT.
pub fn kdf_sha256(key: &[u8], label: &[u8], context: &[u8], bits: usize) -> Vec<u8> {
    let len = bits.div_ceil(8);
    let mut out = Vec::with_capacity(len + 32);
    let mut i = 1u16;
    while out.len() < len {
        out.extend_from_slice(&hmac_sha256(key, &[&i.to_le_bytes(), label, context, &(bits as u16).to_le_bytes()]));
        i += 1;
    }
    out.truncate(len);
    out
}

pub fn aes_cmac(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut m = <cmac::Cmac<Aes128> as Mac>::new_from_slice(key).unwrap();
    m.update(data);
    m.finalize().into_bytes().into()
}

/// RFC 3394 AES key unwrap (EAPOL key data).
pub fn aes_unwrap(kek: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 24 || data.len() % 8 != 0 {
        return None;
    }
    let kw = aes_kw::KekAes128::new(kek.try_into().ok()?);
    let mut out = alloc::vec![0u8; data.len() - 8];
    kw.unwrap(data, &mut out).ok()?;
    Some(out)
}

/// The authenticated header ("AAD") and nonce of a protected frame, per IEEE 802.11 12.5.3.3.
fn ccmp_aad_nonce(hdr: &[u8], pn: &[u8; 6]) -> (Vec<u8>, [u8; 13]) {
    let is_data = hdr[0] & 0x0C == 0x08;
    let qos = is_data && hdr[0] & 0x80 != 0;
    let a4 = hdr[1] & 3 == 3;
    let mut aad = Vec::with_capacity(32);
    let fc0 = if is_data { hdr[0] & 0x8F } else { hdr[0] };
    let mut fc1 = (hdr[1] & !0x38) | 0x40;
    if qos {
        fc1 &= !0x80;
    }
    aad.extend_from_slice(&[fc0, fc1]);
    aad.extend_from_slice(&hdr[4..22]);
    aad.extend_from_slice(&[hdr[22] & 0x0F, 0]);
    let mut p = 24;
    if a4 {
        aad.extend_from_slice(&hdr[24..30]);
        p = 30;
    }
    let mut prio = 0;
    if qos {
        prio = hdr[p] & 0x0F;
        aad.extend_from_slice(&[hdr[p] & 0x0F, 0]);
    }
    if !is_data {
        prio |= 0x10; // management frame
    }
    let mut nonce = [0u8; 13];
    nonce[0] = prio;
    nonce[1..7].copy_from_slice(&hdr[10..16]);
    for i in 0..6 {
        nonce[7 + i] = pn[5 - i];
    }
    (aad, nonce)
}

/// Encrypt a frame in place: `frame` = MAC header (`hdr_len` bytes) + plaintext body.
/// Returns header + CCMP header + ciphertext + MIC. `pn` is the 48-bit packet number.
pub fn ccmp_encrypt(tk: &[u8], frame: &[u8], hdr_len: usize, pn: u64, key_id: u8) -> Vec<u8> {
    let mut hdr = frame[..hdr_len].to_vec();
    hdr[1] |= 0x40;
    let pnb: [u8; 6] = [pn as u8, (pn >> 8) as u8, (pn >> 16) as u8, (pn >> 24) as u8, (pn >> 32) as u8, (pn >> 40) as u8];
    let (aad, nonce) = ccmp_aad_nonce(&hdr, &pnb);
    let mut body = frame[hdr_len..].to_vec();
    let c = Ccmp::new_from_slice(tk).unwrap();
    let tag = c.encrypt_in_place_detached((&nonce).into(), &aad, &mut body).unwrap();
    let mut out = hdr;
    out.extend_from_slice(&[pnb[0], pnb[1], 0, 0x20 | (key_id << 6), pnb[2], pnb[3], pnb[4], pnb[5]]);
    out.extend_from_slice(&body);
    out.extend_from_slice(&tag);
    out
}

/// Decrypt a protected frame. Returns (plaintext frame with the Protected bit cleared, PN, key id).
pub fn ccmp_decrypt(tk: &[u8], frame: &[u8], hdr_len: usize) -> Option<(Vec<u8>, u64, u8)> {
    if frame.len() < hdr_len + 16 {
        return None;
    }
    let h = &frame[hdr_len..hdr_len + 8];
    if h[3] & 0x20 == 0 {
        return None; // not CCMP (no ExtIV)
    }
    let pnb = [h[0], h[1], h[4], h[5], h[6], h[7]];
    let pn = pnb.iter().rev().fold(0u64, |a, &b| (a << 8) | b as u64);
    let key_id = h[3] >> 6;
    let (aad, nonce) = ccmp_aad_nonce(&frame[..hdr_len], &pnb);
    let mut body = frame[hdr_len + 8..frame.len() - 8].to_vec();
    let tag = &frame[frame.len() - 8..];
    let c = Ccmp::new_from_slice(tk).ok()?;
    c.decrypt_in_place_detached((&nonce).into(), &aad, &mut body, tag.into()).ok()?;
    let mut out = frame[..hdr_len].to_vec();
    out[1] &= !0x40;
    out.extend_from_slice(&body);
    Some((out, pn, key_id))
}

/// Constant-time comparison.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Known-answer tests from IEEE 802.11 Annex J, run at boot in debug builds and by the
/// `wifi selftest` terminal command.
pub fn selftest() -> Result<(), &'static str> {
    // J.4.2: passphrase "password", SSID "IEEE"
    let p = psk("password", b"IEEE");
    let want = [0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef, 0x9e, 0xbb, 0x4b, 0x90, 0xb3, 0x8a, 0x5f, 0x90, 0x2e, 0x83, 0xfe, 0x1b, 0x13, 0x5a, 0x70, 0xe2, 0x3a, 0xed, 0x76, 0x2e, 0x97, 0x10, 0xa1, 0x2e];
    if p != want {
        return Err("PBKDF2 PSK");
    }
    // J.3.2 PRF test vector 1: key 0x0b*20, "prefix", "Hi There"
    let out = prf_sha1(&[0x0b; 20], b"prefix", b"Hi There", 64);
    if out[..8] != [0xbc, 0xd4, 0xc6, 0x50, 0xb3, 0x0b, 0x96, 0x84] {
        return Err("PRF-SHA1");
    }
    // CCMP round trip
    let tk = [7u8; 16];
    let frame = data_frame_for_test();
    let enc = ccmp_encrypt(&tk, &frame, 24, 0x1234, 0);
    let (dec, pn, _) = ccmp_decrypt(&tk, &enc, 24).ok_or("CCMP decrypt")?;
    if pn != 0x1234 || dec[24..] != frame[24..] {
        return Err("CCMP round trip");
    }
    // RFC 3394 4.1 key unwrap
    let kek: [u8; 16] = core::array::from_fn(|i| i as u8);
    let wrapped = [0x1F, 0xA6, 0x8B, 0x0A, 0x81, 0x12, 0xB4, 0x47, 0xAE, 0xF3, 0x4B, 0xD8, 0xFB, 0x5A, 0x7B, 0x82, 0x9D, 0x3E, 0x86, 0x23, 0x71, 0xD2, 0xCF, 0xE5];
    let k = aes_unwrap(&kek, &wrapped).ok_or("AES unwrap")?;
    if k != [0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF] {
        return Err("AES unwrap value");
    }
    Ok(())
}

fn data_frame_for_test() -> Vec<u8> {
    let mut f = alloc::vec![0x08, 0x01, 0, 0];
    f.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 0x10, 0]);
    f.extend_from_slice(b"\xAA\xAA\x03\0\0\0\x08\x00hello wifi");
    f
}
