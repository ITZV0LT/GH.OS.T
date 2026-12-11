//! LUKS: Linux's encrypted volumes (versions 1 and 2), unlocked with a passphrase and then read
//! and written like the plain volume inside, through [`Luks`] (itself a [`ByteIo`]).
//!
//! A key slot keeps the volume key split into thousands of stripes (the anti-forensic split),
//! encrypted with a key derived from the passphrase: PBKDF2 (LUKS1, some LUKS2) or Argon2i/id
//! (LUKS2's default, which needs up to a gigabyte of memory: the caller lends it). The data is
//! AES in XTS (plain64 sector numbers), CBC with ESSIV, or CBC with plain sector numbers.

use super::fat::ByteIo;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

const MAGIC: &[u8; 6] = b"LUKS\xBA\xBE";

fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn be64(d: &[u8], o: usize) -> u64 {
    (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64
}

/// A NUL-padded text field.
fn text(d: &[u8]) -> String {
    let n = d.iter().position(|&b| b == 0).unwrap_or(d.len());
    String::from_utf8_lossy(&d[..n]).into_owned()
}

// ---------------------------------------------------------------- JSON and base64 (LUKS2)

/// Just enough JSON for a LUKS2 header (numbers are whole).
#[derive(Clone, Debug)]
pub enum Json {
    Null,
    Bool,
    Num(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(v) => v.iter().find(|(n, _)| n == k).map(|(_, j)| j),
            _ => None,
        }
    }
    pub fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    /// A number, or a number written as a string (LUKS2 writes offsets that way).
    pub fn num(&self) -> Option<u64> {
        match self {
            Json::Num(n) if *n >= 0 => Some(*n as u64),
            Json::Str(s) => s.parse().ok(),
            _ => None,
        }
    }
    pub fn entries(&self) -> &[(String, Json)] {
        match self {
            Json::Obj(v) => v,
            _ => &[],
        }
    }
    pub fn items(&self) -> &[Json] {
        match self {
            Json::Arr(v) => v,
            _ => &[],
        }
    }
}

pub fn parse_json(s: &[u8]) -> Result<Json, String> {
    let mut p = 0;
    let v = value(s, &mut p, 0)?;
    Ok(v)
}

fn ws(s: &[u8], p: &mut usize) {
    while *p < s.len() && matches!(s[*p], b' ' | b'\t' | b'\n' | b'\r') {
        *p += 1;
    }
}

fn value(s: &[u8], p: &mut usize, depth: u32) -> Result<Json, String> {
    if depth > 32 {
        return Err("JSON nested too deeply".into());
    }
    ws(s, p);
    let bad = || String::from("damaged LUKS2 header (JSON)");
    match s.get(*p).copied().ok_or_else(bad)? {
        b'{' => {
            *p += 1;
            let mut v = Vec::new();
            loop {
                ws(s, p);
                if s.get(*p) == Some(&b'}') {
                    *p += 1;
                    return Ok(Json::Obj(v));
                }
                let k = match value(s, p, depth + 1)? {
                    Json::Str(k) => k,
                    _ => return Err(bad()),
                };
                ws(s, p);
                if s.get(*p) != Some(&b':') {
                    return Err(bad());
                }
                *p += 1;
                let x = value(s, p, depth + 1)?;
                v.push((k, x));
                ws(s, p);
                match s.get(*p) {
                    Some(b',') => *p += 1,
                    Some(b'}') => {}
                    _ => return Err(bad()),
                }
            }
        }
        b'[' => {
            *p += 1;
            let mut v = Vec::new();
            loop {
                ws(s, p);
                if s.get(*p) == Some(&b']') {
                    *p += 1;
                    return Ok(Json::Arr(v));
                }
                v.push(value(s, p, depth + 1)?);
                ws(s, p);
                match s.get(*p) {
                    Some(b',') => *p += 1,
                    Some(b']') => {}
                    _ => return Err(bad()),
                }
            }
        }
        b'"' => {
            *p += 1;
            let mut out = Vec::new();
            loop {
                let c = *s.get(*p).ok_or_else(bad)?;
                *p += 1;
                match c {
                    b'"' => return Ok(Json::Str(String::from_utf8_lossy(&out).into_owned())),
                    b'\\' => {
                        let e = *s.get(*p).ok_or_else(bad)?;
                        *p += 1;
                        match e {
                            b'n' => out.push(b'\n'),
                            b't' => out.push(b'\t'),
                            b'r' => out.push(b'\r'),
                            b'b' => out.push(8),
                            b'f' => out.push(12),
                            b'u' => {
                                let h = s.get(*p..*p + 4).ok_or_else(bad)?;
                                *p += 4;
                                let n = u32::from_str_radix(core::str::from_utf8(h).map_err(|_| bad())?, 16).map_err(|_| bad())?;
                                let mut b = [0u8; 4];
                                out.extend_from_slice(char::from_u32(n).unwrap_or('?').encode_utf8(&mut b).as_bytes());
                            }
                            e => out.push(e),
                        }
                    }
                    c => out.push(c),
                }
            }
        }
        b't' if s[*p..].starts_with(b"true") => {
            *p += 4;
            Ok(Json::Bool)
        }
        b'f' if s[*p..].starts_with(b"false") => {
            *p += 5;
            Ok(Json::Bool)
        }
        b'n' if s[*p..].starts_with(b"null") => {
            *p += 4;
            Ok(Json::Null)
        }
        b'-' | b'0'..=b'9' => {
            let start = *p;
            *p += 1;
            while *p < s.len() && (s[*p].is_ascii_digit() || matches!(s[*p], b'.' | b'e' | b'E' | b'+' | b'-')) {
                *p += 1;
            }
            let t = core::str::from_utf8(&s[start..*p]).map_err(|_| bad())?;
            // whole numbers only (LUKS2 has no others)
            Ok(Json::Num(t.split(['.', 'e', 'E']).next().unwrap_or("0").parse().map_err(|_| bad())?))
        }
        _ => Err(bad()),
    }
}

pub fn base64(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    };
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter_map(val) {
        acc = acc << 6 | c as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

// ---------------------------------------------------------------- hashes and key derivation

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hash {
    Sha1,
    Sha256,
    Sha512,
}

impl Hash {
    fn named(n: &str) -> Result<Hash, String> {
        match n.to_ascii_lowercase().as_str() {
            "sha1" => Ok(Hash::Sha1),
            "sha256" => Ok(Hash::Sha256),
            "sha512" => Ok(Hash::Sha512),
            n => Err(format!("This volume uses the {n} hash, which GH.OS.T doesn't have.")),
        }
    }
    fn len(self) -> usize {
        match self {
            Hash::Sha1 => 20,
            Hash::Sha256 => 32,
            Hash::Sha512 => 64,
        }
    }
    fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        match self {
            Hash::Sha1 => {
                let mut h = Sha1::new();
                for p in parts {
                    h.update(p);
                }
                h.finalize().to_vec()
            }
            Hash::Sha256 => {
                let mut h = Sha256::new();
                for p in parts {
                    h.update(p);
                }
                h.finalize().to_vec()
            }
            Hash::Sha512 => {
                let mut h = Sha512::new();
                for p in parts {
                    h.update(p);
                }
                h.finalize().to_vec()
            }
        }
    }
    fn pbkdf2(self, pw: &[u8], salt: &[u8], iters: u32, out: &mut [u8]) {
        let iters = iters.max(1);
        match self {
            Hash::Sha1 => pbkdf2::pbkdf2_hmac::<Sha1>(pw, salt, iters, out),
            Hash::Sha256 => pbkdf2::pbkdf2_hmac::<Sha256>(pw, salt, iters, out),
            Hash::Sha512 => pbkdf2::pbkdf2_hmac::<Sha512>(pw, salt, iters, out),
        }
    }
}

/// Memory lent for Argon2 (`bytes` long, 4 KiB aligned), and taking it back.
pub struct Lender {
    pub lend: fn(bytes: usize) -> Option<*mut u8>,
    pub take_back: fn(ptr: *mut u8, bytes: usize),
}

/// LUKS's anti-forensic merge: the stripes XORed together through the hash's diffusion.
fn af_merge(src: &[u8], key_len: usize, stripes: usize, h: Hash) -> Vec<u8> {
    let mut d = vec![0u8; key_len];
    for i in 0..stripes {
        let s = &src[i * key_len..(i + 1) * key_len];
        for (a, b) in d.iter_mut().zip(s) {
            *a ^= b;
        }
        if i + 1 < stripes {
            // diffuse: each digest-sized block rehashed with its number
            let ds = h.len();
            let blocks = key_len.div_ceil(ds);
            for b in 0..blocks {
                let end = ((b + 1) * ds).min(key_len);
                let x = h.digest(&[&(b as u32).to_be_bytes(), &d[b * ds..end]]);
                let n = end - b * ds;
                d[b * ds..end].copy_from_slice(&x[..n]);
            }
        }
    }
    d
}

// ---------------------------------------------------------------- ciphers

#[derive(Clone)]
enum Aes {
    A128(Aes128),
    A192(Aes192),
    A256(Aes256),
}

impl Aes {
    fn new(k: &[u8]) -> Result<Aes, String> {
        match k.len() {
            16 => Ok(Aes::A128(Aes128::new(GenericArray::from_slice(k)))),
            24 => Ok(Aes::A192(Aes192::new(GenericArray::from_slice(k)))),
            32 => Ok(Aes::A256(Aes256::new(GenericArray::from_slice(k)))),
            n => Err(format!("unusual AES key size ({n} bytes)")),
        }
    }
    fn enc(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Aes::A128(c) => c.encrypt_block(b),
            Aes::A192(c) => c.encrypt_block(b),
            Aes::A256(c) => c.encrypt_block(b),
        }
    }
    fn dec(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Aes::A128(c) => c.decrypt_block(b),
            Aes::A192(c) => c.decrypt_block(b),
            Aes::A256(c) => c.decrypt_block(b),
        }
    }
}

/// A sector cipher: "aes-xts-plain64", "aes-cbc-essiv:sha256", "aes-cbc-plain64"...
#[derive(Clone)]
enum Cipher {
    Xts(Aes, Aes),
    CbcEssiv(Aes, Aes),
    CbcPlain(Aes, bool),
}

impl Cipher {
    fn new(spec: &str, key: &[u8]) -> Result<Cipher, String> {
        let spec = spec.to_ascii_lowercase();
        let (alg, mode) = spec.split_once('-').ok_or_else(|| format!("unknown cipher {spec}"))?;
        if alg != "aes" {
            return Err(format!("This volume is encrypted with {alg}; GH.OS.T unlocks AES volumes."));
        }
        match mode {
            "xts-plain64" | "xts-plain" => {
                let h = key.len() / 2;
                Ok(Cipher::Xts(Aes::new(&key[..h])?, Aes::new(&key[h..])?))
            }
            "cbc-essiv:sha256" => Ok(Cipher::CbcEssiv(Aes::new(key)?, Aes::new(&Sha256::digest(key))?)),
            "cbc-plain64" => Ok(Cipher::CbcPlain(Aes::new(key)?, true)),
            "cbc-plain" => Ok(Cipher::CbcPlain(Aes::new(key)?, false)),
            "ecb" => Err("This volume uses AES in ECB mode, which GH.OS.T doesn't unlock.".into()),
            m => Err(format!("This volume uses AES in {m} mode, which GH.OS.T doesn't unlock yet.")),
        }
    }

    /// The 16-byte IV (or XTS tweak) for sector number `n`.
    fn iv(&self, n: u64) -> [u8; 16] {
        let mut iv = [0u8; 16];
        match self {
            Cipher::Xts(_, k2) => {
                iv[..8].copy_from_slice(&n.to_le_bytes());
                k2.enc(&mut iv);
            }
            Cipher::CbcEssiv(_, e) => {
                iv[..8].copy_from_slice(&n.to_le_bytes());
                e.enc(&mut iv);
            }
            Cipher::CbcPlain(_, wide) => {
                if *wide {
                    iv[..8].copy_from_slice(&n.to_le_bytes());
                } else {
                    iv[..4].copy_from_slice(&(n as u32).to_le_bytes());
                }
            }
        }
        iv
    }

    fn crypt(&self, n: u64, s: &mut [u8], encrypt: bool) {
        let iv = self.iv(n);
        match self {
            Cipher::Xts(k1, _) => {
                let mut t = iv;
                for blk in s.chunks_mut(16) {
                    for i in 0..16 {
                        blk[i] ^= t[i];
                    }
                    if encrypt {
                        k1.enc(blk);
                    } else {
                        k1.dec(blk);
                    }
                    for i in 0..16 {
                        blk[i] ^= t[i];
                    }
                    let carry = t[15] >> 7;
                    for i in (1..16).rev() {
                        t[i] = t[i] << 1 | t[i - 1] >> 7;
                    }
                    t[0] = t[0] << 1 ^ if carry != 0 { 0x87 } else { 0 };
                }
            }
            Cipher::CbcEssiv(k, _) | Cipher::CbcPlain(k, _) => {
                let mut prev = iv;
                for blk in s.chunks_mut(16) {
                    if encrypt {
                        for i in 0..16 {
                            blk[i] ^= prev[i];
                        }
                        k.enc(blk);
                        prev.copy_from_slice(blk);
                    } else {
                        let mut c = [0u8; 16];
                        c.copy_from_slice(blk);
                        k.dec(blk);
                        for i in 0..16 {
                            blk[i] ^= prev[i];
                        }
                        prev = c;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- the header

/// What a locked volume says about itself.
#[derive(Clone, Debug)]
pub struct Info {
    pub version: u16,
    pub cipher: String,
    pub label: String,
    #[allow(dead_code)]
    pub uuid: String,
    /// The key derivation of the first key slot ("pbkdf2", "argon2id"...), and its memory cost
    /// in KiB (Argon2).
    pub kdf: String,
    pub memory_kib: u64,
}

pub fn probe<D: ByteIo>(dev: &mut D) -> Option<Info> {
    let mut h = vec![0u8; 4096];
    dev.read_at(0, &mut h).ok()?;
    if &h[..6] != MAGIC {
        return None;
    }
    let version = be16(&h, 6);
    match version {
        1 => Some(Info {
            version,
            cipher: format!("{}-{}", text(&h[8..40]), text(&h[40..72])),
            label: String::new(),
            uuid: text(&h[168..208]),
            kdf: format!("pbkdf2-{}", text(&h[72..104])),
            memory_kib: 0,
        }),
        2 => {
            let j = luks2_json(dev, &h).ok()?;
            let seg = j.get("segments").and_then(|s| s.entries().first()).map(|(_, v)| v.clone());
            let slot = j.get("keyslots").and_then(|s| s.entries().first()).map(|(_, v)| v.clone());
            let kdf = slot.as_ref().and_then(|s| s.get("kdf"));
            Some(Info {
                version,
                cipher: seg.as_ref().and_then(|s| s.get("encryption")).and_then(|e| e.str()).unwrap_or("?").into(),
                label: text(&h[24..72]),
                uuid: text(&h[168..208]),
                kdf: kdf.and_then(|k| k.get("type")).and_then(|t| t.str()).unwrap_or("?").into(),
                memory_kib: kdf.and_then(|k| k.get("memory")).and_then(|m| m.num()).unwrap_or(0),
            })
        }
        _ => None,
    }
}

fn luks2_json<D: ByteIo>(dev: &mut D, h: &[u8]) -> Result<Json, String> {
    let hdr = be64(h, 8);
    if !(4096 + 1024..=4 << 20).contains(&hdr) {
        return Err("damaged LUKS2 header".into());
    }
    let mut area = vec![0u8; (hdr - 4096) as usize];
    dev.read_at(4096, &mut area)?;
    let n = area.iter().position(|&b| b == 0).unwrap_or(area.len());
    parse_json(&area[..n])
}

// ---------------------------------------------------------------- the volume

/// An unlocked LUKS volume: the plain volume inside.
pub struct Luks<D: ByteIo> {
    dev: D,
    cipher: Cipher,
    /// Where the data starts on the device, and how much there is.
    offset: u64,
    size: u64,
    sector: u64,
    /// Sector numbers (IVs) count 512-byte units even with larger sectors, as dm-crypt does
    /// unless told otherwise (`iv_large_sectors`, which LUKS doesn't use).
    iv_shift: u32,
    iv_tweak: u64,
    /// The cipher and volume key, to open it again without the passphrase.
    material: Vec<u8>,
}

impl<D: ByteIo> Luks<D> {
    /// Unlock with a passphrase. `lender` provides Argon2's memory (a gigabyte, sometimes).
    pub fn unlock(mut dev: D, passphrase: &str, lender: Option<&Lender>) -> Result<Self, String> {
        let mut h = vec![0u8; 4096];
        dev.read_at(0, &mut h)?;
        if &h[..6] != MAGIC {
            return Err("not a LUKS volume".into());
        }
        let pw = passphrase.as_bytes();
        match be16(&h, 6) {
            1 => {
                let cipher = format!("{}-{}", text(&h[8..40]), text(&h[40..72]));
                let hash = Hash::named(&text(&h[72..104]))?;
                let key_len = be32(&h, 108) as usize;
                if !(16..=64).contains(&key_len) {
                    return Err("damaged LUKS header".into());
                }
                let mut found = None;
                for s in 0..8 {
                    let k = &h[208 + s * 48..256 + s * 48];
                    if be32(k, 0) != 0x00AC_71F3 {
                        continue;
                    }
                    let (iters, salt, at, stripes) = (be32(k, 4), &k[8..40], be32(k, 40) as u64 * 512, be32(k, 44) as usize);
                    let mut dk = vec![0u8; key_len];
                    hash.pbkdf2(pw, salt, iters, &mut dk);
                    let vk = Self::open_slot(&mut dev, &cipher, &dk, at, key_len, stripes, hash, 512)?;
                    let mut d = [0u8; 20];
                    hash.pbkdf2(&vk, &h[132..164], be32(&h, 164), &mut d);
                    if d[..] == h[112..132] {
                        found = Some(vk);
                        break;
                    }
                }
                let vk = found.ok_or("Wrong passphrase.")?;
                let size = dev.size().saturating_sub(be32(&h, 104) as u64 * 512);
                Self::finish(dev, &cipher, &vk, be32(&h, 104) as u64 * 512, size, 512, 0)
            }
            2 => {
                let j = luks2_json(&mut dev, &h)?;
                let (_, seg) = j.get("segments").and_then(|s| s.entries().first()).cloned().ok_or("LUKS2: no data segment")?;
                if seg.get("type").and_then(|t| t.str()) != Some("crypt") {
                    return Err("LUKS2: unusual data segment".into());
                }
                let cipher = seg.get("encryption").and_then(|e| e.str()).unwrap_or("").to_string();
                let offset = seg.get("offset").and_then(|o| o.num()).ok_or("LUKS2: damaged segment")?;
                let sector = seg.get("sector_size").and_then(|o| o.num()).unwrap_or(512);
                let iv_tweak = seg.get("iv_tweak").and_then(|o| o.num()).unwrap_or(0);
                let size = match seg.get("size").and_then(|s| s.str()) {
                    Some("dynamic") | None => dev.size().saturating_sub(offset),
                    Some(s) => s.parse().map_err(|_| "LUKS2: damaged segment")?,
                };
                let digests: Vec<Json> = j.get("digests").map(|d| d.entries().iter().map(|(_, v)| v.clone()).collect()).unwrap_or_default();
                let mut found = None;
                let mut why = String::from("Wrong passphrase.");
                for (id, slot) in j.get("keyslots").map(|k| k.entries().to_vec()).unwrap_or_default() {
                    match Self::luks2_slot(&mut dev, &slot, pw, lender) {
                        Ok(vk) => {
                            // the slot's digest must accept it
                            let ok = digests.iter().any(|d| {
                                let ours = d.get("keyslots").map(|k| k.items().iter().any(|x| x.str() == Some(id.as_str()))).unwrap_or(false);
                                ours && Self::digest_ok(d, &vk)
                            });
                            if ok {
                                found = Some(vk);
                                break;
                            }
                        }
                        Err(e) => why = e,
                    }
                }
                let vk = found.ok_or(why)?;
                Self::finish(dev, &cipher, &vk, offset, size, sector, iv_tweak)
            }
            v => Err(format!("LUKS version {v} isn't known to GH.OS.T")),
        }
    }

    fn digest_ok(d: &Json, vk: &[u8]) -> bool {
        if d.get("type").and_then(|t| t.str()) != Some("pbkdf2") {
            return false;
        }
        let (Some(hash), Some(iters), Some(salt), Some(want)) = (
            d.get("hash").and_then(|h| h.str()).and_then(|h| Hash::named(h).ok()),
            d.get("iterations").and_then(|i| i.num()),
            d.get("salt").and_then(|s| s.str()).map(base64),
            d.get("digest").and_then(|s| s.str()).map(base64),
        ) else {
            return false;
        };
        let mut got = vec![0u8; want.len()];
        hash.pbkdf2(vk, &salt, iters as u32, &mut got);
        got == want
    }

    fn luks2_slot(dev: &mut D, slot: &Json, pw: &[u8], lender: Option<&Lender>) -> Result<Vec<u8>, String> {
        let bad = || String::from("LUKS2: damaged key slot");
        if slot.get("type").and_then(|t| t.str()) != Some("luks2") {
            return Err("LUKS2: a key slot of a kind GH.OS.T doesn't know".into());
        }
        let key_len = slot.get("key_size").and_then(|k| k.num()).ok_or_else(bad)? as usize;
        let af = slot.get("af").ok_or_else(bad)?;
        let stripes = af.get("stripes").and_then(|s| s.num()).ok_or_else(bad)? as usize;
        let af_hash = Hash::named(af.get("hash").and_then(|h| h.str()).ok_or_else(bad)?)?;
        let area = slot.get("area").ok_or_else(bad)?;
        let at = area.get("offset").and_then(|o| o.num()).ok_or_else(bad)?;
        let enc = area.get("encryption").and_then(|e| e.str()).ok_or_else(bad)?;
        let area_key = area.get("key_size").and_then(|k| k.num()).ok_or_else(bad)? as usize;
        let kdf = slot.get("kdf").ok_or_else(bad)?;
        let salt = base64(kdf.get("salt").and_then(|s| s.str()).ok_or_else(bad)?);
        let mut dk = vec![0u8; area_key];
        match kdf.get("type").and_then(|t| t.str()) {
            Some("pbkdf2") => {
                let hash = Hash::named(kdf.get("hash").and_then(|h| h.str()).ok_or_else(bad)?)?;
                hash.pbkdf2(pw, &salt, kdf.get("iterations").and_then(|i| i.num()).ok_or_else(bad)? as u32, &mut dk);
            }
            Some(t @ ("argon2i" | "argon2id")) => {
                let time = kdf.get("time").and_then(|i| i.num()).ok_or_else(bad)? as u32;
                let mem = kdf.get("memory").and_then(|i| i.num()).ok_or_else(bad)? as u32;
                let lanes = kdf.get("cpus").and_then(|i| i.num()).ok_or_else(bad)? as u32;
                argon2(t == "argon2id", pw, &salt, time, mem, lanes, &mut dk, lender)?;
            }
            Some(t) => return Err(format!("LUKS2: the {t} key derivation isn't known to GH.OS.T")),
            None => return Err(bad()),
        }
        Self::open_slot(dev, enc, &dk, at, key_len, stripes, af_hash, 512)
    }

    /// Decrypt a key slot's stripes and merge them into the volume key.
    #[allow(clippy::too_many_arguments)]
    fn open_slot(dev: &mut D, cipher: &str, key: &[u8], at: u64, key_len: usize, stripes: usize, h: Hash, sector: u64) -> Result<Vec<u8>, String> {
        if stripes == 0 || stripes > 1 << 16 {
            return Err("damaged LUKS key slot".into());
        }
        let c = Cipher::new(cipher, key)?;
        let len = (key_len * stripes).next_multiple_of(sector as usize);
        let mut buf = vec![0u8; len];
        dev.read_at(at, &mut buf)?;
        for (n, s) in buf.chunks_mut(sector as usize).enumerate() {
            c.crypt(n as u64, s, false);
        }
        Ok(af_merge(&buf, key_len, stripes, h))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(dev: D, cipher: &str, vk: &[u8], offset: u64, size: u64, sector: u64, iv_tweak: u64) -> Result<Self, String> {
        let c = Cipher::new(cipher, vk)?;
        let mut material = Vec::new();
        material.extend_from_slice(&(cipher.len() as u16).to_le_bytes());
        material.extend_from_slice(cipher.as_bytes());
        material.extend_from_slice(vk);
        Ok(Luks { dev, cipher: c, offset, size: size / sector * sector, sector, iv_shift: 9, iv_tweak, material })
    }

    /// Open again with what [`Self::key_material`] gave.
    #[allow(dead_code)]
    pub fn reopen(mut dev: D, material: &[u8]) -> Result<Self, String> {
        let mut h = vec![0u8; 4096];
        dev.read_at(0, &mut h)?;
        let n = u16::from_le_bytes([material[0], material[1]]) as usize;
        let cipher = core::str::from_utf8(&material[2..2 + n]).map_err(|_| "bad key")?.to_string();
        let vk = &material[2 + n..];
        match be16(&h, 6) {
            1 => {
                let size = dev.size().saturating_sub(be32(&h, 104) as u64 * 512);
                Self::finish(dev, &cipher, vk, be32(&h, 104) as u64 * 512, size, 512, 0)
            }
            _ => {
                let j = luks2_json(&mut dev, &h)?;
                let (_, seg) = j.get("segments").and_then(|s| s.entries().first()).cloned().ok_or("LUKS2: no data segment")?;
                let offset = seg.get("offset").and_then(|o| o.num()).ok_or("LUKS2: damaged segment")?;
                let sector = seg.get("sector_size").and_then(|o| o.num()).unwrap_or(512);
                let size = match seg.get("size").and_then(|s| s.str()) {
                    Some("dynamic") | None => dev.size().saturating_sub(offset),
                    Some(s) => s.parse().map_err(|_| "LUKS2: damaged segment")?,
                };
                Self::finish(dev, &cipher, vk, offset, size, sector, seg.get("iv_tweak").and_then(|o| o.num()).unwrap_or(0))
            }
        }
    }

    #[allow(dead_code)]
    pub fn key_material(&self) -> &[u8] {
        &self.material
    }

    pub fn sector_size(&self) -> u64 {
        self.sector
    }

    fn sectors(&mut self, first: u64, buf: &mut [u8], write: bool) -> Result<(), String> {
        let ss = self.sector as usize;
        let mut done = 0;
        while done < buf.len() {
            let n = (buf.len() - done).min(1 << 20);
            let at = first + done as u64;
            let chunk = &mut buf[done..done + n];
            if write {
                let mut tmp = chunk.to_vec();
                for (k, s) in tmp.chunks_mut(ss).enumerate() {
                    let num = ((at + (k * ss) as u64) >> self.iv_shift) + self.iv_tweak;
                    self.cipher.crypt(num, s, true);
                }
                self.dev.write_at(self.offset + at, &tmp)?;
            } else {
                self.dev.read_at(self.offset + at, chunk)?;
                for (k, s) in chunk.chunks_mut(ss).enumerate() {
                    let num = ((at + (k * ss) as u64) >> self.iv_shift) + self.iv_tweak;
                    self.cipher.crypt(num, s, false);
                }
            }
            done += n;
        }
        Ok(())
    }
}

impl<D: ByteIo> ByteIo for Luks<D> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off + buf.len() as u64 > self.size {
            return Err("read past the end of the volume".into());
        }
        let ss = self.sector;
        let first = off / ss * ss;
        let end = (off + buf.len() as u64).div_ceil(ss) * ss;
        if first == off && end == off + buf.len() as u64 {
            return self.sectors(first, buf, false);
        }
        let mut tmp = vec![0u8; (end - first) as usize];
        self.sectors(first, &mut tmp, false)?;
        let s = (off - first) as usize;
        buf.copy_from_slice(&tmp[s..s + buf.len()]);
        Ok(())
    }

    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if off + data.len() as u64 > self.size {
            return Err("write past the end of the volume".into());
        }
        let ss = self.sector;
        let first = off / ss * ss;
        let end = (off + data.len() as u64).div_ceil(ss) * ss;
        let mut tmp = if first == off && end == off + data.len() as u64 {
            data.to_vec()
        } else {
            let mut t = vec![0u8; (end - first) as usize];
            self.sectors(first, &mut t, false)?;
            let s = (off - first) as usize;
            t[s..s + data.len()].copy_from_slice(data);
            t
        };
        self.sectors(first, &mut tmp, true)
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn flush(&mut self) -> Result<(), String> {
        self.dev.flush()
    }
}

/// Argon2 (version 1.3) into `out`, with memory from `lender` when given (else the heap).
#[allow(clippy::too_many_arguments)]
fn argon2(id: bool, pw: &[u8], salt: &[u8], time: u32, mem_kib: u32, lanes: u32, out: &mut [u8], lender: Option<&Lender>) -> Result<(), String> {
    use argon2::{Algorithm, Argon2, Block, Params, Version};
    let params = Params::new(mem_kib, time, lanes, Some(out.len())).map_err(|e| format!("LUKS2: unusual Argon2 settings ({e})"))?;
    let a = Argon2::new(if id { Algorithm::Argon2id } else { Algorithm::Argon2i }, Version::V0x13, params);
    let blocks = a.params().block_count();
    let bytes = blocks * core::mem::size_of::<Block>();
    let short = || format!("Unlocking this volume needs {} MiB of memory for its key, which GH.OS.T couldn't get.", bytes >> 20);
    match lender {
        Some(l) => {
            let p = (l.lend)(bytes).ok_or_else(short)?;
            // SAFETY: the lender gave `bytes` bytes, 4 KiB aligned, that nothing else uses until
            // they're taken back below; zeroed blocks are valid `Block`s.
            let mem = unsafe {
                core::ptr::write_bytes(p, 0, bytes);
                core::slice::from_raw_parts_mut(p as *mut Block, blocks)
            };
            let r = a.hash_password_into_with_memory(pw, salt, out, &mut *mem);
            (l.take_back)(p, bytes);
            r.map_err(|e| format!("Argon2: {e}"))
        }
        None => {
            let mut mem = Vec::new();
            mem.try_reserve_exact(blocks).map_err(|_| short())?;
            mem.resize(blocks, Block::default());
            a.hash_password_into_with_memory(pw, salt, out, &mut mem[..]).map_err(|e| format!("Argon2: {e}"))
        }
    }
}
