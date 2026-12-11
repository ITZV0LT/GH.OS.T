//! BitLocker: Windows' encrypted drives (internal disks and BitLocker To Go sticks, Windows 7
//! and later). A drive is unlocked with its password or its 48-digit recovery key, or with no
//! secret at all when BitLocker is suspended; after that it reads and writes like the plain
//! volume inside (NTFS, exFAT or FAT), through [`BitLocker`], which is itself a [`ByteIo`].
//!
//! On disk: three copies of the FVE metadata hold the key protectors. Each protector wraps the
//! volume master key (VMK) with AES-CCM under a key stretched from the secret (SHA-256, 2^20
//! rounds, with a salt); the VMK wraps the full-volume encryption key (FVEK). Sectors are AES-XTS
//! (Windows 10 and later) or AES-CBC, with Microsoft's "Elephant" diffuser on older volumes. The
//! first sectors of the plain volume are kept elsewhere (the volume header area), and the
//! metadata areas read as zeros.

use super::fat::ByteIo;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};

/// BitLocker To Go's volume identifier (in the discovery volume's boot sector).
const TOGO_GUID: [u8; 16] = [0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0, 0x01];
/// Bytes of each metadata copy that read as zeros.
const META_LEN: u64 = 64 * 1024;

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

/// How a protector keeps the volume master key.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protector {
    /// BitLocker is suspended: the key is stored in the clear.
    ClearKey,
    Tpm,
    StartupKey,
    TpmPin,
    TpmStartupKey,
    TpmPinStartupKey,
    RecoveryPassword,
    Password,
    Other(u16),
}

impl Protector {
    fn from(t: u16) -> Self {
        match t {
            0x0000 => Protector::ClearKey,
            0x0100 => Protector::Tpm,
            0x0200 => Protector::StartupKey,
            0x0500 => Protector::TpmPin,
            0x0300 => Protector::TpmStartupKey,
            0x0700 => Protector::TpmPinStartupKey,
            0x0800 => Protector::RecoveryPassword,
            0x2000 => Protector::Password,
            t => Protector::Other(t),
        }
    }
}

/// What a locked drive says about itself.
#[derive(Clone, Debug)]
pub struct Info {
    pub method: u16,
    pub protectors: Vec<Protector>,
    pub description: String,
}

impl Info {
    pub fn method_name(&self) -> &'static str {
        method_name(self.method)
    }
    /// The PC and drive letter Windows wrote in the description ("DESKTOP-4F2 C:" from
    /// "DESKTOP-4F2 C: 12/3/2025"), to tell drives apart.
    pub fn name(&self) -> Option<String> {
        let mut out = String::new();
        for w in self.description.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(w);
            if w.len() == 2 && w.ends_with(':') {
                return Some(out);
            }
        }
        None
    }

    /// Unlocked without asking (BitLocker suspended).
    pub fn suspended(&self) -> bool {
        self.protectors.contains(&Protector::ClearKey)
    }
}

pub fn method_name(m: u16) -> &'static str {
    match m {
        0x8000 => "AES-CBC 128-bit with diffuser",
        0x8001 => "AES-CBC 256-bit with diffuser",
        0x8002 => "AES-CBC 128-bit",
        0x8003 => "AES-CBC 256-bit",
        0x8004 => "XTS-AES 128-bit",
        0x8005 => "XTS-AES 256-bit",
        _ => "an unknown method",
    }
}

/// One FVE metadata entry: type, value type and the bytes after its 8-byte header.
#[derive(Clone)]
struct Entry {
    ty: u16,
    vt: u16,
    data: Vec<u8>,
}

fn entries(buf: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 8 <= buf.len() {
        let size = le16(buf, off) as usize;
        if size < 8 || off + size > buf.len() {
            break;
        }
        out.push(Entry { ty: le16(buf, off + 2), vt: le16(buf, off + 4), data: buf[off + 8..off + size].to_vec() });
        off += size;
    }
    out
}

struct Meta {
    blocks: [u64; 3],
    encrypted_size: u64,
    header_offset: u64,
    header_size: u64,
    method: u16,
    entries: Vec<Entry>,
}

/// The FVE metadata offsets in the boot sector, or None if this isn't BitLocker.
fn meta_offsets(b: &[u8]) -> Option<[u64; 3]> {
    let at = if &b[3..11] == b"-FVE-FS-" {
        0xB0
    } else if b[0x1A8..0x1B8] == TOGO_GUID {
        0x1B8
    } else {
        return None;
    };
    Some([le64(b, at), le64(b, at + 8), le64(b, at + 16)])
}

fn read_meta<D: ByteIo>(dev: &mut D) -> Result<Meta, String> {
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b)?;
    let offs = meta_offsets(&b).ok_or("not a BitLocker volume")?;
    let mut last = String::from("the BitLocker metadata is damaged");
    // any of the three copies will do
    for &o in &offs {
        if o == 0 || o + 112 > dev.size() {
            continue;
        }
        let mut h = vec![0u8; 112];
        dev.read_at(o, &mut h)?;
        if &h[..8] != b"-FVE-FS-" {
            continue;
        }
        if le16(&h, 10) != 2 {
            last = "This drive was encrypted by Windows Vista, which GH.OS.T can't unlock.".into();
            continue;
        }
        let size = le32(&h, 64) as usize;
        if !(48..=1 << 20).contains(&size) {
            continue;
        }
        let mut m = vec![0u8; size];
        dev.read_at(o + 64, &mut m)?;
        return Ok(Meta {
            blocks: [le64(&h, 32), le64(&h, 40), le64(&h, 48)],
            encrypted_size: le64(&h, 16),
            header_offset: le64(&h, 56),
            header_size: le32(&h, 28) as u64 * le16(&b, 11).max(512) as u64,
            method: le16(&m, 36),
            entries: entries(&m[48..]),
        });
    }
    Err(last)
}

/// Is this volume BitLocker-encrypted? What protects it?
pub fn probe<D: ByteIo>(dev: &mut D) -> Option<Info> {
    let mut b = [0u8; 512];
    dev.read_at(0, &mut b).ok()?;
    meta_offsets(&b)?;
    let m = read_meta(dev).ok();
    let (method, protectors, description) = match m {
        Some(m) => {
            let p = m.entries.iter().filter(|e| e.ty == 0x0002 && e.vt == 0x0008 && e.data.len() >= 28).map(|e| Protector::from(le16(&e.data, 26))).collect();
            let d = m.entries.iter().find(|e| e.ty == 0x0007 && e.vt == 0x0002).map(|e| utf16(&e.data)).unwrap_or_default();
            (m.method, p, d)
        }
        None => (0, Vec::new(), String::new()),
    };
    Some(Info { method, protectors, description })
}

fn utf16(d: &[u8]) -> String {
    let units: Vec<u16> = d.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
    char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect()
}

// ---------------------------------------------------------------- keys

#[derive(Clone)]
enum Cipher {
    A128(Aes128),
    A256(Aes256),
}

impl Cipher {
    fn new(key: &[u8]) -> Option<Cipher> {
        match key.len() {
            16 => Some(Cipher::A128(Aes128::new(GenericArray::from_slice(key)))),
            32 => Some(Cipher::A256(Aes256::new(GenericArray::from_slice(key)))),
            _ => None,
        }
    }
    fn enc(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Cipher::A128(c) => c.encrypt_block(b),
            Cipher::A256(c) => c.encrypt_block(b),
        }
    }
    fn dec(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Cipher::A128(c) => c.decrypt_block(b),
            Cipher::A256(c) => c.decrypt_block(b),
        }
    }
}

/// A 48-digit recovery password ("123456-234567-..."): 16 key bytes, or None if it isn't one.
fn recovery_key(s: &str) -> Option<[u8; 16]> {
    let digits: Vec<u8> = s.bytes().filter(|b| !matches!(b, b'-' | b' ')).collect();
    if digits.len() != 48 || !digits.iter().all(|d| d.is_ascii_digit()) {
        return None;
    }
    let mut k = [0u8; 16];
    for (g, chunk) in digits.chunks(6).enumerate() {
        let v: u32 = chunk.iter().fold(0, |a, d| a * 10 + (d - b'0') as u32);
        if v % 11 != 0 || v / 11 > 0xFFFF {
            return None;
        }
        k[g * 2..g * 2 + 2].copy_from_slice(&((v / 11) as u16).to_le_bytes());
    }
    Some(k)
}

/// The key a protector's secret stretches to: 2^20 rounds of SHA-256 over (last, start, salt,
/// round).
fn stretch(start: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut st = [0u8; 88];
    st[32..64].copy_from_slice(start);
    st[64..80].copy_from_slice(&salt[..16]);
    for i in 0..0x10_0000u64 {
        st[80..88].copy_from_slice(&i.to_le_bytes());
        let h = Sha256::digest(st);
        st[..32].copy_from_slice(&h);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&st[..32]);
    out
}

/// AES-CCM as BitLocker stores it: 12-byte nonce, then the 16-byte MAC and the data, both
/// encrypted. Returns the data if the MAC matches (a wrong key fails here).
fn ccm_open(key: &[u8], nonce: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if nonce.len() != 12 || sealed.len() < 16 {
        return None;
    }
    let c = Cipher::new(key)?;
    let ctr = |i: u32| {
        let mut a = [0u8; 16];
        a[0] = 2; // 15 - nonce length - 1
        a[1..13].copy_from_slice(nonce);
        a[13..16].copy_from_slice(&i.to_be_bytes()[1..]);
        c.enc(&mut a);
        a
    };
    let mut mac = [0u8; 16];
    let s0 = ctr(0);
    for i in 0..16 {
        mac[i] = sealed[i] ^ s0[i];
    }
    let mut data = sealed[16..].to_vec();
    for (k, chunk) in data.chunks_mut(16).enumerate() {
        let s = ctr(k as u32 + 1);
        for (b, x) in chunk.iter_mut().zip(s.iter()) {
            *b ^= x;
        }
    }
    // the CBC-MAC over the plain data
    let mut x = [0u8; 16];
    x[0] = (((16 - 2) / 2) << 3) as u8 | 2;
    x[1..13].copy_from_slice(nonce);
    x[13..16].copy_from_slice(&(data.len() as u32).to_be_bytes()[1..]);
    c.enc(&mut x);
    for chunk in data.chunks(16) {
        for (i, b) in chunk.iter().enumerate() {
            x[i] ^= b;
        }
        c.enc(&mut x);
    }
    (x == mac).then_some(data)
}

/// The key inside a decrypted key entry (entry header, then the method, then the key).
fn key_of(entry: &[u8]) -> Option<Vec<u8>> {
    let size = le16(entry, 0) as usize;
    (entry.len() >= 12 && size >= 12 && size <= entry.len() && le16(entry, 4) == 0x0001).then(|| entry[12..size].to_vec())
}

/// An AES-CCM-sealed key entry, opened with `key`.
fn open_sealed(e: &Entry, key: &[u8]) -> Option<Vec<u8>> {
    if e.vt != 0x0005 || e.data.len() < 28 {
        return None;
    }
    key_of(&ccm_open(key, &e.data[..12], &e.data[12..])?)
}

/// Find the volume master key with `secret` (a password, a recovery password, or "" for a
/// suspended drive).
fn vmk(m: &Meta, secret: &str) -> Result<Vec<u8>, String> {
    let recovery = recovery_key(secret);
    let vmks: Vec<(u16, Vec<Entry>)> = m.entries.iter().filter(|e| e.ty == 0x0002 && e.vt == 0x0008 && e.data.len() >= 28).map(|e| (le16(&e.data, 26), entries(&e.data[28..]))).collect();
    // suspended: the key that opens the VMK is right there
    for (t, props) in &vmks {
        if *t == 0x0000 {
            let clear = props.iter().find(|p| p.vt == 0x0001).and_then(|p| (p.data.len() >= 4).then(|| p.data[4..].to_vec()));
            if let Some(k) = clear {
                if let Some(v) = props.iter().find_map(|p| open_sealed(p, &k)) {
                    return Ok(v);
                }
            }
        }
    }
    if secret.is_empty() {
        return Err("This drive needs its password or recovery key.".into());
    }
    let want = if recovery.is_some() { 0x0800 } else { 0x2000 };
    let start: [u8; 32] = match recovery {
        Some(k) => Sha256::digest(k).into(),
        None => {
            let u: Vec<u8> = secret.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
            Sha256::digest(Sha256::digest(&u)).into()
        }
    };
    let mut found = false;
    for (t, props) in &vmks {
        if *t != want {
            continue;
        }
        found = true;
        let Some(salt) = props.iter().find(|p| p.vt == 0x0003 && p.data.len() >= 20).map(|p| p.data[4..20].to_vec()) else { continue };
        let key = stretch(&start, &salt);
        if let Some(v) = props.iter().find_map(|p| open_sealed(p, &key)) {
            return Ok(v);
        }
    }
    Err(match (found, recovery.is_some()) {
        (false, true) => "This drive has no recovery key protector.".into(),
        (false, false) if vmks.iter().any(|(t, _)| *t == 0x0800) => "This drive has no password; use its 48-digit recovery key.".into(),
        (false, false) => "This drive is unlocked by its computer's TPM; use its 48-digit recovery key.".into(),
        (true, true) => "That recovery key doesn't unlock this drive.".into(),
        (true, false) => "Wrong password.".into(),
    })
}

// ---------------------------------------------------------------- the volume

/// An unlocked BitLocker volume: the plain volume inside, read and written through.
pub struct BitLocker<D: ByteIo> {
    dev: D,
    ss: u64,
    method: u16,
    /// The FVEK (CBC) or XTS's data key.
    key: Cipher,
    /// The diffuser's sector key, or XTS's tweak key.
    tweak: Option<Cipher>,
    encrypted_size: u64,
    header_offset: u64,
    header_size: u64,
    blocks: [u64; 3],
    /// The method and key material, to open the volume again without the secret (fstest does).
    #[allow(dead_code)]
    material: Vec<u8>,
}

impl<D: ByteIo> BitLocker<D> {
    /// Unlock with a password or recovery password ("" for a suspended drive). Slow on purpose
    /// (about a million SHA-256 rounds): keep [`Self::key_material`] to open it again.
    pub fn unlock(mut dev: D, secret: &str) -> Result<Self, String> {
        let m = read_meta(&mut dev)?;
        let vmk = vmk(&m, secret.trim())?;
        let fvek = m.entries.iter().filter(|e| e.ty == 0x0003).find_map(|e| open_sealed(e, &vmk)).ok_or("The drive's encryption key is damaged.")?;
        let mut material = m.method.to_le_bytes().to_vec();
        material.extend_from_slice(&fvek);
        Self::with_material(dev, m, &material)
    }

    /// Open again with the key material an earlier unlock gave.
    #[allow(dead_code)]
    pub fn reopen(mut dev: D, material: &[u8]) -> Result<Self, String> {
        let m = read_meta(&mut dev)?;
        Self::with_material(dev, m, material)
    }

    fn with_material(mut dev: D, m: Meta, material: &[u8]) -> Result<Self, String> {
        if material.len() < 2 + 16 || le16(material, 0) != m.method {
            return Err("the saved key doesn't fit this drive".into());
        }
        let k = &material[2..];
        let (key, tweak) = match m.method {
            0x8000 if k.len() >= 48 => (Cipher::new(&k[..16]), Cipher::new(&k[32..48])),
            0x8001 if k.len() >= 64 => (Cipher::new(&k[..32]), Cipher::new(&k[32..64])),
            0x8002 => (Cipher::new(&k[..16]), None),
            0x8003 if k.len() >= 32 => (Cipher::new(&k[..32]), None),
            0x8004 if k.len() >= 32 => (Cipher::new(&k[..16]), Cipher::new(&k[16..32])),
            0x8005 if k.len() >= 64 => (Cipher::new(&k[..32]), Cipher::new(&k[32..64])),
            m => return Err(format!("This drive uses an encryption method GH.OS.T doesn't know (0x{m:04x}).")),
        };
        let key = key.ok_or("bad key")?;
        let mut b = [0u8; 512];
        dev.read_at(0, &mut b)?;
        let ss = (le16(&b, 11) as u64).clamp(512, 4096);
        Ok(BitLocker {
            dev,
            ss,
            method: m.method,
            key,
            tweak,
            encrypted_size: m.encrypted_size,
            header_offset: m.header_offset,
            header_size: m.header_size,
            blocks: m.blocks,
            material: material.to_vec(),
        })
    }

    #[allow(dead_code)]
    pub fn key_material(&self) -> &[u8] {
        &self.material
    }

    pub fn method(&self) -> u16 {
        self.method
    }

    pub fn sector_size(&self) -> u64 {
        self.ss
    }

    /// Where the sector at logical offset `off` is on the disk, and whether it's encrypted
    /// (None: a metadata area, which reads as zeros).
    fn place(&self, off: u64) -> Option<(u64, bool)> {
        if self.blocks.iter().any(|&b| b != 0 && off >= b && off < b + META_LEN) {
            return None;
        }
        if off < self.header_size {
            return Some((self.header_offset + off, true));
        }
        if self.header_size > 0 && off >= self.header_offset && off < self.header_offset + self.header_size {
            return None;
        }
        Some((off, off < self.encrypted_size))
    }

    /// The diffuser's 32-byte sector key for the sector at byte offset `off`.
    fn sector_key(&self, off: u64) -> [u8; 32] {
        let t = self.tweak.as_ref().unwrap();
        let mut k = [0u8; 32];
        k[..8].copy_from_slice(&off.to_le_bytes());
        k[16..24].copy_from_slice(&off.to_le_bytes());
        k[31] = 0x80;
        t.enc(&mut k[..16]);
        t.enc(&mut k[16..]);
        k
    }

    fn iv(&self, off: u64) -> [u8; 16] {
        let mut iv = [0u8; 16];
        iv[..8].copy_from_slice(&off.to_le_bytes());
        self.key.enc(&mut iv);
        iv
    }

    /// Decrypt one sector in place; `off` is where it is on the disk.
    fn decrypt(&self, off: u64, s: &mut [u8]) {
        match self.method {
            0x8004 | 0x8005 => xts(&self.key, self.tweak.as_ref().unwrap(), off / self.ss, s, false),
            _ => {
                let mut prev = self.iv(off);
                for blk in s.chunks_mut(16) {
                    let mut c = [0u8; 16];
                    c.copy_from_slice(blk);
                    self.key.dec(blk);
                    for i in 0..16 {
                        blk[i] ^= prev[i];
                    }
                    prev = c;
                }
                if matches!(self.method, 0x8000 | 0x8001) {
                    diffuser_b(s, false);
                    diffuser_a(s, false);
                    let k = self.sector_key(off);
                    for (i, b) in s.iter_mut().enumerate() {
                        *b ^= k[i % 32];
                    }
                }
            }
        }
    }

    fn encrypt(&self, off: u64, s: &mut [u8]) {
        match self.method {
            0x8004 | 0x8005 => xts(&self.key, self.tweak.as_ref().unwrap(), off / self.ss, s, true),
            _ => {
                if matches!(self.method, 0x8000 | 0x8001) {
                    let k = self.sector_key(off);
                    for (i, b) in s.iter_mut().enumerate() {
                        *b ^= k[i % 32];
                    }
                    diffuser_a(s, true);
                    diffuser_b(s, true);
                }
                let mut prev = self.iv(off);
                for blk in s.chunks_mut(16) {
                    for i in 0..16 {
                        blk[i] ^= prev[i];
                    }
                    self.key.enc(blk);
                    prev.copy_from_slice(blk);
                }
            }
        }
    }

    /// Read or write whole sectors from `first` (logical byte offset, sector-aligned).
    fn sectors(&mut self, first: u64, buf: &mut [u8], write: bool) -> Result<(), String> {
        let ss = self.ss as usize;
        let mut i = 0;
        while i < buf.len() {
            // a run of sectors that sit together on the disk and are all treated alike
            let off = first + i as u64;
            let p = self.place(off);
            let mut n = ss;
            while i + n < buf.len() && n < 1 << 20 {
                let next = self.place(off + n as u64);
                let together = match (p, next) {
                    (Some((a, ea)), Some((b, eb))) => b == a + n as u64 && ea == eb,
                    (None, None) => true,
                    _ => false,
                };
                if !together {
                    break;
                }
                n += ss;
            }
            let run = &mut buf[i..i + n];
            match p {
                None if write => {}
                None => run.fill(0),
                Some((at, enc)) if write => {
                    if enc {
                        let mut tmp = run.to_vec();
                        for (k, s) in tmp.chunks_mut(ss).enumerate() {
                            self.encrypt(at + (k * ss) as u64, s);
                        }
                        self.dev.write_at(at, &tmp)?;
                    } else {
                        self.dev.write_at(at, run)?;
                    }
                }
                Some((at, enc)) => {
                    self.dev.read_at(at, run)?;
                    if enc {
                        for (k, s) in run.chunks_mut(ss).enumerate() {
                            self.decrypt(at + (k * ss) as u64, s);
                        }
                    }
                }
            }
            i += n;
        }
        Ok(())
    }
}

impl<D: ByteIo> ByteIo for BitLocker<D> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off + buf.len() as u64 > self.size() {
            return Err("read past the end of the volume".into());
        }
        let ss = self.ss;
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
        if off + data.len() as u64 > self.size() {
            return Err("write past the end of the volume".into());
        }
        let ss = self.ss;
        let first = off / ss * ss;
        let end = (off + data.len() as u64).div_ceil(ss) * ss;
        let mut tmp = if first == off && end == off + data.len() as u64 {
            data.to_vec()
        } else {
            // partial sectors: read, change, write back
            let mut t = vec![0u8; (end - first) as usize];
            self.sectors(first, &mut t, false)?;
            let s = (off - first) as usize;
            t[s..s + data.len()].copy_from_slice(data);
            t
        };
        self.sectors(first, &mut tmp, true)
    }

    fn size(&self) -> u64 {
        self.dev.size()
    }

    fn flush(&mut self) -> Result<(), String> {
        self.dev.flush()
    }
}

/// XTS-AES on one sector (`sector` is its number, the tweak).
fn xts(k1: &Cipher, k2: &Cipher, sector: u64, s: &mut [u8], encrypt: bool) {
    let mut t = [0u8; 16];
    t[..8].copy_from_slice(&sector.to_le_bytes());
    k2.enc(&mut t);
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
        // t *= x in GF(2^128)
        let carry = t[15] >> 7;
        for i in (1..16).rev() {
            t[i] = t[i] << 1 | t[i - 1] >> 7;
        }
        t[0] = t[0] << 1 ^ if carry != 0 { 0x87 } else { 0 };
    }
}

fn words(s: &[u8]) -> Vec<u32> {
    s.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn put_words(s: &mut [u8], d: &[u32]) {
    for (c, w) in s.chunks_mut(4).zip(d) {
        c.copy_from_slice(&w.to_le_bytes());
    }
}

/// Elephant diffuser A (5 cycles; rotations 9, 0, 13, 0).
fn diffuser_a(s: &mut [u8], encrypt: bool) {
    const R: [u32; 4] = [9, 0, 13, 0];
    let mut d = words(s);
    let n = d.len();
    for _ in 0..5 {
        if encrypt {
            for i in (0..n).rev() {
                d[i] = d[i].wrapping_sub(d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(R[i % 4]));
            }
        } else {
            for i in 0..n {
                d[i] = d[i].wrapping_add(d[(i + n - 2) % n] ^ d[(i + n - 5) % n].rotate_left(R[i % 4]));
            }
        }
    }
    put_words(s, &d);
}

/// Elephant diffuser B (3 cycles; rotations 0, 10, 0, 25).
fn diffuser_b(s: &mut [u8], encrypt: bool) {
    const R: [u32; 4] = [0, 10, 0, 25];
    let mut d = words(s);
    let n = d.len();
    for _ in 0..3 {
        if encrypt {
            for i in (0..n).rev() {
                d[i] = d[i].wrapping_sub(d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(R[i % 4]));
            }
        } else {
            for i in 0..n {
                d[i] = d[i].wrapping_add(d[(i + 2) % n] ^ d[(i + 5) % n].rotate_left(R[i % 4]));
            }
        }
    }
    put_words(s, &d);
}
