//! APFS (Macs since 2017): read-only. Self-contained like `fat.rs` so host tools can test it.
//!
//! The newest valid checkpoint (Fletcher-64 checked), the container's and each volume's object
//! maps, and each volume's file-system B-tree: folders, files and their extents, symlinks, hard
//! links, zlib-compressed files (decmpfs). A container with several volumes (Data, Preboot,
//! Recovery...) shows one folder per volume. FileVault-encrypted volumes and LZVN/LZFSE-compressed
//! files say why they can't be opened.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use alloc::format;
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
        let mut fs = Apfs { dev, bs, xid: 0, vols: Vec::new(), label: String::new() };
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
        fs.label = if fs.vols.len() == 1 { fs.vols[0].name.clone() } else { "APFS".into() };
        Ok(fs)
    }

    pub fn write_refusal(&self) -> Option<&str> {
        Some("GH.OS.T reads APFS (Mac) drives but doesn't write them yet.")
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
        let paddr = if v.physical_tree {
            oid
        } else {
            match self.omap_lookup(v.omap_root, oid)? {
                Some((_, flags)) if flags & 4 != 0 => return Err("this volume is encrypted with FileVault; GH.OS.T can't unlock it yet".into()),
                Some((p, _)) => p,
                None => return Err("corrupt APFS: object missing from the object map".into()),
            }
        };
        let b = self.block(paddr)?;
        if !valid(&b) {
            return Err(if v.encrypted { "this volume is encrypted with FileVault; GH.OS.T can't unlock it yet".to_string() } else { "corrupt APFS block (checksum)".to_string() });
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
        if v.encrypted {
            return Err("this volume is encrypted with FileVault; GH.OS.T can't unlock it yet".into());
        }
        if v.sealed {
            return Err("this is macOS's sealed system volume; GH.OS.T can list it but not open its files yet".into());
        }
        let mut out = vec![0u8; size as usize];
        for (k, val) in self.records(v, id, T_FILE_EXTENT)? {
            let logical = le64(&k, 8);
            if logical >= size {
                break;
            }
            let len = le64(&val, 0) & 0x00FF_FFFF_FFFF_FFFF;
            let phys = le64(&val, 8);
            if phys == 0 {
                continue; // sparse
            }
            let end = (logical + len).min(size);
            self.dev.read_at(phys * self.bs, &mut out[logical as usize..end as usize])?;
        }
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
            return self.decmpfs(&v, id, max as u64);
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
        if mode == 0xA000 || le32(&ino, 68) & 0x20 != 0 {
            // symlinks and compressed files: whole, then the range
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
        if v.encrypted {
            return Err("this volume is encrypted with FileVault; GH.OS.T can't unlock it yet".into());
        }
        if v.sealed {
            return Err("this is macOS's sealed system volume; GH.OS.T can list it but not open its files yet".into());
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        buf[..want].fill(0);
        let stream = le64(&ino, 8);
        for (k, val) in self.records(&v, stream, T_FILE_EXTENT)? {
            let logical = le64(&k, 8);
            let len = le64(&val, 0) & 0x00FF_FFFF_FFFF_FFFF;
            let phys = le64(&val, 8);
            let (a, b) = (logical.max(off), (logical + len).min(off + want as u64));
            if a >= b || phys == 0 {
                continue;
            }
            self.dev.read_at(phys * self.bs + (a - logical), &mut buf[(a - off) as usize..(b - off) as usize])?;
        }
        let _ = id;
        Ok(want)
    }

    fn decmpfs(&mut self, v: &Vol, id: u64, max: u64) -> Result<Vec<u8>, String> {
        let h = self.xattr(v, id, "com.apple.decmpfs")?.ok_or("compressed file without its header")?;
        if h.len() < 16 || &h[0..4] != b"fpmc" {
            return Err("corrupt compressed file header".into());
        }
        let ty = le32(&h, 4);
        let size = le64(&h, 8);
        let inflate = |b: &[u8]| -> Result<Vec<u8>, String> {
            if b.first().is_some_and(|&x| x & 0x0F == 0x0F) {
                return Ok(b[1..].to_vec());
            }
            miniz_oxide::inflate::decompress_to_vec_zlib(b).map_err(|_| "corrupt compressed file".to_string())
        };
        let mut out = match ty {
            3 => inflate(&h[16..])?,
            4 => {
                let r = self.xattr(v, id, "com.apple.ResourceFork")?.ok_or("compressed file without its data")?;
                if r.len() < 0x104 + 4 {
                    return Err("corrupt compressed file".into());
                }
                let base = u32::from_be_bytes([r[0], r[1], r[2], r[3]]) as usize + 4;
                let count = le32(&r, base) as usize;
                let mut out = Vec::new();
                for i in 0..count {
                    let e = base + 4 + i * 8;
                    if e + 8 > r.len() {
                        break;
                    }
                    let (off, len) = (le32(&r, e) as usize, le32(&r, e + 4) as usize);
                    if base + off + len > r.len() {
                        return Err("corrupt compressed file".into());
                    }
                    out.extend(inflate(&r[base + off..base + off + len])?);
                    if out.len() as u64 >= max {
                        break;
                    }
                }
                out
            }
            7 | 8 => return Err("this file is compressed with LZVN; GH.OS.T can't open it yet".into()),
            11 | 12 => return Err("this file is compressed with LZFSE; GH.OS.T can't open it yet".into()),
            t => return Err(format!("this file uses macOS compression type {t}; GH.OS.T can't open it yet")),
        };
        out.truncate(size.min(max) as usize);
        Ok(out)
    }
}
