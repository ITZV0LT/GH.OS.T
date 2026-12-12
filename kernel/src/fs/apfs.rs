//! APFS (Macs since 2017): read-only. Self-contained like `fat.rs` so host tools can test it.
//!
//! The newest valid checkpoint (Fletcher-64 checked), the container's and each volume's object
//! maps, and each volume's file-system B-tree: folders, files and their extents, symlinks, hard
//! links, files macOS compressed (decmpfs: zlib, LZVN, LZFSE). A container with several volumes
//! (Data, Preboot, Recovery...) shows one folder per volume. FileVault-encrypted volumes open
//! with a user's password or the recovery key.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub id: u64,
}

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const OBJ_PHYSICAL: u32 = 0x4000_0000;
const OBJ_STORAGE_MASK: u32 = 0xC000_0000;

const T_INODE: u64 = 3;
const T_XATTR: u64 = 4;
const T_FILE_EXTENT: u64 = 8;
const T_DIR_REC: u64 = 9;

const ROOT_DIR: u64 = 2;

const BTNODE_ROOT: u16 = 1;
const BTNODE_LEAF: u16 = 2;
const BTNODE_FIXED: u16 = 4;

fn fletcher64(b: &[u8]) -> u64 {
    let (mut s1, mut s2) = (0u64, 0u64);
    for c in b[8..].chunks_exact(4) {
        s1 = (s1 + u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as u64) % 0xFFFF_FFFF;
        s2 = (s2 + s1) % 0xFFFF_FFFF;
    }
    let c1 = 0xFFFF_FFFF - (s1 + s2) % 0xFFFF_FFFF;
    let c2 = 0xFFFF_FFFF - (s1 + c1) % 0xFFFF_FFFF;
    c2 << 32 | c1
}

fn valid(b: &[u8]) -> bool {
    le64(b, 0) == fletcher64(b)
}

#[derive(Clone, Debug)]
struct Vol {
    /// Its place in the container's list (and in `keys`).
    idx: usize,
    uuid: [u8; 16],
    name: String,
    omap_root: u64,
    root_tree: u64,
    physical_tree: bool,
    case_insensitive: bool,
    hashed: bool,
    encrypted: bool,
    sealed: bool,
}

pub struct Apfs<D: ByteIo> {
    dev: D,
    bs: u64,
    xid: u64,
    vols: Vec<Vol>,
    pub label: String,
    /// The container's UUID and where its keybag is (encrypted volumes' keys).
    uuid: [u8; 16],
    keylocker: (u64, u64),
    /// Unlocked volumes' keys (XTS data and tweak keys, and their bytes), by volume.
    keys: Vec<Option<(Aes128, Aes128, [u8; 32])>>,
}

/// A locked volume's message.
const LOCKED: &str = "This Mac volume is encrypted: unlock it with its password (Disk Manager) to open it.";

/// AES-XTS on one 512-byte unit (`tweak` is its number), in place.
fn xts_decrypt(k1: &Aes128, k2: &Aes128, tweak: u64, s: &mut [u8]) {
    let mut t = [0u8; 16];
    t[..8].copy_from_slice(&tweak.to_le_bytes());
    k2.encrypt_block(GenericArray::from_mut_slice(&mut t));
    for blk in s.chunks_mut(16) {
        for i in 0..16 {
            blk[i] ^= t[i];
        }
        k1.decrypt_block(GenericArray::from_mut_slice(blk));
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

/// RFC 3394 AES key unwrap; None if the key is wrong (the check value doesn't come out).
fn key_unwrap(kek: &[u8], wrapped: &[u8]) -> Option<Vec<u8>> {
    if wrapped.len() < 24 || wrapped.len() % 8 != 0 {
        return None;
    }
    let n = wrapped.len() / 8 - 1;
    let mut a = [0u8; 8];
    a.copy_from_slice(&wrapped[..8]);
    let mut r: Vec<[u8; 8]> = wrapped[8..].chunks(8).map(|c| c.try_into().unwrap()).collect();
    let dec = |b: &mut [u8; 16]| -> Option<()> {
        match kek.len() {
            16 => Aes128::new(GenericArray::from_slice(kek)).decrypt_block(GenericArray::from_mut_slice(b)),
            32 => Aes256::new(GenericArray::from_slice(kek)).decrypt_block(GenericArray::from_mut_slice(b)),
            _ => return None,
        }
        Some(())
    };
    for j in (0..6).rev() {
        for i in (0..n).rev() {
            let t = (n * j + i + 1) as u64;
            let mut b = [0u8; 16];
            for k in 0..8 {
                b[k] = a[k] ^ t.to_be_bytes()[k];
            }
            b[8..].copy_from_slice(&r[i]);
            dec(&mut b)?;
            a.copy_from_slice(&b[..8]);
            r[i].copy_from_slice(&b[8..]);
        }
    }
    (a == [0xA6; 8]).then(|| r.concat())
}

/// The DER fields at a path of context tags (e.g. [0x30, 0xA3, 0x83]).
fn der_field<'a>(mut d: &'a [u8], path: &[u8]) -> Option<&'a [u8]> {
    for (depth, &want) in path.iter().enumerate() {
        let mut found = None;
        let mut p = 0;
        while p + 2 <= d.len() {
            let tag = d[p];
            let mut len = d[p + 1] as usize;
            p += 2;
            if len & 0x80 != 0 {
                let n = len & 0x7F;
                if n == 0 || n > 4 || p + n > d.len() {
                    return None;
                }
                len = d[p..p + n].iter().fold(0usize, |v, &b| v << 8 | b as usize);
                p += n;
            }
            if p + len > d.len() {
                return None;
            }
            if tag == want {
                found = Some(&d[p..p + len]);
                break;
            }
            p += len;
        }
        d = found?;
        let _ = depth;
    }
    Some(d)
}

/// A keybag's entries: (UUID, tag, data).
fn keybag_entries(b: &[u8]) -> Vec<([u8; 16], u16, Vec<u8>)> {
    let mut out = Vec::new();
    if b.len() < 0x30 {
        return out;
    }
    let n = le16(b, 0x22) as usize;
    let mut p = 0x30;
    for _ in 0..n {
        if p + 24 > b.len() {
            break;
        }
        let uuid: [u8; 16] = b[p..p + 16].try_into().unwrap();
        let (tag, len) = (le16(b, p + 16), le16(b, p + 18) as usize);
        if p + 24 + len > b.len() {
            break;
        }
        out.push((uuid, tag, b[p + 24..p + 24 + len].to_vec()));
        p += (24 + len).next_multiple_of(16);
    }
    out
}

/// A B-tree node's records: (key, value) slices.
struct Node {
    level: u16,
    entries: Vec<(Vec<u8>, Vec<u8>)>,
}

fn parse_node(b: &[u8], fixed: Option<(usize, usize)>) -> Result<Node, String> {
    let flags = le16(b, 32);
    let level = le16(b, 34);
    let n = le32(b, 36) as usize;
    let (toc_off, toc_len) = (le16(b, 40) as usize, le16(b, 42) as usize);
    let key_start = 56 + toc_off + toc_len;
    let val_end = b.len() - if flags & BTNODE_ROOT != 0 { 40 } else { 0 };
    let mut entries = Vec::with_capacity(n);
    let toc = 56 + toc_off;
    let fixed_node = flags & BTNODE_FIXED != 0;
    for i in 0..n {
        let (k, kl, v, vl) = if fixed_node {
            let e = toc + i * 4;
            let (ks, vs) = fixed.unwrap_or((16, 16));
            let vs = if flags & BTNODE_LEAF != 0 { vs } else { 8 };
            (le16(b, e) as usize, ks, le16(b, e + 2) as usize, vs)
        } else {
            let e = toc + i * 8;
            (le16(b, e) as usize, le16(b, e + 2) as usize, le16(b, e + 4) as usize, le16(b, e + 6) as usize)
        };
        let ks = key_start + k;
        if ks + kl > b.len() || v > val_end || v < vl {
            return Err("corrupt APFS B-tree node".into());
        }
        // a value offset of 0xFFFF means "no value"
        let val = if v == 0xFFFF { Vec::new() } else { b[val_end - v..val_end - v + vl].to_vec() };
        entries.push((b[ks..ks + kl].to_vec(), val));
    }
    Ok(Node { level, entries })
}

/// The decomposed, case-folded form of a name, for matching the way macOS does.
fn fold_name(s: &str, case_insensitive: bool) -> String {
    let c: String = s.chars().collect();
    if case_insensitive { c.to_lowercase() } else { c }
}

impl<D: ByteIo> Apfs<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut b = vec![0u8; 4096];
        dev.read_at(0, &mut b)?;
        if &b[32..36] != b"NXSB" {
            return Err("not an APFS container".into());
        }
        let bs = le32(&b, 36) as u64;
        if !(4096..=65536).contains(&bs) {
            return Err("unsupported APFS block size".into());
        }
        let mut fs = Apfs { dev, bs, xid: 0, vols: Vec::new(), label: String::new(), uuid: [0; 16], keylocker: (0, 0), keys: Vec::new() };
        // the newest valid container superblock in the checkpoint area
        let mut sb = fs.block(0)?;
        let (desc_base, desc_blocks) = (le64(&sb, 112), le32(&sb, 104));
        if desc_blocks & 0x8000_0000 == 0 {
            for i in 0..desc_blocks.min(4096) as u64 {
                let Ok(c) = fs.block(desc_base + i) else { continue };
                if &c[32..36] == b"NXSB" && valid(&c) && le64(&c, 16) > le64(&sb, 16) {
                    sb = c;
                }
            }
        }
        fs.xid = le64(&sb, 16);
        fs.uuid.copy_from_slice(&sb[0x48..0x58]);
        fs.keylocker = (le64(&sb, 0x510), le64(&sb, 0x518));
        let omap = fs.block(le64(&sb, 160))?;
        let omap_root = le64(&omap, 48);
        for i in 0..100 {
            let oid = le64(&sb, 184 + i * 8);
            if oid == 0 {
                continue;
            }
            let Ok(Some((paddr, _))) = fs.omap_lookup(omap_root, oid) else { continue };
            let Ok(v) = fs.block(paddr) else { continue };
            if &v[32..36] != b"APSB" {
                continue;
            }
            let incompat = le64(&v, 56);
            let name_end = v[704..960].iter().position(|&c| c == 0).unwrap_or(256);
            let vomap = fs.block(le64(&v, 128))?;
            fs.vols.push(Vol {
                idx: fs.vols.len(),
                uuid: v[0xF0..0x100].try_into().unwrap(),
                name: String::from_utf8_lossy(&v[704..704 + name_end]).into_owned(),
                omap_root: le64(&vomap, 48),
                root_tree: le64(&v, 136),
                physical_tree: le32(&v, 116) & OBJ_STORAGE_MASK == OBJ_PHYSICAL,
                case_insensitive: incompat & 1 != 0,
                hashed: incompat & (1 | 8) != 0,
                encrypted: le64(&v, 264) & 1 == 0,
                sealed: incompat & 0x20 != 0,
            });
        }
        if fs.vols.is_empty() {
            return Err("APFS container without volumes".into());
        }
        fs.keys = vec![None; fs.vols.len()];
        fs.label = if fs.vols.len() == 1 { fs.vols[0].name.clone() } else { "APFS".into() };
        Ok(fs)
    }

    pub fn write_refusal(&self) -> Option<&str> {
        Some("GH.OS.T reads APFS (Mac) drives but doesn't write them yet.")
    }

    /// Encrypted volumes still locked: their names.
    pub fn locked(&self) -> Vec<String> {
        self.vols.iter().filter(|v| v.encrypted && self.keys[v.idx].is_none()).map(|v| v.name.clone()).collect()
    }

    /// Unlock the encrypted volumes this password opens (each user's password, or the recovery
    /// key, unwraps the volume's key). Returns how many it opened.
    pub fn unlock(&mut self, password: &str) -> Result<usize, String> {
        let (kl, count) = self.keylocker;
        if kl == 0 || count == 0 || count > 16 {
            return Err("This Mac drive's keys are kept elsewhere (a T2 or Apple silicon Mac's chip), so GH.OS.T can't unlock it.".into());
        }
        let uuid = self.uuid;
        let container = self.keybag(kl, count, &uuid)?;
        let mut opened = 0;
        for vi in 0..self.vols.len() {
            let v = self.vols[vi].clone();
            if !v.encrypted || self.keys[vi].is_some() {
                continue;
            }
            let wrapped_vek = container.iter().find(|(u, tag, _)| *u == v.uuid && *tag == 2).and_then(|(_, _, d)| der_field(d, &[0x30, 0xA3, 0x83]).map(|x| x.to_vec()));
            let recs = container.iter().find(|(u, tag, _)| *u == v.uuid && *tag == 3).map(|(_, _, d)| d.clone());
            let (Some(wrapped_vek), Some(recs)) = (wrapped_vek, recs) else { continue };
            if recs.len() < 16 {
                continue;
            }
            let users = self.keybag(le64(&recs, 0), le64(&recs, 8), &v.uuid)?;
            for (_, tag, blob) in users.iter().filter(|(_, t, _)| *t == 3) {
                let _ = tag;
                let (Some(wrapped), Some(iters), Some(salt)) = (der_field(blob, &[0x30, 0xA3, 0x83]), der_field(blob, &[0x30, 0xA3, 0x84]), der_field(blob, &[0x30, 0xA3, 0x85])) else { continue };
                let iters = iters.iter().fold(0u32, |a, &b| a << 8 | b as u32);
                let mut pk = [0u8; 32];
                pbkdf2::pbkdf2_hmac::<sha2::Sha256>(password.as_bytes(), salt, iters.max(1), &mut pk);
                let Some(kek) = key_unwrap(&pk, wrapped).or_else(|| key_unwrap(&pk[..16], wrapped)) else { continue };
                let Some(vek) = key_unwrap(&kek, &wrapped_vek).or_else(|| key_unwrap(&kek[..16.min(kek.len())], &wrapped_vek)) else { continue };
                let mut key = [0u8; 32];
                if vek.len() >= 32 {
                    key.copy_from_slice(&vek[..32]);
                } else {
                    // a 128-bit key: the tweak key comes from it and the volume's UUID
                    let h = <sha2::Sha256 as sha2::Digest>::digest([&vek[..], &v.uuid[..]].concat());
                    key[..16].copy_from_slice(&vek[..16]);
                    key[16..].copy_from_slice(&h[..16]);
                }
                self.set_key(vi, key);
                opened += 1;
                break;
            }
        }
        if opened == 0 {
            return Err("Wrong password.".into());
        }
        Ok(opened)
    }

    fn set_key(&mut self, vi: usize, key: [u8; 32]) {
        self.keys[vi] = Some((Aes128::new(GenericArray::from_slice(&key[..16])), Aes128::new(GenericArray::from_slice(&key[16..])), key));
    }

    /// The unlocked volumes' keys (each volume's UUID and key), for a driver opened later on
    /// the same container, so the password is asked once.
    pub fn keys(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for v in &self.vols {
            if let Some((_, _, k)) = &self.keys[v.idx] {
                out.extend_from_slice(&v.uuid);
                out.extend_from_slice(k);
            }
        }
        out
    }

    pub fn set_keys(&mut self, keys: &[u8]) {
        for rec in keys.chunks_exact(48) {
            if let Some(vi) = self.vols.iter().position(|v| v.encrypted && v.uuid[..] == rec[..16]) {
                self.set_key(vi, rec[16..].try_into().unwrap());
            }
        }
    }

    /// A keybag's blocks, decrypted with `key` (the container's or a volume's UUID), and its
    /// entries.
    fn keybag(&mut self, start: u64, count: u64, key: &[u8; 16]) -> Result<Vec<([u8; 16], u16, Vec<u8>)>, String> {
        let k = Aes128::new(GenericArray::from_slice(key));
        let mut out = Vec::new();
        for i in 0..count.min(16) {
            let mut b = self.block(start + i)?;
            let per = self.bs / 512;
            for (s, chunk) in b.chunks_mut(512).enumerate() {
                xts_decrypt(&k, &k, (start + i) * per + s as u64, chunk);
            }
            if i == 0 && !matches!(&b[0x18..0x1C], b"syek" | b"scer") {
                return Err("This Mac drive's keybag is damaged.".into());
            }
            out.extend(keybag_entries(&b));
        }
        Ok(out)
    }

    /// Decrypt `buf` in place: whole 512-byte units of volume `v` numbered from `tweak`.
    fn decrypt(&self, v: &Vol, tweak: u64, buf: &mut [u8]) -> Result<(), String> {
        let (k1, k2, _) = self.keys[v.idx].as_ref().ok_or(LOCKED)?;
        for (i, s) in buf.chunks_mut(512).enumerate() {
            xts_decrypt(k1, k2, tweak + i as u64, s);
        }
        Ok(())
    }

    fn block(&mut self, n: u64) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; self.bs as usize];
        self.dev.read_at(n * self.bs, &mut b)?;
        Ok(b)
    }

    /// An object map lookup: the newest version of `oid` no newer than the checkpoint.
    fn omap_lookup(&mut self, root: u64, oid: u64) -> Result<Option<(u64, u32)>, String> {
        let mut n = root;
        for _ in 0..16 {
            let b = self.block(n)?;
            let node = parse_node(&b, Some((16, 16)))?;
            let target = (oid, self.xid);
            let pick = node.entries.iter().rposition(|(k, _)| (le64(k, 0), le64(k, 8)) <= target);
            if node.level == 0 {
                return Ok(pick.and_then(|i| {
                    let (k, v) = &node.entries[i];
                    (le64(k, 0) == oid && le32(v, 0) & 1 == 0).then(|| (le64(v, 8), le32(v, 0)))
                }));
            }
            let Some(i) = pick else { return Ok(None) };
            n = le64(&node.entries[i].1, 0);
        }
        Err("corrupt APFS object map".into())
    }

    fn tree_node(&mut self, v: &Vol, oid: u64) -> Result<Node, String> {
        let (paddr, encrypted) = if v.physical_tree {
            (oid, false)
        } else {
            match self.omap_lookup(v.omap_root, oid)? {
                // the object map marks encrypted nodes
                Some((p, flags)) => (p, flags & 4 != 0),
                None => return Err("corrupt APFS: object missing from the object map".into()),
            }
        };
        let mut b = self.block(paddr)?;
        if encrypted {
            self.decrypt(v, paddr * (self.bs / 512), &mut b)?;
        }
        if !valid(&b) {
            return Err(if v.encrypted && self.keys[v.idx].is_none() { LOCKED.to_string() } else { "corrupt APFS block (checksum)".to_string() });
        }
        parse_node(&b, None)
    }

    fn key_prefix(k: &[u8]) -> (u64, u64) {
        let x = le64(k, 0);
        (x & OBJ_ID_MASK, x >> 60)
    }

    /// Every record whose key starts with (id, type), in order.
    fn records(&mut self, v: &Vol, id: u64, ty: u64) -> Result<Vec<(Vec<u8>, Vec<u8>)>, String> {
        let mut out = Vec::new();
        let root = v.root_tree;
        self.walk(v, root, (id, ty), &mut out, 0)?;
        Ok(out)
    }

    /// In-order walk from the first record with prefix >= target; false once past it.
    fn walk(&mut self, v: &Vol, oid: u64, target: (u64, u64), out: &mut Vec<(Vec<u8>, Vec<u8>)>, depth: u32) -> Result<bool, String> {
        if depth > 16 {
            return Err("corrupt APFS B-tree (too deep)".into());
        }
        let node = self.tree_node(v, oid)?;
        if node.level == 0 {
            for (k, val) in node.entries {
                match Self::key_prefix(&k).cmp(&target) {
                    Ordering::Less => continue,
                    Ordering::Equal => out.push((k, val)),
                    Ordering::Greater => return Ok(false),
                }
            }
            return Ok(true);
        }
        // the last child starting strictly before the target may still hold its first records
        let start = node.entries.iter().rposition(|(k, _)| Self::key_prefix(k) < target).unwrap_or(0);
        for (k, val) in node.entries.into_iter().skip(start) {
            if Self::key_prefix(&k) > target {
                return Ok(false);
            }
            let child = le64(&val, 0);
            if !self.walk(v, child, target, out, depth + 1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn drec_name(v: &Vol, k: &[u8]) -> String {
        let (len, at) = if v.hashed { ((le32(k, 8) & 0x3FF) as usize, 12) } else { ((le16(k, 8) & 0x3FF) as usize, 10) };
        let raw = &k[at.min(k.len())..(at + len).min(k.len())];
        let raw = raw.strip_suffix(&[0]).unwrap_or(raw);
        String::from_utf8_lossy(raw).into_owned()
    }

    /// (inode value) for an object id.
    fn inode(&mut self, v: &Vol, id: u64) -> Result<Vec<u8>, String> {
        self.records(v, id, T_INODE)?.into_iter().next().map(|(_, val)| val).ok_or_else(|| "corrupt APFS: missing inode".to_string())
    }

    /// An inode's extended field of `ty`.
    fn xfield(ino: &[u8], ty: u8) -> Option<&[u8]> {
        if ino.len() < 96 {
            return None;
        }
        let n = le16(ino, 92) as usize;
        let mut data = 96 + n * 4;
        for i in 0..n {
            let h = 96 + i * 4;
            let (t, size) = (ino[h], le16(ino, h + 2) as usize);
            if data + size > ino.len() {
                return None;
            }
            if t == ty {
                return Some(&ino[data..data + size]);
            }
            data += (size + 7) & !7;
        }
        None
    }

    fn inode_size(ino: &[u8]) -> u64 {
        Self::xfield(ino, 8).filter(|d| d.len() >= 8).map(|d| le64(d, 0)).unwrap_or(0)
    }

    /// The volume a path is in, and the path inside it.
    fn split_vol<'a>(&self, path: &'a str) -> Result<(usize, &'a str), String> {
        let p = path.trim_start_matches('/');
        if self.vols.len() == 1 {
            return Ok((0, p));
        }
        let (first, rest) = p.split_once('/').unwrap_or((p, ""));
        let i = self.vols.iter().position(|v| v.name == first).ok_or_else(|| "not found".to_string())?;
        Ok((i, rest))
    }

    /// (object id, inode) of a path inside a volume.
    fn lookup(&mut self, v: &Vol, path: &str) -> Result<(u64, Vec<u8>), String> {
        let mut id = ROOT_DIR;
        let mut ino = self.inode(v, id)?;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if le16(&ino, 80) & 0xF000 != 0x4000 {
                return Err("not a directory".into());
            }
            let want = fold_name(part, v.case_insensitive);
            let recs = self.records(v, id, T_DIR_REC)?;
            let hit = recs.into_iter().find(|(k, _)| fold_name(&Self::drec_name(v, k), v.case_insensitive) == want).ok_or_else(|| "not found".to_string())?;
            id = le64(&hit.1, 0);
            ino = self.inode(v, id)?;
        }
        Ok((id, ino))
    }

    fn entry(&mut self, v: &Vol, name: String, id: u64) -> Result<Entry, String> {
        let ino = self.inode(v, id)?;
        let is_dir = le16(&ino, 80) & 0xF000 == 0x4000;
        let mut size = if is_dir { 0 } else { Self::inode_size(&ino) };
        if !is_dir && le32(&ino, 68) & 0x20 != 0 {
            if let Ok(Some(h)) = self.xattr(v, id, "com.apple.decmpfs") {
                if h.len() >= 16 {
                    size = le64(&h, 8);
                }
            }
        }
        if le16(&ino, 80) & 0xF000 == 0xA000 {
            size = self.xattr(v, id, "com.apple.fs.symlink").ok().flatten().map(|t| t.len().saturating_sub(1) as u64).unwrap_or(0);
        }
        Ok(Entry { name, is_dir, size, mtime: le64(&ino, 24) / 1_000_000_000, id })
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        if self.vols.len() > 1 && path.trim_matches('/').is_empty() {
            return Ok(self.vols.iter().map(|v| Entry { name: v.name.clone(), is_dir: true, size: 0, mtime: 0, id: 0 }).collect());
        }
        let (vi, rest) = self.split_vol(path)?;
        let v = self.vols[vi].clone();
        let (id, ino) = self.lookup(&v, rest)?;
        if le16(&ino, 80) & 0xF000 != 0x4000 {
            return Err("not a directory".into());
        }
        let mut out = Vec::new();
        for (k, val) in self.records(&v, id, T_DIR_REC)? {
            let name = Self::drec_name(&v, &k);
            let child = le64(&val, 0);
            match self.entry(&v, name.clone(), child) {
                Ok(e) => out.push(e),
                Err(_) => out.push(Entry { name, is_dir: le16(&val, 16) & 0xF == 4, size: 0, mtime: 0, id: child }),
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        if self.vols.len() > 1 && path.trim_matches('/').split('/').filter(|s| !s.is_empty()).count() <= 1 {
            return Ok(Entry { name: path.trim_matches('/').to_string(), is_dir: true, size: 0, mtime: 0, id: 0 });
        }
        let (vi, rest) = self.split_vol(path)?;
        let v = self.vols[vi].clone();
        let (id, _) = self.lookup(&v, rest)?;
        self.entry(&v, path.rsplit('/').next().unwrap_or("").to_string(), id)
    }

    fn xattr(&mut self, v: &Vol, id: u64, name: &str) -> Result<Option<Vec<u8>>, String> {
        for (k, val) in self.records(v, id, T_XATTR)? {
            let nl = le16(&k, 8) as usize;
            let kn = &k[10.min(k.len())..(10 + nl).min(k.len())];
            if kn.strip_suffix(&[0]).unwrap_or(kn) != name.as_bytes() {
                continue;
            }
            let flags = le16(&val, 0);
            let len = le16(&val, 2) as usize;
            if flags & 2 != 0 {
                return Ok(Some(val[4..(4 + len).min(val.len())].to_vec()));
            }
            // in its own data stream
            let stream = le64(&val, 4);
            let size = le64(&val, 12);
            return self.stream(v, stream, size, u64::MAX).map(Some);
        }
        Ok(None)
    }

    /// `size` bytes of a data stream (its extents), at most `max`.
    fn stream(&mut self, v: &Vol, id: u64, size: u64, max: u64) -> Result<Vec<u8>, String> {
        let size = size.min(max);
        if size > 1 << 31 {
            return Err("file too large to open in one piece yet".into());
        }
        if v.sealed {
            return Err("this is macOS's sealed system volume; GH.OS.T can list it but not open its files yet".into());
        }
        let mut out = vec![0u8; size as usize];
        self.extents_into(v, id, 0, &mut out)?;
        Ok(out)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let (vi, rest) = self.split_vol(path)?;
        let v = self.vols[vi].clone();
        let (id, ino) = self.lookup(&v, rest)?;
        let mode = le16(&ino, 80) & 0xF000;
        if mode == 0x4000 {
            return Err("is a directory".into());
        }
        if mode == 0xA000 {
            let t = self.xattr(&v, id, "com.apple.fs.symlink")?.unwrap_or_default();
            let t = t.strip_suffix(&[0]).unwrap_or(&t).to_vec();
            return Ok(t[..t.len().min(max)].to_vec());
        }
        if le32(&ino, 68) & 0x20 != 0 {
            return self.decmpfs(&v, id, 0, max);
        }
        let stream = le64(&ino, 8);
        let size = Self::inode_size(&ino);
        self.stream(&v, stream, size, max as u64)
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let (vi, rest) = self.split_vol(path)?;
        let v = self.vols[vi].clone();
        let (id, ino) = self.lookup(&v, rest)?;
        let mode = le16(&ino, 80) & 0xF000;
        if mode == 0x4000 {
            return Err("is a directory".into());
        }
        if le32(&ino, 68) & 0x20 != 0 && mode != 0xA000 {
            // compressed: just the pieces holding the range are unpacked
            let part = self.decmpfs(&v, id, off, buf.len())?;
            buf[..part.len()].copy_from_slice(&part);
            return Ok(part.len());
        }
        if mode == 0xA000 {
            // a symlink: whole, then the range
            let all = self.read_head(path, (off + buf.len() as u64) as usize)?;
            let s = (off as usize).min(all.len());
            let n = (all.len() - s).min(buf.len());
            buf[..n].copy_from_slice(&all[s..s + n]);
            return Ok(n);
        }
        let size = Self::inode_size(&ino);
        if off >= size || buf.is_empty() {
            return Ok(0);
        }
        if v.sealed {
            return Err("this is macOS's sealed system volume; GH.OS.T can list it but not open its files yet".into());
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        let stream = le64(&ino, 8);
        self.extents_into(&v, stream, off, &mut buf[..want])?;
        let _ = id;
        Ok(want)
    }

    /// Fill `buf` with a data stream's bytes from `off` (holes read as zeros); on encrypted
    /// volumes each extent is decrypted from its crypto id, in 512-byte units.
    fn extents_into(&mut self, v: &Vol, stream: u64, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        buf.fill(0);
        let end = off + buf.len() as u64;
        for (k, val) in self.records(v, stream, T_FILE_EXTENT)? {
            let logical = le64(&k, 8);
            let len = le64(&val, 0) & 0x00FF_FFFF_FFFF_FFFF;
            let phys = le64(&val, 8);
            let crypto = if val.len() >= 24 { le64(&val, 16) } else { 0 };
            let (a, b) = (logical.max(off), (logical + len).min(end));
            if a >= b || phys == 0 {
                continue;
            }
            let dst = &mut buf[(a - off) as usize..(b - off) as usize];
            if v.encrypted && crypto != 0 {
                // whole 512-byte units around [a, b)
                let s0 = (a - logical) / 512 * 512;
                let s1 = (b - logical).next_multiple_of(512);
                let mut tmp = vec![0u8; (s1 - s0) as usize];
                self.dev.read_at(phys * self.bs + s0, &mut tmp)?;
                self.decrypt(v, crypto * (self.bs / 512) + s0 / 512, &mut tmp)?;
                let from = (a - logical - s0) as usize;
                dst.copy_from_slice(&tmp[from..from + dst.len()]);
            } else {
                self.dev.read_at(phys * self.bs + (a - logical), dst)?;
            }
        }
        Ok(buf.len())
    }

    /// Part of a file compressed by macOS (decmpfs): its data is in the attribute, or in the
    /// resource fork (an attribute of its own on APFS).
    fn decmpfs(&mut self, v: &Vol, id: u64, off: u64, len: usize) -> Result<Vec<u8>, String> {
        let h = self.xattr(v, id, "com.apple.decmpfs")?.ok_or("compressed file without its header")?;
        super::decmpfs::read(&h, || self.xattr(v, id, "com.apple.ResourceFork"), off, len)
    }
}

// ---------------------------------------------------------------- formatting

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// CRC-32C, continuing from `crc` (no inversion at either end, as APFS's name hashes use it).
fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (crc & 1).wrapping_neg());
        }
    }
    crc
}

/// A directory entry's name hash (22 bits), from the name as the volume compares it.
fn name_hash(name: &str, case_insensitive: bool) -> u32 {
    let mut crc = 0xFFFF_FFFF;
    for c in name.chars() {
        if case_insensitive {
            for l in c.to_lowercase() {
                crc = crc32c(crc, &(l as u32).to_le_bytes());
            }
        } else {
            crc = crc32c(crc, &(c as u32).to_le_bytes());
        }
    }
    crc & 0x3F_FFFF
}

/// Fill in an object's header (its id, transaction, type) and checksum.
fn seal(b: &mut [u8], oid: u64, xid: u64, ty: u32, subtype: u32) {
    put64(b, 8, oid);
    put64(b, 16, xid);
    put32(b, 24, ty);
    put32(b, 28, subtype);
    let c = fletcher64(b);
    put64(b, 0, c);
}

const OBJ_EPHEMERAL: u32 = 0x8000_0000;
const T_NX_SUPERBLOCK: u32 = 1;
const T_BTREE: u32 = 2;
const T_SPACEMAN: u32 = 5;
const T_CAB: u32 = 6;
const T_CIB: u32 = 7;
const T_FREE_QUEUE: u32 = 9;
const T_OMAP: u32 = 0x0B;
const T_CHECKPOINT_MAP: u32 = 0x0C;
const T_FS: u32 = 0x0D;
const T_FSTREE: u32 = 0x0E;
const T_BLOCKREFTREE: u32 = 0x0F;
const T_SNAPMETATREE: u32 = 0x10;
const T_REAPER: u32 = 0x11;
const BTREE_EPHEMERAL: u32 = 0x08;
const BTREE_ALLOW_GHOSTS: u32 = 0x04;
const BTREE_PHYSICAL: u32 = 0x10;
const BTREE_KV_NONALIGNED: u32 = 0x40;
const NODE_HEADER: usize = 56;
const INFO: usize = 40;

/// What GH.OS.T writes in a volume it formats (`formatted_by`): how it tells its own volumes.
pub const FORMATTED_BY: &str = "GH.OS.T newfs";

/// Checkpoint area sizes for a container of `blocks` 4 KiB blocks (the sizes macOS's newfs_apfs
/// uses, as apfsprogs measured them).
fn checkpoint_desc_blocks(blocks: u64) -> u64 {
    if blocks < 128 * 1024 {
        8
    } else if blocks < 256 * 1024 {
        12
    } else if blocks < 50 * 256 * 1024 {
        20 + 60 * ((blocks - 256 * 1024) / (128 * 1024)) / 23
    } else {
        280
    }
}

fn checkpoint_data_blocks(blocks: u64) -> u64 {
    match blocks {
        0..4545 => 52,
        4545..13633 => 124,
        13633..36353 => 160 + 36 * ((blocks - 13633) / 4544),
        36353..131777 => 308 + 4 * ((blocks - 36353) / 4544),
        131777..262144 => 648 + 4 * ((blocks - 131777) / 4544),
        262144 => 992,
        262145..1048576 => {
            let off = (blocks - 262144) / 131072;
            (1248 + 488 * off as i64 + 4 * ((blocks as i64 - (261280 + off as i64 * 131776)) / 2272)) as u64
        }
        1048576..4063232 => 4112 + 256 * ((blocks - 1048576) / 131072),
        4063232..13107200 => 10000 + 256 * ((blocks - 4063232) / 131072),
        _ => 27672,
    }
}

fn main_fq_node_limit(blocks: u64) -> u16 {
    let r = if blocks < 0x40000 {
        1 + (blocks - 1) / 4544
    } else if blocks < 0x100000 {
        116 + (blocks - 261281) / 2272
    } else {
        512
    } as u16;
    if r == 2 { 3 } else { r }
}

fn ip_fq_node_limit(chunks: u64) -> u16 {
    let r = (3 * (chunks + 751) / 1127 - 1) as u16;
    if r == 2 { 3 } else { r }
}

/// An empty B-tree root: the extent-reference and snapshot trees (physical), or a free queue
/// (ephemeral, fixed 16-byte keys and 8-byte values).
fn empty_root(bs: usize, oid: u64, xid: u64, subtype: u32) -> Vec<u8> {
    let mut b = vec![0u8; bs];
    let fq = subtype == T_FREE_QUEUE;
    put16(&mut b, 32, BTNODE_ROOT | BTNODE_LEAF | if fq { BTNODE_FIXED } else { 0 });
    let toc = if fq { (bs - NODE_HEADER) / (16 + 8 + 4) * 4 } else { 8 * 16 };
    put16(&mut b, 42, toc as u16);
    put16(&mut b, 46, (bs - NODE_HEADER - toc - INFO) as u16);
    put16(&mut b, 48, 0xFFFF);
    put16(&mut b, 52, 0xFFFF);
    let i = bs - INFO;
    put32(&mut b, i, if fq { BTREE_EPHEMERAL | BTREE_ALLOW_GHOSTS } else { BTREE_PHYSICAL | BTREE_KV_NONALIGNED });
    put32(&mut b, i + 4, bs as u32);
    if fq {
        put32(&mut b, i + 8, 16);
        put32(&mut b, i + 12, 8);
        put32(&mut b, i + 16, 16);
        put32(&mut b, i + 20, 8);
    }
    put64(&mut b, i + 32, 1);
    seal(&mut b, oid, xid, T_BTREE | if fq { OBJ_EPHEMERAL } else { OBJ_PHYSICAL }, subtype);
    b
}

/// An object map holding one mapping (`oid` at `paddr`), and its root node.
fn omap_with(bs: usize, at: u64, root_at: u64, oid: u64, paddr: u64, container: bool) -> (Vec<u8>, Vec<u8>) {
    let mut om = vec![0u8; bs];
    put32(&mut om, 32, if container { 1 } else { 0 });
    put32(&mut om, 40, T_BTREE | OBJ_PHYSICAL);
    put32(&mut om, 44, T_BTREE | OBJ_PHYSICAL);
    put64(&mut om, 48, root_at);
    seal(&mut om, at, 1, T_OMAP | OBJ_PHYSICAL, 0);
    let mut r = vec![0u8; bs];
    put16(&mut r, 32, BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED);
    put32(&mut r, 36, 1);
    let toc = (bs - NODE_HEADER) / (16 + 16 + 4) * 4;
    put16(&mut r, 42, toc as u16);
    put16(&mut r, 44, 16);
    put16(&mut r, 46, (bs - NODE_HEADER - toc - 16 - 16 - INFO) as u16);
    put16(&mut r, 48, 0xFFFF);
    put16(&mut r, 52, 0xFFFF);
    put16(&mut r, NODE_HEADER + 2, 16);
    let k = NODE_HEADER + toc;
    put64(&mut r, k, oid);
    put64(&mut r, k + 8, 1);
    let v = bs - INFO - 16;
    put32(&mut r, v + 4, bs as u32);
    put64(&mut r, v + 8, paddr);
    let i = bs - INFO;
    put32(&mut r, i, BTREE_PHYSICAL);
    put32(&mut r, i + 4, bs as u32);
    for o in [8, 12, 16, 20] {
        put32(&mut r, i + o, 16);
    }
    put64(&mut r, i + 24, 1);
    put64(&mut r, i + 32, 1);
    seal(&mut r, root_at, 1, T_BTREE | OBJ_PHYSICAL, T_OMAP);
    (om, r)
}

/// Make a new APFS container holding one empty volume, filling `dev` (4 KiB blocks). `now` is
/// in nanoseconds since 1970; `seed` makes the UUIDs.
pub fn format<D: ByteIo>(dev: &mut D, label: &str, now: u64, seed: u64, case_sensitive: bool) -> Result<(), String> {
    const BS: usize = 4096;
    let bsu = BS as u64;
    let blocks = dev.size() / bsu;
    if blocks < 4096 {
        return Err("APFS needs at least 16 MB.".into());
    }
    let mut rng = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut uuid = || {
        let mut u = [0u8; 16];
        for c in u.chunks_mut(8) {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            c.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes());
        }
        u[6] = (u[6] & 0x0F) | 0x40;
        u[8] = (u[8] & 0x3F) | 0x80;
        u
    };
    let (nx_uuid, vol_uuid) = (uuid(), uuid());

    // where everything goes (the layout mkapfs and newfs_apfs use)
    let desc_blocks = checkpoint_desc_blocks(blocks);
    let data_blocks = checkpoint_data_blocks(blocks);
    let (desc_base, data_base) = (1u64, 1 + desc_blocks);
    let end = data_base + data_blocks;
    let (nx_omap, nx_omap_root, vol_at, vol_omap, vol_omap_root, cat_at, extref_at, snap_at) = (end, end + 1, end + 2, end + 3, end + 4, end + 5, end + 6, end + 7);
    let ip_bmap_base = end + 10;
    const SPACEMAN_OID: u64 = 1024;
    const REAPER_OID: u64 = 1025;
    const VOL_OID: u64 = 1026;
    const CAT_OID: u64 = 1027;
    const IP_FQ_OID: u64 = 1028;
    const MAIN_FQ_OID: u64 = 1029;

    // the space manager: one bitmap block per chunk of 32768 blocks, chunk-info blocks (and
    // their address blocks on big disks) and the bitmaps in an internal pool
    let bpc = 8 * bsu;
    let chunks_per_cib = ((BS - 40) / 32) as u64;
    let cibs_per_cab = ((BS - 40) / 8) as u64;
    let chunks = blocks.div_ceil(bpc);
    let cibs = chunks.div_ceil(chunks_per_cib);
    let cabs = match cibs.div_ceil(cibs_per_cab) {
        1 => 0,
        n => n,
    };
    let ip_blocks = (chunks + cibs + cabs) * 3;
    let ip_bm_size = ip_blocks.div_ceil(bpc);
    let ip_bmap_blocks = 16 * ip_bm_size;
    let ip_base = ip_bmap_base + ip_bmap_blocks;
    let bm_xid_off = 0x150u64;
    let bm_addr_off = bm_xid_off + 8 * ip_bm_size;
    let bm_free_next_off = bm_addr_off + (2 * ip_bm_size).div_ceil(8) * 8;
    let cib_addr_off = bm_free_next_off + ip_bmap_blocks * 2;
    let tier2_addr_off = cib_addr_off + 8 * if cabs > 0 { cabs } else { cibs };
    let used_end = ip_base + ip_blocks;
    let used_chunks = used_end.div_ceil(bpc);
    let first_bmap = ip_base;
    let first_cib = first_bmap + used_chunks;
    let first_cab = first_cib + cibs;
    let entries = if cabs > 1 { cabs } else { cibs };
    let sm_size = (entries * 8 + cib_addr_off).div_ceil(bsu) * bsu;
    let sm_blocks = sm_size / bsu;
    let (reaper_at, sm_at) = (data_base, data_base + 1);
    let (ip_fq_at, main_fq_at) = (sm_at + sm_blocks, sm_at + sm_blocks + 1);
    let eph_blocks = main_fq_at - reaper_at + 1;
    if used_end > blocks || eph_blocks >= data_blocks / 4 {
        return Err("This partition is too small for APFS.".into());
    }
    // blocks in use per chunk
    let first_chunk_ip = ip_blocks.min(bpc.saturating_sub(ip_base));
    let used_in = |c: u64| -> u64 {
        if c >= used_chunks {
            0
        } else if c == 0 {
            1 + desc_blocks + data_blocks + 2 + 6 + ip_bmap_blocks + first_chunk_ip
        } else if c != used_chunks - 1 {
            bpc
        } else {
            (ip_blocks - first_chunk_ip) % bpc
        }
    };
    let used_total: u64 = (0..used_chunks).map(used_in).sum();

    // the allocation bitmaps of the chunks in use
    let mut bmap = vec![0u8; (used_chunks * bsu) as usize];
    let mut mark = |s: u64, n: u64| {
        for i in s..s + n {
            bmap[(i / 8) as usize] |= 1 << (i % 8);
        }
    };
    mark(0, 1);
    mark(desc_base, desc_blocks);
    mark(data_base, data_blocks);
    mark(nx_omap, 2);
    mark(vol_at, 6);
    mark(ip_bmap_base, ip_bmap_blocks);
    mark(ip_base, ip_blocks);
    dev.write_at(first_bmap * bsu, &bmap)?;
    // chunk-info blocks (and address blocks)
    let mut start = 0u64;
    let mut cib_addrs = Vec::new();
    for ci in 0..cibs {
        let at = first_cib + ci;
        cib_addrs.push(at);
        let mut b = vec![0u8; BS];
        put32(&mut b, 32, ci as u32);
        let mut n = 0;
        while n < chunks_per_cib && start < blocks {
            let c = start / bpc;
            let e = 40 + n as usize * 32;
            let count = bpc.min(blocks - start);
            put64(&mut b, e, 1);
            put64(&mut b, e + 8, start);
            put32(&mut b, e + 16, count as u32);
            put32(&mut b, e + 20, (count - used_in(c)) as u32);
            if start < used_end {
                put64(&mut b, e + 24, first_bmap + c);
            }
            start += count;
            n += 1;
        }
        put32(&mut b, 36, n as u32);
        seal(&mut b, at, 1, T_CIB | OBJ_PHYSICAL, 0);
        dev.write_at(at * bsu, &b)?;
    }
    let mut cab_addrs = Vec::new();
    for ai in 0..cabs {
        let at = first_cab + ai;
        cab_addrs.push(at);
        let mut b = vec![0u8; BS];
        put32(&mut b, 32, ai as u32);
        let list: Vec<u64> = cib_addrs.iter().skip((ai * cibs_per_cab) as usize).take(cibs_per_cab as usize).copied().collect();
        for (i, a) in list.iter().enumerate() {
            put64(&mut b, 40 + i * 8, *a);
        }
        put32(&mut b, 36, list.len() as u32);
        seal(&mut b, at, 1, T_CAB | OBJ_PHYSICAL, 0);
        dev.write_at(at * bsu, &b)?;
    }
    // the internal pool's bitmaps: the pool's own blocks in use (chunk bitmaps, cibs, cabs)
    let mut ipb = vec![0u8; (ip_bmap_blocks * bsu) as usize];
    for (s, n) in [(first_cab - ip_base, cabs), (first_cib - ip_base, cibs), (first_bmap - ip_base, used_chunks)] {
        for i in s..s + n {
            ipb[(i / 8) as usize] |= 1 << (i % 8);
        }
    }
    dev.write_at(ip_bmap_base * bsu, &ipb)?;
    // the space manager itself
    let mut sm = vec![0u8; sm_size as usize];
    put32(&mut sm, 32, BS as u32);
    put32(&mut sm, 36, bpc as u32);
    put32(&mut sm, 40, chunks_per_cib as u32);
    put32(&mut sm, 44, cibs_per_cab as u32);
    let d = 48;
    put64(&mut sm, d, blocks);
    put64(&mut sm, d + 8, chunks);
    put32(&mut sm, d + 16, cibs as u32);
    put32(&mut sm, d + 20, cabs as u32);
    put64(&mut sm, d + 24, blocks - used_total);
    put32(&mut sm, d + 32, cib_addr_off as u32);
    put32(&mut sm, d + 48 + 32, tier2_addr_off as u32);
    for (i, a) in if cabs > 0 { &cab_addrs } else { &cib_addrs }.iter().enumerate() {
        put64(&mut sm, cib_addr_off as usize + i * 8, *a);
    }
    put32(&mut sm, 148, 16);
    put64(&mut sm, 152, ip_blocks);
    put32(&mut sm, 160, ip_bm_size as u32);
    put32(&mut sm, 164, ip_bmap_blocks as u32);
    put64(&mut sm, 168, ip_bmap_base);
    put64(&mut sm, 176, ip_base);
    // free queues: internal pool, main device
    put64(&mut sm, 200 + 8, IP_FQ_OID);
    put16(&mut sm, 200 + 24, ip_fq_node_limit(chunks));
    put64(&mut sm, 240 + 8, MAIN_FQ_OID);
    put16(&mut sm, 240 + 24, main_fq_node_limit(blocks));
    put16(&mut sm, 320, ip_bm_size as u16);
    put16(&mut sm, 322, (ip_bmap_blocks - 1) as u16);
    put32(&mut sm, 324, bm_xid_off as u32);
    put32(&mut sm, 328, bm_addr_off as u32);
    put32(&mut sm, 332, bm_free_next_off as u32);
    for i in 0..ip_bm_size as usize {
        put64(&mut sm, bm_xid_off as usize + i * 8, 1);
        put16(&mut sm, bm_addr_off as usize + i * 2, i as u16);
    }
    for i in 0..ip_bmap_blocks as usize {
        let next = if i < ip_bm_size as usize || i == ip_bmap_blocks as usize - 1 { 0xFFFF } else { i as u16 + 1 };
        put16(&mut sm, bm_free_next_off as usize + i * 2, next);
    }
    seal(&mut sm, SPACEMAN_OID, 1, T_SPACEMAN | OBJ_EPHEMERAL, 0);
    dev.write_at(sm_at * bsu, &sm)?;
    dev.write_at(ip_fq_at * bsu, &empty_root(BS, IP_FQ_OID, 1, T_FREE_QUEUE))?;
    dev.write_at(main_fq_at * bsu, &empty_root(BS, MAIN_FQ_OID, 1, T_FREE_QUEUE))?;
    // the reaper (nothing to reap)
    let mut r = vec![0u8; BS];
    put64(&mut r, 32, 1);
    put32(&mut r, 64, 1);
    put32(&mut r, 108, (BS - 112) as u32);
    seal(&mut r, REAPER_OID, 1, T_REAPER | OBJ_EPHEMERAL, 0);
    dev.write_at(reaper_at * bsu, &r)?;
    // the container's object map: the volume superblock
    let (om, omr) = omap_with(BS, nx_omap, nx_omap_root, VOL_OID, vol_at, true);
    dev.write_at(nx_omap * bsu, &om)?;
    dev.write_at(nx_omap_root * bsu, &omr)?;
    // the volume: its object map (the catalog root), catalog, and empty extent and snapshot trees
    let (om, omr) = omap_with(BS, vol_omap, vol_omap_root, CAT_OID, cat_at, false);
    dev.write_at(vol_omap * bsu, &om)?;
    dev.write_at(vol_omap_root * bsu, &omr)?;
    dev.write_at(extref_at * bsu, &empty_root(BS, extref_at, 1, T_BLOCKREFTREE))?;
    dev.write_at(snap_at * bsu, &empty_root(BS, snap_at, 1, T_SNAPMETATREE))?;
    dev.write_at(cat_at * bsu, &catalog_root(BS, CAT_OID, now, !case_sensitive))?;
    let mut v = vec![0u8; BS];
    v[32..36].copy_from_slice(b"APSB");
    put64(&mut v, 40, 2); // hard link map records
    put64(&mut v, 56, if case_sensitive { 8 } else { 1 });
    put16(&mut v, 96, 5);
    put32(&mut v, 96 + 8, 6);
    put16(&mut v, 96 + 16, 1);
    put32(&mut v, 116, T_BTREE);
    put32(&mut v, 120, T_BTREE | OBJ_PHYSICAL);
    put32(&mut v, 124, T_BTREE | OBJ_PHYSICAL);
    put64(&mut v, 128, vol_omap);
    put64(&mut v, 136, CAT_OID);
    put64(&mut v, 144, extref_at);
    put64(&mut v, 152, snap_at);
    put64(&mut v, 176, 16);
    v[240..256].copy_from_slice(&vol_uuid);
    put64(&mut v, 256, now);
    put64(&mut v, 264, 1); // unencrypted
    v[272..272 + FORMATTED_BY.len()].copy_from_slice(FORMATTED_BY.as_bytes());
    put64(&mut v, 272 + 32, now);
    put64(&mut v, 272 + 40, 1);
    let name = label.as_bytes();
    let n = name.len().min(255);
    v[704..704 + n].copy_from_slice(&name[..n]);
    put32(&mut v, 960, 3);
    put64(&mut v, 88, 5);
    seal(&mut v, VOL_OID, 1, T_FS, 0);
    dev.write_at(vol_at * bsu, &v)?;

    // the checkpoint: its map of the ephemeral objects, then the superblock
    let mut nx = vec![0u8; BS];
    nx[32..36].copy_from_slice(b"NXSB");
    put32(&mut nx, 36, BS as u32);
    put64(&mut nx, 40, blocks);
    put64(&mut nx, 64, 2); // version 2
    nx[72..88].copy_from_slice(&nx_uuid);
    put64(&mut nx, 88, 1024 + 100);
    put64(&mut nx, 96, 2);
    put32(&mut nx, 104, desc_blocks as u32);
    put32(&mut nx, 108, data_blocks as u32);
    put64(&mut nx, 112, desc_base);
    put64(&mut nx, 120, data_base);
    put32(&mut nx, 128, 2);
    put32(&mut nx, 132, eph_blocks as u32);
    put32(&mut nx, 140, 2);
    put32(&mut nx, 148, eph_blocks as u32);
    put64(&mut nx, 152, SPACEMAN_OID);
    put64(&mut nx, 160, nx_omap);
    put64(&mut nx, 168, REAPER_OID);
    put32(&mut nx, 180, (blocks * bsu).div_ceil(512 << 20).min(100) as u32);
    put64(&mut nx, 184, VOL_OID);
    let min_blocks = if blocks * bsu < 128 << 20 { main_fq_node_limit(blocks) as u64 } else { 8 };
    put64(&mut nx, 1312, min_blocks << 32 | 4 << 16 | 1);
    seal(&mut nx, 1, 1, T_NX_SUPERBLOCK | OBJ_EPHEMERAL, 0);
    for i in 0..desc_blocks {
        dev.write_at((desc_base + i) * bsu, &[0u8; BS])?;
    }
    let mut map = vec![0u8; BS];
    put32(&mut map, 32, 1);
    let maps = [
        (T_REAPER | OBJ_EPHEMERAL, 0, BS as u64, REAPER_OID, reaper_at),
        (T_SPACEMAN | OBJ_EPHEMERAL, 0, sm_size, SPACEMAN_OID, sm_at),
        (T_BTREE | OBJ_EPHEMERAL, T_FREE_QUEUE, BS as u64, IP_FQ_OID, ip_fq_at),
        (T_BTREE | OBJ_EPHEMERAL, T_FREE_QUEUE, BS as u64, MAIN_FQ_OID, main_fq_at),
    ];
    for (i, (ty, sub, size, oid, at)) in maps.iter().enumerate() {
        let e = 40 + i * 40;
        put32(&mut map, e, *ty);
        put32(&mut map, e + 4, *sub);
        put32(&mut map, e + 8, *size as u32);
        put64(&mut map, e + 24, *oid);
        put64(&mut map, e + 32, *at);
    }
    put32(&mut map, 36, maps.len() as u32);
    seal(&mut map, desc_base, 1, T_CHECKPOINT_MAP | OBJ_PHYSICAL, 0);
    dev.write_at(desc_base * bsu, &map)?;
    dev.write_at((desc_base + 1) * bsu, &nx)?;
    dev.write_at(0, &nx)?;
    dev.flush()
}

/// The catalog of a new volume: the root folder and the private folder, and their entries in
/// their (invisible) parent.
fn catalog_root(bs: usize, oid: u64, now: u64, case_insensitive: bool) -> Vec<u8> {
    let mut b = vec![0u8; bs];
    put16(&mut b, 32, BTNODE_ROOT | BTNODE_LEAF);
    put32(&mut b, 36, 4);
    let toc = 8 * 16;
    put16(&mut b, 42, toc as u16);
    let key_area = NODE_HEADER + toc;
    let val_end = bs - INFO;
    let (mut kpos, mut vpos) = (0usize, 0usize);
    let mut recs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    // entries in the root folder's parent (id 1), in hash order
    let mut entries: Vec<(u32, &str, u64)> = [("root", ROOT_DIR), ("private-dir", 3)].iter().map(|&(n, ino)| (name_hash(n, case_insensitive), n, ino)).collect();
    entries.sort_by_key(|e| e.0);
    for (hash, name, ino) in entries {
        let mut k = vec![0u8; 12];
        put64(&mut k, 0, T_DIR_REC << 60 | 1);
        put32(&mut k, 8, hash << 10 | (name.len() as u32 + 1));
        k.extend_from_slice(name.as_bytes());
        k.push(0);
        let mut v = vec![0u8; 18];
        put64(&mut v, 0, ino);
        put64(&mut v, 8, now);
        put16(&mut v, 16, 4); // a folder
        recs.push((k, v));
    }
    for (ino, name) in [(ROOT_DIR, "root"), (3, "private-dir")] {
        let mut k = vec![0u8; 8];
        put64(&mut k, 0, T_INODE << 60 | ino);
        let nl = name.len() + 1;
        let padded = nl.div_ceil(8) * 8;
        let mut v = vec![0u8; 92 + 4 + 4 + padded];
        put64(&mut v, 0, 1);
        put64(&mut v, 8, ino);
        for o in [16, 24, 32, 40] {
            put64(&mut v, o, now);
        }
        put64(&mut v, 48, 0x8000); // no resource fork
        put16(&mut v, 80, 0o040755);
        put16(&mut v, 92, 1);
        put16(&mut v, 94, padded as u16);
        v[96] = 4; // the name
        v[97] = 2;
        put16(&mut v, 98, nl as u16);
        v[100..100 + name.len()].copy_from_slice(name.as_bytes());
        recs.push((k, v));
    }
    for (i, (k, v)) in recs.iter().enumerate() {
        b[key_area + kpos..key_area + kpos + k.len()].copy_from_slice(k);
        vpos += v.len();
        b[val_end - vpos..val_end - vpos + v.len()].copy_from_slice(v);
        let t = NODE_HEADER + i * 8;
        put16(&mut b, t, kpos as u16);
        put16(&mut b, t + 2, k.len() as u16);
        put16(&mut b, t + 4, vpos as u16);
        put16(&mut b, t + 6, v.len() as u16);
        kpos += k.len();
    }
    put16(&mut b, 44, kpos as u16);
    put16(&mut b, 46, (bs - NODE_HEADER - toc - kpos - vpos - INFO) as u16);
    put16(&mut b, 48, 0xFFFF);
    put16(&mut b, 52, 0xFFFF);
    let i = bs - INFO;
    put32(&mut b, i, BTREE_KV_NONALIGNED);
    put32(&mut b, i + 4, bs as u32);
    put32(&mut b, i + 16, (12 + "private-dir".len() + 1) as u32);
    put32(&mut b, i + 20, (92 + 4 + 4 + 16) as u32);
    put64(&mut b, i + 24, 4);
    put64(&mut b, i + 32, 1);
    seal(&mut b, oid, 1, T_BTREE, T_FSTREE);
    b
}
