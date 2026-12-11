//! HFS+ and HFSX (Macs before APFS, Mac-formatted USB drives, older Time Machine disks): read
//! and write. Self-contained like `fat.rs` so host tools can test it.
//!
//! Reading: the catalog and extents-overflow B-trees, file hard links, zlib-compressed files
//! (decmpfs). Names are stored decomposed and shown composed, as macOS does.
//! Writing: create, overwrite, mkdir, delete, rename and move. B-tree nodes are split and freed
//! as needed (index keys always the first key of their child), the allocation bitmap, counters
//! and both volume headers are kept right. GH.OS.T only writes a volume macOS unmounted
//! cleanly with an empty journal; like Linux, it marks the volume not-unmounted and
//! inconsistent while a change is under way, so macOS checks it if a change is ever cut short.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use super::hfsuni::{COMP, DECOMP, FOLD};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Wall clock for timestamps: Unix seconds (UTC).
pub type Now = fn() -> u64;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub cnid: u32,
}

fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn be64(d: &[u8], o: usize) -> u64 {
    (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64
}
fn put16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_be_bytes());
}
fn put32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put64(d: &mut [u8], o: usize, v: u64) {
    d[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

/// Seconds between 1904-01-01 and 1970-01-01.
const MAC_EPOCH: u64 = 2_082_844_800;

const ROOT_FOLDER: u32 = 2;
const EXTENTS_FILE: u32 = 3;
const CATALOG_FILE: u32 = 4;
const ATTRIBUTES_FILE: u32 = 8;
const FIRST_USER_CNID: u32 = 16;

const REC_FOLDER: u16 = 1;
const REC_FILE: u16 = 2;
const REC_FOLDER_THREAD: u16 = 3;
const REC_FILE_THREAD: u16 = 4;

const VOL_UNMOUNTED: u32 = 1 << 8;
const VOL_JOURNALED: u32 = 1 << 13;
const VOL_INCONSISTENT: u32 = 1 << 14;
const VOL_LOCKED: u32 = 1 << 15 | 1 << 7;
const VOL_CNIDS_REUSED: u32 = 1 << 12;

const LEAF: i8 = -1;
const INDEX: i8 = 0;
const HEADER: i8 = 1;
const MAP: i8 = 2;

const THREAD_EXISTS: u16 = 0x0002;
const HAS_FOLDER_COUNT: u16 = 0x0010;

// ---------------------------------------------------------------- names

fn decompose(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    for &c in units {
        if (0xAC00..=0xD7A3).contains(&c) {
            let s = (c - 0xAC00) as u32;
            out.push(0x1100 + (s / 588) as u16);
            out.push(0x1161 + ((s % 588) / 28) as u16);
            if s % 28 != 0 {
                out.push(0x11A7 + (s % 28) as u16);
            }
        } else if let Ok(i) = DECOMP.binary_search_by_key(&c, |e| e.0) {
            out.extend(DECOMP[i].1.iter().copied().filter(|&x| x != 0));
        } else {
            out.push(c);
        }
    }
    out
}

fn compose(units: &[u16]) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    for &c in units {
        if let Some(&last) = out.last() {
            // Hangul: L+V, LV+T
            if (0x1100..0x1113).contains(&last) && (0x1161..0x1176).contains(&c) {
                *out.last_mut().unwrap() = 0xAC00 + ((last - 0x1100) * 21 + (c - 0x1161)) * 28;
                continue;
            }
            if (0xAC00..=0xD7A3).contains(&last) && (last - 0xAC00) % 28 == 0 && (0x11A8..0x11C3).contains(&c) {
                *out.last_mut().unwrap() = last + (c - 0x11A7);
                continue;
            }
            if let Ok(i) = COMP.binary_search_by(|e| (e.0, e.1).cmp(&(last, c))) {
                *out.last_mut().unwrap() = COMP[i].2;
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// Apple's case folding (FastUnicodeCompare): 0 means "ignore this character".
fn fold(c: u16) -> u16 {
    if c < 0x100 {
        return match c {
            0 => 0xFFFF,
            0x41..=0x5A | 0xC0..=0xD6 | 0xD8..=0xDE => c + 32,
            _ => c,
        };
    }
    match FOLD.binary_search_by_key(&c, |e| e.0) {
        Ok(i) => FOLD[i].1,
        Err(_) => c,
    }
}

fn fast_unicode_compare(a: &[u16], b: &[u16]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    loop {
        let mut c1 = 0;
        while i < a.len() && c1 == 0 {
            c1 = fold(a[i]);
            i += 1;
        }
        let mut c2 = 0;
        while j < b.len() && c2 == 0 {
            c2 = fold(b[j]);
            j += 1;
        }
        if c1 != c2 {
            return c1.cmp(&c2);
        }
        if c1 == 0 {
            return Ordering::Equal;
        }
    }
}

/// A name as stored: decomposed, with '/' standing for the ':' macOS shows.
fn to_hfs(name: &str) -> Vec<u16> {
    let units: Vec<u16> = name.encode_utf16().map(|c| if c == b':' as u16 { b'/' as u16 } else { c }).collect();
    decompose(&units)
}

fn from_hfs(units: &[u16]) -> String {
    let c = compose(units);
    char::decode_utf16(c.iter().map(|&u| if u == b'/' as u16 { b':' as u16 } else { u })).map(|r| r.unwrap_or('\u{FFFD}')).collect()
}

// ---------------------------------------------------------------- forks

#[derive(Clone, Debug, Default)]
struct Fork {
    size: u64,
    clump: u32,
    blocks: u32,
    /// (start block, block count), the inline eight first, then any from the overflow file
    ext: Vec<(u32, u32)>,
}

fn parse_fork(d: &[u8]) -> Fork {
    let mut ext = Vec::new();
    for i in 0..8 {
        let (s, n) = (be32(d, 16 + i * 8), be32(d, 20 + i * 8));
        if n == 0 {
            break;
        }
        ext.push((s, n));
    }
    Fork { size: be64(d, 0), clump: be32(d, 8), blocks: be32(d, 12), ext }
}

fn put_fork(d: &mut [u8], f: &Fork) {
    put64(d, 0, f.size);
    put32(d, 8, f.clump);
    put32(d, 12, f.blocks);
    for i in 0..8 {
        let (s, n) = f.ext.get(i).copied().unwrap_or((0, 0));
        put32(d, 16 + i * 8, s);
        put32(d, 20 + i * 8, n);
    }
}

// ---------------------------------------------------------------- B-trees

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Catalog,
    Extents,
    Attributes,
}

#[derive(Clone, Debug)]
struct Tree {
    kind: Kind,
    file_id: u32,
    /// Where its fork lives in the volume header.
    vh_off: usize,
    fork: Fork,
    ns: usize,
    var_index_keys: bool,
    max_key: u16,
    binary: bool,
}

#[derive(Clone, Debug)]
struct NodeBuf {
    kind: i8,
    height: u8,
    flink: u32,
    blink: u32,
    recs: Vec<Vec<u8>>,
}

fn parse_node(b: &[u8]) -> Result<NodeBuf, String> {
    let ns = b.len();
    let n = be16(b, 10) as usize;
    if 14 + 2 * (n + 1) > ns {
        return Err("corrupt HFS+ B-tree node".into());
    }
    let off = |i: usize| be16(b, ns - 2 * (i + 1)) as usize;
    let mut recs = Vec::with_capacity(n);
    for i in 0..n {
        let (s, e) = (off(i), off(i + 1));
        if s < 14 || e < s || e > ns {
            return Err("corrupt HFS+ B-tree node".into());
        }
        recs.push(b[s..e].to_vec());
    }
    Ok(NodeBuf { kind: b[8] as i8, height: b[9], flink: be32(b, 0), blink: be32(b, 4), recs })
}

fn node_fits(n: &NodeBuf, ns: usize) -> bool {
    14 + n.recs.iter().map(|r| r.len()).sum::<usize>() + 2 * (n.recs.len() + 1) <= ns
}

fn build_node(n: &NodeBuf, ns: usize) -> Vec<u8> {
    let mut b = vec![0u8; ns];
    put32(&mut b, 0, n.flink);
    put32(&mut b, 4, n.blink);
    b[8] = n.kind as u8;
    b[9] = n.height;
    put16(&mut b, 10, n.recs.len() as u16);
    let mut p = 14;
    for (i, r) in n.recs.iter().enumerate() {
        put16(&mut b, ns - 2 * (i + 1), p as u16);
        b[p..p + r.len()].copy_from_slice(r);
        p += r.len();
    }
    put16(&mut b, ns - 2 * (n.recs.len() + 1), p as u16);
    b
}

fn key_of(rec: &[u8]) -> &[u8] {
    let kl = be16(rec, 0) as usize;
    &rec[..(2 + kl).min(rec.len())]
}

fn data_of(rec: &[u8]) -> &[u8] {
    let kl = be16(rec, 0) as usize;
    &rec[(2 + kl).min(rec.len())..]
}

fn cat_key(parent: u32, name: &[u16]) -> Vec<u8> {
    let mut k = vec![0u8; 8 + name.len() * 2];
    put16(&mut k, 0, (6 + name.len() * 2) as u16);
    put32(&mut k, 2, parent);
    put16(&mut k, 6, name.len() as u16);
    for (i, &c) in name.iter().enumerate() {
        put16(&mut k, 8 + i * 2, c);
    }
    k
}

fn cat_key_parts(k: &[u8]) -> (u32, Vec<u16>) {
    let n = (be16(k, 6) as usize).min((k.len().saturating_sub(8)) / 2);
    (be32(k, 2), (0..n).map(|i| be16(k, 8 + i * 2)).collect())
}

fn ext_key(fork: u8, file: u32, start: u32) -> Vec<u8> {
    let mut k = vec![0u8; 12];
    put16(&mut k, 0, 10);
    k[2] = fork;
    put32(&mut k, 4, file);
    put32(&mut k, 8, start);
    k
}

/// A B-tree file holding only its header node (and, for the catalog, one leaf with `leaf`).
fn new_tree(ns: usize, nodes: u32, max_key: u16, compare: u8, attrs: u32, leaf: Option<&NodeBuf>) -> Vec<u8> {
    let mut f = vec![0u8; ns * nodes as usize];
    let mut hr = vec![0u8; 106];
    let used = 1 + leaf.is_some() as u32;
    if leaf.is_some() {
        put16(&mut hr, 0, 1); // depth
        put32(&mut hr, 2, 1); // root
        put32(&mut hr, 6, leaf.map(|l| l.recs.len() as u32).unwrap_or(0));
        put32(&mut hr, 10, 1);
        put32(&mut hr, 14, 1);
    }
    put16(&mut hr, 18, ns as u16);
    put16(&mut hr, 20, max_key);
    put32(&mut hr, 22, nodes);
    put32(&mut hr, 26, nodes - used);
    put32(&mut hr, 32, (ns * 16) as u32);
    hr[37] = compare;
    put32(&mut hr, 38, attrs);
    // the map record fills the rest of the header node
    let map_len = ns - 14 - 106 - 128 - 8;
    let mut map = vec![0u8; map_len];
    for i in 0..used {
        map[(i / 8) as usize] |= 0x80 >> (i % 8);
    }
    let header = NodeBuf { kind: HEADER, height: 0, flink: 0, blink: 0, recs: vec![hr, vec![0u8; 128], map] };
    f[..ns].copy_from_slice(&build_node(&header, ns));
    if let Some(l) = leaf {
        f[ns..2 * ns].copy_from_slice(&build_node(l, ns));
    }
    f
}

/// Make an empty HFS+ volume (HFSX, case-sensitive, when asked) filling the device: no journal,
/// 4 KiB blocks, catalog, extents and attributes B-trees with 4 KiB nodes (they grow as needed).
pub fn format<D: ByteIo>(dev: &mut D, label: &str, now: Now, case_sensitive: bool) -> Result<(), String> {
    let size = dev.size();
    let bs: u64 = 4096;
    let total = size / bs;
    if total < 64 {
        return Err("too small for HFS+".into());
    }
    if total > u32::MAX as u64 {
        return Err("too large for HFS+ with 4 KiB blocks".into());
    }
    let ns = 4096usize;
    // the allocation bitmap, then the extents, catalog and attributes trees, scaled to the volume
    let alloc_blocks = total.div_ceil(8).div_ceil(bs);
    let ext_nodes = ((size / 4000).clamp(4 * 4096, 4 << 20) / ns as u64) as u32;
    let cat_nodes = ((size / 400).clamp(8 * 4096, 64 << 20) / ns as u64) as u32;
    let (a0, e0) = (1u64, 1 + alloc_blocks);
    let c0 = e0 + ext_nodes as u64;
    let t0 = c0 + cat_nodes as u64;
    let used = t0 + ext_nodes as u64; // blocks 0.. used-1, plus the last one
    if used + 1 > total {
        return Err("too small for HFS+".into());
    }
    let mac = ((now)() + MAC_EPOCH) as u32;
    let name = to_hfs(label);
    let name: Vec<u16> = if name.is_empty() { "Untitled".encode_utf16().collect() } else { name.into_iter().take(255).collect() };
    // the root folder (parent 1, the volume's name) and its thread (key: CNID 2, no name)
    let mut folder = vec![0u8; 88];
    put16(&mut folder, 0, REC_FOLDER);
    if case_sensitive {
        put16(&mut folder, 2, HAS_FOLDER_COUNT);
    }
    put32(&mut folder, 8, ROOT_FOLDER);
    for o in [12, 16, 20, 24] {
        put32(&mut folder, o, mac);
    }
    put16(&mut folder, 42, 0o40755);
    let mut rec = cat_key(1, &name);
    rec.extend(folder);
    let leaf = NodeBuf { kind: LEAF, height: 1, flink: 0, blink: 0, recs: vec![rec, HfsPlus::<D>::thread_rec(REC_FOLDER_THREAD, ROOT_FOLDER, 1, &name)] };
    let ext = new_tree(ns, ext_nodes, 10, 0, 0x2, None);
    let cat = new_tree(ns, cat_nodes, 516, if case_sensitive { 0xBC } else { 0xCF }, 0x2 | 0x4, Some(&leaf));
    let attrs = new_tree(ns, ext_nodes, 266, 0, 0x2 | 0x4, None);
    // allocation bitmap: the used blocks and the last one (alternate volume header)
    let mut bm = vec![0u8; (alloc_blocks * bs) as usize];
    for b in (0..used).chain(core::iter::once(total - 1)) {
        bm[(b / 8) as usize] |= 0x80 >> (b % 8);
    }
    dev.write_at(a0 * bs, &bm)?;
    dev.write_at(e0 * bs, &ext)?;
    dev.write_at(c0 * bs, &cat)?;
    dev.write_at(t0 * bs, &attrs)?;
    let mut vh = vec![0u8; 512];
    put16(&mut vh, 0, if case_sensitive { 0x4858 } else { 0x482B });
    put16(&mut vh, 2, if case_sensitive { 5 } else { 4 });
    put32(&mut vh, 4, VOL_UNMOUNTED);
    put32(&mut vh, 8, 0x3130_2E30); // "10.0"
    for o in [16, 20, 28] {
        put32(&mut vh, o, mac);
    }
    put32(&mut vh, 40, bs as u32);
    put32(&mut vh, 44, total as u32);
    put32(&mut vh, 48, (total - used - 1) as u32);
    put32(&mut vh, 52, used as u32);
    put32(&mut vh, 56, 65536);
    put32(&mut vh, 60, 65536);
    put32(&mut vh, 64, FIRST_USER_CNID);
    put64(&mut vh, 72, 1); // MacRoman
    let fork = |start: u64, blocks: u64| Fork { size: blocks * bs, clump: (blocks * bs) as u32, blocks: blocks as u32, ext: vec![(start as u32, blocks as u32)] };
    put_fork(&mut vh[112..192], &fork(a0, alloc_blocks));
    put_fork(&mut vh[192..272], &fork(e0, ext_nodes as u64));
    put_fork(&mut vh[272..352], &fork(c0, cat_nodes as u64));
    put_fork(&mut vh[352..432], &fork(t0, ext_nodes as u64));
    dev.write_at(0, &[0u8; 1024])?;
    dev.write_at(1024, &vh)?;
    dev.write_at(total * bs - 1024, &vh)?;
    dev.flush()
}

pub struct HfsPlus<D: ByteIo> {
    dev: D,
    vh: Vec<u8>,
    bs: u64,
    total_blocks: u32,
    catalog: Tree,
    extents: Tree,
    attributes: Option<Tree>,
    pub label: String,
    pub hfsx: bool,
    now: Now,
    refusal: Option<String>,
    pub read_only: bool,
    private_dir: Option<u32>,
    // writing
    chunks: BTreeMap<u64, (Vec<u8>, bool)>,
    broken: bool,
    /// Changes under way (files being written in pieces count until closed).
    changes: u32,
    /// Files being written in pieces: handle -> (path, block runs, size).
    pending: BTreeMap<u64, (String, Vec<(u32, u32)>, u64)>,
    next_handle: u64,
}

const CHUNK: u64 = 64 * 1024;

impl<D: ByteIo> HfsPlus<D> {
    /// Open read-only; `set_read_only(false)` asks for write access.
    pub fn open(mut dev: D, now: Now) -> Result<Self, String> {
        let mut vh = vec![0u8; 512];
        dev.read_at(1024, &mut vh)?;
        let sig = be16(&vh, 0);
        if sig != 0x482B && sig != 0x4858 {
            return Err("not an HFS+ volume".into());
        }
        let bs = be32(&vh, 40) as u64;
        if !(512..=1 << 20).contains(&bs) || !bs.is_power_of_two() {
            return Err("unsupported HFS+ block size".into());
        }
        let total_blocks = be32(&vh, 44);
        let dummy = Tree { kind: Kind::Extents, file_id: EXTENTS_FILE, vh_off: 192, fork: parse_fork(&vh[192..272]), ns: 512, var_index_keys: false, max_key: 10, binary: true };
        let mut fs = HfsPlus {
            dev,
            bs,
            total_blocks,
            catalog: dummy.clone(),
            extents: dummy,
            attributes: None,
            label: String::new(),
            hfsx: sig == 0x4858,
            now,
            refusal: None,
            read_only: true,
            private_dir: None,
            chunks: BTreeMap::new(),
            broken: false,
            changes: 0,
            pending: BTreeMap::new(),
            next_handle: 1,
            vh,
        };
        fs.extents = fs.load_tree(Kind::Extents, EXTENTS_FILE, 192)?;
        fs.catalog = fs.load_tree(Kind::Catalog, CATALOG_FILE, 272)?;
        if parse_fork(&fs.vh[352..432]).blocks > 0 {
            fs.attributes = Some(fs.load_tree(Kind::Attributes, ATTRIBUTES_FILE, 352)?);
        }
        // the volume name is the root folder's thread name
        if let Some(t) = fs.find(&fs.catalog.clone(), &cat_key(ROOT_FOLDER, &[]))? {
            let d = data_of(&t.1);
            if d.len() >= 10 {
                let n = (be16(d, 8) as usize).min((d.len() - 10) / 2);
                let u: Vec<u16> = (0..n).map(|i| be16(d, 10 + i * 2)).collect();
                fs.label = from_hfs(&u);
            }
        }
        let private: Vec<u16> = [0u16, 0, 0, 0].iter().copied().chain("HFS+ Private Data".encode_utf16()).collect();
        if let Some((_, r)) = fs.find(&fs.catalog.clone(), &cat_key(ROOT_FOLDER, &private))? {
            fs.private_dir = Some(be32(data_of(&r), 8));
        }
        fs.refusal = fs.check_writable();
        Ok(fs)
    }

    fn check_writable(&mut self) -> Option<String> {
        let a = be32(&self.vh, 4);
        if a & VOL_UNMOUNTED == 0 {
            return Some("This Mac drive wasn't ejected cleanly. Plug it into a Mac once (or run fsck.hfsplus), then GH.OS.T can write to it.".into());
        }
        if a & VOL_INCONSISTENT != 0 {
            return Some("macOS marked this drive as damaged. Repair it with Disk Utility's First Aid, then GH.OS.T can write to it.".into());
        }
        if a & VOL_LOCKED != 0 {
            return Some("This Mac drive is locked.".into());
        }
        if a & VOL_CNIDS_REUSED != 0 {
            return Some("This Mac drive has used up its file numbers once; GH.OS.T only reads it.".into());
        }
        if a & VOL_JOURNALED != 0 && !self.journal_empty() {
            return Some("This Mac drive's journal still has changes to replay. Plug it into a Mac once, then GH.OS.T can write to it.".into());
        }
        if self.catalog.fork.ext.len() > 8 || self.extents.fork.ext.len() > 8 {
            return Some("This Mac drive's catalog is too fragmented for GH.OS.T to change.".into());
        }
        None
    }

    fn journal_empty(&mut self) -> bool {
        let jib = be32(&self.vh, 12) as u64;
        if jib == 0 {
            return false;
        }
        let mut b = [0u8; 52];
        if self.dev.read_at(jib * self.bs, &mut b).is_err() {
            return false;
        }
        if be32(&b, 0) & 0x2 != 0 {
            return false; // journal on another device
        }
        if be32(&b, 0) & 0x4 != 0 {
            return true; // never initialised (macOS sets it up on first mount): nothing in it
        }
        let off = be64(&b, 0x24);
        let mut h = [0u8; 40];
        if self.dev.read_at(off, &mut h).is_err() {
            return false;
        }
        // the header is written in the Mac's byte order (endian field 0x12345678)
        let (magic, endian) = (u32::from_le_bytes([h[0], h[1], h[2], h[3]]), u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        let le = magic == 0x4A4E_4C78 && endian == 0x1234_5678;
        let be = be32(&h, 0) == 0x4A4E_4C78 && be32(&h, 4) == 0x1234_5678;
        let get = |o: usize| if le { u64::from_le_bytes(h[o..o + 8].try_into().unwrap()) } else { be64(&h, o) };
        (le || be) && get(8) == get(16)
    }

    /// Why this volume can't be written (None = it can).
    pub fn write_refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    pub fn set_read_only(&mut self, ro: bool) -> bool {
        self.read_only = ro || self.refusal.is_some();
        self.read_only == ro
    }

    // ------------------------------------------------------------ fork I/O

    /// All extents of a fork: the inline eight and any in the extents-overflow file.
    fn full_fork(&mut self, d: &[u8], file: u32, fork_type: u8) -> Result<Fork, String> {
        let mut f = parse_fork(d);
        let mut have: u32 = f.ext.iter().map(|e| e.1).sum();
        if f.ext.len() == 8 && have < f.blocks {
            let ext_tree = self.extents.clone();
            while have < f.blocks {
                let Some((_, r)) = self.find(&ext_tree, &ext_key(fork_type, file, have))? else {
                    return Err("corrupt HFS+: missing overflow extents".into());
                };
                let d = data_of(&r);
                let mut added = 0;
                for i in 0..8 {
                    let (s, n) = (be32(d, i * 8), be32(d, i * 8 + 4));
                    if n == 0 {
                        break;
                    }
                    f.ext.push((s, n));
                    added += n;
                }
                if added == 0 {
                    return Err("corrupt HFS+: empty overflow extent record".into());
                }
                have += added;
            }
        }
        Ok(f)
    }

    fn fork_offset(&self, f: &Fork, pos: u64) -> Result<(u64, u64), String> {
        let mut b = pos / self.bs;
        for &(s, n) in &f.ext {
            if b < n as u64 {
                let left = (n as u64 - b) * self.bs - pos % self.bs;
                return Ok(((s as u64 + b) * self.bs + pos % self.bs, left));
            }
            b -= n as u64;
        }
        Err("corrupt HFS+: read past a fork's extents".into())
    }

    fn read_fork(&mut self, f: &Fork, pos: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let (off, left) = self.fork_offset(f, pos + done as u64)?;
            let n = (left as usize).min(buf.len() - done);
            self.dev.read_at(off, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    fn write_fork(&mut self, f: &Fork, pos: u64, buf: &[u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let (off, left) = self.fork_offset(f, pos + done as u64)?;
            let n = (left as usize).min(buf.len() - done);
            self.put(off, &buf[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    // ------------------------------------------------------------ B-tree reading

    fn load_tree(&mut self, kind: Kind, file_id: u32, vh_off: usize) -> Result<Tree, String> {
        let fork = parse_fork(&self.vh[vh_off..vh_off + 80]);
        let mut t = Tree { kind, file_id, vh_off, fork, ns: 512, var_index_keys: false, max_key: 0, binary: true };
        if kind != Kind::Extents && t.fork.ext.len() == 8 {
            let d = self.vh[vh_off..vh_off + 80].to_vec();
            t.fork = self.full_fork(&d, file_id, 0)?;
        }
        let mut h = [0u8; 106];
        self.read_fork(&t.fork, 0, &mut h)?;
        if h[8] as i8 != HEADER {
            return Err("corrupt HFS+: bad B-tree header".into());
        }
        t.ns = be16(&h, 32) as usize;
        if !(512..=32768).contains(&t.ns) || !t.ns.is_power_of_two() {
            return Err("corrupt HFS+: bad B-tree node size".into());
        }
        t.max_key = be16(&h, 34);
        t.var_index_keys = be32(&h, 14 + 0x26) & 0x4 != 0;
        t.binary = match kind {
            Kind::Catalog => h[14 + 0x25] == 0xBC,
            _ => true,
        };
        Ok(t)
    }

    fn read_node(&mut self, t: &Tree, n: u32) -> Result<NodeBuf, String> {
        let mut b = vec![0u8; t.ns];
        self.read_fork(&t.fork, n as u64 * t.ns as u64, &mut b)?;
        parse_node(&b)
    }

    fn header(&mut self, t: &Tree) -> Result<NodeBuf, String> {
        self.read_node(t, 0)
    }

    fn cmp(&self, t: &Tree, a: &[u8], b: &[u8]) -> Ordering {
        match t.kind {
            Kind::Catalog => {
                let (pa, na) = cat_key_parts(a);
                let (pb, nb) = cat_key_parts(b);
                pa.cmp(&pb).then_with(|| if t.binary { na.cmp(&nb) } else { fast_unicode_compare(&na, &nb) })
            }
            Kind::Extents => {
                let (fa, fb) = (be32(a, 4), be32(b, 4));
                fa.cmp(&fb).then(a[2].cmp(&b[2])).then(be32(a, 8).cmp(&be32(b, 8)))
            }
            Kind::Attributes => {
                let name = |k: &[u8]| -> Vec<u16> {
                    let n = (be16(k, 12) as usize).min((k.len().saturating_sub(14)) / 2);
                    (0..n).map(|i| be16(k, 14 + i * 2)).collect()
                };
                be32(a, 4).cmp(&be32(b, 4)).then_with(|| name(a).cmp(&name(b))).then(be32(a, 8).cmp(&be32(b, 8)))
            }
        }
    }

    /// The path from the root to the leaf where `key` is or would go: (node, record index).
    fn descend(&mut self, t: &Tree, key: &[u8]) -> Result<Vec<(u32, usize)>, String> {
        let h = self.header(t)?;
        let hr = &h.recs[0];
        let mut n = be32(hr, 2);
        let mut path = Vec::new();
        if n == 0 {
            return Ok(path);
        }
        for _ in 0..64 {
            let node = self.read_node(t, n)?;
            if node.kind == LEAF {
                let pos = node.recs.iter().position(|r| self.cmp(t, key_of(r), key) != Ordering::Less).unwrap_or(node.recs.len());
                path.push((n, pos));
                return Ok(path);
            }
            if node.kind != INDEX || node.recs.is_empty() {
                return Err("corrupt HFS+ B-tree".into());
            }
            let mut i = 0;
            for (k, r) in node.recs.iter().enumerate() {
                if self.cmp(t, key_of(r), key) != Ordering::Greater {
                    i = k;
                } else {
                    break;
                }
            }
            path.push((n, i));
            let d = data_of(&node.recs[i]);
            if d.len() < 4 {
                return Err("corrupt HFS+ index record".into());
            }
            n = be32(d, 0);
        }
        Err("corrupt HFS+ B-tree (too deep)".into())
    }

    fn find(&mut self, t: &Tree, key: &[u8]) -> Result<Option<(Vec<(u32, usize)>, Vec<u8>)>, String> {
        let path = self.descend(t, key)?;
        let Some(&(n, pos)) = path.last() else { return Ok(None) };
        let node = self.read_node(t, n)?;
        match node.recs.get(pos) {
            Some(r) if self.cmp(t, key_of(r), key) == Ordering::Equal => Ok(Some((path, r.clone()))),
            _ => Ok(None),
        }
    }

    /// Leaf records from `key` on while `keep` says so.
    fn scan(&mut self, t: &Tree, key: &[u8], keep: impl Fn(&[u8]) -> bool) -> Result<Vec<Vec<u8>>, String> {
        let path = self.descend(t, key)?;
        let Some(&(mut n, mut pos)) = path.last() else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        for _ in 0..1 << 24 {
            let node = self.read_node(t, n)?;
            while pos < node.recs.len() {
                if !keep(key_of(&node.recs[pos])) {
                    return Ok(out);
                }
                out.push(node.recs[pos].clone());
                pos += 1;
            }
            if node.flink == 0 {
                break;
            }
            n = node.flink;
            pos = 0;
        }
        Ok(out)
    }

    // ------------------------------------------------------------ catalog reading

    fn lookup(&mut self, path: &str) -> Result<(u32, Option<Vec<u8>>), String> {
        // (folder or file CNID, its catalog record; None for the root)
        let mut cnid = ROOT_FOLDER;
        let mut rec: Option<Vec<u8>> = None;
        let cat = self.catalog.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if let Some(r) = &rec {
                if be16(data_of(r), 0) != REC_FOLDER {
                    return Err("not a directory".into());
                }
            }
            let (_, r) = self.find(&cat, &cat_key(cnid, &to_hfs(part)))?.ok_or_else(|| "not found".to_string())?;
            let d = data_of(&r);
            cnid = be32(d, 8);
            rec = Some(r);
        }
        Ok((cnid, rec))
    }

    fn entry_of(&mut self, rec: &[u8]) -> Option<Entry> {
        let (_, name) = cat_key_parts(key_of(rec));
        let d = data_of(rec);
        match be16(d, 0) {
            REC_FOLDER => Some(Entry { name: from_hfs(&name), is_dir: true, size: 0, mtime: (be32(d, 16) as u64).saturating_sub(MAC_EPOCH), cnid: be32(d, 8) }),
            REC_FILE => {
                let mut size = be64(d, 88);
                if let Some(ino) = self.link_target(d) {
                    size = ino.1;
                } else if d[41] & 0x20 != 0 {
                    size = self.compressed_size(be32(d, 8)).unwrap_or(size);
                }
                Some(Entry { name: from_hfs(&name), is_dir: false, size, mtime: (be32(d, 16) as u64).saturating_sub(MAC_EPOCH), cnid: be32(d, 8) })
            }
            _ => None,
        }
    }

    /// A hard link file ('hlnk'/'hfs+'): the CNID and size of the file it stands for.
    fn link_target(&mut self, d: &[u8]) -> Option<(Vec<u8>, u64)> {
        if be32(d, 48) != 0x686C_6E6B || be32(d, 52) != 0x6866_732B {
            return None;
        }
        let dir = self.private_dir?;
        let name: Vec<u16> = format!("iNode{}", be32(d, 44)).encode_utf16().collect();
        let cat = self.catalog.clone();
        let (_, r) = self.find(&cat, &cat_key(dir, &name)).ok()??;
        let rd = data_of(&r).to_vec();
        let size = be64(&rd, 88);
        Some((rd, size))
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let (cnid, rec) = self.lookup(path)?;
        if rec.as_ref().is_some_and(|r| be16(data_of(r), 0) != REC_FOLDER) {
            return Err("not a directory".into());
        }
        let cat = self.catalog.clone();
        let recs = self.scan(&cat, &cat_key(cnid, &[]), |k| be32(k, 2) == cnid)?;
        let mut out = Vec::new();
        for r in recs {
            let (_, name) = cat_key_parts(key_of(&r));
            // macOS's own hidden metadata folders
            if cnid == ROOT_FOLDER && (name.first() == Some(&0) || from_hfs(&name) == ".HFS+ Private Directory Data\r" || from_hfs(&name) == ".journal" || from_hfs(&name) == ".journal_info_block") {
                continue;
            }
            if let Some(e) = self.entry_of(&r) {
                out.push(e);
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let (cnid, rec) = self.lookup(path)?;
        match rec {
            None => Ok(Entry { name: String::new(), is_dir: true, size: 0, mtime: 0, cnid }),
            Some(r) => self.entry_of(&r).ok_or_else(|| "not found".to_string()),
        }
    }

    fn file_data(&mut self, d: &[u8], max: u64) -> Result<Vec<u8>, String> {
        let (d, cnid) = match self.link_target(d) {
            Some((t, _)) => {
                let c = be32(&t, 8);
                (t, c)
            }
            None => (d.to_vec(), be32(d, 8)),
        };
        if d[41] & 0x20 != 0 {
            return self.decmpfs(cnid, max);
        }
        let fork = self.full_fork(&d[88..168], cnid, 0)?;
        let size = fork.size.min(max);
        if size > 1 << 31 {
            return Err("file too large to open in one piece yet".into());
        }
        let mut out = vec![0u8; size as usize];
        self.read_fork(&fork, 0, &mut out)?;
        Ok(out)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let (_, rec) = self.lookup(path)?;
        let r = rec.ok_or("is a directory")?;
        let d = data_of(&r).to_vec();
        if be16(&d, 0) != REC_FILE {
            return Err("is a directory".into());
        }
        self.file_data(&d, max as u64)
    }

    // ------------------------------------------------------------ compressed files

    fn attr_key(file: u32, name: &str) -> Vec<u8> {
        let u: Vec<u16> = name.encode_utf16().collect();
        let mut k = vec![0u8; 14 + u.len() * 2];
        put16(&mut k, 0, (12 + u.len() * 2) as u16);
        put32(&mut k, 4, file);
        put16(&mut k, 12, u.len() as u16);
        for (i, &c) in u.iter().enumerate() {
            put16(&mut k, 14 + i * 2, c);
        }
        k
    }

    /// An extended attribute's value (inline or in its own fork).
    fn xattr(&mut self, file: u32, name: &str) -> Result<Option<Vec<u8>>, String> {
        let Some(t) = self.attributes.clone() else { return Ok(None) };
        let Some((_, r)) = self.find(&t, &Self::attr_key(file, name))? else { return Ok(None) };
        let d = data_of(&r).to_vec();
        match be32(&d, 0) {
            0x10 => {
                let n = be32(&d, 12) as usize;
                Ok(Some(d[16..(16 + n).min(d.len())].to_vec()))
            }
            0x20 => {
                let f = parse_fork(&d[8..88]);
                if f.size > 1 << 30 {
                    return Err("extended attribute too large".into());
                }
                let mut out = vec![0u8; f.size as usize];
                let mut fork = f;
                // more extents in attribute extent records
                let have: u32 = fork.ext.iter().map(|e| e.1).sum();
                if have < fork.blocks {
                    let recs = self.scan(&t, &Self::attr_key(file, name), |k| be32(k, 4) == file)?;
                    for r in recs.iter().skip(1) {
                        let x = data_of(r);
                        if be32(x, 0) != 0x30 {
                            continue;
                        }
                        for i in 0..8 {
                            let (s, n) = (be32(x, 8 + i * 8), be32(x, 12 + i * 8));
                            if n > 0 {
                                fork.ext.push((s, n));
                            }
                        }
                    }
                }
                self.read_fork(&fork, 0, &mut out)?;
                Ok(Some(out))
            }
            _ => Ok(None),
        }
    }

    fn compressed_size(&mut self, cnid: u32) -> Option<u64> {
        let h = self.xattr(cnid, "com.apple.decmpfs").ok()??;
        (h.len() >= 16 && &h[0..4] == b"fpmc").then(|| u64::from_le_bytes(h[8..16].try_into().unwrap()))
    }

    /// A file compressed by macOS (decmpfs): zlib, inline or in the resource fork.
    fn decmpfs(&mut self, cnid: u32, max: u64) -> Result<Vec<u8>, String> {
        let h = self.xattr(cnid, "com.apple.decmpfs")?.ok_or("compressed file without its header")?;
        if h.len() < 16 || &h[0..4] != b"fpmc" {
            return Err("corrupt compressed file header".into());
        }
        let ty = u32::from_le_bytes(h[4..8].try_into().unwrap());
        let size = u64::from_le_bytes(h[8..16].try_into().unwrap());
        if size > 1 << 31 {
            return Err("file too large to open in one piece yet".into());
        }
        let inflate = |b: &[u8]| -> Result<Vec<u8>, String> {
            if b.first().is_some_and(|&x| x & 0x0F == 0x0F) {
                return Ok(b[1..].to_vec()); // stored, not compressed
            }
            miniz_oxide::inflate::decompress_to_vec_zlib(b).map_err(|_| "corrupt compressed file".to_string())
        };
        let mut out = match ty {
            3 => inflate(&h[16..])?,
            4 => {
                let rsrc = self.xattr(cnid, "com.apple.ResourceFork")?.ok_or("compressed file without its data")?;
                if rsrc.len() < 0x104 + 4 {
                    return Err("corrupt compressed file".into());
                }
                let data_off = be32(&rsrc, 0) as usize;
                let base = data_off + 4;
                let count = u32::from_le_bytes(rsrc[base..base + 4].try_into().unwrap()) as usize;
                let mut out = Vec::with_capacity(size as usize);
                for i in 0..count {
                    let e = base + 4 + i * 8;
                    if e + 8 > rsrc.len() {
                        break;
                    }
                    let off = u32::from_le_bytes(rsrc[e..e + 4].try_into().unwrap()) as usize;
                    let len = u32::from_le_bytes(rsrc[e + 4..e + 8].try_into().unwrap()) as usize;
                    let s = base + off;
                    if s + len > rsrc.len() {
                        return Err("corrupt compressed file".into());
                    }
                    out.extend(inflate(&rsrc[s..s + len])?);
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

    // ------------------------------------------------------------ writing: plumbing

    fn put(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        self.dev.write_at(off, data).inspect_err(|_| self.broken = true)
    }

    fn write_vh(&mut self) -> Result<(), String> {
        let v = self.vh.clone();
        self.put(1024, &v)?;
        // the alternate header, 1024 bytes before the end
        let alt = self.total_blocks as u64 * self.bs - 1024;
        self.put(alt, &v)
    }

    fn begin(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        self.changes += 1;
        if self.changes > 1 {
            return Ok(());
        }
        self.broken = false;
        let a = be32(&self.vh, 4);
        put32(&mut self.vh, 4, (a & !VOL_UNMOUNTED) | VOL_INCONSISTENT);
        self.write_vh()?;
        self.dev.flush()
    }

    fn finish(&mut self, r: Result<(), String>) -> Result<(), String> {
        let tail = (|| {
            let alloc = parse_fork(&self.vh[112..192]);
            let dirty: Vec<u64> = self.chunks.iter().filter(|(_, (_, d))| *d).map(|(k, _)| *k).collect();
            for k in dirty {
                let data = self.chunks[&k].0.clone();
                self.write_fork(&alloc, k * CHUNK, &data)?;
                self.chunks.get_mut(&k).unwrap().1 = false;
            }
            for t in [self.catalog.clone(), self.extents.clone()].into_iter().chain(self.attributes.clone()) {
                if t.fork.ext.len() <= 8 {
                    put_fork(&mut self.vh[t.vh_off..t.vh_off + 80], &t.fork);
                }
            }
            let now = ((self.now)() + MAC_EPOCH) as u32;
            put32(&mut self.vh, 20, now);
            let wc = be32(&self.vh, 68);
            put32(&mut self.vh, 68, wc.wrapping_add(1));
            self.write_vh()?;
            self.dev.flush()?;
            self.changes = self.changes.saturating_sub(1);
            if self.changes == 0 && !self.broken {
                let a = be32(&self.vh, 4);
                put32(&mut self.vh, 4, (a | VOL_UNMOUNTED) & !VOL_INCONSISTENT);
                self.write_vh()?;
                self.dev.flush()?;
            }
            Ok(())
        })();
        r.and(tail)
    }

    // ------------------------------------------------------------ writing: blocks

    fn chunk(&mut self, k: u64) -> Result<&mut Vec<u8>, String> {
        if !self.chunks.contains_key(&k) {
            let alloc = parse_fork(&self.vh[112..192]);
            let total = (self.total_blocks as u64).div_ceil(8);
            let start = k * CHUNK;
            let n = (total - start).min(CHUNK) as usize;
            let mut b = vec![0u8; n];
            self.read_fork(&alloc, start, &mut b)?;
            self.chunks.insert(k, (b, false));
        }
        Ok(&mut self.chunks.get_mut(&k).unwrap().0)
    }

    fn used(&mut self, b: u64) -> Result<bool, String> {
        let k = b / 8 / CHUNK;
        let i = (b / 8 % CHUNK) as usize;
        Ok(self.chunk(k)?[i] & (0x80 >> (b % 8)) != 0)
    }

    fn mark(&mut self, start: u64, n: u64, used: bool) -> Result<(), String> {
        let mut changed: i64 = 0;
        for b in start..start + n {
            let k = b / 8 / CHUNK;
            let i = (b / 8 % CHUNK) as usize;
            let c = self.chunk(k)?;
            let m = 0x80 >> (b % 8);
            if (c[i] & m != 0) != used {
                c[i] ^= m;
                changed += 1;
            }
            self.chunks.get_mut(&k).unwrap().1 = true;
        }
        let free = be32(&self.vh, 48) as i64 + if used { -changed } else { changed };
        put32(&mut self.vh, 48, free.max(0) as u32);
        Ok(())
    }

    /// n blocks: one run if possible, otherwise pieces, from nextAllocation on.
    fn alloc(&mut self, n: u64, near: Option<u64>) -> Result<Vec<(u32, u32)>, String> {
        if n == 0 {
            return Ok(Vec::new());
        }
        if (be32(&self.vh, 48) as u64) < n {
            return Err("disk full".into());
        }
        let total = self.total_blocks as u64;
        let start = near.unwrap_or(be32(&self.vh, 52) as u64) % total;
        for whole in [true, false] {
            let mut got: Vec<(u32, u32)> = Vec::new();
            let mut left = n;
            let mut b = start;
            let mut scanned = 0;
            while scanned < total && left > 0 {
                if b % 8 == 0 && b + 8 <= total && self.chunk(b / 8 / CHUNK)?[(b / 8 % CHUNK) as usize] == 0xFF {
                    b = (b + 8) % total;
                    scanned += 8;
                    continue;
                }
                if !self.used(b)? {
                    let s = b;
                    let mut len = 0;
                    while b < total && len < left && !self.used(b)? {
                        len += 1;
                        b += 1;
                    }
                    scanned += len;
                    if whole {
                        if len >= n {
                            got.push((s as u32, n as u32));
                            left = 0;
                            break;
                        }
                    } else {
                        got.push((s as u32, len as u32));
                        left -= len;
                    }
                    if b >= total {
                        b = 0;
                    }
                    continue;
                }
                b = (b + 1) % total;
                scanned += 1;
            }
            if left == 0 {
                for &(s, l) in &got {
                    self.mark(s as u64, l as u64, true)?;
                }
                let next = got.last().map(|&(s, l)| s + l).unwrap_or(0);
                put32(&mut self.vh, 52, next % self.total_blocks);
                return Ok(got);
            }
        }
        Err("disk full".into())
    }

    fn free_ext(&mut self, ext: &[(u32, u32)]) -> Result<(), String> {
        for &(s, n) in ext {
            if n > 0 && (s as u64 + n as u64) <= self.total_blocks as u64 {
                self.mark(s as u64, n as u64, false)?;
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ writing: B-trees

    fn write_node(&mut self, t: &Tree, n: u32, node: &NodeBuf) -> Result<(), String> {
        let b = build_node(node, t.ns);
        self.write_fork(&t.fork, n as u64 * t.ns as u64, &b)
    }

    fn header_get(&mut self, t: &Tree) -> Result<(NodeBuf, Vec<u8>), String> {
        let h = self.header(t)?;
        let r = h.recs.first().cloned().ok_or("corrupt HFS+ B-tree header")?;
        Ok((h, r))
    }

    fn header_put(&mut self, t: &Tree, mut h: NodeBuf, rec: Vec<u8>) -> Result<(), String> {
        h.recs[0] = rec;
        self.write_node(t, 0, &h)
    }

    /// Bits of the node map: in the header node's map record, then in map nodes.
    fn map_nodes(&mut self, t: &Tree) -> Result<Vec<(u32, usize)>, String> {
        // (node holding map bits, its map record index)
        let mut out = vec![(0u32, 2usize)];
        let mut n = self.header(t)?.flink;
        let mut guard = 0;
        while n != 0 && guard < 4096 {
            out.push((n, 0));
            n = self.read_node(t, n)?.flink;
            guard += 1;
        }
        Ok(out)
    }

    fn alloc_node(&mut self, t: &mut Tree) -> Result<u32, String> {
        for _ in 0..2 {
            let (h, hr) = self.header_get(t)?;
            let total = be32(&hr, 22);
            let mut base = 0u32;
            for (mn, ri) in self.map_nodes(t)? {
                let mut node = if mn == 0 { h.clone() } else { self.read_node(t, mn)? };
                let Some(map) = node.recs.get_mut(ri) else { continue };
                let bits = (map.len() * 8) as u32;
                let found = (0..bits).find(|&i| base + i < total && map[(i / 8) as usize] & (0x80 >> (i % 8)) == 0);
                if let Some(i) = found {
                    map[(i / 8) as usize] |= 0x80 >> (i % 8);
                    let n = base + i;
                    if mn == 0 {
                        let mut hr2 = node.recs[0].clone();
                        let v = be32(&hr2, 26).saturating_sub(1);
                        put32(&mut hr2, 26, v);
                        node.recs[0] = hr2;
                        self.write_node(t, 0, &node)?;
                    } else {
                        self.write_node(t, mn, &node)?;
                        let (h, mut hr) = self.header_get(t)?;
                        let v = be32(&hr, 26).saturating_sub(1);
                        put32(&mut hr, 26, v);
                        self.header_put(t, h, hr)?;
                    }
                    return Ok(n);
                }
                base += bits;
            }
            self.grow_tree(t)?;
        }
        Err("B-tree full".into())
    }

    fn free_node(&mut self, t: &mut Tree, n: u32) -> Result<(), String> {
        let mut base = 0u32;
        for (mn, ri) in self.map_nodes(t)? {
            let mut node = self.read_node(t, mn)?;
            let Some(map) = node.recs.get_mut(ri) else { continue };
            let bits = (map.len() * 8) as u32;
            if n < base + bits {
                let i = n - base;
                map[(i / 8) as usize] &= !(0x80 >> (i % 8));
                if mn == 0 {
                    let mut hr = node.recs[0].clone();
                    let v = be32(&hr, 26) + 1;
                    put32(&mut hr, 26, v);
                    node.recs[0] = hr;
                    self.write_node(t, 0, &node)?;
                } else {
                    self.write_node(t, mn, &node)?;
                    let (h, mut hr) = self.header_get(t)?;
                    let v = be32(&hr, 26) + 1;
                    put32(&mut hr, 26, v);
                    self.header_put(t, h, hr)?;
                }
                // a freed node is zeroed, as macOS leaves them
                let z = vec![0u8; t.ns];
                return self.write_fork(&t.fork.clone(), n as u64 * t.ns as u64, &z);
            }
            base += bits;
        }
        Err("internal error: node outside the map".into())
    }

    /// Give a B-tree file one more clump of nodes.
    fn grow_tree(&mut self, t: &mut Tree) -> Result<(), String> {
        let (h, mut hr) = self.header_get(t)?;
        let total = be32(&hr, 22);
        let clump = (be32(&hr, 32) as u64).max(t.ns as u64 * 16);
        let blocks = clump.div_ceil(self.bs);
        let add_nodes = (blocks * self.bs / t.ns as u64) as u32;
        // the map must reach the new nodes
        let mut bits = 0u32;
        for (mn, ri) in self.map_nodes(t)? {
            let node = if mn == 0 { h.clone() } else { self.read_node(t, mn)? };
            bits += node.recs.get(ri).map(|m| (m.len() * 8) as u32).unwrap_or(0);
        }
        if total + add_nodes > bits {
            return Err("this Mac drive's catalog is too big for GH.OS.T to grow".into());
        }
        let near = t.fork.ext.last().map(|&(s, n)| (s + n) as u64);
        let pieces = self.alloc(blocks, near)?;
        for &(s, n) in &pieces {
            match t.fork.ext.last_mut() {
                Some(l) if l.0 + l.1 == s => l.1 += n,
                _ => t.fork.ext.push((s, n)),
            }
            let z = vec![0u8; (n as u64 * self.bs) as usize];
            self.put(s as u64 * self.bs, &z)?;
        }
        if t.fork.ext.len() > 8 {
            return Err("this Mac drive's catalog is too fragmented for GH.OS.T to grow".into());
        }
        t.fork.blocks += blocks as u32;
        t.fork.size += blocks * self.bs;
        put32(&mut hr, 22, total + add_nodes);
        let v = be32(&hr, 26) + add_nodes;
        put32(&mut hr, 26, v);
        self.header_put(t, h, hr)?;
        self.store_tree(t);
        put_fork(&mut self.vh[t.vh_off..t.vh_off + 80], &t.fork);
        Ok(())
    }

    fn store_tree(&mut self, t: &Tree) {
        match t.kind {
            Kind::Catalog => self.catalog = t.clone(),
            Kind::Extents => self.extents = t.clone(),
            Kind::Attributes => self.attributes = Some(t.clone()),
        }
    }

    fn index_rec(&self, t: &Tree, first_key: &[u8], child: u32) -> Vec<u8> {
        let mut k = first_key.to_vec();
        if !t.var_index_keys {
            k.resize(2 + t.max_key as usize, 0);
            put16(&mut k, 0, t.max_key);
        }
        k.extend_from_slice(&child.to_be_bytes());
        k
    }

    fn leaf_count(&mut self, t: &Tree, delta: i32) -> Result<(), String> {
        let (h, mut hr) = self.header_get(t)?;
        let v = (be32(&hr, 6) as i64 + delta as i64).max(0) as u32;
        put32(&mut hr, 6, v);
        self.header_put(t, h, hr)
    }

    /// Insert (or, with `replace`, overwrite) a record at path level `lv`, position `pos`;
    /// splits nodes and keeps parent keys right on the way up.
    fn put_rec(&mut self, t: &mut Tree, path: &mut Vec<(u32, usize)>, lv: usize, pos: usize, rec: Vec<u8>, replace: bool) -> Result<(), String> {
        let n = path[lv].0;
        let mut node = self.read_node(t, n)?;
        if replace {
            node.recs[pos] = rec;
        } else {
            node.recs.insert(pos, rec);
        }
        if node_fits(&node, t.ns) {
            self.write_node(t, n, &node)?;
            if pos == 0 && lv > 0 {
                let k = key_of(&node.recs[0]).to_vec();
                self.fix_key(t, path, lv - 1, &k)?;
            }
            return Ok(());
        }
        // split: the right half moves to a new node
        let m = self.alloc_node(t)?;
        let total: usize = node.recs.iter().map(|r| r.len() + 2).sum();
        let mut acc = 0;
        let mut cut = node.recs.len() / 2;
        for (i, r) in node.recs.iter().enumerate() {
            acc += r.len() + 2;
            if acc * 2 >= total {
                cut = (i + 1).clamp(1, node.recs.len() - 1);
                break;
            }
        }
        let right_recs = node.recs.split_off(cut);
        let right = NodeBuf { kind: node.kind, height: node.height, flink: node.flink, blink: n, recs: right_recs };
        node.flink = m;
        if right.flink != 0 {
            let mut nx = self.read_node(t, right.flink)?;
            nx.blink = m;
            self.write_node(t, right.flink, &nx)?;
        } else if node.kind == LEAF {
            let (h, mut hr) = self.header_get(t)?;
            put32(&mut hr, 14, m);
            self.header_put(t, h, hr)?;
        }
        if !node_fits(&node, t.ns) || !node_fits(&right, t.ns) {
            return Err("internal error: B-tree record too large".into());
        }
        self.write_node(t, n, &node)?;
        self.write_node(t, m, &right)?;
        let left_key = key_of(&node.recs[0]).to_vec();
        let right_key = key_of(&right.recs[0]).to_vec();
        if lv == 0 {
            // the root split: a new root above both
            let r = self.alloc_node(t)?;
            let root = NodeBuf { kind: INDEX, height: node.height + 1, flink: 0, blink: 0, recs: vec![self.index_rec(t, &left_key, n), self.index_rec(t, &right_key, m)] };
            self.write_node(t, r, &root)?;
            let (h, mut hr) = self.header_get(t)?;
            let v = be16(&hr, 0) + 1;
            put16(&mut hr, 0, v);
            put32(&mut hr, 2, r);
            self.header_put(t, h, hr)?;
            return Ok(());
        }
        let ppos = path[lv - 1].1;
        if pos == 0 {
            self.fix_key(t, path, lv - 1, &left_key)?;
        }
        let rec = self.index_rec(t, &right_key, m);
        // the parent may itself split: re-find its path from the root
        let mut ppath = self.descend_to(t, &right_key, node.height + 1)?;
        let plv = ppath.len() - 1;
        let at = ppath[plv].1 + 1;
        let _ = ppos;
        self.put_rec(t, &mut ppath, plv, at, rec, false)
    }

    /// The path down to the index node at `height` covering `key`.
    fn descend_to(&mut self, t: &Tree, key: &[u8], height: u8) -> Result<Vec<(u32, usize)>, String> {
        let full = self.descend(t, key)?;
        let mut out = Vec::new();
        for (n, i) in full {
            let node = self.read_node(t, n)?;
            out.push((n, i));
            if node.height == height {
                return Ok(out);
            }
        }
        Err("internal error: B-tree level not found".into())
    }

    /// The first key of the child at path[lv] changed: put it in the parent's index record.
    fn fix_key(&mut self, t: &mut Tree, path: &mut Vec<(u32, usize)>, lv: usize, key: &[u8]) -> Result<(), String> {
        let (n, i) = path[lv];
        let node = self.read_node(t, n)?;
        let Some(old) = node.recs.get(i) else { return Ok(()) };
        if key_of(old) == key {
            return Ok(());
        }
        let child = be32(data_of(old), 0);
        let rec = self.index_rec(t, key, child);
        self.put_rec(t, path, lv, i, rec, true)
    }

    fn insert(&mut self, t: &mut Tree, rec: Vec<u8>) -> Result<(), String> {
        let key = key_of(&rec).to_vec();
        let mut path = self.descend(t, &key)?;
        if path.is_empty() {
            // an empty tree gets its first leaf
            let n = self.alloc_node(t)?;
            let leaf = NodeBuf { kind: LEAF, height: 1, flink: 0, blink: 0, recs: vec![rec] };
            self.write_node(t, n, &leaf)?;
            let (h, mut hr) = self.header_get(t)?;
            put16(&mut hr, 0, 1);
            put32(&mut hr, 2, n);
            put32(&mut hr, 6, 1);
            put32(&mut hr, 10, n);
            put32(&mut hr, 14, n);
            self.header_put(t, h, hr)?;
            self.store_tree(t);
            return Ok(());
        }
        let lv = path.len() - 1;
        let pos = path[lv].1;
        let node = self.read_node(t, path[lv].0)?;
        if node.recs.get(pos).is_some_and(|r| self.cmp(t, key_of(r), &key) == Ordering::Equal) {
            return Err("already exists".into());
        }
        self.put_rec(t, &mut path, lv, pos, rec, false)?;
        self.leaf_count(t, 1)?;
        self.store_tree(t);
        Ok(())
    }

    /// Replace a leaf record's data (same key).
    fn update(&mut self, t: &mut Tree, rec: Vec<u8>) -> Result<(), String> {
        let key = key_of(&rec).to_vec();
        let Some((mut path, _)) = self.find(t, &key)? else { return Err("not found".into()) };
        let lv = path.len() - 1;
        let pos = path[lv].1;
        self.put_rec(t, &mut path, lv, pos, rec, true)?;
        self.store_tree(t);
        Ok(())
    }

    fn delete(&mut self, t: &mut Tree, key: &[u8]) -> Result<(), String> {
        let Some((mut path, _)) = self.find(t, key)? else { return Err("not found".into()) };
        let lv = path.len() - 1;
        let pos = path[lv].1;
        self.del_rec(t, &mut path, lv, pos)?;
        self.leaf_count(t, -1)?;
        // a root index node with one child gives way to that child
        loop {
            let (h, hr) = self.header_get(t)?;
            let root = be32(&hr, 2);
            if root == 0 {
                break;
            }
            let rn = self.read_node(t, root)?;
            if rn.kind != INDEX || rn.recs.len() != 1 {
                break;
            }
            let child = be32(data_of(&rn.recs[0]), 0);
            let mut hr = hr;
            put32(&mut hr, 2, child);
            let v = be16(&hr, 0).saturating_sub(1);
            put16(&mut hr, 0, v);
            self.header_put(t, h, hr)?;
            self.free_node(t, root)?;
        }
        self.store_tree(t);
        Ok(())
    }

    fn del_rec(&mut self, t: &mut Tree, path: &mut Vec<(u32, usize)>, lv: usize, pos: usize) -> Result<(), String> {
        let n = path[lv].0;
        let mut node = self.read_node(t, n)?;
        node.recs.remove(pos);
        if node.recs.is_empty() {
            if lv == 0 {
                // the tree is empty now
                self.free_node(t, n)?;
                let (h, mut hr) = self.header_get(t)?;
                for o in [0usize, 2, 10, 14] {
                    if o == 0 {
                        put16(&mut hr, 0, 0);
                    } else {
                        put32(&mut hr, o, 0);
                    }
                }
                return self.header_put(t, h, hr);
            }
            // unlink the empty node from its level and drop its parent record
            if node.blink != 0 {
                let mut p = self.read_node(t, node.blink)?;
                p.flink = node.flink;
                self.write_node(t, node.blink, &p)?;
            }
            if node.flink != 0 {
                let mut x = self.read_node(t, node.flink)?;
                x.blink = node.blink;
                self.write_node(t, node.flink, &x)?;
            }
            if node.kind == LEAF {
                let (h, mut hr) = self.header_get(t)?;
                if be32(&hr, 10) == n {
                    put32(&mut hr, 10, node.flink);
                }
                if be32(&hr, 14) == n {
                    put32(&mut hr, 14, node.blink);
                }
                self.header_put(t, h, hr)?;
            }
            self.free_node(t, n)?;
            let ppos = path[lv - 1].1;
            return self.del_rec(t, path, lv - 1, ppos);
        }
        self.write_node(t, n, &node)?;
        if pos == 0 && lv > 0 {
            let k = key_of(&node.recs[0]).to_vec();
            self.fix_key(t, path, lv - 1, &k)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------ writing: catalog

    fn check_name(name: &str) -> Result<Vec<u16>, String> {
        let u = to_hfs(name);
        if u.is_empty() || u.len() > 255 || name == "." || name == ".." || u.contains(&0) {
            return Err("invalid name".into());
        }
        Ok(u)
    }

    fn now_mac(&self) -> u32 {
        ((self.now)() + MAC_EPOCH) as u32
    }

    fn cat(&mut self) -> Tree {
        self.catalog.clone()
    }

    fn folder_rec(&mut self, cnid: u32) -> Result<Vec<u8>, String> {
        // a folder's record, through its thread
        let cat = self.cat();
        let (_, th) = self.find(&cat, &cat_key(cnid, &[]))?.ok_or("corrupt HFS+: missing thread record")?;
        let d = data_of(&th);
        let parent = be32(d, 4);
        let n = (be16(d, 8) as usize).min((d.len() - 10) / 2);
        let name: Vec<u16> = (0..n).map(|i| be16(d, 10 + i * 2)).collect();
        let (_, r) = self.find(&cat, &cat_key(parent, &name))?.ok_or("corrupt HFS+: thread without record")?;
        Ok(r)
    }

    /// Change a folder's item counts (and its modification time).
    fn bump_folder(&mut self, cnid: u32, items: i32, folders: i32) -> Result<(), String> {
        let mut r = self.folder_rec(cnid)?;
        let kl = 2 + be16(&r, 0) as usize;
        let now = self.now_mac();
        let d = &mut r[kl..];
        put32(d, 4, (be32(d, 4) as i64 + items as i64).max(0) as u32);
        put32(d, 16, now);
        put32(d, 20, now);
        if be16(d, 2) & HAS_FOLDER_COUNT != 0 && d.len() >= 88 {
            put32(d, 84, (be32(d, 84) as i64 + folders as i64).max(0) as u32);
        }
        let mut cat = self.cat();
        self.update(&mut cat, r)
    }

    fn vh_add(&mut self, off: usize, delta: i32) {
        let v = (be32(&self.vh, off) as i64 + delta as i64).max(0) as u32;
        put32(&mut self.vh, off, v);
    }

    fn new_cnid(&mut self) -> Result<u32, String> {
        let c = be32(&self.vh, 64);
        if c < FIRST_USER_CNID || c == u32::MAX {
            return Err("this Mac drive has run out of file numbers".into());
        }
        put32(&mut self.vh, 64, c + 1);
        Ok(c)
    }

    fn thread_rec(kind: u16, cnid: u32, parent: u32, name: &[u16]) -> Vec<u8> {
        let mut r = cat_key(cnid, &[]);
        let mut d = vec![0u8; 10 + name.len() * 2];
        put16(&mut d, 0, kind);
        put32(&mut d, 4, parent);
        put16(&mut d, 8, name.len() as u16);
        for (i, &c) in name.iter().enumerate() {
            put16(&mut d, 10 + i * 2, c);
        }
        r.extend(d);
        r
    }

    /// The fork for blocks already written (extents past the eighth go to the extents-overflow
    /// file).
    fn fork_from(&mut self, cnid: u32, pieces: &[(u32, u32)], size: u64) -> Result<Fork, String> {
        let blocks: u32 = pieces.iter().map(|e| e.1).sum();
        let fork = Fork { size, clump: 0, blocks, ext: pieces.to_vec() };
        if pieces.len() > 8 {
            let mut start: u32 = pieces[..8].iter().map(|e| e.1).sum();
            let mut et = self.extents.clone();
            for group in pieces[8..].chunks(8) {
                let mut rec = ext_key(0, cnid, start);
                let mut d = vec![0u8; 64];
                for (i, &(s, l)) in group.iter().enumerate() {
                    put32(&mut d, i * 8, s);
                    put32(&mut d, i * 8 + 4, l);
                }
                rec.extend(d);
                self.insert(&mut et, rec)?;
                start += group.iter().map(|e| e.1).sum::<u32>();
            }
        }
        Ok(fork)
    }

    /// Free a fork's blocks and its overflow extent records.
    fn release_fork(&mut self, cnid: u32, fork_type: u8, d: &[u8]) -> Result<(), String> {
        let f = self.full_fork(d, cnid, fork_type)?;
        if f.ext.len() > 8 {
            let et = self.extents.clone();
            let recs = self.scan(&et, &ext_key(fork_type, cnid, 0), |k| be32(k, 4) == cnid && k[2] == fork_type)?;
            let mut et = self.extents.clone();
            for r in recs {
                self.delete(&mut et, key_of(&r))?;
            }
        }
        self.free_ext(&f.ext)
    }

    /// Remove a file's extended attributes (and their blocks).
    fn drop_xattrs(&mut self, cnid: u32) -> Result<(), String> {
        let Some(t) = self.attributes.clone() else { return Ok(()) };
        let recs = self.scan(&t, &Self::attr_key(cnid, ""), |k| be32(k, 4) == cnid)?;
        let mut t = t;
        for r in recs {
            let d = data_of(&r);
            match be32(d, 0) {
                0x20 => {
                    let f = parse_fork(&d[8..88]);
                    self.free_ext(&f.ext)?;
                }
                0x30 => {
                    let mut ext = Vec::new();
                    for i in 0..8 {
                        ext.push((be32(d, 8 + i * 8), be32(d, 12 + i * 8)));
                    }
                    self.free_ext(&ext)?;
                }
                _ => {}
            }
            self.delete(&mut t, key_of(&r))?;
        }
        Ok(())
    }

    fn parent_and_name(&mut self, path: &str) -> Result<(u32, Vec<u8>, String), String> {
        let p = path.trim_end_matches('/');
        let (parent, name) = match p.rsplit_once('/') {
            Some((a, b)) if !b.is_empty() => (a.to_string(), b.to_string()),
            None if !p.is_empty() => (String::new(), p.to_string()),
            _ => return Err("invalid name".into()),
        };
        let (cnid, rec) = self.lookup(&parent)?;
        if rec.as_ref().is_some_and(|r| be16(data_of(r), 0) != REC_FOLDER) {
            return Err("not a directory".into());
        }
        let prec = match rec {
            Some(r) => r,
            None => self.folder_rec(ROOT_FOLDER)?,
        };
        Ok((cnid, prec, name))
    }

    pub fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let h = self.create(path, data.len() as u64)?;
        if let Err(e) = self.write_at(h, 0, data) {
            self.abort(h);
            return Err(e);
        }
        self.close(h)
    }

    /// The folder, its record, the name and any existing file for a path being written.
    fn write_target(&mut self, path: &str) -> Result<(u32, Vec<u8>, Vec<u16>, Option<Vec<u8>>), String> {
        let (dir, prec, name) = self.parent_and_name(path)?;
        let units = Self::check_name(&name)?;
        let cat = self.cat();
        let existing = self.find(&cat, &cat_key(dir, &units))?.map(|(_, r)| r);
        if let Some(r) = &existing {
            let d = data_of(r);
            if be16(d, 0) == REC_FOLDER {
                return Err("is a directory".into());
            }
            if be32(d, 48) == 0x686C_6E6B || d[41] & 0x20 != 0 {
                return Err("GH.OS.T can't overwrite hard-linked or macOS-compressed files yet".into());
            }
        }
        Ok((dir, prec, units, existing))
    }

    /// Start writing a file of `size` bytes in pieces (`write_at`, then `close`). Its blocks are
    /// set aside now; the file appears (or the old contents go) only at `close`.
    pub fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        if size > u32::MAX as u64 * self.bs {
            return Err("file too large".into());
        }
        self.write_target(path)?;
        self.begin()?;
        let pieces = match self.alloc(size.div_ceil(self.bs), None) {
            Ok(p) => p,
            Err(e) => {
                let _ = self.finish(Ok(()));
                return Err(e);
            }
        };
        let h = self.next_handle;
        self.next_handle += 1;
        self.pending.insert(h, (path.to_string(), pieces, size));
        Ok(h)
    }

    /// Write part of a file started with `create`.
    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
        let (_, pieces, size) = self.pending.get(&h).ok_or("no such file being written")?;
        if off + data.len() as u64 > *size {
            return Err("write past the end of the file".into());
        }
        let f = Fork { size: *size, clump: 0, blocks: 0, ext: pieces.clone() };
        self.write_fork(&f, off, data)
    }

    /// Give up a file started with `create`: its blocks are freed, nothing else changes.
    pub fn abort(&mut self, h: u64) {
        if let Some((_, pieces, _)) = self.pending.remove(&h) {
            let _ = self.free_ext(&pieces);
            let _ = self.finish(Ok(()));
        }
    }

    /// Finish a file started with `create`: its catalog records are written (or the old file
    /// gets the new blocks, and its old ones are freed).
    pub fn close(&mut self, h: u64) -> Result<(), String> {
        let (path, pieces, size) = self.pending.remove(&h).ok_or("no such file being written")?;
        let mut taken = false;
        let r = self.close_inner(&path, &pieces, size, &mut taken);
        if r.is_err() && !taken {
            let _ = self.free_ext(&pieces);
        }
        self.finish(r)
    }

    fn close_inner(&mut self, path: &str, pieces: &[(u32, u32)], size: u64, taken: &mut bool) -> Result<(), String> {
        // the rest of the last block is zeroed
        let alloc: u64 = pieces.iter().map(|e| e.1 as u64).sum::<u64>() * self.bs;
        if alloc > size {
            let f = Fork { size: alloc, clump: 0, blocks: 0, ext: pieces.to_vec() };
            self.write_fork(&f, size, &vec![0u8; (alloc - size) as usize])?;
        }
        let (dir, prec, units, existing) = self.write_target(path)?;
        match existing {
            Some(r) => {
                let mut r = r;
                let kl = 2 + be16(&r, 0) as usize;
                let cnid = be32(&r, kl + 8);
                let old = r[kl + 88..kl + 168].to_vec();
                // the old fork's overflow records make way for the new fork's
                let old_fork = self.full_fork(&old, cnid, 0)?;
                if old_fork.ext.len() > 8 {
                    let et = self.extents.clone();
                    let recs = self.scan(&et, &ext_key(0, cnid, 0), |k| be32(k, 4) == cnid && k[2] == 0)?;
                    let mut et = self.extents.clone();
                    for x in recs {
                        self.delete(&mut et, key_of(&x))?;
                    }
                }
                let fork = self.fork_from(cnid, pieces, size)?;
                let now = self.now_mac();
                {
                    let d = &mut r[kl..];
                    put_fork(&mut d[88..168], &fork);
                    put32(d, 16, now);
                    put32(d, 20, now);
                }
                let mut cat = self.cat();
                self.update(&mut cat, r)?;
                *taken = true;
                self.free_ext(&old_fork.ext)
            }
            None => {
                let cnid = self.new_cnid()?;
                let fork = self.fork_from(cnid, pieces, size)?;
                let now = self.now_mac();
                let mut d = vec![0u8; 248];
                put16(&mut d, 0, REC_FILE);
                put16(&mut d, 2, THREAD_EXISTS);
                put32(&mut d, 8, cnid);
                for o in [12, 16, 20, 24] {
                    put32(&mut d, o, now);
                }
                // owner and group from the folder, mode rw-r--r--
                let pd = data_of(&prec);
                d[32..40].copy_from_slice(&pd[32..40]);
                put16(&mut d, 42, 0o100644);
                put_fork(&mut d[88..168], &fork);
                let mut rec = cat_key(dir, &units);
                rec.extend(d);
                let mut cat = self.cat();
                self.insert(&mut cat, rec)?;
                *taken = true;
                let mut cat = self.cat();
                self.insert(&mut cat, Self::thread_rec(REC_FILE_THREAD, cnid, dir, &units))?;
                self.bump_folder(dir, 1, 0)?;
                self.vh_add(32, 1);
                Ok(())
            }
        }
    }

    /// Change bytes inside a file without moving it (an attached disk image).
    pub fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (_, rec) = self.lookup(path)?;
        let r = rec.ok_or("is a directory")?;
        let d = data_of(&r).to_vec();
        if be16(&d, 0) != REC_FILE || be32(&d, 48) == 0x686C_6E6B || d[41] & 0x20 != 0 {
            return Err("GH.OS.T can't change this file in place".into());
        }
        let fork = self.full_fork(&d[88..168], be32(&d, 8), 0)?;
        if off + data.len() as u64 > fork.size {
            return Err("write past the end of the file".into());
        }
        self.write_fork(&fork, off, data)?;
        self.dev.flush()
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let (_, rec) = self.lookup(path)?;
        let r = rec.ok_or("is a directory")?;
        let d = data_of(&r).to_vec();
        if be16(&d, 0) != REC_FILE {
            return Err("is a directory".into());
        }
        let (d, cnid) = match self.link_target(&d) {
            Some((t, _)) => {
                let c = be32(&t, 8);
                (t, c)
            }
            None => (d.clone(), be32(&d, 8)),
        };
        if d[41] & 0x20 != 0 {
            // compressed: decompressed whole, then the range
            let all = self.decmpfs(cnid, off + buf.len() as u64)?;
            let s = (off as usize).min(all.len());
            let n = (all.len() - s).min(buf.len());
            buf[..n].copy_from_slice(&all[s..s + n]);
            return Ok(n);
        }
        let fork = self.full_fork(&d[88..168], cnid, 0)?;
        if off >= fork.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (fork.size - off).min(buf.len() as u64) as usize;
        self.read_fork(&fork, off, &mut buf[..want])?;
        Ok(want)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (dir, prec, name) = self.parent_and_name(path)?;
        let units = Self::check_name(&name)?;
        let cat = self.cat();
        if self.find(&cat, &cat_key(dir, &units))?.is_some() {
            return Err("already exists".into());
        }
        self.begin()?;
        let r = (|| {
            let cnid = self.new_cnid()?;
            let now = self.now_mac();
            let pd = data_of(&prec).to_vec();
            let mut d = vec![0u8; 88];
            put16(&mut d, 0, REC_FOLDER);
            put16(&mut d, 2, be16(&pd, 2) & HAS_FOLDER_COUNT);
            put32(&mut d, 8, cnid);
            for o in [12, 16, 20, 24] {
                put32(&mut d, o, now);
            }
            d[32..40].copy_from_slice(&pd[32..40]);
            put16(&mut d, 42, 0o40755);
            let mut rec = cat_key(dir, &units);
            rec.extend(d);
            let mut cat = self.cat();
            self.insert(&mut cat, rec)?;
            let mut cat = self.cat();
            self.insert(&mut cat, Self::thread_rec(REC_FOLDER_THREAD, cnid, dir, &units))?;
            self.bump_folder(dir, 1, 1)?;
            self.vh_add(36, 1);
            Ok(())
        })();
        self.finish(r)
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (dir, _, name) = self.parent_and_name(path)?;
        let units = to_hfs(&name);
        let cat = self.cat();
        let (_, r) = self.find(&cat, &cat_key(dir, &units))?.ok_or("not found")?;
        let d = data_of(&r).to_vec();
        let is_dir = be16(&d, 0) == REC_FOLDER;
        let cnid = be32(&d, 8);
        if is_dir && be32(&d, 4) != 0 {
            return Err("directory not empty".into());
        }
        if !is_dir && be32(&d, 48) == 0x686C_6E6B {
            return Err("GH.OS.T can't delete hard links on Mac drives yet".into());
        }
        if cnid < FIRST_USER_CNID {
            return Err("that's a system item of this Mac drive".into());
        }
        self.begin()?;
        let r = (|| {
            let mut cat = self.cat();
            self.delete(&mut cat, key_of(&r))?;
            let mut cat = self.cat();
            self.delete(&mut cat, &cat_key(cnid, &[]))?;
            if !is_dir {
                self.release_fork(cnid, 0, &d[88..168])?;
                self.release_fork(cnid, 0xFF, &d[168..248])?;
            }
            self.drop_xattrs(cnid)?;
            self.bump_folder(dir, -1, if is_dir { -1 } else { 0 })?;
            self.vh_add(if is_dir { 36 } else { 32 }, -1);
            Ok(())
        })();
        self.finish(r)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (fdir, _, fname) = self.parent_and_name(from)?;
        let (tdir, _, tname) = self.parent_and_name(to)?;
        let tunits = Self::check_name(&tname)?;
        let funits = to_hfs(&fname);
        let cat = self.cat();
        let (_, r) = self.find(&cat, &cat_key(fdir, &funits))?.ok_or("not found")?;
        let d = data_of(&r).to_vec();
        let cnid = be32(&d, 8);
        let is_dir = be16(&d, 0) == REC_FOLDER;
        if cnid < FIRST_USER_CNID {
            return Err("that's a system item of this Mac drive".into());
        }
        let (_, old_units) = cat_key_parts(key_of(&r));
        if fdir == tdir && old_units == tunits {
            return Ok(());
        }
        if let Some((_, t)) = self.find(&cat, &cat_key(tdir, &tunits))? {
            if be32(data_of(&t), 8) != cnid {
                return Err("already exists".into());
            }
        }
        if is_dir {
            // not into itself: walk up from the target folder through thread records
            let mut cur = tdir;
            for _ in 0..4096 {
                if cur == cnid {
                    return Err("can't move a folder into itself".into());
                }
                if cur == ROOT_FOLDER {
                    break;
                }
                let (_, th) = self.find(&cat, &cat_key(cur, &[]))?.ok_or("corrupt HFS+: missing thread")?;
                cur = be32(data_of(&th), 4);
            }
        }
        self.begin()?;
        let r = (|| {
            let mut cat = self.cat();
            self.delete(&mut cat, key_of(&r))?;
            let mut rec = cat_key(tdir, &tunits);
            rec.extend_from_slice(&d);
            let mut cat = self.cat();
            self.insert(&mut cat, rec)?;
            let kind = if is_dir { REC_FOLDER_THREAD } else { REC_FILE_THREAD };
            let mut cat = self.cat();
            self.delete(&mut cat, &cat_key(cnid, &[]))?;
            let mut cat = self.cat();
            self.insert(&mut cat, Self::thread_rec(kind, cnid, tdir, &tunits))?;
            if fdir != tdir {
                self.bump_folder(fdir, -1, if is_dir { -1 } else { 0 })?;
                self.bump_folder(tdir, 1, if is_dir { 1 } else { 0 })?;
            } else {
                self.bump_folder(fdir, 0, 0)?;
            }
            Ok(())
        })();
        self.finish(r)
    }
}
