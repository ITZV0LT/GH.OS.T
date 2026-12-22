//! NTFS: reads Windows drives (attribute lists, compressed and sparse files, every folder index)
//! and writes them: create, overwrite, mkdir, delete, rename and move. Self-contained like
//! `fat.rs` so host tools can test it.
//!
//! Writing follows what ntfs-3g has done safely for years. GH.OS.T only writes a volume that
//! Windows shut down fully (not hibernated, no Fast Startup, nothing waiting in $LogFile, not
//! marked dirty). On the first change it empties $LogFile so Windows starts a fresh log, it
//! marks the volume dirty while a change is under way, and it keeps $MFTMirr in step. Folder
//! indexes are B-trees: a name is added or removed in place when its node has room, and the
//! index is rebuilt otherwise.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use alloc::collections::{BTreeMap, BTreeSet};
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
    /// Last modified, Unix seconds (UTC).
    pub mtime: u64,
    pub mft: u64,
}

const AT_STANDARD_INFORMATION: u32 = 0x10;
const AT_ATTRIBUTE_LIST: u32 = 0x20;
const AT_FILE_NAME: u32 = 0x30;
const AT_SECURITY_DESCRIPTOR: u32 = 0x50;
const AT_VOLUME_NAME: u32 = 0x60;
const AT_VOLUME_INFORMATION: u32 = 0x70;
const AT_DATA: u32 = 0x80;
const AT_INDEX_ROOT: u32 = 0x90;
const AT_INDEX_ALLOCATION: u32 = 0xA0;
const AT_BITMAP: u32 = 0xB0;
const AT_REPARSE_POINT: u32 = 0xC0;
const AT_END: u32 = 0xFFFF_FFFF;

const MFT_RECORD_IN_USE: u16 = 1;
const MFT_RECORD_IS_DIR: u16 = 2;
const FILE_ATTR_ARCHIVE: u32 = 0x20;
const FILE_ATTR_DIR_INDEX: u32 = 0x1000_0000;
const VOLUME_IS_DIRTY: u16 = 1;
/// First MFT record GH.OS.T hands out (below are system files and Windows' reserved ones).
const FIRST_USER_RECORD: u64 = 64;
const NS_POSIX: u8 = 0;
const NS_DOS: u8 = 2;
const I30: [u16; 4] = [b'$' as u16, b'I' as u16, b'3' as u16, b'0' as u16];
/// Seconds between 1601-01-01 and 1970-01-01.
const EPOCH_DIFF: u64 = 11_644_473_600;

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}
fn put16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(d: &mut [u8], o: usize, v: u64) {
    d[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn filetime(unix: u64) -> u64 {
    (unix + EPOCH_DIFF) * 10_000_000
}
fn unix_time(ft: u64) -> u64 {
    (ft / 10_000_000).saturating_sub(EPOCH_DIFF)
}

fn utf16_name(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied()).map(|r| r.unwrap_or('\u{FFFD}')).collect()
}

/// A run of an attribute: `len` clusters from `vcn`, at `lcn` (None = sparse).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    vcn: u64,
    len: u64,
    lcn: Option<u64>,
}

fn signed(b: &[u8]) -> i64 {
    let mut v: i64 = if b.last().is_some_and(|&x| x & 0x80 != 0) { -1 } else { 0 };
    for &x in b.iter().rev() {
        v = (v << 8) | x as i64;
    }
    v
}

fn sbytes(v: i64) -> Vec<u8> {
    let mut n = 1;
    while n < 8 {
        let lim = 1i64 << (8 * n - 1);
        if v >= -lim && v < lim {
            break;
        }
        n += 1;
    }
    v.to_le_bytes()[..n].to_vec()
}

fn decode_runs(d: &[u8], start_vcn: u64) -> Result<Vec<Run>, String> {
    let mut out = Vec::new();
    let mut p = 0;
    let mut vcn = start_vcn;
    let mut lcn: i64 = 0;
    while p < d.len() && d[p] != 0 {
        let h = d[p];
        let (ls, os) = ((h & 0xF) as usize, (h >> 4) as usize);
        p += 1;
        if ls == 0 || ls > 8 || os > 8 || p + ls + os > d.len() {
            return Err("corrupt NTFS runlist".into());
        }
        let len = signed(&d[p..p + ls]);
        p += ls;
        if len <= 0 {
            return Err("corrupt NTFS runlist".into());
        }
        if os == 0 {
            out.push(Run { vcn, len: len as u64, lcn: None });
        } else {
            lcn += signed(&d[p..p + os]);
            p += os;
            if lcn < 0 {
                return Err("corrupt NTFS runlist".into());
            }
            out.push(Run { vcn, len: len as u64, lcn: Some(lcn as u64) });
        }
        vcn += len as u64;
    }
    Ok(out)
}

fn encode_runs(runs: &[Run]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev: i64 = 0;
    for r in runs {
        let lb = sbytes(r.len as i64);
        match r.lcn {
            None => {
                out.push(lb.len() as u8);
                out.extend(lb);
            }
            Some(l) => {
                let ob = sbytes(l as i64 - prev);
                out.push(lb.len() as u8 | (ob.len() as u8) << 4);
                out.extend(lb);
                out.extend(ob);
                prev = l as i64;
            }
        }
    }
    out.push(0);
    out
}

/// Merge neighbouring runs that continue each other.
fn merge_runs(runs: &mut Vec<Run>) {
    let mut out: Vec<Run> = Vec::with_capacity(runs.len());
    for r in runs.drain(..) {
        if let Some(l) = out.last_mut() {
            let follows = match (l.lcn, r.lcn) {
                (Some(a), Some(b)) => a + l.len == b,
                (None, None) => true,
                _ => false,
            };
            if follows && l.vcn + l.len == r.vcn {
                l.len += r.len;
                continue;
            }
        }
        out.push(r);
    }
    *runs = out;
}

/// LZNT1 (NTFS compression): decompress chunks into `out` until it holds `want` bytes.
fn lznt1(src: &[u8], out: &mut Vec<u8>, want: usize) -> Result<(), String> {
    let mut p = 0;
    while p + 2 <= src.len() && out.len() < want {
        let h = le16(src, p);
        if h == 0 {
            break;
        }
        let end = (p + (h & 0x0FFF) as usize + 3).min(src.len());
        let start = out.len();
        if h & 0x8000 == 0 {
            out.extend_from_slice(&src[p + 2..end]);
        } else {
            let mut q = p + 2;
            'chunk: while q < end {
                let flags = src[q];
                q += 1;
                for bit in 0..8 {
                    if q >= end || out.len() - start >= 4096 {
                        break 'chunk;
                    }
                    if flags & (1 << bit) == 0 {
                        out.push(src[q]);
                        q += 1;
                    } else {
                        if q + 2 > end {
                            break 'chunk;
                        }
                        let t = le16(src, q) as usize;
                        q += 2;
                        let pos = out.len() - start;
                        if pos == 0 {
                            return Err("corrupt compressed NTFS data".into());
                        }
                        let mut lg = 0;
                        let mut i = pos - 1;
                        while i >= 0x10 {
                            lg += 1;
                            i >>= 1;
                        }
                        let off = (t >> (12 - lg)) + 1;
                        let len = (t & (0xFFF >> lg)) + 3;
                        if off > pos {
                            return Err("corrupt compressed NTFS data".into());
                        }
                        for _ in 0..len {
                            let b = out[out.len() - off];
                            out.push(b);
                        }
                    }
                }
            }
        }
        // every chunk stands for 4096 bytes; a short one ends in zeros (as ntfs-3g reads it)
        if out.len() - start < 4096 {
            out.resize(start + 4096, 0);
        }
        p = end;
    }
    Ok(())
}

/// An attribute as stored in an MFT record (kept as raw bytes, so unchanged ones are written
/// back exactly as they were).
#[derive(Clone, Debug)]
struct Attr {
    raw: Vec<u8>,
}

impl Attr {
    fn ty(&self) -> u32 {
        le32(&self.raw, 0)
    }
    fn nonres(&self) -> bool {
        self.raw[8] != 0
    }
    fn name(&self) -> Vec<u16> {
        let (n, o) = (self.raw[9] as usize, le16(&self.raw, 10) as usize);
        (0..n).map(|i| le16(&self.raw, o + i * 2)).collect()
    }
    fn flags(&self) -> u16 {
        le16(&self.raw, 0x0C)
    }
    fn id(&self) -> u16 {
        le16(&self.raw, 0x0E)
    }
    fn value(&self) -> &[u8] {
        let (len, off) = (le32(&self.raw, 0x10) as usize, le16(&self.raw, 0x14) as usize);
        &self.raw[off.min(self.raw.len())..(off + len).min(self.raw.len())]
    }
    fn start_vcn(&self) -> u64 {
        le64(&self.raw, 0x10)
    }
    fn alloc_size(&self) -> u64 {
        le64(&self.raw, 0x28)
    }
    fn data_size(&self) -> u64 {
        if self.nonres() { le64(&self.raw, 0x30) } else { le32(&self.raw, 0x10) as u64 }
    }
    fn init_size(&self) -> u64 {
        le64(&self.raw, 0x38)
    }
    fn comp_unit(&self) -> u16 {
        le16(&self.raw, 0x22)
    }
    fn runs(&self) -> Result<Vec<Run>, String> {
        let o = le16(&self.raw, 0x20) as usize;
        if o >= self.raw.len() {
            return Err("corrupt NTFS attribute".into());
        }
        decode_runs(&self.raw[o..], self.start_vcn())
    }

    fn resident(ty: u32, name: &[u16], value: &[u8], id: u16, indexed: bool) -> Attr {
        let voff = align8(0x18 + name.len() * 2);
        let len = align8(voff + value.len());
        let mut r = vec![0u8; len];
        put32(&mut r, 0, ty);
        put32(&mut r, 4, len as u32);
        r[9] = name.len() as u8;
        put16(&mut r, 10, 0x18);
        put16(&mut r, 0x0E, id);
        put32(&mut r, 0x10, value.len() as u32);
        put16(&mut r, 0x14, voff as u16);
        r[0x16] = indexed as u8;
        for (i, &c) in name.iter().enumerate() {
            put16(&mut r, 0x18 + i * 2, c);
        }
        r[voff..voff + value.len()].copy_from_slice(value);
        Attr { raw: r }
    }

    fn nonresident(ty: u32, name: &[u16], runs: &[Run], alloc: u64, size: u64, init: u64, id: u16) -> Attr {
        let mp = encode_runs(runs);
        let moff = align8(0x40 + name.len() * 2);
        let len = align8(moff + mp.len());
        let mut r = vec![0u8; len];
        put32(&mut r, 0, ty);
        put32(&mut r, 4, len as u32);
        r[8] = 1;
        r[9] = name.len() as u8;
        put16(&mut r, 10, 0x40);
        put16(&mut r, 0x0E, id);
        let last = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
        put64(&mut r, 0x10, 0);
        put64(&mut r, 0x18, last.wrapping_sub(1));
        put16(&mut r, 0x20, moff as u16);
        put64(&mut r, 0x28, alloc);
        put64(&mut r, 0x30, size);
        put64(&mut r, 0x38, init);
        for (i, &c) in name.iter().enumerate() {
            put16(&mut r, 0x40 + i * 2, c);
        }
        r[moff..moff + mp.len()].copy_from_slice(&mp);
        Attr { raw: r }
    }

    fn with_value(&self, value: &[u8]) -> Attr {
        let mut a = Attr::resident(self.ty(), &self.name(), value, self.id(), self.raw[0x16] != 0);
        put16(&mut a.raw, 0x0C, self.flags());
        a
    }
}

/// An MFT record: its header bytes and attributes.
#[derive(Clone, Debug)]
struct Rec {
    num: u64,
    hdr: Vec<u8>,
    attrs: Vec<Attr>,
}

impl Rec {
    fn flags(&self) -> u16 {
        le16(&self.hdr, 0x16)
    }
    fn seq(&self) -> u16 {
        le16(&self.hdr, 0x10)
    }
    fn mref(&self) -> u64 {
        self.num | (self.seq() as u64) << 48
    }
    fn in_use(&self) -> bool {
        self.flags() & MFT_RECORD_IN_USE != 0
    }
    fn is_dir(&self) -> bool {
        self.flags() & MFT_RECORD_IS_DIR != 0
    }
    fn base(&self) -> u64 {
        le64(&self.hdr, 0x20) & 0xFFFF_FFFF_FFFF
    }
    fn find(&self, ty: u32, name: &[u16]) -> Option<usize> {
        self.attrs.iter().position(|a| a.ty() == ty && a.name() == name)
    }
    fn get(&self, ty: u32, name: &[u16]) -> Option<&Attr> {
        self.find(ty, name).map(|i| &self.attrs[i])
    }
    fn next_id(&mut self) -> u16 {
        let id = le16(&self.hdr, 0x28);
        let used = |id: u16| self.attrs.iter().any(|a| a.id() == id);
        let mut id = id;
        while used(id) {
            id = id.wrapping_add(1);
        }
        put16(&mut self.hdr, 0x28, id.wrapping_add(1));
        id
    }
    /// Add an attribute in type order.
    fn insert(&mut self, a: Attr) {
        let at = self.attrs.iter().position(|x| x.ty() > a.ty()).unwrap_or(self.attrs.len());
        self.attrs.insert(at, a);
    }
    /// Windows counts every name, the 8.3 twin of a long name included.
    fn links(&self) -> u16 {
        self.attrs.iter().filter(|a| a.ty() == AT_FILE_NAME).count() as u16
    }
}

/// One entry of a folder index: the file and its $FILE_NAME (the key).
#[derive(Clone, Debug)]
struct IEntry {
    mref: u64,
    key: Vec<u8>,
    sub: Option<u64>,
}

fn key_name(key: &[u8]) -> Vec<u16> {
    let n = key.get(0x40).copied().unwrap_or(0) as usize;
    (0..n).filter(|i| 0x42 + i * 2 + 2 <= key.len()).map(|i| le16(key, 0x42 + i * 2)).collect()
}

/// A folder index node: its entries and the child after the last one.
#[derive(Clone, Debug)]
struct Node {
    vcn: Option<u64>,
    entries: Vec<IEntry>,
    end_sub: Option<u64>,
}

fn ser_entries(entries: &[IEntry], end_sub: Option<u64>) -> Vec<u8> {
    let mut out = Vec::new();
    for e in entries {
        let base = align8(0x10 + e.key.len());
        let len = base + if e.sub.is_some() { 8 } else { 0 };
        let mut b = vec![0u8; len];
        put64(&mut b, 0, e.mref);
        put16(&mut b, 8, len as u16);
        put16(&mut b, 0x0A, e.key.len() as u16);
        put16(&mut b, 0x0C, e.sub.is_some() as u16);
        b[0x10..0x10 + e.key.len()].copy_from_slice(&e.key);
        if let Some(v) = e.sub {
            put64(&mut b, len - 8, v);
        }
        out.extend(b);
    }
    let len = 0x10 + if end_sub.is_some() { 8 } else { 0 };
    let mut b = vec![0u8; len];
    put16(&mut b, 8, len as u16);
    put16(&mut b, 0x0C, 2 | end_sub.is_some() as u16);
    if let Some(v) = end_sub {
        put64(&mut b, len - 8, v);
    }
    out.extend(b);
    out
}

fn entry_len(e: &IEntry) -> usize {
    align8(0x10 + e.key.len()) + if e.sub.is_some() { 8 } else { 0 }
}

fn parse_entries(d: &[u8], start: usize, end: usize) -> Result<(Vec<IEntry>, Option<u64>), String> {
    let mut p = start;
    let mut out = Vec::new();
    let end = end.min(d.len());
    loop {
        if p + 0x10 > end {
            return Err("corrupt NTFS index".into());
        }
        let len = le16(d, p + 8) as usize;
        let klen = le16(d, p + 0x0A) as usize;
        let flags = le16(d, p + 0x0C);
        if len < 0x10 || p + len > end || 0x10 + klen > len {
            return Err("corrupt NTFS index".into());
        }
        let sub = if flags & 1 != 0 { Some(le64(d, p + len - 8)) } else { None };
        if flags & 2 != 0 {
            return Ok((out, sub));
        }
        out.push(IEntry { mref: le64(d, p), key: d[p + 0x10..p + 0x10 + klen].to_vec(), sub });
        p += len;
    }
}

fn split(path: &str) -> Result<(String, String), String> {
    let p = path.trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => Ok((parent.to_string(), name.to_string())),
        None if !p.is_empty() => Ok((String::new(), p.to_string())),
        _ => Err("invalid name".into()),
    }
}

pub struct Ntfs<D: ByteIo> {
    dev: D,
    cs: u64,
    clusters: u64,
    rec_size: u64,
    mft_lcn: u64,
    mirr_lcn: u64,
    mft_runs: Vec<Run>,
    /// Bytes of $MFT in use (its data size); records past it aren't formatted yet.
    mft_size: u64,
    upcase: Vec<u16>,
    pub label: String,
    pub version: (u8, u8),
    now: Now,
    refusal: Option<String>,
    pub read_only: bool,
    // writing
    log_reset: bool,
    bitmap_runs: Vec<Run>,
    chunks: BTreeMap<u64, (Vec<u8>, bool)>,
    mft_bitmap: Vec<u8>,
    mft_bitmap_dirty: bool,
    hint: u64,
    usn: u16,
    broken: bool,
    /// Changes under way (files being written in pieces count until closed).
    changes: u32,
    /// Files being written in pieces: handle -> (path, contents so far).
    pending: BTreeMap<u64, (String, Payload)>,
    next_handle: u64,
}

/// A file's contents on the way in: small ones in memory (they may fit in the record), the
/// rest in clusters already set aside.
enum Payload {
    Inline(Vec<u8>),
    Runs(Vec<Run>, u64),
}

/// Bytes of the cluster bitmap per cached chunk.
const CHUNK: u64 = 64 * 1024;

impl<D: ByteIo> Ntfs<D> {
    /// Open read-only; `set_read_only(false)` asks for write access.
    pub fn open(mut dev: D, now: Now) -> Result<Self, String> {
        let mut b = [0u8; 512];
        dev.read_at(0, &mut b)?;
        if &b[3..11] != b"NTFS    " {
            return Err("not an NTFS volume".into());
        }
        let bps = le16(&b, 0x0B) as u64;
        let spc = b[0x0D] as u64;
        let spc = if spc > 0x80 { 1u64 << (256 - spc) } else { spc };
        let cs = bps * spc;
        if !(256..=4096).contains(&bps) || cs == 0 || cs > 2 << 20 {
            return Err("unsupported NTFS geometry".into());
        }
        let size_of = |v: u8| -> u64 { if v >= 0x80 { 1u64 << (256 - v as u64) } else { v as u64 * cs } };
        let rec_size = size_of(b[0x40]);
        if !(512..=65536).contains(&rec_size) {
            return Err("unsupported NTFS record size".into());
        }
        let clusters = le64(&b, 0x28) * bps / cs;
        let mut fs = Ntfs {
            dev,
            cs,
            clusters,
            rec_size,
            mft_lcn: le64(&b, 0x30),
            mirr_lcn: le64(&b, 0x38),
            mft_runs: Vec::new(),
            mft_size: 0,
            upcase: Vec::new(),
            label: String::new(),
            version: (0, 0),
            now,
            refusal: None,
            read_only: true,
            log_reset: false,
            bitmap_runs: Vec::new(),
            chunks: BTreeMap::new(),
            mft_bitmap: Vec::new(),
            mft_bitmap_dirty: false,
            hint: 0,
            usn: 1,
            broken: false,
            changes: 0,
            pending: BTreeMap::new(),
            next_handle: 1,
        };
        // the MFT maps itself: record 0 sits at the start of its first run
        fs.mft_runs = vec![Run { vcn: 0, len: (rec_size * 16).div_ceil(cs), lcn: Some(fs.mft_lcn) }];
        let r0 = fs.record(0)?;
        // with an attribute list, the first extent (in record 0 itself) maps the extension records
        if let Some(a) = r0.attrs.iter().find(|a| a.ty() == AT_DATA && a.name().is_empty() && a.nonres() && a.start_vcn() == 0) {
            fs.mft_runs = a.runs()?;
        }
        let mut runs = Vec::new();
        for a in fs.extents(&r0, AT_DATA, &[])? {
            if a.start_vcn() == 0 {
                fs.mft_size = a.data_size();
            }
            runs.extend(a.runs()?);
        }
        if runs.is_empty() {
            return Err("corrupt NTFS: $MFT has no data".into());
        }
        fs.mft_runs = runs;
        // $UpCase, $Volume
        let up = fs.record(10)?;
        let raw = fs.read_attr(&up, AT_DATA, &[], 1 << 17)?;
        fs.upcase = (0..65536).map(|i| if i * 2 + 2 <= raw.len() { le16(&raw, i * 2) } else { i as u16 }).collect();
        let vol = fs.record(3)?;
        if let Some(a) = vol.get(AT_VOLUME_NAME, &[]) {
            let v = a.value();
            fs.label = utf16_name(&(0..v.len() / 2).map(|i| le16(v, i * 2)).collect::<Vec<_>>());
        }
        let vflags = match vol.get(AT_VOLUME_INFORMATION, &[]) {
            Some(a) if a.value().len() >= 12 => {
                fs.version = (a.value()[8], a.value()[9]);
                le16(a.value(), 10)
            }
            _ => 0,
        };
        fs.hint = (fs.mft_lcn + fs.clusters / 8).min(fs.clusters.saturating_sub(1));
        fs.refusal = fs.check_writable(vflags);
        Ok(fs)
    }

    fn check_writable(&mut self, vflags: u16) -> Option<String> {
        if self.hibernated() {
            return Some("Windows is hibernated or used Fast Startup on this drive, so GH.OS.T only reads it. Start Windows and choose Restart (or Shift + Shut down), then GH.OS.T can write to it.".into());
        }
        if !self.logfile_clean() {
            return Some("Windows didn't shut down cleanly: $LogFile still has changes to replay. Start Windows once (or run chkdsk), then GH.OS.T can write to this drive.".into());
        }
        if vflags & VOLUME_IS_DIRTY != 0 {
            return Some("Windows marked this drive as needing a check. Run chkdsk on it in Windows, then GH.OS.T can write to it.".into());
        }
        if self.version.0 != 3 {
            return Some(format!("NTFS {}.{} is read-only in GH.OS.T (it writes NTFS 3.x).", self.version.0, self.version.1));
        }
        None
    }

    /// hiberfil.sys starts with "hibr": Windows is hibernated (or Fast Startup) on this volume.
    fn hibernated(&mut self) -> bool {
        let Ok(root) = self.record(5) else { return true };
        let name: Vec<u16> = "hiberfil.sys".encode_utf16().collect();
        let Ok(Some(e)) = self.idx_lookup(&root, &name) else { return false };
        let Ok(r) = self.record(e.mref & 0xFFFF_FFFF_FFFF) else { return true };
        match self.read_attr(&r, AT_DATA, &[], 4) {
            Ok(d) if d.len() >= 4 => d[..4].eq_ignore_ascii_case(b"hibr"),
            _ => false,
        }
    }

    /// $LogFile's newest restart area says the volume was shut down cleanly (or it is empty).
    fn logfile_clean(&mut self) -> bool {
        let Ok(log) = self.record(2) else { return false };
        let Ok(d) = self.read_attr(&log, AT_DATA, &[], 8192) else { return false };
        if d.iter().all(|&b| b == 0xFF) {
            return true;
        }
        let mut best: Option<(u64, bool)> = None;
        for page in [0usize, 4096] {
            if page + 512 > d.len() || &d[page..page + 4] != b"RSTR" {
                continue;
            }
            let psize = (le32(&d, page + 0x10) as usize).clamp(512, 4096).min(d.len() - page);
            let mut p = d[page..page + psize].to_vec();
            if Self::unfix(&mut p).is_err() {
                continue;
            }
            let ra = le16(&p, 0x18) as usize;
            if ra + 0x10 > p.len() {
                continue;
            }
            let lsn = le64(&p, ra);
            let in_use = le16(&p, ra + 0x0C);
            let flags = le16(&p, ra + 0x0E);
            let clean = in_use == 0xFFFF || flags & 2 != 0;
            if best.is_none_or(|(l, _)| lsn > l) {
                best = Some((lsn, clean));
            }
        }
        best.is_some_and(|(_, c)| c)
    }

    /// Why this volume can't be written (None = it can).
    pub fn write_refusal(&self) -> Option<&str> {
        self.refusal.as_deref()
    }

    /// Ask for read-only or write access; writing is refused on unsafe volumes.
    pub fn set_read_only(&mut self, ro: bool) -> bool {
        self.read_only = ro || self.refusal.is_some();
        self.read_only == ro
    }

    // ------------------------------------------------------------ records

    /// Undo the update sequence fixups of a multi-sector record.
    fn unfix(b: &mut [u8]) -> Result<(), String> {
        let (uo, uc) = (le16(b, 4) as usize, le16(b, 6) as usize);
        if uc == 0 || uo + uc * 2 > b.len() || (uc - 1) * 512 > b.len() {
            return Err("corrupt NTFS record (fixups)".into());
        }
        let usn = le16(b, uo);
        for i in 1..uc {
            let end = i * 512 - 2;
            if le16(b, end) != usn {
                return Err("corrupt NTFS record (torn write)".into());
            }
            let v = le16(b, uo + i * 2);
            put16(b, end, v);
        }
        Ok(())
    }

    fn fix(&mut self, b: &mut [u8]) {
        let (uo, uc) = (le16(b, 4) as usize, le16(b, 6) as usize);
        self.usn = self.usn.wrapping_add(1);
        if self.usn == 0 || self.usn == 0xFFFF {
            self.usn = 1;
        }
        put16(b, uo, self.usn);
        for i in 1..uc {
            let end = i * 512 - 2;
            let v = le16(b, end);
            put16(b, uo + i * 2, v);
            put16(b, end, self.usn);
        }
    }

    /// Byte offset of an MFT record on the volume.
    fn record_offset(&self, n: u64) -> Result<u64, String> {
        let byte = n * self.rec_size;
        let vcn = byte / self.cs;
        for r in &self.mft_runs {
            if vcn >= r.vcn && vcn < r.vcn + r.len {
                let lcn = r.lcn.ok_or("corrupt NTFS: sparse $MFT")?;
                return Ok((lcn + vcn - r.vcn) * self.cs + byte % self.cs);
            }
        }
        Err("MFT record past the end of $MFT".into())
    }

    fn record_count(&self) -> u64 {
        self.mft_size / self.rec_size
    }

    fn read_raw_record(&mut self, n: u64) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; self.rec_size as usize];
        // a record can straddle runs when clusters are smaller than records
        if self.rec_size <= self.cs {
            let off = self.record_offset(n)?;
            self.dev.read_at(off, &mut b)?;
        } else {
            for k in 0..(self.rec_size / 512) {
                let byte = n * self.rec_size + k * 512;
                let vcn = byte / self.cs;
                let r = self.mft_runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len).ok_or("MFT record past the end of $MFT")?;
                let off = (r.lcn.ok_or("corrupt NTFS: sparse $MFT")? + vcn - r.vcn) * self.cs + byte % self.cs;
                self.dev.read_at(off, &mut b[(k * 512) as usize..(k * 512 + 512) as usize])?;
            }
        }
        Ok(b)
    }

    fn record(&mut self, n: u64) -> Result<Rec, String> {
        let b = self.read_raw_record(n)?;
        Self::parse_record(n, b)
    }

    fn parse_record(n: u64, mut b: Vec<u8>) -> Result<Rec, String> {
        if &b[0..4] != b"FILE" {
            return Err(format!("corrupt NTFS: MFT record {n} is damaged"));
        }
        Self::unfix(&mut b)?;
        let first = le16(&b, 0x14) as usize;
        let used = (le32(&b, 0x18) as usize).min(b.len());
        if first < 0x18 || first >= used {
            return Err(format!("corrupt NTFS: MFT record {n}"));
        }
        let mut attrs = Vec::new();
        let mut p = first;
        while p + 8 <= used {
            let ty = le32(&b, p);
            if ty == AT_END {
                break;
            }
            let len = le32(&b, p + 4) as usize;
            if len < 0x18 || p + len > used || len % 8 != 0 {
                return Err(format!("corrupt NTFS: attribute in MFT record {n}"));
            }
            attrs.push(Attr { raw: b[p..p + len].to_vec() });
            p += len;
        }
        Ok(Rec { num: n, hdr: b[..first].to_vec(), attrs })
    }

    fn serialize(&mut self, r: &Rec) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; self.rec_size as usize];
        let first = r.hdr.len();
        b[..first].copy_from_slice(&r.hdr);
        put16(&mut b, 0x14, first as u16);
        let mut p = first;
        for a in &r.attrs {
            if p + a.raw.len() + 8 > b.len() {
                return Err("MFT record full".into());
            }
            b[p..p + a.raw.len()].copy_from_slice(&a.raw);
            p += a.raw.len();
        }
        put32(&mut b, p, AT_END);
        put32(&mut b, 0x18, (p + 8) as u32);
        put32(&mut b, 0x1C, self.rec_size as u32);
        put16(&mut b, 0x12, r.links().max(if r.is_dir() || !r.in_use() { 1 } else { 0 }));
        if !r.in_use() {
            put16(&mut b, 0x12, 0);
        }
        put32(&mut b, 0x2C, r.num as u32);
        self.fix(&mut b);
        Ok(b)
    }

    fn fits(&self, r: &Rec) -> bool {
        r.hdr.len() + r.attrs.iter().map(|a| a.raw.len()).sum::<usize>() + 8 <= self.rec_size as usize
    }

    fn write_record(&mut self, r: &Rec) -> Result<(), String> {
        let b = self.serialize(r)?;
        if self.rec_size <= self.cs {
            let off = self.record_offset(r.num)?;
            self.put(off, &b)?;
        } else {
            for k in 0..(self.rec_size / 512) {
                let byte = r.num * self.rec_size + k * 512;
                let vcn = byte / self.cs;
                let run = *self.mft_runs.iter().find(|x| vcn >= x.vcn && vcn < x.vcn + x.len).ok_or("MFT record past the end of $MFT")?;
                let off = (run.lcn.ok_or("corrupt NTFS: sparse $MFT")? + vcn - run.vcn) * self.cs + byte % self.cs;
                self.put(off, &b[(k * 512) as usize..(k * 512 + 512) as usize])?;
            }
        }
        // $MFTMirr keeps the first records
        let mirrored = (4 * self.rec_size).max(self.cs) / self.rec_size;
        if r.num < mirrored {
            let off = self.mirr_lcn * self.cs + r.num * self.rec_size;
            self.put(off, &b)?;
        }
        Ok(())
    }

    /// Every extent of an attribute: from the record itself or through its attribute list.
    fn extents(&mut self, rec: &Rec, ty: u32, name: &[u16]) -> Result<Vec<Attr>, String> {
        let Some(list) = rec.get(AT_ATTRIBUTE_LIST, &[]).cloned() else {
            return Ok(rec.attrs.iter().filter(|a| a.ty() == ty && a.name() == name).cloned().collect());
        };
        let data = if list.nonres() { self.read_nonres(&list, &list.runs()?, u64::MAX)? } else { list.value().to_vec() };
        let mut out: Vec<Attr> = Vec::new();
        let mut cache: BTreeMap<u64, Rec> = BTreeMap::new();
        let mut p = 0;
        while p + 0x1A <= data.len() {
            let len = le16(&data, p + 4) as usize;
            if len < 0x1A || p + len > data.len() {
                break;
            }
            let ety = le32(&data, p);
            let (nl, no) = (data[p + 6] as usize, data[p + 7] as usize);
            let ename: Vec<u16> = (0..nl).filter(|i| p + no + i * 2 + 2 <= data.len()).map(|i| le16(&data, p + no + i * 2)).collect();
            if ety == ty && ename == name {
                let mref = le64(&data, p + 0x10) & 0xFFFF_FFFF_FFFF;
                let id = le16(&data, p + 0x18);
                let r = if mref == rec.num {
                    rec.clone()
                } else {
                    if !cache.contains_key(&mref) {
                        let r = self.record(mref)?;
                        cache.insert(mref, r);
                    }
                    cache[&mref].clone()
                };
                if let Some(a) = r.attrs.iter().find(|a| a.ty() == ty && a.id() == id && a.name() == name) {
                    out.push(a.clone());
                }
            }
            p += len;
        }
        out.sort_by_key(|a| if a.nonres() { a.start_vcn() } else { 0 });
        Ok(out)
    }

    // ------------------------------------------------------------ data

    fn read_nonres(&mut self, first: &Attr, runs: &[Run], max: u64) -> Result<Vec<u8>, String> {
        let size = first.data_size().min(max);
        let init = first.init_size().min(size);
        if size > 1 << 31 {
            return Err("file too large to open in one piece yet".into());
        }
        let mut out = vec![0u8; size as usize];
        for r in runs {
            let start = r.vcn * self.cs;
            if start >= init {
                break;
            }
            let end = ((r.vcn + r.len) * self.cs).min(init);
            if let Some(l) = r.lcn {
                if l + r.len > self.clusters + 1 {
                    return Err("corrupt NTFS: run past the end of the volume".into());
                }
                self.dev.read_at(l * self.cs, &mut out[start as usize..end as usize])?;
            }
        }
        Ok(out)
    }

    fn read_compressed(&mut self, first: &Attr, runs: &[Run], max: u64) -> Result<Vec<u8>, String> {
        let size = first.data_size().min(max);
        if size > 1 << 31 {
            return Err("file too large to open in one piece yet".into());
        }
        self.compressed_range(first, runs, 0, size as usize)
    }

    /// `len` bytes from `off` of a compressed attribute: only the compression units they touch
    /// are read and decompressed.
    fn compressed_range(&mut self, first: &Attr, runs: &[Run], off: u64, len: usize) -> Result<Vec<u8>, String> {
        let uc = 1u64 << first.comp_unit();
        let ubytes = uc * self.cs;
        let (u0, u1) = (off / ubytes, (off + len as u64).div_ceil(ubytes));
        let mut out = Vec::with_capacity(((u1 - u0) * ubytes) as usize);
        for u in u0..u1 {
            let (v0, v1) = (u * uc, (u + 1) * uc);
            // the allocated clusters of this unit, in order
            let mut lcns = Vec::new();
            for r in runs {
                let (a, b) = (r.vcn.max(v0), (r.vcn + r.len).min(v1));
                if a < b {
                    if let Some(l) = r.lcn {
                        lcns.extend((a..b).map(|v| l + v - r.vcn));
                    }
                }
            }
            let start = out.len();
            if lcns.is_empty() {
                out.resize(start + ubytes as usize, 0);
            } else {
                let mut buf = vec![0u8; lcns.len() * self.cs as usize];
                for (k, &l) in lcns.iter().enumerate() {
                    self.dev.read_at(l * self.cs, &mut buf[k * self.cs as usize..(k + 1) * self.cs as usize])?;
                }
                if lcns.len() as u64 == uc {
                    out.extend_from_slice(&buf);
                } else {
                    lznt1(&buf, &mut out, start + ubytes as usize)?;
                    out.resize(start + ubytes as usize, 0);
                }
            }
        }
        let s = (off - u0 * ubytes) as usize;
        Ok(out[s..s + len].to_vec())
    }

    fn read_attr(&mut self, rec: &Rec, ty: u32, name: &[u16], max: u64) -> Result<Vec<u8>, String> {
        let ext = self.extents(rec, ty, name)?;
        let Some(first) = ext.first().cloned() else { return Err("not found".into()) };
        if !first.nonres() {
            let v = first.value();
            return Ok(v[..v.len().min(max as usize)].to_vec());
        }
        let mut runs = Vec::new();
        for a in &ext {
            runs.extend(a.runs()?);
        }
        if first.flags() & 0x4000 != 0 {
            return Err("this file is encrypted (EFS); GH.OS.T can't read it".into());
        }
        if first.flags() & 0x00FF != 0 && first.comp_unit() != 0 {
            return self.read_compressed(&first, &runs, max);
        }
        self.read_nonres(&first, &runs, max)
    }

    // ------------------------------------------------------------ folder indexes (read)

    fn collate(&self, a: &[u16], b: &[u16]) -> Ordering {
        let up = |x: &[u16]| -> Vec<u16> { x.iter().map(|&c| self.upcase[c as usize]).collect() };
        up(a).cmp(&up(b)).then_with(|| a.cmp(b))
    }

    fn same_name(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| self.upcase[x as usize] == self.upcase[y as usize])
    }

    fn root_node(&self, dir: &Rec) -> Result<(Node, Vec<u8>), String> {
        let a = dir.get(AT_INDEX_ROOT, &I30).ok_or("not a directory")?;
        let v = a.value();
        if v.len() < 0x20 {
            return Err("corrupt NTFS index root".into());
        }
        let eo = 0x10 + le32(v, 0x10) as usize;
        let il = 0x10 + le32(v, 0x14) as usize;
        let (entries, end_sub) = parse_entries(v, eo, il)?;
        Ok((Node { vcn: None, entries, end_sub }, v[..0x10].to_vec()))
    }

    /// (index block size, bytes per VCN) of a folder.
    fn index_geometry(&self, dir: &Rec) -> Result<(u64, u64), String> {
        let a = dir.get(AT_INDEX_ROOT, &I30).ok_or("not a directory")?;
        let ib = le32(a.value(), 8) as u64;
        if !(512..=65536).contains(&ib) {
            return Err("corrupt NTFS index root".into());
        }
        Ok((ib, if ib >= self.cs { self.cs } else { 512 }))
    }

    fn alloc_runs(&mut self, dir: &Rec) -> Result<Vec<Run>, String> {
        let mut runs = Vec::new();
        for a in self.extents(dir, AT_INDEX_ALLOCATION, &I30)? {
            runs.extend(a.runs()?);
        }
        Ok(runs)
    }

    /// Byte offset on the volume of a position inside a non-resident attribute.
    fn map(&self, runs: &[Run], byte: u64) -> Result<u64, String> {
        let vcn = byte / self.cs;
        let r = runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len).ok_or("corrupt NTFS: position not mapped")?;
        Ok((r.lcn.ok_or("corrupt NTFS: sparse index")? + vcn - r.vcn) * self.cs + byte % self.cs)
    }

    fn read_mapped(&mut self, runs: &[Run], byte: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let off = self.map(runs, byte + done as u64)?;
            let n = ((self.cs - (byte + done as u64) % self.cs) as usize).min(buf.len() - done);
            self.dev.read_at(off, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    fn write_mapped(&mut self, runs: &[Run], byte: u64, buf: &[u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let off = self.map(runs, byte + done as u64)?;
            let n = ((self.cs - (byte + done as u64) % self.cs) as usize).min(buf.len() - done);
            self.put(off, &buf[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    fn load_node(&mut self, dir: &Rec, runs: &[Run], vcn: u64) -> Result<Node, String> {
        let (ib, unit) = self.index_geometry(dir)?;
        let mut b = vec![0u8; ib as usize];
        self.read_mapped(runs, vcn * unit, &mut b)?;
        if &b[0..4] != b"INDX" {
            return Err("corrupt NTFS index block".into());
        }
        Self::unfix(&mut b)?;
        let eo = 0x18 + le32(&b, 0x18) as usize;
        let il = 0x18 + le32(&b, 0x1C) as usize;
        let (entries, end_sub) = parse_entries(&b, eo, il)?;
        Ok(Node { vcn: Some(vcn), entries, end_sub })
    }

    /// Every entry of a folder (in index order).
    fn idx_all(&mut self, dir: &Rec) -> Result<Vec<IEntry>, String> {
        let (root, _) = self.root_node(dir)?;
        let runs = self.alloc_runs(dir)?;
        let mut out = Vec::new();
        self.walk(dir, &runs, &root, &mut out, 0)?;
        Ok(out)
    }

    fn walk(&mut self, dir: &Rec, runs: &[Run], n: &Node, out: &mut Vec<IEntry>, depth: u32) -> Result<(), String> {
        if depth > 16 {
            return Err("corrupt NTFS index (too deep)".into());
        }
        for e in &n.entries {
            if let Some(v) = e.sub {
                let c = self.load_node(dir, runs, v)?;
                self.walk(dir, runs, &c, out, depth + 1)?;
            }
            out.push(IEntry { mref: e.mref, key: e.key.clone(), sub: None });
        }
        if let Some(v) = n.end_sub {
            let c = self.load_node(dir, runs, v)?;
            self.walk(dir, runs, &c, out, depth + 1)?;
        }
        Ok(())
    }

    /// Find a name in a folder (case-insensitively, as Windows does).
    fn idx_lookup(&mut self, dir: &Rec, name: &[u16]) -> Result<Option<IEntry>, String> {
        let (mut node, _) = self.root_node(dir)?;
        let runs = self.alloc_runs(dir)?;
        for _ in 0..32 {
            let mut next = node.end_sub;
            for e in &node.entries {
                let k = key_name(&e.key);
                if self.same_name(&k, name) && e.key.get(0x41) != Some(&NS_DOS) {
                    return Ok(Some(e.clone()));
                }
                if self.collate(&k, name) == Ordering::Greater {
                    next = e.sub;
                    break;
                }
            }
            match next {
                Some(v) => node = self.load_node(dir, &runs, v)?,
                None => break,
            }
        }
        // a DOS-only match or a differently cased POSIX twin: fall back to a full walk
        let all = self.idx_all(dir)?;
        Ok(all.into_iter().find(|e| e.key.get(0x41) != Some(&NS_DOS) && self.same_name(&key_name(&e.key), name)))
    }

    fn lookup(&mut self, path: &str) -> Result<Rec, String> {
        let mut cur = self.record(5)?;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !cur.is_dir() {
                return Err("not a directory".into());
            }
            let name: Vec<u16> = part.encode_utf16().collect();
            let e = self.idx_lookup(&cur, &name)?.ok_or_else(|| "not found".to_string())?;
            cur = self.record(e.mref & 0xFFFF_FFFF_FFFF)?;
            if !cur.in_use() || cur.seq() != (e.mref >> 48) as u16 {
                return Err("corrupt NTFS: folder entry points to a reused record".into());
            }
        }
        Ok(cur)
    }

    fn entry_of(&self, e: &IEntry) -> Entry {
        let k = &e.key;
        Entry {
            name: utf16_name(&key_name(k)),
            is_dir: le32(k, 0x38) & FILE_ATTR_DIR_INDEX != 0,
            size: le64(k, 0x30),
            mtime: unix_time(le64(k, 0x10)),
            mft: e.mref & 0xFFFF_FFFF_FFFF,
        }
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = self.lookup(path)?;
        if !dir.is_dir() {
            return Err("not a directory".into());
        }
        let is_root = dir.num == 5;
        Ok(self
            .idx_all(&dir)?
            .into_iter()
            .filter(|e| e.key.len() > 0x41 && e.key[0x41] != NS_DOS && !(is_root && (e.mref & 0xFFFF_FFFF_FFFF) < 16))
            .map(|e| self.entry_of(&e))
            .collect())
    }

    fn data_size(&mut self, r: &Rec) -> u64 {
        match self.extents(r, AT_DATA, &[]) {
            Ok(e) => e.first().map(|a| a.data_size()).unwrap_or(0),
            Err(_) => 0,
        }
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let r = self.lookup(path)?;
        let is_dir = r.is_dir();
        let size = if is_dir { 0 } else { self.data_size(&r) };
        let mtime = r.get(AT_STANDARD_INFORMATION, &[]).map(|a| unix_time(le64(a.value(), 8))).unwrap_or(0);
        Ok(Entry { name: path.rsplit('/').next().unwrap_or("").to_string(), is_dir, size, mtime, mft: r.num })
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let r = self.lookup(path)?;
        if r.is_dir() {
            return Err("is a directory".into());
        }
        if let Some(rp) = r.get(AT_REPARSE_POINT, &[]) {
            if !rp.nonres() && rp.value().len() >= 4 && le32(rp.value(), 0) == 0x8000_0017 {
                return Err("this file is compressed by Windows (CompactOS); GH.OS.T can't read it yet".into());
            }
        }
        match self.read_attr(&r, AT_DATA, &[], max as u64) {
            Err(e) if e == "not found" => Ok(Vec::new()),
            x => x,
        }
    }

    // ------------------------------------------------------------ checking

    /// A read-only consistency check, like `chkdsk` without /f: every cluster claimed once and
    /// matching $Bitmap, the MFT bitmap matching the records in use, every folder index in
    /// order and B-tree shaped with its block bitmap right, names and link counts agreeing
    /// between records and indexes. Returns the problems found (empty = clean).
    pub fn check(&mut self) -> Vec<String> {
        let mut p: Vec<String> = Vec::new();
        let r0 = match self.record(0) {
            Ok(r) => r,
            Err(e) => return vec![e],
        };
        let mft_bm = self.read_attr(&r0, AT_BITMAP, &[], u64::MAX).unwrap_or_default();
        let bit = |bm: &[u8], i: u64| bm.get((i / 8) as usize).is_some_and(|b| b & (1 << (i % 8)) != 0);
        let mut claimed = vec![0u8; self.clusters.div_ceil(8) as usize];
        let mut names: Vec<(u64, Vec<u16>, u64, u8)> = Vec::new(); // (parent, name, file mref, namespace)
        let mut indexed: Vec<(u64, Vec<u16>, u64)> = Vec::new(); // (folder, name, file mref)
        let mut seqs: BTreeMap<u64, u16> = BTreeMap::new();
        // records with a reparse point / an object id (what $Reparse and $ObjId may index)
        let mut reparse: BTreeSet<u64> = BTreeSet::new();
        let mut objid: BTreeSet<u64> = BTreeSet::new();
        for n in 0..self.record_count() {
            let rec = match self.record(n) {
                Ok(r) => r,
                Err(e) => {
                    if bit(&mft_bm, n) {
                        p.push(format!("record {n}: {e}"));
                    }
                    continue;
                }
            };
            if n >= 24 && rec.in_use() != bit(&mft_bm, n) {
                p.push(format!("record {n}: in use {} but the MFT bitmap says {}", rec.in_use(), bit(&mft_bm, n)));
            }
            if !rec.in_use() {
                continue;
            }
            seqs.insert(n, rec.seq());
            let owner = if rec.base() != 0 { rec.base() & 0xFFFF_FFFF_FFFF } else { n };
            for a in &rec.attrs {
                if a.ty() == AT_REPARSE_POINT {
                    reparse.insert(owner);
                }
                if a.ty() == AT_OBJECT_ID {
                    objid.insert(owner);
                }
                if !a.nonres() {
                    continue;
                }
                match a.runs() {
                    Ok(runs) => {
                        for r in runs {
                            let Some(l) = r.lcn else { continue };
                            for c in l..l + r.len {
                                if c >= self.clusters {
                                    p.push(format!("record {n}: attribute 0x{:x} runs past the end of the volume", a.ty()));
                                    break;
                                }
                                let (i, b) = ((c / 8) as usize, 1u8 << (c % 8));
                                if claimed[i] & b != 0 && p.len() < 200 {
                                    p.push(format!("cluster {c} is used twice (record {n}, attribute 0x{:x})", a.ty()));
                                }
                                claimed[i] |= b;
                            }
                        }
                    }
                    Err(e) => p.push(format!("record {n}: {e}")),
                }
            }
            // (a very fragmented file's names may have moved to an extension record)
            let file = if rec.base() != 0 { rec.base() } else { rec.mref() };
            for a in rec.attrs.iter().filter(|a| a.ty() == AT_FILE_NAME && !a.nonres() && a.value().len() >= 0x42) {
                names.push((le64(a.value(), 0) & 0xFFFF_FFFF_FFFF, key_name(a.value()), file, a.value()[0x41]));
            }
            if rec.base() != 0 {
                continue;
            }
            let hdr_links = le16(&rec.hdr, 0x12);
            if n >= 24 && hdr_links != rec.links() && rec.get(AT_ATTRIBUTE_LIST, &[]).is_none() {
                p.push(format!("record {n}: link count {hdr_links}, but it has {} names", rec.links()));
            }
            if rec.is_dir() && rec.get(AT_INDEX_ROOT, &I30).is_some() {
                for e in self.check_index(&rec, &mut p) {
                    indexed.push((n, key_name(&e.key), e.mref));
                }
            }
        }
        // the cluster bitmap against what the records hold
        let b6 = self.record(6).ok();
        let bm = b6.as_ref().and_then(|r| self.read_attr(r, AT_DATA, &[], u64::MAX).ok()).unwrap_or_default();
        let mut wrong = 0;
        for c in 0..self.clusters {
            let (a, b) = (bit(&bm, c), bit(&claimed, c));
            if a != b {
                if wrong < 10 {
                    p.push(format!("cluster {c}: $Bitmap says {}, but {}", if a { "used" } else { "free" }, if b { "a file uses it" } else { "nothing uses it" }));
                }
                wrong += 1;
            }
        }
        if wrong > 10 {
            p.push(format!("... {wrong} clusters wrong in $Bitmap"));
        }
        // names in records against index entries
        let index_set: BTreeSet<(u64, &[u16], u64)> = indexed.iter().map(|(d, n, m)| (*d, n.as_slice(), m & 0xFFFF_FFFF_FFFF)).collect();
        let name_set: BTreeSet<(u64, &[u16], u64)> = names.iter().map(|(d, n, m, _)| (*d, n.as_slice(), m & 0xFFFF_FFFF_FFFF)).collect();
        for (dir, name, mref, ns) in &names {
            if (*mref & 0xFFFF_FFFF_FFFF) == 5 {
                continue;
            }
            if !index_set.contains(&(*dir, name.as_slice(), mref & 0xFFFF_FFFF_FFFF)) {
                p.push(format!("record {}: name {:?} (namespace {ns}) isn't in folder {dir}'s index", mref & 0xFFFF_FFFF_FFFF, utf16_name(name)));
            }
        }
        for (dir, name, mref) in &indexed {
            let num = mref & 0xFFFF_FFFF_FFFF;
            match seqs.get(&num) {
                None => p.push(format!("folder {dir}: {:?} points to record {num}, which isn't in use", utf16_name(name))),
                Some(&s) if s != (mref >> 48) as u16 => p.push(format!("folder {dir}: {:?} points to record {num} with sequence {}, the record has {s}", utf16_name(name), mref >> 48)),
                _ => {}
            }
            if !name_set.contains(&(*dir, name.as_slice(), num)) {
                p.push(format!("folder {dir}: {:?} -> record {num}, which has no such name", utf16_name(name)));
            }
        }
        // $Reparse and $ObjId point only at records that have a reparse point / object id
        for (path, idx, set, what) in [("/$Extend/$Reparse", "$R", &reparse, "a reparse point"), ("/$Extend/$ObjId", "$O", &objid, "an object id")] {
            let units: Vec<u16> = idx.encode_utf16().collect();
            let entries = match self.view_entries(path, &units) {
                Ok(e) => e,
                Err(e) => {
                    p.push(format!("{path}: {e}"));
                    continue;
                }
            };
            let mut bad = 0;
            for e in &entries {
                let m = if idx == "$R" {
                    if e.len() < 0x1C {
                        continue;
                    }
                    le64(e, 0x14)
                } else {
                    let off = le16(e, 0) as usize;
                    if off + 8 > e.len() {
                        continue;
                    }
                    le64(e, off)
                };
                let num = m & 0xFFFF_FFFF_FFFF;
                if !set.contains(&num) {
                    if bad < 10 {
                        p.push(format!("{path}: an entry points to record {num}, which {}", if seqs.contains_key(&num) { format!("has no {what}") } else { "isn't in use".into() }));
                    }
                    bad += 1;
                }
            }
            if bad > 10 {
                p.push(format!("{path}: ... {bad} such entries"));
            }
        }
        p
    }

    /// Every entry of a view index (in order), as raw bytes; empty if the file isn't there.
    pub fn view_entries(&mut self, path: &str, name: &[u16]) -> Result<Vec<Vec<u8>>, String> {
        let Ok(rec) = self.lookup(path) else { return Ok(Vec::new()) };
        let Some(root) = rec.get(AT_INDEX_ROOT, name) else { return Ok(Vec::new()) };
        let v = root.value().to_vec();
        if v.len() < 0x20 {
            return Err("corrupt index root".into());
        }
        let ib = le32(&v, 8) as u64;
        if !(512..=65536).contains(&ib) {
            return Err("corrupt index root".into());
        }
        let unit = if ib >= self.cs { self.cs } else { 512 };
        let (top, top_end) = raw_entries(&v, 0x10 + le32(&v, 0x10) as usize, 0x10 + le32(&v, 0x14) as usize)?;
        let mut runs = Vec::new();
        for a in self.extents(&rec, AT_INDEX_ALLOCATION, name)? {
            runs.extend(a.runs()?);
        }
        let mut all = Vec::new();
        self.raw_walk(&runs, ib, unit, &top, top_end, &mut all, 0)?;
        Ok(all)
    }

    /// Check one folder's index; returns its entries.
    fn check_index(&mut self, dir: &Rec, p: &mut Vec<String>) -> Vec<IEntry> {
        let n = dir.num;
        let (root, _) = match self.root_node(dir) {
            Ok(x) => x,
            Err(e) => {
                p.push(format!("folder {n}: {e}"));
                return Vec::new();
            }
        };
        let runs = self.alloc_runs(dir).unwrap_or_default();
        let (ib, unit) = self.index_geometry(dir).unwrap_or((4096, self.cs));
        let bm = self.read_attr(dir, AT_BITMAP, &I30, u64::MAX).unwrap_or_default();
        let mut seen: Vec<u64> = Vec::new();
        let mut out = Vec::new();
        let mut leaf_depths = Vec::new();
        // (node, lower bound, upper bound, depth)
        let mut stack: Vec<(Node, Option<Vec<u16>>, Option<Vec<u16>>, u32)> = vec![(root, None, None, 0)];
        while let Some((node, lo, hi, depth)) = stack.pop() {
            if depth > 16 {
                p.push(format!("folder {n}: index too deep"));
                break;
            }
            let internal = node.end_sub.is_some();
            if node.entries.iter().any(|e| e.sub.is_some() != internal) {
                p.push(format!("folder {n}: index node {:?} mixes leaf and branch entries", node.vcn));
            }
            if !internal {
                leaf_depths.push(depth);
            }
            let mut prev = lo.clone();
            for e in &node.entries {
                let k = key_name(&e.key);
                if let Some(pv) = &prev {
                    if self.collate(pv, &k) != Ordering::Less {
                        p.push(format!("folder {n}: index out of order at {:?} (after {:?})", utf16_name(&k), utf16_name(pv)));
                    }
                }
                if let Some(h) = &hi {
                    if self.collate(&k, h) != Ordering::Less {
                        p.push(format!("folder {n}: {:?} is in the wrong subtree", utf16_name(&k)));
                    }
                }
                if let Some(v) = e.sub {
                    match self.load_node(dir, &runs, v) {
                        Ok(c) => stack.push((c, prev.clone(), Some(k.clone()), depth + 1)),
                        Err(err) => p.push(format!("folder {n}: block at VCN {v}: {err}")),
                    }
                    seen.push(v);
                }
                out.push(e.clone());
                prev = Some(k);
            }
            if let Some(v) = node.end_sub {
                match self.load_node(dir, &runs, v) {
                    Ok(c) => stack.push((c, prev.clone(), hi.clone(), depth + 1)),
                    Err(err) => p.push(format!("folder {n}: block at VCN {v}: {err}")),
                }
                seen.push(v);
            }
        }
        if leaf_depths.iter().any(|&d| d != leaf_depths[0]) {
            p.push(format!("folder {n}: index leaves at different depths {leaf_depths:?}"));
        }
        let per = (ib / unit).max(1);
        let mut used: Vec<u64> = Vec::new();
        for (i, b) in bm.iter().enumerate() {
            for k in 0..8 {
                if b & (1 << k) != 0 {
                    used.push((i * 8 + k) as u64 * per);
                }
            }
        }
        seen.sort_unstable();
        if seen.windows(2).any(|w| w[0] == w[1]) {
            p.push(format!("folder {n}: an index block is linked twice"));
        }
        if seen != used {
            p.push(format!("folder {n}: index blocks in use {seen:?}, but its bitmap says {used:?}"));
        }
        out
    }

    // ------------------------------------------------------------ writing: plumbing

    fn put(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        self.dev.write_at(off, data).inspect_err(|_| self.broken = true)
    }

    fn set_volume_flags(&mut self, set: u16, clear: u16) -> Result<(), String> {
        let mut vol = self.record(3)?;
        let i = vol.find(AT_VOLUME_INFORMATION, &[]).ok_or("corrupt NTFS: no $VOLUME_INFORMATION")?;
        let mut v = vol.attrs[i].value().to_vec();
        let f = (le16(&v, 10) | set) & !clear;
        put16(&mut v, 10, f);
        vol.attrs[i] = vol.attrs[i].with_value(&v);
        self.write_record(&vol)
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
        if !self.log_reset {
            // like ntfs-3g: an empty $LogFile makes Windows start a fresh log
            let log = self.record(2)?;
            let a = log.get(AT_DATA, &[]).ok_or("corrupt NTFS: $LogFile")?.clone();
            let runs = a.runs()?;
            let size = a.data_size();
            let ones = vec![0xFFu8; 1 << 20];
            let mut p = 0;
            while p < size {
                let n = (size - p).min(ones.len() as u64) as usize;
                self.write_mapped(&runs, p, &ones[..n])?;
                p += n as u64;
            }
            self.dev.flush()?;
            self.log_reset = true;
        }
        if self.bitmap_runs.is_empty() {
            let b = self.record(6)?;
            self.bitmap_runs = b.get(AT_DATA, &[]).ok_or("corrupt NTFS: $Bitmap")?.runs()?;
        }
        if self.mft_bitmap.is_empty() {
            let r0 = self.record(0)?;
            self.mft_bitmap = self.read_attr(&r0, AT_BITMAP, &[], u64::MAX)?;
        }
        self.set_volume_flags(VOLUME_IS_DIRTY, 0)?;
        self.dev.flush()
    }

    fn finish(&mut self, r: Result<(), String>) -> Result<(), String> {
        let tail = (|| {
            let dirty: Vec<u64> = self.chunks.iter().filter(|(_, (_, d))| *d).map(|(k, _)| *k).collect();
            for k in dirty {
                let data = self.chunks[&k].0.clone();
                let runs = self.bitmap_runs.clone();
                self.write_mapped(&runs, k * CHUNK, &data)?;
                self.chunks.get_mut(&k).unwrap().1 = false;
            }
            if self.mft_bitmap_dirty {
                let r0 = self.record(0)?;
                let a = r0.get(AT_BITMAP, &[]).ok_or("corrupt NTFS: $MFT bitmap")?.clone();
                let bm = self.mft_bitmap.clone();
                if a.nonres() {
                    let runs = a.runs()?;
                    self.write_mapped(&runs, 0, &bm[..(a.data_size() as usize).min(bm.len())])?;
                } else {
                    let mut r0 = r0;
                    let i = r0.find(AT_BITMAP, &[]).unwrap();
                    r0.attrs[i] = r0.attrs[i].with_value(&bm);
                    self.write_record(&r0)?;
                }
                self.mft_bitmap_dirty = false;
            }
            self.dev.flush()?;
            self.changes = self.changes.saturating_sub(1);
            if self.changes == 0 && !self.broken {
                self.set_volume_flags(0, VOLUME_IS_DIRTY)?;
                self.dev.flush()?;
            }
            Ok(())
        })();
        r.and(tail)
    }

    // ------------------------------------------------------------ writing: clusters

    fn chunk(&mut self, k: u64) -> Result<&mut Vec<u8>, String> {
        if !self.chunks.contains_key(&k) {
            let total = self.clusters.div_ceil(8);
            let start = k * CHUNK;
            let n = (total - start).min(CHUNK) as usize;
            let mut b = vec![0u8; n];
            let runs = self.bitmap_runs.clone();
            self.read_mapped(&runs, start, &mut b)?;
            self.chunks.insert(k, (b, false));
        }
        Ok(&mut self.chunks.get_mut(&k).unwrap().0)
    }

    fn used(&mut self, c: u64) -> Result<bool, String> {
        let k = c / 8 / CHUNK;
        let i = (c / 8 % CHUNK) as usize;
        Ok(self.chunk(k)?[i] & (1 << (c % 8)) != 0)
    }

    fn mark(&mut self, start: u64, n: u64, used: bool) -> Result<(), String> {
        let end = start + n;
        let mut c = start;
        while c < end {
            let k = c / 8 / CHUNK;
            let stop = ((k + 1) * CHUNK * 8).min(end);
            let b = self.chunk(k)?;
            while c < stop {
                let i = (c / 8 % CHUNK) as usize;
                if c % 8 == 0 && c + 8 <= stop {
                    // whole bytes at a time (freeing a big file touches millions of bits)
                    b[i] = if used { 0xFF } else { 0 };
                    c += 8;
                    continue;
                }
                if used {
                    b[i] |= 1 << (c % 8);
                } else {
                    b[i] &= !(1 << (c % 8));
                }
                c += 1;
            }
            self.chunks.get_mut(&k).unwrap().1 = true;
        }
        Ok(())
    }

    /// n clusters: one run if possible, otherwise the first free runs from the hint on.
    fn alloc(&mut self, n: u64, near: Option<u64>) -> Result<Vec<(u64, u64)>, String> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let total = self.clusters;
        let start = near.unwrap_or(self.hint) % total;
        // pass 1: a whole run; pass 2: pieces
        for whole in [true, false] {
            let mut got: Vec<(u64, u64)> = Vec::new();
            let mut left = n;
            let mut c = start;
            let mut scanned = 0u64;
            while scanned < total && left > 0 {
                if c % 8 == 0 && c + 8 <= total {
                    let k = c / 8 / CHUNK;
                    let i = (c / 8 % CHUNK) as usize;
                    if self.chunk(k)?[i] == 0xFF {
                        c = (c + 8) % total;
                        scanned += 8;
                        continue;
                    }
                }
                if !self.used(c)? {
                    let s = c;
                    let mut len = 0;
                    while c < total && len < left && !self.used(c)? {
                        len += 1;
                        c += 1;
                    }
                    scanned += len;
                    if whole {
                        if len >= n {
                            got.push((s, n));
                            left = 0;
                            break;
                        }
                    } else {
                        got.push((s, len));
                        left -= len;
                    }
                    if c >= total {
                        c = 0;
                    }
                    continue;
                }
                c = (c + 1) % total;
                scanned += 1;
            }
            if left == 0 {
                for &(s, l) in &got {
                    self.mark(s, l, true)?;
                }
                self.hint = got.last().map(|&(s, l)| s + l).unwrap_or(self.hint) % total;
                return Ok(got);
            }
        }
        Err("disk full".into())
    }

    fn free_runs(&mut self, runs: &[Run]) -> Result<(), String> {
        for r in runs {
            if let Some(l) = r.lcn {
                if l + r.len <= self.clusters {
                    self.mark(l, r.len, false)?;
                }
            }
        }
        Ok(())
    }

    fn to_runs(pieces: &[(u64, u64)], mut vcn: u64) -> Vec<Run> {
        let mut out = Vec::new();
        for &(s, l) in pieces {
            out.push(Run { vcn, len: l, lcn: Some(s) });
            vcn += l;
        }
        out
    }

    // ------------------------------------------------------------ writing: MFT records

    fn mft_bit(&self, n: u64) -> bool {
        self.mft_bitmap.get((n / 8) as usize).is_some_and(|b| b & (1 << (n % 8)) != 0)
    }

    fn set_mft_bit(&mut self, n: u64, used: bool) {
        let i = (n / 8) as usize;
        if i >= self.mft_bitmap.len() {
            return;
        }
        if used {
            self.mft_bitmap[i] |= 1 << (n % 8);
        } else {
            self.mft_bitmap[i] &= !(1 << (n % 8));
        }
        self.mft_bitmap_dirty = true;
    }

    /// A free MFT record number (the MFT grows when it is full).
    fn alloc_record(&mut self) -> Result<u64, String> {
        for _ in 0..2 {
            let count = self.record_count().min(self.mft_bitmap.len() as u64 * 8);
            if let Some(n) = (FIRST_USER_RECORD..count).find(|&n| !self.mft_bit(n)) {
                self.set_mft_bit(n, true);
                return Ok(n);
            }
            self.grow_mft()?;
        }
        Err("the MFT is full".into())
    }

    /// Add 64 records to $MFT (and room in its bitmap).
    fn grow_mft(&mut self) -> Result<(), String> {
        let mut r0 = self.record(0)?;
        if r0.get(AT_ATTRIBUTE_LIST, &[]).is_some() {
            return Err("this volume's MFT is too fragmented for GH.OS.T to grow".into());
        }
        let di = r0.find(AT_DATA, &[]).ok_or("corrupt NTFS: $MFT")?;
        let data = r0.attrs[di].clone();
        let old_size = data.data_size();
        let add = 64 * self.rec_size;
        let need = (old_size + add).div_ceil(self.cs) * self.cs;
        let mut runs = data.runs()?;
        let mut alloc = data.alloc_size();
        if need > alloc {
            let n = (need - alloc) / self.cs;
            let end = runs.last().and_then(|r| r.lcn.map(|l| l + r.len));
            let pieces = self.alloc(n, end)?;
            let vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
            runs.extend(Self::to_runs(&pieces, vcn));
            merge_runs(&mut runs);
            alloc = need;
        }
        let new_size = old_size + add;
        let mut na = Attr::nonresident(AT_DATA, &[], &runs, alloc, new_size, new_size, data.id());
        put16(&mut na.raw, 0x0C, data.flags());
        r0.attrs[di] = na;
        self.mft_runs = runs.clone();
        self.mft_size = new_size;
        // format the new records (empty, not in use)
        let first_new = old_size / self.rec_size;
        for n in first_new..new_size / self.rec_size {
            let hdr = self.fresh_header(n, 0, 0);
            let rec = Rec { num: n, hdr, attrs: Vec::new() };
            self.write_record(&rec)?;
        }
        // the bitmap needs a bit per record, in whole 8-byte steps
        let bytes = ((new_size / self.rec_size).div_ceil(64) * 8) as usize;
        if bytes > self.mft_bitmap.len() {
            self.mft_bitmap.resize(bytes, 0);
            let bi = r0.find(AT_BITMAP, &[]).ok_or("corrupt NTFS: $MFT bitmap")?;
            let ba = r0.attrs[bi].clone();
            if ba.nonres() {
                let mut bruns = ba.runs()?;
                let mut balloc = ba.alloc_size();
                if bytes as u64 > balloc {
                    let n = (bytes as u64 - balloc).div_ceil(self.cs);
                    let end = bruns.last().and_then(|r| r.lcn.map(|l| l + r.len));
                    let pieces = self.alloc(n, end)?;
                    let vcn = bruns.last().map(|r| r.vcn + r.len).unwrap_or(0);
                    bruns.extend(Self::to_runs(&pieces, vcn));
                    merge_runs(&mut bruns);
                    balloc += n * self.cs;
                    // zero the new bitmap clusters
                    for &(s, l) in &pieces {
                        self.put(s * self.cs, &vec![0u8; (l * self.cs) as usize])?;
                    }
                }
                let mut nb = Attr::nonresident(AT_BITMAP, &[], &bruns, balloc, bytes as u64, bytes as u64, ba.id());
                put16(&mut nb.raw, 0x0C, ba.flags());
                r0.attrs[bi] = nb;
            } else {
                r0.attrs[bi] = ba.with_value(&self.mft_bitmap.clone());
            }
            self.mft_bitmap_dirty = true;
        }
        if !self.fits(&r0) {
            return Err("this volume's MFT is too fragmented for GH.OS.T to grow".into());
        }
        self.write_record(&r0)
    }

    /// Header bytes of a record: magic, fixup array, sequence number, flags.
    fn fresh_header(&self, num: u64, seq: u16, flags: u16) -> Vec<u8> {
        let uc = (self.rec_size / 512) as usize + 1;
        let first = align8(0x30 + uc * 2);
        let mut h = vec![0u8; first];
        h[0..4].copy_from_slice(b"FILE");
        put16(&mut h, 4, 0x30);
        put16(&mut h, 6, uc as u16);
        put16(&mut h, 0x10, seq);
        put16(&mut h, 0x14, first as u16);
        put16(&mut h, 0x16, flags);
        put32(&mut h, 0x2C, num as u32);
        h
    }

    /// Free a record: no longer in use, and its sequence number moves on.
    fn free_record(&mut self, r: &Rec) -> Result<(), String> {
        let mut seq = r.seq().wrapping_add(1);
        if seq == 0 {
            seq = 1;
        }
        let mut hdr = r.hdr.clone();
        put16(&mut hdr, 0x10, seq);
        put16(&mut hdr, 0x16, r.flags() & !(MFT_RECORD_IN_USE | MFT_RECORD_IS_DIR));
        let dead = Rec { num: r.num, hdr, attrs: r.attrs.clone() };
        self.write_record(&dead)?;
        self.set_mft_bit(r.num, false);
        Ok(())
    }

    // ------------------------------------------------------------ writing: folder indexes

    fn node_capacity(&self, ib: u64) -> usize {
        let uc = (ib / 512) as usize + 1;
        let eo = align8(0x28 + uc * 2);
        ib as usize - eo
    }

    fn write_node(&mut self, dir: &Rec, runs: &[Run], node: &Node) -> Result<(), String> {
        let (ib, unit) = self.index_geometry(dir)?;
        let vcn = node.vcn.ok_or("internal error: root is not a block")?;
        let uc = (ib / 512) as usize + 1;
        let eo = align8(0x28 + uc * 2);
        let ents = ser_entries(&node.entries, node.end_sub);
        if eo + ents.len() > ib as usize {
            return Err("internal error: index node overflow".into());
        }
        let mut b = vec![0u8; ib as usize];
        b[0..4].copy_from_slice(b"INDX");
        put16(&mut b, 4, 0x28);
        put16(&mut b, 6, uc as u16);
        put64(&mut b, 0x10, vcn);
        put32(&mut b, 0x18, (eo - 0x18) as u32);
        put32(&mut b, 0x1C, (eo - 0x18 + ents.len()) as u32);
        put32(&mut b, 0x20, (ib - 0x18) as u32);
        b[0x24] = node.end_sub.is_some() as u8;
        b[eo..eo + ents.len()].copy_from_slice(&ents);
        self.fix(&mut b);
        self.write_mapped(runs, vcn * unit, &b)
    }

    /// Put a root node into the folder's record; false if the record has no room for it.
    fn set_root(&mut self, dir: &mut Rec, node: &Node, info: &[u8]) -> Result<bool, String> {
        let ents = ser_entries(&node.entries, node.end_sub);
        let mut v = vec![0u8; 0x20];
        v[..0x10].copy_from_slice(info);
        put32(&mut v, 0x10, 0x10);
        put32(&mut v, 0x14, (0x10 + ents.len()) as u32);
        put32(&mut v, 0x18, (0x10 + ents.len()) as u32);
        v[0x1C] = node.end_sub.is_some() as u8;
        v.extend(ents);
        let i = dir.find(AT_INDEX_ROOT, &I30).ok_or("not a directory")?;
        let old = dir.attrs[i].clone();
        dir.attrs[i] = old.with_value(&v);
        if !self.fits(dir) {
            dir.attrs[i] = old;
            return Ok(false);
        }
        Ok(true)
    }

    fn store(&mut self, dir: &mut Rec, node: &Node, info: &[u8]) -> Result<bool, String> {
        match node.vcn {
            None => {
                if self.set_root(dir, node, info)? {
                    self.write_record(dir)?;
                    return Ok(true);
                }
                Ok(false)
            }
            Some(_) => {
                let (ib, _) = self.index_geometry(dir)?;
                let len: usize = node.entries.iter().map(entry_len).sum::<usize>() + 0x10 + if node.end_sub.is_some() { 8 } else { 0 };
                if len > self.node_capacity(ib) {
                    return Ok(false);
                }
                let runs = self.alloc_runs(dir)?;
                self.write_node(dir, &runs, node)?;
                Ok(true)
            }
        }
    }

    fn idx_insert(&mut self, dir: &mut Rec, e: IEntry) -> Result<(), String> {
        let name = key_name(&e.key);
        let (mut node, info) = self.root_node(dir)?;
        let runs = self.alloc_runs(dir)?;
        for _ in 0..32 {
            let pos = node.entries.iter().position(|x| self.collate(&key_name(&x.key), &name) == Ordering::Greater).unwrap_or(node.entries.len());
            let sub = if pos < node.entries.len() { node.entries[pos].sub } else { node.end_sub };
            match sub {
                Some(v) => node = self.load_node(dir, &runs, v)?,
                None => {
                    node.entries.insert(pos, IEntry { sub: None, ..e.clone() });
                    if self.store(dir, &node, &info)? {
                        return Ok(());
                    }
                    break;
                }
            }
        }
        let mut all = self.idx_all(dir)?;
        all.push(e);
        self.idx_rebuild(dir, all)
    }

    /// Remove the entry for (name, file) from a folder.
    fn idx_remove(&mut self, dir: &mut Rec, name: &[u16], mref: u64) -> Result<(), String> {
        let (root, info) = self.root_node(dir)?;
        let runs = self.alloc_runs(dir)?;
        let mut node = root;
        let num = mref & 0xFFFF_FFFF_FFFF;
        for _ in 0..32 {
            let mut next = node.end_sub;
            let mut found = None;
            for (i, e) in node.entries.iter().enumerate() {
                let k = key_name(&e.key);
                if (e.mref & 0xFFFF_FFFF_FFFF) == num && k == name {
                    found = Some(i);
                    break;
                }
                if self.collate(&k, name) == Ordering::Greater {
                    next = e.sub;
                    break;
                }
            }
            if let Some(i) = found {
                let leaf = node.entries[i].sub.is_none();
                if leaf && (node.vcn.is_none() || node.entries.len() > 1) {
                    node.entries.remove(i);
                    if self.store(dir, &node, &info)? {
                        return Ok(());
                    }
                }
                break;
            }
            match next {
                Some(v) => node = self.load_node(dir, &runs, v)?,
                None => break,
            }
        }
        let mut all = self.idx_all(dir)?;
        let before = all.len();
        all.retain(|e| !((e.mref & 0xFFFF_FFFF_FFFF) == num && key_name(&e.key) == name));
        if all.len() == before {
            return Err("not found".into());
        }
        self.idx_rebuild(dir, all)
    }

    /// Replace the key of (name, file) in place (sizes and times changed, same length).
    fn idx_update(&mut self, dir: &mut Rec, name: &[u16], mref: u64, key: &[u8]) -> Result<(), String> {
        let (root, info) = self.root_node(dir)?;
        let runs = self.alloc_runs(dir)?;
        let mut node = root;
        let num = mref & 0xFFFF_FFFF_FFFF;
        for _ in 0..32 {
            let mut next = node.end_sub;
            for i in 0..node.entries.len() {
                let k = key_name(&node.entries[i].key);
                if (node.entries[i].mref & 0xFFFF_FFFF_FFFF) == num && k == name {
                    node.entries[i].key = key.to_vec();
                    node.entries[i].mref = mref;
                    if self.store(dir, &node, &info)? {
                        return Ok(());
                    }
                    return Err("internal error: index entry grew".into());
                }
                if self.collate(&k, name) == Ordering::Greater {
                    next = node.entries[i].sub;
                    break;
                }
            }
            match next {
                Some(v) => node = self.load_node(dir, &runs, v)?,
                None => break,
            }
        }
        Ok(()) // not indexed under that name: nothing to refresh
    }

    /// Rewrite a folder's whole index from its entries.
    fn idx_rebuild(&mut self, dir: &mut Rec, mut all: Vec<IEntry>) -> Result<(), String> {
        all.sort_by(|a, b| self.collate(&key_name(&a.key), &key_name(&b.key)));
        let (_, info) = self.root_node(dir)?;
        let (ib, unit) = self.index_geometry(dir)?;
        for e in &mut all {
            e.sub = None;
        }
        let has_alloc = dir.get(AT_INDEX_ALLOCATION, &I30).is_some();
        if !has_alloc {
            let small = Node { vcn: None, entries: all.clone(), end_sub: None };
            if self.set_root(dir, &small, &info)? {
                return self.write_record(dir);
            }
            // the folder outgrows its record: it gets index blocks
            let id = dir.next_id();
            dir.insert(Attr::nonresident(AT_INDEX_ALLOCATION, &I30, &[], 0, 0, 0, id));
            let id = dir.next_id();
            dir.insert(Attr::resident(AT_BITMAP, &I30, &[0u8; 8], id, false));
        }
        let cap = self.node_capacity(ib);
        let per_vcn = ib / unit;
        let mut blocks: Vec<Node> = Vec::new();
        // leaves, with the entry between two leaves going up a level
        let mut level: Vec<IEntry> = Vec::new();
        let mut cur: Vec<IEntry> = Vec::new();
        let mut used = 0x10usize;
        for e in all {
            if used + entry_len(&e) <= cap {
                used += entry_len(&e);
                cur.push(e);
            } else {
                let vcn = blocks.len() as u64 * per_vcn;
                blocks.push(Node { vcn: Some(vcn), entries: core::mem::take(&mut cur), end_sub: None });
                level.push(IEntry { sub: Some(vcn), ..e });
                used = 0x10;
            }
        }
        if cur.is_empty() && !level.is_empty() {
            // the last entry went up with nothing to its right: it becomes the last leaf, and
            // the leaf before gives up its last entry as the separator
            let s = level.pop().unwrap();
            let lk = blocks.last_mut().unwrap();
            let x = lk.entries.pop().ok_or("internal error: empty index leaf")?;
            let lv = lk.vcn;
            level.push(IEntry { sub: lv, ..x });
            cur.push(IEntry { sub: None, ..s });
        }
        let vcn = blocks.len() as u64 * per_vcn;
        blocks.push(Node { vcn: Some(vcn), entries: cur, end_sub: None });
        let mut last = vcn;
        // internal levels until the top fits in the root
        loop {
            let top = Node { vcn: None, entries: level.clone(), end_sub: Some(last) };
            if self.set_root(dir, &top, &info)? {
                break;
            }
            if level.is_empty() || blocks.len() > 1 << 20 {
                return Err("this folder's record is too full for GH.OS.T to change it".into());
            }
            let mut next: Vec<IEntry> = Vec::new();
            let mut cur: Vec<IEntry> = Vec::new();
            let mut used = 0x18usize;
            for e in core::mem::take(&mut level) {
                if used + entry_len(&e) <= cap {
                    used += entry_len(&e);
                    cur.push(e);
                } else {
                    let vcn = blocks.len() as u64 * per_vcn;
                    blocks.push(Node { vcn: Some(vcn), entries: core::mem::take(&mut cur), end_sub: e.sub });
                    next.push(IEntry { sub: Some(vcn), ..e });
                    used = 0x18;
                }
            }
            if cur.is_empty() && !next.is_empty() {
                // as with leaves: p becomes the last node's entry, the node before gives up
                // its last entry as the separator
                let p = next.pop().unwrap();
                let n = blocks.last_mut().unwrap();
                let porig = n.end_sub;
                let x = n.entries.pop().ok_or("internal error: empty index node")?;
                n.end_sub = x.sub;
                let nv = n.vcn;
                next.push(IEntry { sub: nv, ..x });
                cur = vec![IEntry { sub: porig, ..p }];
            }
            let vcn = blocks.len() as u64 * per_vcn;
            blocks.push(Node { vcn: Some(vcn), entries: cur, end_sub: Some(last) });
            last = vcn;
            level = next;
        }
        // room for the blocks in $INDEX_ALLOCATION, and the bitmap of blocks in use
        let ai = dir.find(AT_INDEX_ALLOCATION, &I30).ok_or("corrupt NTFS: index allocation")?;
        let a = dir.attrs[ai].clone();
        if a.start_vcn() != 0 || dir.get(AT_ATTRIBUTE_LIST, &[]).is_some() {
            return Err("this folder is too large for GH.OS.T to change yet".into());
        }
        let mut runs = a.runs()?;
        let need = blocks.len() as u64 * ib;
        let mut alloc = a.alloc_size();
        if need > alloc {
            let n = (need - alloc).div_ceil(self.cs);
            let near = runs.last().and_then(|r| r.lcn.map(|l| l + r.len));
            let pieces = self.alloc(n, near)?;
            let vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
            runs.extend(Self::to_runs(&pieces, vcn));
            merge_runs(&mut runs);
            alloc += n * self.cs;
        }
        let total_blocks = alloc / ib;
        let size = total_blocks * ib;
        let mut na = Attr::nonresident(AT_INDEX_ALLOCATION, &I30, &runs, alloc, size, size, a.id());
        put16(&mut na.raw, 0x0C, a.flags());
        dir.attrs[ai] = na;
        let mut bm = vec![0u8; (total_blocks.div_ceil(64) * 8) as usize];
        for i in 0..blocks.len() {
            bm[i / 8] |= 1 << (i % 8);
        }
        let bi = dir.find(AT_BITMAP, &I30).ok_or("corrupt NTFS: index bitmap")?;
        if dir.attrs[bi].nonres() {
            return Err("this folder is too large for GH.OS.T to change yet".into());
        }
        dir.attrs[bi] = dir.attrs[bi].with_value(&bm);
        let top = Node { vcn: None, entries: level, end_sub: Some(last) };
        if !self.set_root(dir, &top, &info)? {
            return Err("this folder is too large for GH.OS.T to change yet".into());
        }
        for b in &blocks {
            self.write_node(dir, &runs, b)?;
        }
        self.write_record(dir)
    }

    // ------------------------------------------------------------ writing: files

    fn check_name(name: &str) -> Result<Vec<u16>, String> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let base = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&base.as_str()) || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit() && base.as_bytes()[3] != b'0');
        if units.is_empty() || units.len() > 255 || name == "." || name == ".." || name.ends_with(' ') || name.ends_with('.') || reserved || name.chars().any(|c| (c as u32) < 0x20 || "\"*/:<>?\\|".contains(c)) {
            return Err("invalid name".into());
        }
        Ok(units)
    }

    fn file_name_value(&self, parent: u64, name: &[u16], times: u64, alloc: u64, size: u64, attrs: u32) -> Vec<u8> {
        let mut v = vec![0u8; 0x42 + name.len() * 2];
        put64(&mut v, 0, parent);
        for o in [8, 0x10, 0x18, 0x20] {
            put64(&mut v, o, times);
        }
        put64(&mut v, 0x28, alloc);
        put64(&mut v, 0x30, size);
        put32(&mut v, 0x38, attrs);
        v[0x40] = name.len() as u8;
        v[0x41] = NS_POSIX;
        for (i, &c) in name.iter().enumerate() {
            put16(&mut v, 0x42 + i * 2, c);
        }
        v
    }

    /// $STANDARD_INFORMATION for a new file, in the style of its folder (security ID or not).
    fn new_si(&self, parent: &Rec, now: u64, attrs: u32) -> Vec<u8> {
        let psi = parent.get(AT_STANDARD_INFORMATION, &[]).map(|a| a.value().to_vec()).unwrap_or_default();
        let mut v = vec![0u8; if psi.len() >= 0x48 { 0x48 } else { 0x30 }];
        for o in [0, 8, 0x10, 0x18] {
            put64(&mut v, o, now);
        }
        put32(&mut v, 0x20, attrs);
        if v.len() >= 0x48 {
            v[0x34..0x38].copy_from_slice(&psi[0x34..0x38]);
        }
        v
    }

    /// A new file or folder record (not yet written).
    fn new_record(&mut self, parent: &Rec, name: &[u16], dir: bool) -> Result<Rec, String> {
        let num = self.alloc_record()?;
        let old_seq = self.read_raw_record(num).ok().filter(|b| &b[0..4] == b"FILE").map(|b| le16(&b, 0x10)).unwrap_or(0);
        let seq = old_seq.max(1);
        let flags = MFT_RECORD_IN_USE | if dir { MFT_RECORD_IS_DIR } else { 0 };
        let mut r = Rec { num, hdr: self.fresh_header(num, seq, flags), attrs: Vec::new() };
        let now = filetime((self.now)());
        let id = r.next_id();
        r.insert(Attr::resident(AT_STANDARD_INFORMATION, &[], &self.new_si(parent, now, FILE_ATTR_ARCHIVE), id, false));
        let fattrs = FILE_ATTR_ARCHIVE | if dir { FILE_ATTR_DIR_INDEX } else { 0 };
        let fname = self.file_name_value(parent.mref(), name, now, 0, 0, fattrs);
        let id = r.next_id();
        r.insert(Attr::resident(AT_FILE_NAME, &[], &fname, id, true));
        // a folder without $Secure IDs gives each file its own descriptor: copy it
        let psi_len = parent.get(AT_STANDARD_INFORMATION, &[]).map(|a| a.value().len()).unwrap_or(0);
        if psi_len < 0x48 {
            if let Some(sd) = parent.get(AT_SECURITY_DESCRIPTOR, &[]) {
                if !sd.nonres() {
                    let id = r.next_id();
                    r.insert(Attr::resident(AT_SECURITY_DESCRIPTOR, &[], &sd.value().to_vec(), id, false));
                }
            }
        }
        Ok(r)
    }

    /// Put data into a record's unnamed $DATA (resident when it fits); returns the clusters it
    /// took, so a failure can give them back.
    fn set_data(&mut self, r: &mut Rec, data: &[u8]) -> Result<Vec<Run>, String> {
        self.set_data_as(r, data, false)
    }

    fn set_data_as(&mut self, r: &mut Rec, data: &[u8], outside: bool) -> Result<Vec<Run>, String> {
        let old = r.find(AT_DATA, &[]);
        let id = match old {
            Some(i) => r.attrs[i].id(),
            None => r.next_id(),
        };
        if let Some(i) = old {
            r.attrs.remove(i);
        }
        if data.len() <= 640 && !outside {
            r.insert(Attr::resident(AT_DATA, &[], data, id, false));
            if self.fits(r) {
                return Ok(Vec::new());
            }
            let i = r.find(AT_DATA, &[]).unwrap();
            r.attrs.remove(i);
        }
        let n = (data.len() as u64).div_ceil(self.cs);
        let pieces = self.alloc(n, None)?;
        let runs = Self::to_runs(&pieces, 0);
        let mut pos = 0usize;
        for &(s, l) in &pieces {
            let len = (l * self.cs) as usize;
            let end = (pos + len).min(data.len());
            self.put(s * self.cs, &data[pos..end])?;
            if pos + len > end {
                self.put(s * self.cs + (end - pos) as u64, &vec![0u8; pos + len - end])?;
            }
            pos += len;
        }
        r.insert(Attr::nonresident(AT_DATA, &[], &runs, n * self.cs, data.len() as u64, data.len() as u64, id));
        if let Err(e) = self.make_room(r) {
            self.free_runs(&runs)?;
            return Err(e);
        }
        Ok(runs)
    }

    /// Move an attribute's value out of the record into clusters.
    fn to_nonresident(&mut self, r: &mut Rec, i: usize) -> Result<(), String> {
        let a = r.attrs[i].clone();
        let v = a.value().to_vec();
        let n = (v.len() as u64).div_ceil(self.cs).max(1);
        let pieces = self.alloc(n, None)?;
        let runs = Self::to_runs(&pieces, 0);
        let mut buf = v.clone();
        buf.resize((n * self.cs) as usize, 0);
        let mut pos = 0usize;
        for &(s, l) in &pieces {
            let len = (l * self.cs) as usize;
            self.put(s * self.cs, &buf[pos..pos + len])?;
            pos += len;
        }
        let mut na = Attr::nonresident(a.ty(), &a.name(), &runs, n * self.cs, v.len() as u64, v.len() as u64, a.id());
        put16(&mut na.raw, 0x0C, a.flags());
        r.attrs[i] = na;
        Ok(())
    }

    /// A record too full to write: move its biggest movable attributes (unnamed $DATA, the
    /// security descriptor) out into clusters, as Windows does.
    fn make_room(&mut self, r: &mut Rec) -> Result<(), String> {
        while !self.fits(r) {
            let pick = r
                .attrs
                .iter()
                .enumerate()
                .filter(|(_, a)| !a.nonres() && ((a.ty() == AT_DATA && a.name().is_empty()) || a.ty() == AT_SECURITY_DESCRIPTOR) && a.raw.len() > 0x48)
                .max_by_key(|(_, a)| a.raw.len())
                .map(|(i, _)| i);
            match pick {
                Some(i) => self.to_nonresident(r, i)?,
                // a folder keeping its names in the record: they move out to index blocks
                None if r.is_dir() && self.root_node(r).is_ok_and(|(n, _)| !n.entries.is_empty()) => {
                    let all = self.idx_all(r)?;
                    self.idx_rebuild(r, all)?;
                }
                None => return Err("this file's MFT record is full (GH.OS.T can't split records yet)".into()),
            }
        }
        Ok(())
    }

    /// Clusters held by every non-resident attribute of a record (and its extensions).
    fn all_runs(&mut self, r: &Rec) -> Result<Vec<Run>, String> {
        let mut out = Vec::new();
        let mut recs = vec![r.clone()];
        if let Some(list) = r.get(AT_ATTRIBUTE_LIST, &[]).cloned() {
            if list.nonres() {
                out.extend(list.runs()?);
            }
            let data = if list.nonres() { self.read_nonres(&list, &list.runs()?, u64::MAX)? } else { list.value().to_vec() };
            let mut p = 0;
            let mut seen = Vec::new();
            while p + 0x1A <= data.len() {
                let len = le16(&data, p + 4) as usize;
                if len < 0x1A {
                    break;
                }
                let m = le64(&data, p + 0x10) & 0xFFFF_FFFF_FFFF;
                if m != r.num && !seen.contains(&m) {
                    seen.push(m);
                    recs.push(self.record(m)?);
                }
                p += len;
            }
        }
        for rec in &recs {
            for a in &rec.attrs {
                if a.nonres() && a.ty() != AT_ATTRIBUTE_LIST {
                    out.extend(a.runs()?);
                }
            }
        }
        Ok(out)
    }

    /// Free a record, its extension records and all their clusters.
    fn destroy(&mut self, r: &Rec) -> Result<(), String> {
        let runs = self.all_runs(r)?;
        if let Some(list) = r.get(AT_ATTRIBUTE_LIST, &[]).cloned() {
            let data = if list.nonres() { self.read_nonres(&list, &list.runs()?, u64::MAX)? } else { list.value().to_vec() };
            let mut p = 0;
            let mut seen = Vec::new();
            while p + 0x1A <= data.len() {
                let len = le16(&data, p + 4) as usize;
                if len < 0x1A {
                    break;
                }
                let m = le64(&data, p + 0x10) & 0xFFFF_FFFF_FFFF;
                if m != r.num && !seen.contains(&m) {
                    seen.push(m);
                    let ext = self.record(m)?;
                    self.free_record(&ext)?;
                }
                p += len;
            }
        }
        self.free_record(r)?;
        self.free_runs(&runs)
    }

    /// The parent folder and name a path names.
    fn parent_and_name(&mut self, path: &str) -> Result<(Rec, String, Vec<u16>), String> {
        let (parent, name) = split(path)?;
        let dir = self.lookup(&parent)?;
        if !dir.is_dir() {
            return Err("not a directory".into());
        }
        let units: Vec<u16> = name.encode_utf16().collect();
        Ok((dir, name, units))
    }

    /// The $FILE_NAME attributes of a record that live in a folder.
    fn names_in(r: &Rec, dir: u64) -> Vec<(usize, Vec<u16>, u8)> {
        r.attrs
            .iter()
            .enumerate()
            .filter(|(_, a)| a.ty() == AT_FILE_NAME && !a.nonres() && a.value().len() >= 0x42 && le64(a.value(), 0) & 0xFFFF_FFFF_FFFF == dir)
            .map(|(i, a)| (i, key_name(a.value()), a.value()[0x41]))
            .collect()
    }

    pub fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let h = self.create(path, data.len() as u64)?;
        if let Err(e) = self.write_at(h, 0, data) {
            self.abort(h);
            return Err(e);
        }
        self.close(h)
    }

    /// Start writing a file of `size` bytes in pieces (`write_at`, then `close`). Its clusters
    /// are set aside now (small files wait in memory: they may fit in the MFT record); the file
    /// appears (or the old contents go) only at `close`.
    pub fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (dir, name, units) = self.parent_and_name(path)?;
        Self::check_name(&name)?;
        if let Some(e) = self.idx_lookup(&dir, &units)? {
            if le32(&e.key, 0x38) & FILE_ATTR_DIR_INDEX != 0 {
                return Err("is a directory".into());
            }
        }
        self.begin()?;
        let payload = if size <= 640 {
            Payload::Inline(vec![0u8; size as usize])
        } else {
            match self.alloc(size.div_ceil(self.cs), None) {
                Ok(pieces) => Payload::Runs(Self::to_runs(&pieces, 0), size),
                Err(e) => {
                    let _ = self.finish(Ok(()));
                    return Err(e);
                }
            }
        };
        let h = self.next_handle;
        self.next_handle += 1;
        self.pending.insert(h, (path.to_string(), payload));
        Ok(h)
    }

    /// Write part of a file started with `create`.
    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
        let (_, payload) = self.pending.get_mut(&h).ok_or("no such file being written")?;
        match payload {
            Payload::Inline(b) => {
                let end = off as usize + data.len();
                if end > b.len() {
                    return Err("write past the end of the file".into());
                }
                b[off as usize..end].copy_from_slice(data);
                Ok(())
            }
            Payload::Runs(runs, size) => {
                if off + data.len() as u64 > *size {
                    return Err("write past the end of the file".into());
                }
                let runs = runs.clone();
                self.write_mapped(&runs, off, data)
            }
        }
    }

    /// Give up a file started with `create`: its clusters are freed, nothing else changes.
    pub fn abort(&mut self, h: u64) {
        if let Some((_, payload)) = self.pending.remove(&h) {
            if let Payload::Runs(runs, _) = payload {
                let _ = self.free_runs(&runs);
            }
            let _ = self.finish(Ok(()));
        }
    }

    /// Finish a file started with `create`: its record and folder entry are written (or the
    /// old record gets the new data and its old clusters are freed).
    pub fn close(&mut self, h: u64) -> Result<(), String> {
        let (path, payload) = self.pending.remove(&h).ok_or("no such file being written")?;
        let mut taken = false;
        let r = self.close_inner(&path, &payload, &mut taken);
        if r.is_err() && !taken {
            if let Payload::Runs(runs, _) = &payload {
                let _ = self.free_runs(runs);
            }
        }
        self.finish(r)
    }

    fn close_inner(&mut self, path: &str, payload: &Payload, taken: &mut bool) -> Result<(), String> {
        let size = match payload {
            Payload::Inline(b) => b.len() as u64,
            Payload::Runs(runs, size) => {
                // the rest of the last cluster is zeroed
                let alloc: u64 = runs.iter().map(|r| r.len).sum::<u64>() * self.cs;
                if alloc > *size {
                    let runs = runs.clone();
                    self.write_mapped(&runs, *size, &vec![0u8; (alloc - size) as usize])?;
                }
                *size
            }
        };
        let (mut dir, _, units) = self.parent_and_name(path)?;
        let existing = self.idx_lookup(&dir, &units)?;
        match existing {
            Some(e) => {
                if le32(&e.key, 0x38) & FILE_ATTR_DIR_INDEX != 0 {
                    return Err("is a directory".into());
                }
                let mut f = self.record(e.mref & 0xFFFF_FFFF_FFFF)?;
                let encrypted = f.get(AT_DATA, &[]).is_some_and(|a| a.flags() & 0x4000 != 0) || f.get(AT_STANDARD_INFORMATION, &[]).is_some_and(|a| le32(a.value(), 0x20) & 0x4000 != 0);
                if f.get(AT_ATTRIBUTE_LIST, &[]).is_some() || f.get(AT_REPARSE_POINT, &[]).is_some() || encrypted {
                    // split over several records, a link, or EFS-encrypted (new contents
                    // can't be encrypted here): replace it with a plain file
                    self.unlink(&mut dir, &mut f, &key_name(&e.key))?;
                    let mut dir = self.record(dir.num)?;
                    return self.make_file(&mut dir, &units, payload, size, taken);
                }
                let old = match f.get(AT_DATA, &[]) {
                    Some(a) if a.nonres() => a.runs()?,
                    _ => Vec::new(),
                };
                let new_runs = self.place(&mut f, payload)?;
                let now = filetime((self.now)());
                let alloc = f.get(AT_DATA, &[]).map(|a| if a.nonres() { a.alloc_size() } else { align8(size as usize) as u64 }).unwrap_or(0);
                if let Some(i) = f.find(AT_STANDARD_INFORMATION, &[]) {
                    let mut v = f.attrs[i].value().to_vec();
                    for o in [8, 0x10, 0x18] {
                        put64(&mut v, o, now);
                    }
                    let a = le32(&v, 0x20) | FILE_ATTR_ARCHIVE;
                    put32(&mut v, 0x20, a & !0x0800);
                    f.attrs[i] = f.attrs[i].with_value(&v);
                }
                let mut key = e.key.clone();
                for (i, _, _) in Self::names_in(&f, dir.num) {
                    let mut v = f.attrs[i].value().to_vec();
                    for o in [0x10, 0x18, 0x20] {
                        put64(&mut v, o, now);
                    }
                    put64(&mut v, 0x28, alloc);
                    put64(&mut v, 0x30, size);
                    // the new contents aren't compressed
                    let fa = le32(&v, 0x38) & !0x0800;
                    put32(&mut v, 0x38, fa);
                    f.attrs[i] = f.attrs[i].with_value(&v);
                    if key_name(&v) == key_name(&e.key) {
                        key = v;
                    }
                }
                if let Err(err) = self.write_record(&f) {
                    self.free_runs(&new_runs)?;
                    return Err(err);
                }
                *taken = true;
                self.free_runs(&old)?;
                let kn = key_name(&e.key);
                // the folder's copy of size and times, under each of the file's names here
                for (_, n, _) in Self::names_in(&f, dir.num) {
                    let mut k = key.clone();
                    if n != kn {
                        k = f.attrs.iter().find(|a| a.ty() == AT_FILE_NAME && key_name(a.value()) == n).map(|a| a.value().to_vec()).unwrap_or(k);
                    }
                    self.idx_update(&mut dir, &n, f.mref(), &k)?;
                }
                Ok(())
            }
            None => self.make_file(&mut dir, &units, payload, size, taken),
        }
    }

    /// A record's unnamed $DATA from a payload: resident if it fits, else the payload's
    /// clusters (or, for a small payload that doesn't fit, new ones it returns).
    fn place(&mut self, r: &mut Rec, payload: &Payload) -> Result<Vec<Run>, String> {
        match payload {
            Payload::Inline(d) => self.set_data(r, d),
            Payload::Runs(runs, size) => {
                let old = r.find(AT_DATA, &[]);
                let id = match old {
                    Some(i) => r.attrs[i].id(),
                    None => r.next_id(),
                };
                if let Some(i) = old {
                    r.attrs.remove(i);
                }
                let n: u64 = runs.iter().map(|x| x.len).sum();
                r.insert(Attr::nonresident(AT_DATA, &[], runs, n * self.cs, *size, *size, id));
                self.make_room(r)?;
                Ok(Vec::new())
            }
        }
    }

    fn make_file(&mut self, dir: &mut Rec, units: &[u16], payload: &Payload, size: u64, taken: &mut bool) -> Result<(), String> {
        let mut f = self.new_record(dir, units, false)?;
        let runs = match self.place(&mut f, payload) {
            Ok(r) => r,
            Err(e) => {
                self.set_mft_bit(f.num, false);
                return Err(e);
            }
        };
        let alloc = f.get(AT_DATA, &[]).map(|a| if a.nonres() { a.alloc_size() } else { align8(size as usize) as u64 }).unwrap_or(0);
        let fi = f.find(AT_FILE_NAME, &[]).unwrap();
        let mut v = f.attrs[fi].value().to_vec();
        put64(&mut v, 0x28, alloc);
        put64(&mut v, 0x30, size);
        f.attrs[fi] = f.attrs[fi].with_value(&v);
        if let Err(e) = self.write_record(&f) {
            self.free_runs(&runs)?;
            self.set_mft_bit(f.num, false);
            return Err(e);
        }
        *taken = true;
        if let Err(e) = self.idx_insert(dir, IEntry { mref: f.mref(), key: v, sub: None }) {
            self.destroy(&f)?;
            return Err(e);
        }
        Ok(())
    }

    /// Change bytes inside a file without moving it (an attached disk image). Compressed,
    /// sparse or in-record data is refused.
    pub fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let r = self.lookup(path)?;
        let ext = self.extents(&r, AT_DATA, &[])?;
        let first = ext.first().cloned().ok_or("the file has no data")?;
        if !first.nonres() || first.flags() & 0xC0FF != 0 {
            return Err("GH.OS.T can't change compressed, sparse or encrypted files in place".into());
        }
        if off + data.len() as u64 > first.init_size().min(first.data_size()) {
            return Err("write past the written part of the file".into());
        }
        let mut runs = Vec::new();
        for a in &ext {
            runs.extend(a.runs()?);
        }
        self.write_mapped(&runs, off, data)?;
        self.dev.flush()
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let r = self.lookup(path)?;
        if r.is_dir() {
            return Err("is a directory".into());
        }
        if let Some(rp) = r.get(AT_REPARSE_POINT, &[]) {
            if !rp.nonres() && rp.value().len() >= 4 && le32(rp.value(), 0) == 0x8000_0017 {
                return Err("this file is compressed by Windows (CompactOS); GH.OS.T can't read it yet".into());
            }
        }
        let ext = self.extents(&r, AT_DATA, &[])?;
        let Some(first) = ext.first().cloned() else { return Ok(0) };
        let size = first.data_size();
        if off >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        if !first.nonres() {
            buf[..want].copy_from_slice(&first.value()[off as usize..off as usize + want]);
            return Ok(want);
        }
        if first.flags() & 0x4000 != 0 {
            return Err("this file is encrypted (EFS); GH.OS.T can't read it".into());
        }
        let mut runs = Vec::new();
        for a in &ext {
            runs.extend(a.runs()?);
        }
        if first.flags() & 0x00FF != 0 && first.comp_unit() != 0 {
            let d = self.compressed_range(&first, &runs, off, want)?;
            buf[..want].copy_from_slice(&d);
            return Ok(want);
        }
        let init = first.init_size().min(size);
        buf[..want].fill(0); // sparse runs and anything past the initialised size read as zeros
        for run in &runs {
            let (s, e) = (run.vcn * self.cs, (run.vcn + run.len) * self.cs);
            let (a, b) = (s.max(off), e.min(off + want as u64).min(init));
            if a >= b {
                continue;
            }
            if let Some(l) = run.lcn {
                self.dev.read_at(l * self.cs + (a - s), &mut buf[(a - off) as usize..(b - off) as usize])?;
            }
        }
        Ok(want)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (mut dir, name, units) = self.parent_and_name(path)?;
        Self::check_name(&name)?;
        if self.idx_lookup(&dir, &units)?.is_some() {
            return Err("already exists".into());
        }
        let (_, info) = self.root_node(&dir)?;
        self.begin()?;
        let r = (|| {
            let mut d = self.new_record(&dir, &units, true)?;
            let id = d.next_id();
            d.insert(Attr::resident(AT_INDEX_ROOT, &I30, &[0u8; 0x30], id, false));
            let empty = Node { vcn: None, entries: Vec::new(), end_sub: None };
            if !self.set_root(&mut d, &empty, &info)? {
                return Err("internal error: empty folder doesn't fit".into());
            }
            self.write_record(&d)?;
            let key = d.get(AT_FILE_NAME, &[]).unwrap().value().to_vec();
            if let Err(e) = self.idx_insert(&mut dir, IEntry { mref: d.mref(), key, sub: None }) {
                self.destroy(&d)?;
                return Err(e);
            }
            Ok(())
        })();
        self.finish(r)
    }

    /// Take one name of a file out of a folder; the file goes when it has no names left.
    fn unlink(&mut self, dir: &mut Rec, f: &mut Rec, name: &[u16]) -> Result<(), String> {
        let here = Self::names_in(f, dir.num);
        let Some((wi, _, _)) = here.iter().find(|(_, n, ns)| *ns != NS_DOS && self.same_name(n, name)).cloned() else { return Err("not found".into()) };
        let wname = key_name(f.attrs[wi].value());
        self.idx_remove(dir, &wname, f.mref())?;
        // its 8.3 twin goes with it
        let dos: Vec<(usize, Vec<u16>)> = here.iter().filter(|(_, _, ns)| *ns == NS_DOS).map(|(i, n, _)| (*i, n.clone())).collect();
        let win_dos = f.attrs[wi].value()[0x41] == 1;
        for (_, n) in &dos {
            if win_dos || here.len() == 2 {
                let _ = self.idx_remove(dir, n, f.mref());
            }
        }
        let mut drop: Vec<usize> = vec![wi];
        if win_dos || here.len() == 2 {
            drop.extend(dos.iter().map(|(i, _)| *i));
        }
        drop.sort_unstable();
        let mut f2 = f.clone();
        for i in drop.into_iter().rev() {
            f2.attrs.remove(i);
        }
        if f2.links() == 0 {
            self.destroy(f)
        } else {
            *f = f2;
            self.write_record(f)
        }
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (mut dir, _, units) = self.parent_and_name(path)?;
        let e = self.idx_lookup(&dir, &units)?.ok_or("not found")?;
        let mut f = self.record(e.mref & 0xFFFF_FFFF_FFFF)?;
        if f.is_dir() && !self.idx_all(&f)?.is_empty() {
            return Err("directory not empty".into());
        }
        if f.num < 24 {
            return Err("that's an NTFS system file".into());
        }
        self.begin()?;
        let r = self.unlink(&mut dir, &mut f, &key_name(&e.key));
        self.finish(r)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (fdir, _, funits) = self.parent_and_name(from)?;
        let (tdir, tname, tunits) = self.parent_and_name(to)?;
        Self::check_name(&tname)?;
        let e = self.idx_lookup(&fdir, &funits)?.ok_or("not found")?;
        let f = self.record(e.mref & 0xFFFF_FFFF_FFFF)?;
        if f.num < 24 {
            return Err("that's an NTFS system file".into());
        }
        let old_name = key_name(&e.key);
        if fdir.num == tdir.num && old_name == tunits {
            return Ok(());
        }
        if let Some(t) = self.idx_lookup(&tdir, &tunits)? {
            if (t.mref & 0xFFFF_FFFF_FFFF) != f.num {
                return Err("already exists".into());
            }
        }
        if f.is_dir() {
            // not into itself: walk up from the target folder
            let mut cur = tdir.clone();
            for _ in 0..4096 {
                if cur.num == f.num {
                    return Err("can't move a folder into itself".into());
                }
                if cur.num == 5 {
                    break;
                }
                let p = cur.attrs.iter().find(|a| a.ty() == AT_FILE_NAME).map(|a| le64(a.value(), 0) & 0xFFFF_FFFF_FFFF).unwrap_or(5);
                cur = self.record(p)?;
            }
        }
        if f.get(AT_ATTRIBUTE_LIST, &[]).is_some() {
            return Err("GH.OS.T can't rename this file yet (it is split over several MFT records)".into());
        }
        self.begin()?;
        let r = (|| {
            let mut fdir = self.record(fdir.num)?;
            let mut f = self.record(f.num)?;
            let here = Self::names_in(&f, fdir.num);
            let (wi, _, _) = here.iter().find(|(_, n, ns)| *ns != NS_DOS && *n == old_name).cloned().ok_or("not found")?;
            let win_dos = f.attrs[wi].value()[0x41] == 1;
            let mut drop = Vec::new();
            let mut dos_names = Vec::new();
            for (i, n, ns) in &here {
                if *ns == NS_DOS && (win_dos || here.len() == 2) {
                    dos_names.push(n.clone());
                    drop.push(*i);
                }
            }
            // the name itself: new parent and name, keeping times and sizes
            let tdir_now = self.record(tdir.num)?;
            let old = f.attrs[wi].value().to_vec();
            // sizes from $DATA itself: ntfs-3g leaves the record's $FILE_NAME copy at zero
            let (alloc, size) = match f.get(AT_DATA, &[]) {
                _ if f.is_dir() => (0, 0),
                Some(a) if a.nonres() => (a.alloc_size(), a.data_size()),
                Some(a) => (align8(a.value().len()) as u64, a.value().len() as u64),
                None => (0, 0),
            };
            let mut v = self.file_name_value(tdir_now.mref(), &tunits, 0, alloc, size, le32(&old, 0x38));
            v[8..0x28].copy_from_slice(&old[8..0x28]);
            put64(&mut v, 0x18, filetime((self.now)()));
            f.attrs[wi] = f.attrs[wi].with_value(&v);
            drop.sort_unstable();
            for i in drop.into_iter().rev() {
                f.attrs.remove(i);
            }
            // keep $FILE_NAME attributes in order
            f.attrs.sort_by_key(|a| a.ty());
            // a longer name may not fit beside what the record holds: make room first, and
            // fail before touching any index if it still won't
            self.make_room(&mut f)?;
            self.idx_remove(&mut fdir, &old_name, f.mref())?;
            for n in &dos_names {
                let _ = self.idx_remove(&mut fdir, n, f.mref());
            }
            self.write_record(&f)?;
            let mut tdir = self.record(tdir.num)?;
            self.idx_insert(&mut tdir, IEntry { mref: f.mref(), key: v, sub: None })
        })();
        self.finish(r)
    }
}

// ---------------------------------------------------------------- shrinking

/// What shrinking a volume can do (bytes).
#[derive(Clone, Copy, Debug)]
pub struct ShrinkInfo {
    /// The volume now (its whole partition).
    pub size: u64,
    /// What its files take.
    pub used: u64,
    /// The smallest it can become: what's used and a little room.
    pub min: u64,
}

/// `len` clusters copied from `from` to `to` while shrinking.
#[derive(Clone, Copy, Debug)]
struct Move {
    from: u64,
    to: u64,
    len: u64,
}

/// Free clusters below the new end, handed out best fit first.
struct FreeList {
    /// (length, start)
    runs: BTreeSet<(u64, u64)>,
    total: u64,
}

impl FreeList {
    /// `want` clusters: one run (`whole`), or the biggest runs left when no run is long enough.
    fn take(&mut self, want: u64, whole: bool) -> Option<Vec<(u64, u64)>> {
        if let Some(&(len, start)) = self.runs.range((want, 0)..).next() {
            self.runs.remove(&(len, start));
            if len > want {
                self.runs.insert((len - want, start + want));
            }
            self.total -= want;
            return Some(vec![(start, want)]);
        }
        if whole || self.total < want {
            return None;
        }
        let mut out = Vec::new();
        let mut left = want;
        while left > 0 {
            let &(len, start) = self.runs.iter().next_back()?;
            self.runs.remove(&(len, start));
            let t = len.min(left);
            out.push((start, t));
            if len > t {
                self.runs.insert((len - t, start + t));
            }
            left -= t;
        }
        self.total -= want;
        Some(out)
    }

    fn give(&mut self, pieces: &[(u64, u64)]) {
        for &(s, l) in pieces {
            self.runs.insert((l, s));
            self.total += l;
        }
    }
}

/// The first `n` clusters (by VCN) of a run list, and the real clusters cut off after them.
fn truncate_runs(runs: &[Run], n: u64) -> (Vec<Run>, Vec<(u64, u64)>) {
    let (mut kept, mut cut) = (Vec::new(), Vec::new());
    for r in runs {
        if r.vcn + r.len <= n {
            kept.push(*r);
        } else if r.vcn < n {
            let k = n - r.vcn;
            kept.push(Run { vcn: r.vcn, len: k, lcn: r.lcn });
            if let Some(l) = r.lcn {
                cut.push((l + k, r.len - k));
            }
        } else if let Some(l) = r.lcn {
            cut.push((l, r.len));
        }
    }
    (kept, cut)
}

/// Where a cluster went (moves sorted by `from`).
fn remap_lcn(moves: &[Move], l: u64) -> u64 {
    let i = moves.partition_point(|m| m.from <= l);
    match i.checked_sub(1).map(|i| moves[i]) {
        Some(m) if l < m.from + m.len => m.to + (l - m.from),
        _ => l,
    }
}

/// A run list after the moves (sorted by `from`).
fn remap_runs(runs: &[Run], moves: &[Move]) -> Vec<Run> {
    let mut out = Vec::new();
    for r in runs {
        let Some(mut l) = r.lcn else {
            out.push(*r);
            continue;
        };
        let (mut vcn, mut left) = (r.vcn, r.len);
        while left > 0 {
            let i = moves.partition_point(|m| m.from <= l);
            let n = match i.checked_sub(1).map(|i| moves[i]) {
                Some(m) if l < m.from + m.len => {
                    let n = left.min(m.from + m.len - l);
                    out.push(Run { vcn, len: n, lcn: Some(m.to + (l - m.from)) });
                    n
                }
                _ => {
                    let next = moves.get(i).map(|m| m.from).unwrap_or(u64::MAX);
                    let n = left.min(next - l);
                    out.push(Run { vcn, len: n, lcn: Some(l) });
                    n
                }
            };
            vcn += n;
            l += n;
            left -= n;
        }
    }
    merge_runs(&mut out);
    out
}

impl Attr {
    /// The same non-resident attribute mapped by other runs (and with other sizes).
    fn with_runs(&self, runs: &[Run], sizes: Option<(u64, u64, u64)>) -> Attr {
        let moff = le16(&self.raw, 0x20) as usize;
        let mp = encode_runs(runs);
        let len = align8(moff + mp.len());
        let mut r = self.raw[..moff].to_vec();
        r.extend_from_slice(&mp);
        r.resize(len, 0);
        put32(&mut r, 4, len as u32);
        if let Some((alloc, size, init)) = sizes {
            let last = runs.last().map(|x| x.vcn + x.len).unwrap_or(0);
            put64(&mut r, 0x18, last.wrapping_sub(1));
            put64(&mut r, 0x28, alloc);
            put64(&mut r, 0x30, size);
            put64(&mut r, 0x38, init);
        }
        Attr { raw: r }
    }
}

/// One attribute's new runs in a shrink plan, and what giving it them costs.
struct Placed {
    runs: Vec<Run>,
    moves: Vec<Move>,
    /// Free clusters taken for it (handed back if the plan for its record changes).
    taken: Vec<(u64, u64)>,
    /// Clusters below the new end it no longer uses.
    freed: Vec<(u64, u64)>,
}

impl<D: ByteIo> Ntfs<D> {
    /// Part of a non-resident stream in as few reads as its runs allow.
    fn read_stream(&mut self, runs: &[Run], byte: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = byte + done as u64;
            let vcn = pos / self.cs;
            let r = *runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len).ok_or("corrupt NTFS: position not mapped")?;
            let n = (((r.vcn + r.len) * self.cs - pos) as usize).min(buf.len() - done);
            match r.lcn {
                Some(l) => self.dev.read_at((l + vcn - r.vcn) * self.cs + pos % self.cs, &mut buf[done..done + n])?,
                None => buf[done..done + n].fill(0),
            }
            done += n;
        }
        Ok(())
    }

    /// Every record in use, read a megabyte at a time.
    fn records_in_use(&mut self, f: &mut dyn FnMut(Rec)) -> Result<(), String> {
        let count = self.record_count();
        let per = ((1u64 << 20) / self.rec_size).max(1);
        let runs = self.mft_runs.clone();
        let mut n = 0;
        while n < count {
            let k = per.min(count - n);
            let mut buf = vec![0u8; (k * self.rec_size) as usize];
            self.read_stream(&runs, n * self.rec_size, &mut buf)?;
            for i in 0..k {
                let b = &buf[(i * self.rec_size) as usize..((i + 1) * self.rec_size) as usize];
                if &b[0..4] == b"FILE" && le16(b, 0x16) & MFT_RECORD_IN_USE != 0 {
                    f(Self::parse_record(n + i, b.to_vec())?);
                }
            }
            n += k;
        }
        Ok(())
    }

    /// $Bitmap's runs and the volume's cluster count, from the records themselves.
    fn bitmap_stream(&mut self) -> Result<Vec<Run>, String> {
        let b = self.record(6)?;
        b.get(AT_DATA, &[]).ok_or("corrupt NTFS: $Bitmap")?.runs()
    }

    /// Clusters in use, and the free runs below `limit` (only when asked).
    fn scan_bitmap(&mut self, limit: Option<u64>) -> Result<(u64, Vec<(u64, u64)>), String> {
        let runs = self.bitmap_stream()?;
        let mut used = 0u64;
        let mut free = Vec::new();
        let mut run_start: Option<u64> = None;
        let mut c = 0u64;
        let mut buf = vec![0u8; CHUNK as usize];
        while c < self.clusters {
            let bytes = ((self.clusters - c).div_ceil(8)).min(CHUNK) as usize;
            self.read_stream(&runs, c / 8, &mut buf[..bytes])?;
            for (i, &byte) in buf[..bytes].iter().enumerate() {
                let base = c + i as u64 * 8;
                if base >= self.clusters {
                    break;
                }
                let bits = (self.clusters - base).min(8);
                let mask = if bits == 8 { 0xFF } else { (1u8 << bits) - 1 };
                used += (byte & mask).count_ones() as u64;
                let Some(lim) = limit else { continue };
                if base >= lim {
                    continue;
                }
                // whole bytes at a time when they're all used or all free
                if base + 8 <= lim && (byte == 0xFF || byte == 0) {
                    match (byte, run_start) {
                        (0xFF, Some(s)) => {
                            free.push((s, base - s));
                            run_start = None;
                        }
                        (0, None) => run_start = Some(base),
                        _ => {}
                    }
                    continue;
                }
                for k in 0..8u64 {
                    let cl = base + k;
                    if cl >= lim || cl >= self.clusters {
                        break;
                    }
                    let is_used = byte & (1 << k) != 0;
                    match (is_used, run_start) {
                        (true, Some(s)) => {
                            free.push((s, cl - s));
                            run_start = None;
                        }
                        (false, None) => run_start = Some(cl),
                        _ => {}
                    }
                }
            }
            c += bytes as u64 * 8;
        }
        if let (Some(s), Some(lim)) = (run_start, limit) {
            free.push((s, lim.min(self.clusters) - s));
        }
        Ok((used, free))
    }

    /// Where the system files that shrinking moves with care live (for tests): one line each,
    /// "name: lcn+len ...".
    pub fn layout(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for (n, what) in [(0u64, "$MFT"), (1, "$MFTMirr"), (2, "$LogFile"), (6, "$Bitmap")] {
            let Ok(r) = self.record(n) else { continue };
            let Ok(ext) = self.extents(&r, AT_DATA, &[]) else { continue };
            let runs: Vec<String> = ext.iter().flat_map(|a| a.runs().unwrap_or_default()).filter_map(|x| x.lcn.map(|l| format!("{l}+{}", x.len))).collect();
            out.push(format!("{what}: {} (of {} clusters)", runs.join(" "), self.clusters));
        }
        out
    }

    /// How far this volume can shrink.
    pub fn shrink_info(&mut self) -> Result<ShrinkInfo, String> {
        let (used, _) = self.scan_bitmap(None)?;
        let reserve = (used / 50).max((32 << 20) / self.cs);
        let min = ((used + reserve) * self.cs + 512).next_multiple_of(1 << 20);
        Ok(ShrinkInfo { size: self.dev.size(), used: used * self.cs, min: min.min(self.dev.size()) })
    }

    /// New runs for an attribute that may reach past `limit`: the clusters past it go to free
    /// ones below it. `whole` moves every real cluster of the extent into one run (fewer runs to
    /// store); `first_whole` keeps the run at VCN 0 in one piece ($MFT's first records).
    fn relocate(runs: &[Run], limit: u64, free: &mut FreeList, whole: bool, first_whole: bool) -> Option<Placed> {
        let mut p = Placed { runs: Vec::new(), moves: Vec::new(), taken: Vec::new(), freed: Vec::new() };
        if whole {
            if runs.iter().any(|r| r.lcn.is_none()) {
                return None;
            }
            let total: u64 = runs.iter().map(|r| r.len).sum();
            let (start, _) = *free.take(total, true)?.first()?;
            p.taken.push((start, total));
            let mut to = start;
            for r in runs {
                let l = r.lcn?;
                p.moves.push(Move { from: l, to, len: r.len });
                if l < limit {
                    p.freed.push((l, r.len.min(limit - l)));
                }
                to += r.len;
            }
            p.runs.push(Run { vcn: runs[0].vcn, len: total, lcn: Some(start) });
            return Some(p);
        }
        for r in runs {
            let Some(l) = r.lcn else {
                p.runs.push(*r);
                continue;
            };
            if l + r.len <= limit {
                p.runs.push(*r);
                continue;
            }
            // the whole run moves when it must stay in one piece
            let (low, from, vcn, len) = if first_whole && r.vcn == 0 { (0, l, r.vcn, r.len) } else {
                let low = limit.saturating_sub(l).min(r.len);
                (low, l + low, r.vcn + low, r.len - low)
            };
            if low > 0 {
                p.runs.push(Run { vcn: r.vcn, len: low, lcn: Some(l) });
            }
            let one = first_whole && r.vcn == 0;
            let Some(pieces) = free.take(len, one) else {
                free.give(&p.taken);
                return None;
            };
            if from < limit {
                p.freed.push((from, limit - from));
            }
            let (mut v, mut src) = (vcn, from);
            for &(s, n) in &pieces {
                p.runs.push(Run { vcn: v, len: n, lcn: Some(s) });
                p.moves.push(Move { from: src, to: s, len: n });
                v += n;
                src += n;
            }
            p.taken.extend(pieces);
        }
        merge_runs(&mut p.runs);
        Some(p)
    }

    /// Shrink the volume to `new_size` bytes (the partition's new size; the caller shrinks the
    /// partition afterwards). Data past the new end moves to free space below it first, then
    /// $Bitmap, $BadClus and both boot sectors take the new size. Until the last steps the old
    /// layout stays whole: nothing is overwritten that the volume still uses.
    pub fn shrink(&mut self, new_size: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<u64, String> {
        if self.read_only {
            return Err(self.refusal.clone().unwrap_or_else(|| "read-only filesystem".into()));
        }
        if !self.pending.is_empty() || self.changes > 0 {
            return Err("files are still being written".into());
        }
        let mut boot = [0u8; 512];
        self.dev.read_at(0, &mut boot)?;
        let bps = le16(&boot, 0x0B) as u64;
        let sectors = new_size / bps;
        let new_num = sectors.checked_sub(1).ok_or("too small")?;
        let limit = new_num * bps / self.cs;
        if limit >= self.clusters {
            return Err("that isn't smaller than the volume".into());
        }
        let info = self.shrink_info()?;
        if new_size < info.min {
            return Err(format!("it can't be smaller than {} MB (its files take {} MB)", info.min >> 20, info.used >> 20));
        }
        let new_bitmap_bytes = limit.div_ceil(8).next_multiple_of(8);
        let bitmap_clusters = new_bitmap_bytes.div_ceil(self.cs);

        // what reaches past the new end
        let mut affected: Vec<Rec> = Vec::new();
        let mut high: Vec<(u64, u64, u64)> = Vec::new(); // (lcn, len, record)
        let mut bad_runs: Option<String> = None;
        self.records_in_use(&mut |r: Rec| {
            let mut hit = matches!(r.num, 6 | 8);
            for a in r.attrs.iter().filter(|a| a.nonres()) {
                if r.num == 8 && a.ty() == AT_DATA && !a.name().is_empty() {
                    continue; // $BadClus:$Bad maps bad clusters, not data
                }
                let runs = match a.runs() {
                    Ok(x) => x,
                    Err(e) => {
                        bad_runs.get_or_insert(format!("record {}: {e}", r.num));
                        continue;
                    }
                };
                for x in runs {
                    let Some(l) = x.lcn else { continue };
                    if l + x.len > limit {
                        hit = true;
                        let s = l.max(limit);
                        high.push((s, l + x.len - s, r.num));
                    }
                }
            }
            if hit {
                affected.push(r);
            }
        })?;
        if let Some(e) = bad_runs {
            return Err(format!("this volume needs a check first (run chkdsk in Windows): {e}"));
        }
        high.sort_unstable();
        if let Some(w) = high.windows(2).find(|w| w[0].0 + w[0].1 > w[1].0) {
            return Err(format!("records {} and {} share clusters: run chkdsk in Windows first", w[0].2, w[1].2));
        }

        // where it goes
        let (_, free_runs) = self.scan_bitmap(Some(limit))?;
        let mut free = FreeList { runs: BTreeSet::new(), total: 0 };
        free.give(&free_runs);
        let mut moves: Vec<Move> = Vec::new();
        let mut freed: Vec<(u64, u64)> = Vec::new();
        // record -> (attribute index, new attribute)
        let mut changes: BTreeMap<u64, Vec<(usize, Attr)>> = BTreeMap::new();
        for rec in &affected {
            let mut tries = 0;
            loop {
                let mut r = rec.clone();
                let mut placed: Vec<(usize, Attr, Placed)> = Vec::new();
                let mut failed = None;
                for i in 0..r.attrs.len() {
                    let a = r.attrs[i].clone();
                    if !a.nonres() {
                        continue;
                    }
                    let runs = a.runs()?;
                    if r.num == 8 && a.ty() == AT_DATA && !a.name().is_empty() {
                        // $BadClus:$Bad: as long as the volume, sparse but for real bad clusters
                        let (mut kept, _) = truncate_runs(&runs, limit);
                        let end = kept.last().map(|x| x.vcn + x.len).unwrap_or(0);
                        if end < limit {
                            kept.push(Run { vcn: end, len: limit - end, lcn: None });
                        }
                        merge_runs(&mut kept);
                        let na = a.with_runs(&kept, Some((limit * self.cs, limit * self.cs, a.init_size().min(limit * self.cs))));
                        placed.push((i, na, Placed { runs: kept, moves: Vec::new(), taken: Vec::new(), freed: Vec::new() }));
                        continue;
                    }
                    let (runs, sizes, cut) = if r.num == 6 && a.ty() == AT_DATA && a.name().is_empty() {
                        let (kept, cut) = truncate_runs(&runs, bitmap_clusters);
                        (kept, Some((bitmap_clusters * self.cs, new_bitmap_bytes, new_bitmap_bytes)), cut)
                    } else {
                        (runs, None, Vec::new())
                    };
                    let reaches = runs.iter().any(|x| x.lcn.is_some_and(|l| l + x.len > limit));
                    if !reaches && sizes.is_none() {
                        continue;
                    }
                    let first_whole = r.num == 0 && a.ty() == AT_DATA && a.name().is_empty() && a.start_vcn() == 0;
                    let whole = tries > 0 && reaches;
                    let Some(mut p) = (if reaches { Self::relocate(&runs, limit, &mut free, whole, first_whole) } else { Some(Placed { runs: runs.clone(), moves: Vec::new(), taken: Vec::new(), freed: Vec::new() }) }) else {
                        failed = Some(i);
                        break;
                    };
                    p.freed.extend(cut.into_iter().filter(|&(l, _)| l < limit).map(|(l, n)| (l, n.min(limit - l))));
                    let na = a.with_runs(&p.runs, sizes);
                    placed.push((i, na, p));
                }
                for (i, na, _) in &placed {
                    r.attrs[*i] = na.clone();
                }
                if failed.is_none() && self.fits(&r) {
                    for (i, na, p) in placed {
                        moves.extend(p.moves);
                        freed.extend(p.freed);
                        changes.entry(r.num).or_default().push((i, na));
                    }
                    break;
                }
                // undo this record's plan and try again keeping each moved extent in one run
                for (_, _, p) in &placed {
                    free.give(&p.taken);
                }
                tries += 1;
                if tries > 1 {
                    let name = rec.attrs.iter().find(|a| a.ty() == AT_FILE_NAME && !a.nonres() && a.value().len() >= 0x42).map(|a| utf16_name(&key_name(a.value()))).unwrap_or_default();
                    return Err(if failed.is_some() {
                        format!("there isn't enough free space in one piece to move \"{name}\" (record {}); try a bigger size, or defragment in Windows first", rec.num)
                    } else {
                        format!("\"{name}\" (record {}) is too fragmented to move; defragment in Windows first", rec.num)
                    });
                }
            }
        }
        moves.sort_unstable_by_key(|m| m.from);

        // from here on the volume changes
        self.begin()?;
        let r = (|| -> Result<(), String> {
            // 1. copy the data; nothing refers to the copies yet
            let total: u64 = moves.iter().map(|m| m.len).sum::<u64>() * self.cs;
            let mut done = 0u64;
            let step = ((1u64 << 20) / self.cs).max(1);
            let mut buf = vec![0u8; (step * self.cs) as usize];
            progress(0, total);
            for m in &moves {
                let mut k = 0;
                while k < m.len {
                    let n = (m.len - k).min(step);
                    let bytes = (n * self.cs) as usize;
                    self.dev.read_at((m.from + k) * self.cs, &mut buf[..bytes])?;
                    self.put((m.to + k) * self.cs, &buf[..bytes])?;
                    k += n;
                    done += n * self.cs;
                    progress(done, total);
                }
            }
            self.dev.flush()?;
            // 2. the records point at the copies ($MFT and $MFTMirr first, so records are
            // written where they now live)
            self.mft_runs = remap_runs(&self.mft_runs, &moves);
            self.mirr_lcn = remap_lcn(&moves, self.mirr_lcn);
            for (&num, list) in &changes {
                let mut r = self.record(num)?;
                for (i, na) in list {
                    let a = r.attrs.get(*i).ok_or("a record changed while shrinking")?;
                    if a.ty() != na.ty() || a.id() != na.id() || a.start_vcn() != na.start_vcn() {
                        return Err(format!("record {num} changed while shrinking"));
                    }
                    r.attrs[*i] = na.clone();
                }
                self.write_record(&r)?;
            }
            self.dev.flush()?;
            // 3. $Bitmap for the new size: copies in use, what was let go free, the bits past
            // the end set
            let bm_runs = self.bitmap_stream()?;
            let mut sets: Vec<(u64, u64)> = moves.iter().map(|m| (m.to, m.len)).collect();
            sets.sort_unstable();
            freed.sort_unstable();
            let mut c = 0u64;
            let total_bits = new_bitmap_bytes * 8;
            while c < total_bits {
                let bytes = ((total_bits - c) / 8).min(CHUNK) as usize;
                let mut b = vec![0u8; bytes];
                self.read_stream(&bm_runs, c / 8, &mut b)?;
                let end = c + bytes as u64 * 8;
                let set_bit = |b: &mut [u8], cl: u64, on: bool| {
                    let i = ((cl - c) / 8) as usize;
                    if on {
                        b[i] |= 1 << (cl % 8);
                    } else {
                        b[i] &= !(1 << (cl % 8));
                    }
                };
                // (both lists are sorted and their ranges don't overlap)
                for list_on in [(&freed, false), (&sets, true)] {
                    let (list, on) = list_on;
                    let first = list.partition_point(|&(s, l)| s + l <= c);
                    for &(s, l) in list[first..].iter().take_while(|&&(s, _)| s < end) {
                        for cl in s.max(c)..(s + l).min(end) {
                            if on || cl < limit {
                                set_bit(&mut b, cl, on);
                            }
                        }
                    }
                }
                for cl in limit.max(c)..end {
                    set_bit(&mut b, cl, true);
                }
                self.write_mapped(&bm_runs, c / 8, &b)?;
                c = end;
            }
            self.dev.flush()?;
            // 4. the boot sector and its backup in the new last sector; the old backup goes
            let old_last = le64(&boot, 0x28);
            put64(&mut boot, 0x28, new_num);
            put64(&mut boot, 0x30, self.mft_runs.first().and_then(|r| r.lcn).ok_or("corrupt NTFS: $MFT")?);
            put64(&mut boot, 0x38, self.mirr_lcn);
            self.put(new_num * bps, &boot)?;
            self.put(0, &boot)?;
            if old_last > new_num {
                self.put(old_last * bps, &[0u8; 512])?;
            }
            self.mft_lcn = self.mft_runs[0].lcn.unwrap_or(self.mft_lcn);
            self.clusters = limit;
            self.bitmap_runs = bm_runs;
            self.chunks.clear();
            self.hint = 0;
            Ok(())
        })();
        self.finish(r)?;
        Ok(sectors * bps)
    }
}

// ---------------------------------------------------------------- whole trees at once

/// No parent known (a record without names, or not in use).
const NO_PARENT: u32 = u32::MAX;
const SV_USED: u8 = 1;
const SV_DIR: u8 = 2;
/// An extension record (its base is in Survey::ext).
const SV_EXT: u8 = 4;
/// A OneDrive-style placeholder whose contents are only in the cloud.
const SV_ONLINE_ONLY: u8 = 8;
const AT_OBJECT_ID: u32 = 0x40;
const MASK48: u64 = 0xFFFF_FFFF_FFFF;

/// What one pass over the MFT tells about every record: where its names are, how big it is.
struct Survey {
    /// The folder of each record's first name.
    parent: Vec<u32>,
    /// More folders, for files with hard links in several.
    extra: BTreeMap<u32, Vec<u32>>,
    /// Extension record -> its base record.
    ext: BTreeMap<u32, u32>,
    /// Bytes of each file's unnamed data stream.
    size: Vec<u64>,
    flags: Vec<u8>,
}

impl Survey {
    fn parents(&self, n: usize) -> impl Iterator<Item = u32> + '_ {
        let first = (self.parent[n] != NO_PARENT).then_some(self.parent[n]);
        first.into_iter().chain(self.extra.get(&(n as u32)).into_iter().flatten().copied())
    }

    /// (bytes, files, online-only files) under each of `roots` (records), each counted once.
    fn totals(&self, roots: &[u64]) -> Vec<(u64, u64, u64)> {
        let index: BTreeMap<u32, usize> = roots.iter().enumerate().map(|(i, &r)| (r as u32, i)).collect();
        let mut out = vec![(0u64, 0u64, 0u64); roots.len()];
        for n in 0..self.parent.len() {
            let f = self.flags[n];
            if f & SV_USED == 0 || f & SV_EXT != 0 {
                continue;
            }
            let mut cur = n as u32;
            for _ in 0..256 {
                if let Some(&i) = index.get(&cur) {
                    out[i].0 += self.size[n];
                    if f & SV_DIR == 0 {
                        out[i].1 += 1;
                    }
                    if f & SV_ONLINE_ONLY != 0 {
                        out[i].2 += 1;
                    }
                    break;
                }
                let p = self.parent[cur as usize];
                if p == NO_PARENT || p == cur || cur == 5 || p as usize >= self.parent.len() {
                    break;
                }
                cur = p;
            }
        }
        out
    }
}

/// A view index entry ($Reparse's $R, $ObjId's $O: key and data) kept as its bytes, without
/// the pointer to a child node; with that child.
type RawEntry = (Vec<u8>, Option<u64>);

fn raw_entries(d: &[u8], start: usize, end: usize) -> Result<(Vec<RawEntry>, Option<u64>), String> {
    let mut p = start;
    let end = end.min(d.len());
    let mut out = Vec::new();
    loop {
        if p + 0x10 > end {
            return Err("corrupt NTFS index".into());
        }
        let len = le16(d, p + 8) as usize;
        let flags = le16(d, p + 0x0C);
        if len < 0x10 || p + len > end || len % 8 != 0 {
            return Err("corrupt NTFS index".into());
        }
        let sub = if flags & 1 != 0 {
            if len < 0x18 {
                return Err("corrupt NTFS index".into());
            }
            Some(le64(d, p + len - 8))
        } else {
            None
        };
        if flags & 2 != 0 {
            return Ok((out, sub));
        }
        let body = len - if sub.is_some() { 8 } else { 0 };
        let mut e = d[p..p + body].to_vec();
        put16(&mut e, 8, body as u16);
        put16(&mut e, 0x0C, 0);
        out.push((e, sub));
        p += len;
    }
}

fn raw_len(e: &RawEntry) -> usize {
    e.0.len() + if e.1.is_some() { 8 } else { 0 }
}

fn ser_raw(entries: &[RawEntry], end_sub: Option<u64>) -> Vec<u8> {
    let mut out = Vec::new();
    for (e, sub) in entries {
        let mut b = e.clone();
        if let Some(v) = sub {
            b.extend_from_slice(&v.to_le_bytes());
            put16(&mut b, 0x0C, 1);
        }
        let n = b.len() as u16;
        put16(&mut b, 8, n);
        out.extend(b);
    }
    let len = 0x10 + if end_sub.is_some() { 8 } else { 0 };
    let mut b = vec![0u8; len];
    put16(&mut b, 8, len as u16);
    put16(&mut b, 0x0C, 2 | end_sub.is_some() as u16);
    if let Some(v) = end_sub {
        put64(&mut b, len - 8, v);
    }
    out.extend(b);
    out
}

impl<D: ByteIo> Ntfs<D> {
    /// One pass over the MFT (`progress` hears records done of `total`, from `base`).
    fn survey(&mut self, progress: &mut dyn FnMut(u64, u64), base: u64, total: u64) -> Result<Survey, String> {
        let count = self.record_count() as usize;
        let mut sv = Survey { parent: vec![NO_PARENT; count], extra: BTreeMap::new(), ext: BTreeMap::new(), size: vec![0; count], flags: vec![0; count] };
        let per = ((1u64 << 20) / self.rec_size).max(1);
        let runs = self.mft_runs.clone();
        let mut n = 0u64;
        while n < count as u64 {
            let k = per.min(count as u64 - n);
            let mut buf = vec![0u8; (k * self.rec_size) as usize];
            self.read_stream(&runs, n * self.rec_size, &mut buf)?;
            for i in 0..k {
                let num = (n + i) as usize;
                let b = &buf[(i * self.rec_size) as usize..((i + 1) * self.rec_size) as usize];
                if &b[0..4] != b"FILE" || le16(b, 0x16) & MFT_RECORD_IN_USE == 0 {
                    continue;
                }
                let mut f = SV_USED;
                if le16(b, 0x16) & MFT_RECORD_IS_DIR != 0 {
                    f |= SV_DIR;
                }
                let base_ref = (le64(b, 0x20) & MASK48) as usize;
                let owner = if base_ref != 0 && base_ref != num && base_ref < count {
                    f |= SV_EXT;
                    sv.ext.insert(num as u32, base_ref as u32);
                    base_ref
                } else {
                    num
                };
                sv.flags[num] |= f;
                // a record that doesn't parse keeps no names: nothing below counts it removed
                let Ok(r) = Self::parse_record(num as u64, b.to_vec()) else { continue };
                for a in &r.attrs {
                    match a.ty() {
                        AT_FILE_NAME if !a.nonres() && a.value().len() >= 0x42 => {
                            let p = (le64(a.value(), 0) & MASK48) as u32;
                            if sv.parent[owner] == NO_PARENT {
                                sv.parent[owner] = p;
                            } else if sv.parent[owner] != p {
                                let e = sv.extra.entry(owner as u32).or_default();
                                if !e.contains(&p) {
                                    e.push(p);
                                }
                            }
                        }
                        // (start_vcn means nothing for data kept in the record itself)
                        AT_DATA if a.name().is_empty() && (!a.nonres() || a.start_vcn() == 0) => {
                            sv.size[owner] = if a.nonres() { a.data_size() } else { a.value().len() as u64 };
                        }
                        AT_STANDARD_INFORMATION if !a.nonres() && a.value().len() >= 0x24 => {
                            // offline, or "recall on data access": contents only in the cloud
                            if le32(a.value(), 0x20) & (0x1000 | 0x0040_0000) != 0 {
                                sv.flags[owner] |= SV_ONLINE_ONLY;
                            }
                        }
                        _ => {}
                    }
                }
            }
            n += k;
            progress(base + n, total);
        }
        Ok(sv)
    }

    /// Bytes, files and online-only files under each path (a missing path counts nothing).
    pub fn tree_sizes(&mut self, paths: &[String], progress: &mut dyn FnMut(u64, u64)) -> Result<Vec<(u64, u64, u64)>, String> {
        let mut roots = Vec::new();
        for p in paths {
            roots.push(self.lookup(p).map(|r| r.num).unwrap_or(u64::MAX));
        }
        let count = self.record_count();
        let sv = self.survey(progress, 0, count)?;
        Ok(sv.totals(&roots))
    }

    /// Remove whole folders (and files) with everything under them, in one go: their entries
    /// leave their folders first (from then on nothing can reach them), then every record
    /// under them is freed in MFT order with its clusters. Files with another name outside
    /// the trees stay (they lose only the names inside). Nothing in `keep` may be inside a
    /// tree. Returns (files removed, bytes freed).
    pub fn remove_trees(&mut self, paths: &[String], keep: &[String], progress: &mut dyn FnMut(u64, u64)) -> Result<(u64, u64), String> {
        if self.read_only {
            return Err(self.refusal.clone().unwrap_or_else(|| "read-only filesystem".into()));
        }
        if !self.pending.is_empty() || self.changes > 0 {
            return Err("files are still being written".into());
        }
        // the tops: (folder they're in, record)
        let mut tops: Vec<(u64, u64)> = Vec::new();
        for p in paths {
            if p.trim_matches('/').is_empty() {
                return Err("the whole volume can't be removed this way".into());
            }
            let (dir, _, units) = self.parent_and_name(p)?;
            let Some(e) = self.idx_lookup(&dir, &units)? else { continue };
            let num = e.mref & MASK48;
            if num < 24 || dir.num == 11 {
                return Err(format!("{p} is an NTFS system file"));
            }
            tops.push((dir.num, num));
        }
        let mut kept = Vec::new();
        for k in keep {
            if let Ok(r) = self.lookup(k) {
                kept.push(r.num);
            }
        }
        let count = self.record_count() as usize;
        let sv = self.survey(progress, 0, 2 * count as u64)?;

        // which records go: 0 unknown, 1 goes, 2 stays
        let mut state = vec![0u8; count];
        for &(_, n) in &tops {
            state[n as usize] = 1;
        }
        for n in 0..24.min(count) {
            state[n] = 2;
        }
        // a folder goes when a folder above it does
        let mut chain: Vec<usize> = Vec::new();
        let mut folder_goes = |state: &mut Vec<u8>, d: usize| -> bool {
            chain.clear();
            let mut cur = d;
            let verdict = loop {
                if cur >= count {
                    break 2;
                }
                if state[cur] != 0 {
                    break state[cur];
                }
                chain.push(cur);
                let p = sv.parent[cur];
                if p == NO_PARENT || p as usize == cur || chain.len() > 1024 {
                    break 2;
                }
                cur = p as usize;
            };
            for &c in &chain {
                state[c] = verdict;
            }
            verdict == 1
        };
        let top_set: BTreeSet<u64> = tops.iter().map(|&(_, t)| t).collect();
        let mut doomed = vec![false; count];
        let mut partial: Vec<u64> = Vec::new();
        for n in 0..count {
            let f = sv.flags[n];
            if f & SV_USED == 0 || f & SV_EXT != 0 {
                continue;
            }
            if top_set.contains(&(n as u64)) {
                doomed[n] = true;
                continue;
            }
            if f & SV_DIR != 0 {
                doomed[n] = folder_goes(&mut state, n);
                continue;
            }
            let parents: Vec<u32> = sv.parents(n).collect();
            if parents.is_empty() || n < 24 {
                continue;
            }
            let gone = parents.iter().filter(|&&p| folder_goes(&mut state, p as usize)).count();
            if gone == parents.len() {
                doomed[n] = true;
            } else if gone > 0 {
                partial.push(n as u64);
            }
        }
        for (&e, &b) in &sv.ext {
            if (b as usize) < count && doomed[b as usize] {
                doomed[e as usize] = true;
            }
        }
        for &k in &kept {
            if doomed.get(k as usize).copied().unwrap_or(false) {
                return Err("internal error: something to keep is inside what would be removed".into());
            }
        }
        let files = (0..count).filter(|&n| doomed[n] && sv.flags[n] & (SV_DIR | SV_EXT) == 0).count() as u64;
        let mut freed = 0u64;

        self.begin()?;
        let r = (|| -> Result<(), String> {
            // 1. out of their folders
            for &(pd, num) in &tops {
                if doomed[pd as usize] {
                    continue;
                }
                let f = self.record(num)?;
                for (_, name, ns) in Self::names_in(&f, pd) {
                    let mut dir = self.record(pd)?;
                    let r = self.idx_remove(&mut dir, &name, f.mref());
                    if ns != NS_DOS {
                        r?; // (an 8.3 twin may not be indexed on its own)
                    }
                }
            }
            self.dev.flush()?;
            // 2. the records and their clusters, a megabyte of MFT at a time
            let per = ((1u64 << 20) / self.rec_size).max(1);
            let runs = self.mft_runs.clone();
            let mut n = 0u64;
            while n < count as u64 {
                let k = per.min(count as u64 - n);
                if !(n..n + k).any(|x| doomed[x as usize]) {
                    n += k;
                    progress(count as u64 + n, 2 * count as u64);
                    continue;
                }
                let mut buf = vec![0u8; (k * self.rec_size) as usize];
                self.read_stream(&runs, n * self.rec_size, &mut buf)?;
                for i in 0..k {
                    let num = n + i;
                    if !doomed[num as usize] {
                        continue;
                    }
                    let o = (i * self.rec_size) as usize;
                    let b = &mut buf[o..o + self.rec_size as usize];
                    if &b[0..4] != b"FILE" || le16(b, 0x16) & MFT_RECORD_IN_USE == 0 {
                        continue;
                    }
                    if let Ok(rec) = Self::parse_record(num, b.to_vec()) {
                        for a in rec.attrs.iter().filter(|a| a.nonres()) {
                            if let Ok(rs) = a.runs() {
                                freed += rs.iter().filter(|x| x.lcn.is_some()).map(|x| x.len).sum::<u64>() * self.cs;
                                self.free_runs(&rs)?;
                            }
                        }
                    }
                    // not in use, and a new sequence number (both in the first sector, clear of
                    // the update sequence array, so the fixups stay valid)
                    let mut seq = le16(b, 0x10).wrapping_add(1);
                    if seq == 0 {
                        seq = 1;
                    }
                    put16(b, 0x10, seq);
                    let fl = le16(b, 0x16) & !(MFT_RECORD_IN_USE | MFT_RECORD_IS_DIR);
                    put16(b, 0x16, fl);
                    self.set_mft_bit(num, false);
                }
                self.write_mapped(&runs, n * self.rec_size, &buf)?;
                n += k;
                progress(count as u64 + n, 2 * count as u64);
            }
            self.dev.flush()?;
            // 3. files that stay lose their names inside the removed folders
            for &num in &partial {
                let mut rec = self.record(num)?;
                if rec.get(AT_ATTRIBUTE_LIST, &[]).is_some() {
                    continue; // its names may sit in extension records: left for chkdsk
                }
                let before = rec.attrs.len();
                rec.attrs.retain(|a| !(a.ty() == AT_FILE_NAME && !a.nonres() && a.value().len() >= 0x42 && doomed.get((le64(a.value(), 0) & MASK48) as usize).copied().unwrap_or(false)));
                if rec.attrs.len() != before && rec.links() > 0 {
                    self.write_record(&rec)?;
                }
            }
            // 4. $Reparse and $ObjId forget the removed files
            let gone = |m: u64| doomed.get((m & MASK48) as usize).copied().unwrap_or(false);
            self.view_purge("/$Extend/$Reparse", &[b'$' as u16, b'R' as u16], &|e: &[u8]| e.len() >= 0x1C && gone(le64(e, 0x14)))?;
            self.view_purge("/$Extend/$ObjId", &[b'$' as u16, b'O' as u16], &|e: &[u8]| {
                let off = le16(e, 0) as usize;
                off + 8 <= e.len() && gone(le64(e, off))
            })?;
            Ok(())
        })();
        self.finish(r)?;
        Ok((files, freed))
    }

    /// Drop the entries `dead` picks from a view index (an index of a system file, like
    /// $Reparse's $R) and write the index anew. Returns how many went.
    fn view_purge(&mut self, path: &str, name: &[u16], dead: &dyn Fn(&[u8]) -> bool) -> Result<usize, String> {
        let Ok(mut rec) = self.lookup(path) else { return Ok(0) };
        if rec.get(AT_ATTRIBUTE_LIST, &[]).is_some() {
            return Ok(0); // too big to rewrite here; stale entries are only noise for chkdsk
        }
        let Some(root) = rec.get(AT_INDEX_ROOT, name) else { return Ok(0) };
        let v = root.value().to_vec();
        if v.len() < 0x20 {
            return Err(format!("corrupt NTFS: {path} index root"));
        }
        let info = v[..0x10].to_vec();
        let ib = le32(&v, 8) as u64;
        if !(512..=65536).contains(&ib) {
            return Err(format!("corrupt NTFS: {path} index root"));
        }
        let unit = if ib >= self.cs { self.cs } else { 512 };
        let eo = 0x10 + le32(&v, 0x10) as usize;
        let il = 0x10 + le32(&v, 0x14) as usize;
        let (top, top_end) = raw_entries(&v, eo, il)?;
        let runs = match rec.get(AT_INDEX_ALLOCATION, name) {
            Some(a) => a.runs()?,
            None => Vec::new(),
        };
        let mut all = Vec::new();
        self.raw_walk(&runs, ib, unit, &top, top_end, &mut all, 0)?;
        let before = all.len();
        all.retain(|e| !dead(e));
        let removed = before - all.len();
        if removed > 0 {
            self.raw_rebuild(&mut rec, name, &info, ib, unit, all)?;
        }
        Ok(removed)
    }

    fn raw_block(&mut self, runs: &[Run], ib: u64, unit: u64, vcn: u64) -> Result<(Vec<RawEntry>, Option<u64>), String> {
        let mut b = vec![0u8; ib as usize];
        self.read_mapped(runs, vcn * unit, &mut b)?;
        if &b[0..4] != b"INDX" {
            return Err("corrupt NTFS index block".into());
        }
        Self::unfix(&mut b)?;
        let eo = 0x18 + le32(&b, 0x18) as usize;
        let il = 0x18 + le32(&b, 0x1C) as usize;
        raw_entries(&b, eo, il)
    }

    #[allow(clippy::too_many_arguments)]
    fn raw_walk(&mut self, runs: &[Run], ib: u64, unit: u64, entries: &[RawEntry], end_sub: Option<u64>, out: &mut Vec<Vec<u8>>, depth: u32) -> Result<(), String> {
        if depth > 16 {
            return Err("corrupt NTFS index (too deep)".into());
        }
        for (e, sub) in entries {
            if let Some(v) = sub {
                let (c, ce) = self.raw_block(runs, ib, unit, *v)?;
                self.raw_walk(runs, ib, unit, &c, ce, out, depth + 1)?;
            }
            out.push(e.clone());
        }
        if let Some(v) = end_sub {
            let (c, ce) = self.raw_block(runs, ib, unit, v)?;
            self.raw_walk(runs, ib, unit, &c, ce, out, depth + 1)?;
        }
        Ok(())
    }

    fn raw_set_root(&self, rec: &mut Rec, name: &[u16], info: &[u8], entries: &[RawEntry], end_sub: Option<u64>) -> Result<bool, String> {
        let ents = ser_raw(entries, end_sub);
        let mut v = vec![0u8; 0x20];
        v[..0x10].copy_from_slice(info);
        put32(&mut v, 0x10, 0x10);
        put32(&mut v, 0x14, (0x10 + ents.len()) as u32);
        put32(&mut v, 0x18, (0x10 + ents.len()) as u32);
        v[0x1C] = end_sub.is_some() as u8;
        v.extend(ents);
        let i = rec.find(AT_INDEX_ROOT, name).ok_or("corrupt NTFS: index root")?;
        let old = rec.attrs[i].clone();
        rec.attrs[i] = old.with_value(&v);
        if !self.fits(rec) {
            rec.attrs[i] = old;
            return Ok(false);
        }
        Ok(true)
    }

    fn raw_write_block(&mut self, runs: &[Run], ib: u64, unit: u64, vcn: u64, entries: &[RawEntry], end_sub: Option<u64>) -> Result<(), String> {
        let uc = (ib / 512) as usize + 1;
        let eo = align8(0x28 + uc * 2);
        let ents = ser_raw(entries, end_sub);
        if eo + ents.len() > ib as usize {
            return Err("internal error: index node overflow".into());
        }
        let mut b = vec![0u8; ib as usize];
        b[0..4].copy_from_slice(b"INDX");
        put16(&mut b, 4, 0x28);
        put16(&mut b, 6, uc as u16);
        put64(&mut b, 0x10, vcn);
        put32(&mut b, 0x18, (eo - 0x18) as u32);
        put32(&mut b, 0x1C, (eo - 0x18 + ents.len()) as u32);
        put32(&mut b, 0x20, (ib - 0x18) as u32);
        b[0x24] = end_sub.is_some() as u8;
        b[eo..eo + ents.len()].copy_from_slice(&ents);
        self.fix(&mut b);
        self.write_mapped(runs, vcn * unit, &b)
    }

    /// Write a view index anew from its entries (in order), like idx_rebuild does folders.
    fn raw_rebuild(&mut self, rec: &mut Rec, name: &[u16], info: &[u8], ib: u64, unit: u64, all: Vec<Vec<u8>>) -> Result<(), String> {
        let items: Vec<RawEntry> = all.into_iter().map(|e| (e, None)).collect();
        if rec.get(AT_INDEX_ALLOCATION, name).is_none() {
            if self.raw_set_root(rec, name, info, &items, None)? {
                return self.write_record(rec);
            }
            return Err("internal error: a smaller index doesn't fit".into());
        }
        let cap = self.node_capacity(ib);
        let per_vcn = ib / unit;
        // (vcn, entries, child after the last)
        let mut blocks: Vec<(u64, Vec<RawEntry>, Option<u64>)> = Vec::new();
        let mut level: Vec<RawEntry> = Vec::new();
        let mut cur: Vec<RawEntry> = Vec::new();
        let mut used = 0x10usize;
        for e in items {
            if used + raw_len(&e) <= cap {
                used += raw_len(&e);
                cur.push(e);
            } else {
                let vcn = blocks.len() as u64 * per_vcn;
                blocks.push((vcn, core::mem::take(&mut cur), None));
                level.push((e.0, Some(vcn)));
                used = 0x10;
            }
        }
        if cur.is_empty() && !level.is_empty() {
            let s = level.pop().unwrap();
            let lk = blocks.last_mut().unwrap();
            let x = lk.1.pop().ok_or("internal error: empty index leaf")?;
            let lv = lk.0;
            level.push((x.0, Some(lv)));
            cur.push((s.0, None));
        }
        let vcn = blocks.len() as u64 * per_vcn;
        blocks.push((vcn, cur, None));
        let mut last = vcn;
        loop {
            let mut probe = rec.clone();
            if self.raw_set_root(&mut probe, name, info, &level, Some(last))? {
                break;
            }
            if level.is_empty() || blocks.len() > 1 << 20 {
                return Err("this index's record is too full for GH.OS.T to change it".into());
            }
            let mut next: Vec<RawEntry> = Vec::new();
            let mut cur: Vec<RawEntry> = Vec::new();
            let mut used = 0x18usize;
            for e in core::mem::take(&mut level) {
                if used + raw_len(&e) <= cap {
                    used += raw_len(&e);
                    cur.push(e);
                } else {
                    let vcn = blocks.len() as u64 * per_vcn;
                    blocks.push((vcn, core::mem::take(&mut cur), e.1));
                    next.push((e.0, Some(vcn)));
                    used = 0x18;
                }
            }
            if cur.is_empty() && !next.is_empty() {
                let p = next.pop().unwrap();
                let n = blocks.last_mut().unwrap();
                let porig = n.2;
                let x = n.1.pop().ok_or("internal error: empty index node")?;
                n.2 = x.1;
                let nv = n.0;
                next.push((x.0, Some(nv)));
                cur = vec![(p.0, porig)];
            }
            let vcn = blocks.len() as u64 * per_vcn;
            blocks.push((vcn, cur, Some(last)));
            last = vcn;
            level = next;
        }
        let ai = rec.find(AT_INDEX_ALLOCATION, name).ok_or("corrupt NTFS: index allocation")?;
        let a = rec.attrs[ai].clone();
        if a.start_vcn() != 0 {
            return Err("this index is too large for GH.OS.T to change".into());
        }
        let mut runs = a.runs()?;
        let need = blocks.len() as u64 * ib;
        let mut alloc = a.alloc_size();
        if need > alloc {
            let n = (need - alloc).div_ceil(self.cs);
            let near = runs.last().and_then(|r| r.lcn.map(|l| l + r.len));
            let pieces = self.alloc(n, near)?;
            let vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
            runs.extend(Self::to_runs(&pieces, vcn));
            merge_runs(&mut runs);
            alloc += n * self.cs;
            let total_blocks = alloc / ib;
            let mut na = Attr::nonresident(AT_INDEX_ALLOCATION, name, &runs, alloc, total_blocks * ib, total_blocks * ib, a.id());
            put16(&mut na.raw, 0x0C, a.flags());
            rec.attrs[ai] = na;
        }
        let total_blocks = rec.attrs[ai].data_size() / ib;
        let mut bm = vec![0u8; (total_blocks.div_ceil(64) * 8) as usize];
        for i in 0..blocks.len() {
            bm[i / 8] |= 1 << (i % 8);
        }
        let bi = rec.find(AT_BITMAP, name).ok_or("corrupt NTFS: index bitmap")?;
        if rec.attrs[bi].nonres() {
            let ba = rec.attrs[bi].clone();
            let size = ba.data_size() as usize;
            if bm.len() > size {
                return Err("this index is too large for GH.OS.T to change".into());
            }
            bm.resize(size, 0);
            let bruns = ba.runs()?;
            self.write_mapped(&bruns, 0, &bm)?;
        } else {
            rec.attrs[bi] = rec.attrs[bi].with_value(&bm);
        }
        if !self.raw_set_root(rec, name, info, &level, Some(last))? {
            return Err("this index is too large for GH.OS.T to change".into());
        }
        for (vcn, entries, end) in &blocks {
            self.raw_write_block(&runs, ib, unit, *vcn, entries, *end)?;
        }
        self.write_record(rec)
    }

    /// Name the volume (up to 32 characters).
    pub fn set_label(&mut self, label: &str) -> Result<(), String> {
        let units: Vec<u16> = label.encode_utf16().collect();
        if units.len() > 32 {
            return Err("a drive's name can have 32 characters at most".into());
        }
        self.begin()?;
        let r = (|| {
            let mut vol = self.record(3)?;
            let value: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
            match vol.find(AT_VOLUME_NAME, &[]) {
                Some(i) => vol.attrs[i] = vol.attrs[i].with_value(&value),
                None => {
                    let id = vol.next_id();
                    vol.insert(Attr::resident(AT_VOLUME_NAME, &[], &value, id, false));
                }
            }
            if !self.fits(&vol) {
                return Err("no room for the name".into());
            }
            self.write_record(&vol)
        })();
        self.finish(r)?;
        self.label = label.to_string();
        Ok(())
    }

    /// Grow the volume to `new_size` bytes (its partition must already be that big): $Bitmap
    /// gets bits for the new clusters (free), $BadClus covers them, and the boot sector and
    /// its backup in the new last sector say so.
    pub fn grow(&mut self, new_size: u64) -> Result<u64, String> {
        if self.read_only {
            return Err(self.refusal.clone().unwrap_or_else(|| "read-only filesystem".into()));
        }
        if !self.pending.is_empty() || self.changes > 0 {
            return Err("files are still being written".into());
        }
        if new_size > self.dev.size() {
            return Err("the partition isn't that big".into());
        }
        let mut boot = [0u8; 512];
        self.dev.read_at(0, &mut boot)?;
        let bps = le16(&boot, 0x0B) as u64;
        let sectors = new_size / bps;
        let new_num = sectors.checked_sub(1).ok_or("too small")?;
        let new_clusters = new_num * bps / self.cs;
        let old_clusters = self.clusters;
        if new_clusters <= old_clusters {
            return Err("that isn't bigger than the volume".into());
        }
        self.begin()?;
        let r = (|| -> Result<(), String> {
            // the old backup boot sector is free space now; it sits in the first new cluster,
            // which may become part of $Bitmap just below, so it goes first
            let old_last = le64(&boot, 0x28);
            if old_last < new_num {
                self.put(old_last * bps, &[0u8; 512])?;
            }
            // $Bitmap: room for a bit per new cluster (whole 8-byte steps), in the new space
            let mut b6 = self.record(6)?;
            let di = b6.find(AT_DATA, &[]).ok_or("corrupt NTFS: $Bitmap")?;
            let da = b6.attrs[di].clone();
            let old_bytes = da.data_size();
            let new_bytes = new_clusters.div_ceil(8).next_multiple_of(8);
            let mut runs = da.runs()?;
            let mut alloc = da.alloc_size();
            let mut taken: Option<(u64, u64)> = None;
            if new_bytes > alloc {
                let n = (new_bytes - alloc).div_ceil(self.cs);
                if old_clusters + n > new_clusters {
                    return Err("that's too little to grow by".into());
                }
                // the new clusters are free by definition: the first ones hold the bitmap's tail
                let vcn = runs.last().map(|r| r.vcn + r.len).unwrap_or(0);
                runs.push(Run { vcn, len: n, lcn: Some(old_clusters) });
                merge_runs(&mut runs);
                alloc += n * self.cs;
                taken = Some((old_clusters, n));
                self.put(old_clusters * self.cs, &vec![0u8; (n * self.cs) as usize])?;
            }
            // the old tail bits (past the old end, set) are real free clusters now; the bytes
            // past the old size start out zero; the new tail bits are set
            let first_byte = old_clusters / 8;
            let mut tail = vec![0u8; (new_bytes - first_byte) as usize];
            // in the byte the old end falls in, only the bits below it are real clusters
            let lowbits = (old_clusters % 8) as u32;
            if lowbits != 0 && first_byte < old_bytes {
                self.read_mapped(&da.runs()?, first_byte, &mut tail[..1])?;
                tail[0] &= ((1u16 << lowbits) - 1) as u8;
            }
            let set = |t: &mut [u8], c: u64| t[(c / 8 - first_byte) as usize] |= 1 << (c % 8);
            if let Some((s, n)) = taken {
                for c in s..s + n {
                    set(&mut tail, c);
                }
            }
            for c in new_clusters..new_bytes * 8 {
                set(&mut tail, c);
            }
            let mut na = Attr::nonresident(AT_DATA, &[], &runs, alloc, new_bytes, new_bytes, da.id());
            put16(&mut na.raw, 0x0C, da.flags());
            b6.attrs[di] = na;
            if !self.fits(&b6) {
                return Err("$Bitmap is too fragmented to grow".into());
            }
            self.write_mapped(&runs, first_byte, &tail)?;
            self.dev.flush()?;
            self.write_record(&b6)?;
            // $BadClus:$Bad: as long as the volume, sparse but for real bad clusters
            let mut b8 = self.record(8)?;
            let bad: Vec<u16> = "$Bad".encode_utf16().collect();
            if let Some(bi) = b8.find(AT_DATA, &bad) {
                let a = b8.attrs[bi].clone();
                let mut br = a.runs()?;
                let end = br.last().map(|x| x.vcn + x.len).unwrap_or(0);
                if end < new_clusters {
                    br.push(Run { vcn: end, len: new_clusters - end, lcn: None });
                    merge_runs(&mut br);
                }
                b8.attrs[bi] = a.with_runs(&br, Some((new_clusters * self.cs, new_clusters * self.cs, a.init_size())));
                self.write_record(&b8)?;
            }
            self.dev.flush()?;
            // the boot sector: backup in the new last sector first, then the first sector
            put64(&mut boot, 0x28, new_num);
            self.put(new_num * bps, &boot)?;
            self.put(0, &boot)?;
            self.clusters = new_clusters;
            self.bitmap_runs = runs;
            self.chunks.clear();
            Ok(())
        })();
        self.finish(r)?;
        Ok(sectors * bps)
    }
}

// ---------------------------------------------------------------- formatting

/// The up-case table NTFS volumes get (Windows Vista and 7's, as mkntfs writes it): exFAT's
/// recommended table with these differences.
const UPCASE_PATCH: [(u16, u16); 109] = [
    (0x023A, 0x023A), (0x023E, 0x023E), (0x0250, 0x2C6F), (0x0251, 0x2C6D), (0x0271, 0x2C6E), (0x0371, 0x0370),
    (0x0373, 0x0372), (0x0377, 0x0376), (0x03C2, 0x03C2), (0x03D7, 0x03CF), (0x0515, 0x0514), (0x0517, 0x0516),
    (0x0519, 0x0518), (0x051B, 0x051A), (0x051D, 0x051C), (0x051F, 0x051E), (0x0521, 0x0520), (0x0523, 0x0522),
    (0x1D79, 0xA77D), (0x1EFB, 0x1EFA), (0x1EFD, 0x1EFC), (0x1EFF, 0x1EFE), (0x1FC3, 0x1FCC), (0x1FCC, 0x1FCC),
    (0x1FF3, 0x1FFC), (0x1FFC, 0x1FFC), (0x2C65, 0x023A), (0x2C66, 0x023E), (0x2C73, 0x2C72), (0xA641, 0xA640),
    (0xA643, 0xA642), (0xA645, 0xA644), (0xA647, 0xA646), (0xA649, 0xA648), (0xA64B, 0xA64A), (0xA64D, 0xA64C),
    (0xA64F, 0xA64E), (0xA651, 0xA650), (0xA653, 0xA652), (0xA655, 0xA654), (0xA657, 0xA656), (0xA659, 0xA658),
    (0xA65B, 0xA65A), (0xA65D, 0xA65C), (0xA65F, 0xA65E), (0xA663, 0xA662), (0xA665, 0xA664), (0xA667, 0xA666),
    (0xA669, 0xA668), (0xA66B, 0xA66A), (0xA66D, 0xA66C), (0xA681, 0xA680), (0xA683, 0xA682), (0xA685, 0xA684),
    (0xA687, 0xA686), (0xA689, 0xA688), (0xA68B, 0xA68A), (0xA68D, 0xA68C), (0xA68F, 0xA68E), (0xA691, 0xA690),
    (0xA693, 0xA692), (0xA695, 0xA694), (0xA697, 0xA696), (0xA723, 0xA722), (0xA725, 0xA724), (0xA727, 0xA726),
    (0xA729, 0xA728), (0xA72B, 0xA72A), (0xA72D, 0xA72C), (0xA72F, 0xA72E), (0xA733, 0xA732), (0xA735, 0xA734),
    (0xA737, 0xA736), (0xA739, 0xA738), (0xA73B, 0xA73A), (0xA73D, 0xA73C), (0xA73F, 0xA73E), (0xA741, 0xA740),
    (0xA743, 0xA742), (0xA745, 0xA744), (0xA747, 0xA746), (0xA749, 0xA748), (0xA74B, 0xA74A), (0xA74D, 0xA74C),
    (0xA74F, 0xA74E), (0xA751, 0xA750), (0xA753, 0xA752), (0xA755, 0xA754), (0xA757, 0xA756), (0xA759, 0xA758),
    (0xA75B, 0xA75A), (0xA75D, 0xA75C), (0xA75F, 0xA75E), (0xA761, 0xA760), (0xA763, 0xA762), (0xA765, 0xA764),
    (0xA767, 0xA766), (0xA769, 0xA768), (0xA76B, 0xA76A), (0xA76D, 0xA76C), (0xA76F, 0xA76E), (0xA77A, 0xA779),
    (0xA77C, 0xA77B), (0xA77F, 0xA77E), (0xA781, 0xA780), (0xA783, 0xA782), (0xA785, 0xA784), (0xA787, 0xA786),
    (0xA78C, 0xA78B),
];
/// $AttrDef: the attribute types of NTFS 3.1 (name, type, flags, smallest and largest size).
const ATTR_DEFS: [(&str, u32, u32, i64, i64); 15] = [
    ("$STANDARD_INFORMATION", 0x10, 0x40, 48, 72),
    ("$ATTRIBUTE_LIST", 0x20, 0x80, 0, -1),
    ("$FILE_NAME", 0x30, 0x42, 68, 578),
    ("$OBJECT_ID", 0x40, 0x40, 0, 256),
    ("$SECURITY_DESCRIPTOR", 0x50, 0x80, 0, -1),
    ("$VOLUME_NAME", 0x60, 0x40, 2, 256),
    ("$VOLUME_INFORMATION", 0x70, 0x40, 12, 12),
    ("$DATA", 0x80, 0x00, 0, -1),
    ("$INDEX_ROOT", 0x90, 0x40, 0, -1),
    ("$INDEX_ALLOCATION", 0xA0, 0x80, 0, -1),
    ("$BITMAP", 0xB0, 0x80, 0, -1),
    ("$REPARSE_POINT", 0xC0, 0x80, 0, 16384),
    ("$EA_INFORMATION", 0xD0, 0x40, 8, 8),
    ("$EA", 0xE0, 0x00, 0, 65536),
    ("$LOGGED_UTILITY_STREAM", 0x100, 0x80, 0, 65536),
];

/// Well-known SIDs (all S-1-5-...): Local System, Administrators, Users, Authenticated Users.
const SID_SYSTEM: &[u32] = &[18];
const SID_ADMINS: &[u32] = &[32, 544];
const SID_USERS: &[u32] = &[32, 545];
const SID_AUTH_USERS: &[u32] = &[11];

/// Access masks: read, and read/write (with delete and the attributes).
const ACCESS_READ: u32 = 0x0012_0089;
const ACCESS_RW: u32 = 0x0012_019F;

fn sid(subs: &[u32]) -> Vec<u8> {
    let mut s = vec![1, subs.len() as u8, 0, 0, 0, 0, 0, 5];
    for v in subs {
        s.extend_from_slice(&v.to_le_bytes());
    }
    s
}

/// A self-relative security descriptor: a DACL of "allow" entries (inherit flags, access mask,
/// who), then the owner and group.
fn security_descriptor(owner: &[u32], group: &[u32], aces: &[(u8, u32, &[u32])]) -> Vec<u8> {
    let mut acl = vec![2u8, 0, 0, 0, 0, 0, 0, 0];
    for (flags, mask, who) in aces {
        let s = sid(who);
        let mut ace = vec![0u8, *flags, 0, 0];
        put16(&mut ace, 2, (8 + s.len()) as u16);
        ace.extend_from_slice(&mask.to_le_bytes());
        ace.extend(s);
        acl.extend(ace);
    }
    let n = acl.len();
    put16(&mut acl, 2, n as u16);
    put16(&mut acl, 4, aces.len() as u16);
    let (o, g) = (sid(owner), sid(group));
    let mut sd = vec![0u8; 20];
    sd[0] = 1;
    put16(&mut sd, 2, 0x8004); // self-relative, DACL present
    put32(&mut sd, 4, (20 + acl.len()) as u32);
    put32(&mut sd, 8, (20 + acl.len() + o.len()) as u32);
    put32(&mut sd, 16, 20);
    sd.extend(acl);
    sd.extend(o);
    sd.extend(g);
    sd
}

/// The hash $Secure indexes descriptors by.
fn sd_hash(sd: &[u8]) -> u32 {
    sd.chunks_exact(4).fold(0u32, |h, w| h.rotate_left(3).wrapping_add(u32::from_le_bytes([w[0], w[1], w[2], w[3]])))
}

/// CRC-64 of the up-case table, for $UpCase:$Info.
fn crc64(d: &[u8]) -> u64 {
    let mut c = !0u64;
    for &b in d {
        c ^= b as u64;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0x9A6C_9329_AC4B_C9B5 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// Fixups for a multi-sector record (sequence number `usn`).
fn fixup(b: &mut [u8], usn: u16) {
    let (uo, uc) = (le16(b, 4) as usize, le16(b, 6) as usize);
    put16(b, uo, usn);
    for i in 1..uc {
        let end = i * 512 - 2;
        let v = le16(b, end);
        put16(b, uo + i * 2, v);
        put16(b, end, usn);
    }
}

/// A view index entry ($Secure, $Quota): key, data, padded to 8 bytes (with `pad` first).
fn view_entry(key: &[u8], data: &[u8], pad: &[u8]) -> Vec<u8> {
    let len = align8(0x10 + key.len() + data.len());
    let mut e = vec![0u8; len];
    put16(&mut e, 0, (0x10 + key.len()) as u16);
    put16(&mut e, 2, data.len() as u16);
    put16(&mut e, 8, len as u16);
    put16(&mut e, 0x0A, key.len() as u16);
    e[0x10..0x10 + key.len()].copy_from_slice(key);
    e[0x10 + key.len()..0x10 + key.len() + data.len()].copy_from_slice(data);
    let at = 0x10 + key.len() + data.len();
    let n = pad.len().min(len - at);
    e[at..at + n].copy_from_slice(&pad[..n]);
    e
}

/// The end entry of an index node.
fn end_entry() -> Vec<u8> {
    let mut e = vec![0u8; 0x10];
    put16(&mut e, 8, 0x10);
    put16(&mut e, 0x0C, 2);
    e
}

/// An $INDEX_ROOT value: what's indexed, how it sorts, the block size, then the entries.
fn index_root(ty: u32, collation: u32, ib: u64, cs: u64, entries: &[u8], large: bool) -> Vec<u8> {
    let mut v = vec![0u8; 0x20];
    put32(&mut v, 0, ty);
    put32(&mut v, 4, collation);
    put32(&mut v, 8, ib as u32);
    v[12] = if ib >= cs { (ib / cs) as u8 } else { (ib / 512) as u8 };
    put32(&mut v, 0x10, 0x10);
    put32(&mut v, 0x14, (0x10 + entries.len()) as u32);
    put32(&mut v, 0x18, (0x10 + entries.len()) as u32);
    v[0x1C] = large as u8;
    v.extend_from_slice(entries);
    v
}

/// An MFT record: header, attributes (each with its id set), the end marker, fixups.
fn record_bytes(rs: u64, num: u64, seq: u16, flags: u16, links: u16, next_id: u16, attrs: &[Attr]) -> Result<Vec<u8>, String> {
    let mut b = vec![0u8; rs as usize];
    let uc = (rs / 512) as usize + 1;
    let first = align8(0x30 + uc * 2);
    b[0..4].copy_from_slice(b"FILE");
    put16(&mut b, 4, 0x30);
    put16(&mut b, 6, uc as u16);
    put16(&mut b, 0x10, seq);
    put16(&mut b, 0x12, links);
    put16(&mut b, 0x14, first as u16);
    put16(&mut b, 0x16, flags);
    put32(&mut b, 0x1C, rs as u32);
    put16(&mut b, 0x28, next_id);
    put32(&mut b, 0x2C, num as u32);
    let mut p = first;
    for a in attrs {
        if p + a.raw.len() + 8 > b.len() {
            return Err(format!("internal error: MFT record {num} overflows"));
        }
        b[p..p + a.raw.len()].copy_from_slice(&a.raw);
        p += a.raw.len();
    }
    put32(&mut b, p, AT_END);
    put32(&mut b, 0x18, (p + 8) as u32);
    fixup(&mut b, 1);
    Ok(b)
}

/// Make an empty NTFS 3.1 volume filling the device, laid out as mkntfs (and so Windows) lays
/// one out: 1 KiB MFT records, 4 KiB index blocks, 4 KiB clusters up to 16 TiB (larger beyond),
/// the 27 system files, $MFTMirr and $LogFile in the middle of the volume, a backup boot sector in
/// the last sector. `hidden` is the partition's first sector on its disk (for the boot sector).
pub fn format<D: ByteIo>(dev: &mut D, label: &str, serial: u64, now: Now, hidden: u32) -> Result<(), String> {
    let bps = 512u64;
    let sectors = dev.size() / bps;
    if sectors < 16384 {
        return Err("too small for NTFS (8 MiB at least)".into());
    }
    let size = sectors * bps;
    if size > 256 << 40 {
        return Err("too large for NTFS (256 TiB at most)".into());
    }
    let num_sectors = sectors - 1; // the last one keeps the backup boot sector
    let cs: u64 = match size {
        s if s <= 16 << 40 => 4096,
        s if s <= 32 << 40 => 8192,
        s if s <= 64 << 40 => 16384,
        s if s <= 128 << 40 => 32768,
        _ => 65536,
    };
    let (rs, ib) = (1024u64, 4096u64);
    let clusters = num_sectors * bps / cs;
    let bitmap_bytes = clusters.div_ceil(8).next_multiple_of(8);
    let t = filetime(now());

    // where everything goes
    let boot_clusters = 8192u64.div_ceil(cs);
    let mftbmp_lcn = boot_clusters;
    let mft_lcn = (mftbmp_lcn + 1).max(16384u64.div_ceil(cs));
    let mft_records = 27u64.max(cs / rs);
    let mft_bytes = mft_records * rs;
    let mft_clusters = mft_bytes.div_ceil(cs);
    let mftbmp_bytes = mft_records.div_ceil(8).next_multiple_of(8);
    let zone_end = mft_lcn + clusters / 8;
    let mirr_lcn = (num_sectors * bps / 2) / cs;
    let mirr_clusters = (4 * rs).div_ceil(cs);
    let log_lcn = mirr_lcn + mirr_clusters;
    let vol_bytes = clusters * cs;
    let mut log_size: u64 = if vol_bytes < 2 << 20 {
        256 << 10
    } else if vol_bytes < 4_000_000 {
        512 << 10
    } else if vol_bytes <= 200 << 20 {
        2 << 20
    } else if vol_bytes >= 12 << 30 {
        64 << 20
    } else {
        (vol_bytes / 200) & !(cs - 1)
    };
    while log_lcn + log_size / cs >= clusters {
        log_size >>= 1;
    }
    let log_size = log_size.next_multiple_of(cs);
    if log_size < 256 << 10 {
        return Err("too small for NTFS".into());
    }
    let log_clusters = log_size / cs;
    // the rest one after another past the MFT zone, in the order mkntfs makes them
    let mut next = zone_end;
    let mut take = |n: u64| {
        let at = next;
        next += n;
        (at, n)
    };
    let idx = take(ib.div_ceil(cs));
    let attrdef = take(2560u64.div_ceil(cs));
    let bitmap = take(bitmap_bytes.div_ceil(cs));
    let sds_size = 0x40000u64 + 0xFC;
    let sds = take(sds_size.div_ceil(cs));
    let upcase = take(131072u64.div_ceil(cs));
    if next > mirr_lcn || log_lcn + log_clusters > clusters {
        return Err("too small for NTFS".into());
    }

    // contents
    let read_sd = security_descriptor(SID_SYSTEM, SID_ADMINS, &[(0, ACCESS_READ, SID_SYSTEM), (0, ACCESS_READ, SID_ADMINS)]);
    let rw_sd = security_descriptor(SID_SYSTEM, SID_ADMINS, &[(0, ACCESS_RW, SID_SYSTEM), (0, ACCESS_RW, SID_ADMINS)]);
    // the root: full control for Administrators and SYSTEM, change for signed-in users, read for
    // Users; each also inherited by what's made inside (flags 0x0B: objects, folders, inherit-only)
    let root_sd = security_descriptor(
        SID_SYSTEM,
        SID_SYSTEM,
        &[
            (0x00, 0x001F_01FF, SID_ADMINS),
            (0x0B, 0x1000_0000, SID_ADMINS),
            (0x00, 0x001F_01FF, SID_SYSTEM),
            (0x0B, 0x1000_0000, SID_SYSTEM),
            (0x00, 0x0013_01BF, SID_AUTH_USERS),
            (0x0B, 0xE001_0000, SID_AUTH_USERS),
            (0x00, 0x0012_00A9, SID_USERS),
            (0x0B, 0xA000_0000, SID_USERS),
        ],
    );
    // $Secure: the descriptors files refer to by number (0x100: read-only, 0x101: read/write)
    let mut sds_data = vec![0u8; sds_size as usize];
    let mut sec_entries: Vec<(u32, u32, u64, u32)> = Vec::new(); // (hash, id, offset, length)
    let mut at = 0usize;
    for (id, mask) in [(0x100u32, ACCESS_READ), (0x101, ACCESS_RW)] {
        let sd = security_descriptor(SID_ADMINS, SID_ADMINS, &[(0, mask, SID_SYSTEM), (0, mask, SID_ADMINS)]);
        let h = sd_hash(&sd);
        let len = 20 + sd.len();
        put32(&mut sds_data, at, h);
        put32(&mut sds_data, at + 4, id);
        put64(&mut sds_data, at + 8, at as u64);
        put32(&mut sds_data, at + 16, len as u32);
        sds_data[at + 20..at + len].copy_from_slice(&sd);
        sec_entries.push((h, id, at as u64, len as u32));
        at = (at + len).next_multiple_of(16);
    }
    let first_part = sds_data[..0xFC].to_vec();
    sds_data[0x40000..0x40000 + 0xFC].copy_from_slice(&first_part);
    let sdh_entries = {
        let mut v: Vec<&(u32, u32, u64, u32)> = sec_entries.iter().collect();
        v.sort_by_key(|e| (e.0, e.1));
        let mut b = Vec::new();
        for e in v {
            let mut key = Vec::new();
            key.extend_from_slice(&e.0.to_le_bytes());
            key.extend_from_slice(&e.1.to_le_bytes());
            let mut data = key.clone();
            data.extend_from_slice(&e.2.to_le_bytes());
            data.extend_from_slice(&e.3.to_le_bytes());
            b.extend(view_entry(&key, &data, &[0x49, 0, 0x49, 0]));
        }
        b.extend(end_entry());
        b
    };
    let sii_entries = {
        let mut b = Vec::new();
        for e in &sec_entries {
            let mut data = Vec::new();
            data.extend_from_slice(&e.0.to_le_bytes());
            data.extend_from_slice(&e.1.to_le_bytes());
            data.extend_from_slice(&e.2.to_le_bytes());
            data.extend_from_slice(&e.3.to_le_bytes());
            b.extend(view_entry(&e.1.to_le_bytes(), &data, &[]));
        }
        b.extend(end_entry());
        b
    };
    // $Quota: default limits (none) for owner 1 and the Administrators (owner 0x100)
    let quota = |sid_bytes: &[u8]| {
        let mut q = vec![0u8; 48];
        put32(&mut q, 0, 2);
        put32(&mut q, 4, 1);
        put64(&mut q, 16, t);
        put64(&mut q, 24, u64::MAX);
        put64(&mut q, 32, u64::MAX);
        q.extend_from_slice(sid_bytes);
        q
    };
    let q_entries = [view_entry(&1u32.to_le_bytes(), &quota(&[]), &[]), view_entry(&0x100u32.to_le_bytes(), &quota(&sid(SID_ADMINS)), &[]), end_entry()].concat();
    let o_entries = [view_entry(&sid(SID_ADMINS), &0x100u32.to_le_bytes(), &[]), end_entry()].concat();
    let mut upcase_table = super::exfat::recommended_upcase();
    for (c, u) in UPCASE_PATCH {
        upcase_table[c as usize] = u;
    }
    let up_bytes: Vec<u8> = upcase_table.iter().flat_map(|u| u.to_le_bytes()).collect();
    let mut up_info = vec![0u8; 32];
    put32(&mut up_info, 0, 32);
    put64(&mut up_info, 8, crc64(&up_bytes));
    let mut attrdef_bytes = vec![0u8; 2560];
    for (k, (name, ty, flags, min, max)) in ATTR_DEFS.iter().enumerate() {
        let e = &mut attrdef_bytes[k * 160..k * 160 + 160];
        for (i, u) in name.encode_utf16().enumerate() {
            put16(e, i * 2, u);
        }
        put32(e, 128, *ty);
        put32(e, 140, *flags);
        put64(e, 144, *min as u64);
        put64(e, 152, *max as u64);
    }

    // attributes
    let si = |attrs: u32, sec: u32| {
        let mut v = vec![0u8; if sec != 0 { 72 } else { 48 }];
        for o in [0, 8, 16, 24] {
            put64(&mut v, o, t);
        }
        put32(&mut v, 0x20, attrs);
        if sec != 0 {
            put32(&mut v, 0x34, sec);
        }
        Attr::resident(AT_STANDARD_INFORMATION, &[], &v, 0, false)
    };
    let fname = |parent: u64, name: &str, alloc: u64, size: u64, flags: u32| {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut v = vec![0u8; 0x42 + units.len() * 2];
        put64(&mut v, 0, parent);
        for o in [8, 0x10, 0x18, 0x20] {
            put64(&mut v, o, t);
        }
        put64(&mut v, 0x28, alloc);
        put64(&mut v, 0x30, size);
        put32(&mut v, 0x38, flags);
        v[0x40] = units.len() as u8;
        v[0x41] = 3; // a Win32 name that is also a valid DOS name
        for (i, &c) in units.iter().enumerate() {
            put16(&mut v, 0x42 + i * 2, c);
        }
        v
    };
    let with_id = |mut a: Attr, id: u16| {
        put16(&mut a.raw, 0x0E, id);
        a
    };
    let res = |ty: u32, name: &[u16], value: &[u8], id: u16| Attr::resident(ty, name, value, id, ty == AT_FILE_NAME);
    let nonres = |ty: u32, name: &[u16], place: (u64, u64), size: u64, init: u64, id: u16| Attr::nonresident(ty, name, &[Run { vcn: 0, len: place.1, lcn: Some(place.0) }], place.1 * cs, size, init, id);
    let root_ref = 5u64 | 5 << 48;
    let extend_ref = 11u64 | 11 << 48;
    const HS: u32 = 0x06; // hidden, system
    let name = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };

    // the system files' names, as their records and the folders listing them have them
    let fn_mft = fname(root_ref, "$MFT", mft_clusters * cs, mft_bytes, HS);
    let fn_mirr = fname(root_ref, "$MFTMirr", mirr_clusters * cs, mirr_clusters * cs, HS);
    let fn_log = fname(root_ref, "$LogFile", log_size, log_size, HS);
    let fn_vol = fname(root_ref, "$Volume", 0, 0, HS);
    let fn_attrdef = fname(root_ref, "$AttrDef", attrdef.1 * cs, 2560, HS);
    let fn_root = fname(root_ref, ".", 0, 0, HS | 0x1000_0000);
    let fn_bitmap = fname(root_ref, "$Bitmap", bitmap.1 * cs, bitmap_bytes, HS);
    let fn_boot = fname(root_ref, "$Boot", boot_clusters * cs, 8192, HS);
    let fn_bad = fname(root_ref, "$BadClus", 0, 0, HS);
    let fn_secure = fname(root_ref, "$Secure", 0, 0, HS | 0x2000_0000);
    let fn_upcase = fname(root_ref, "$UpCase", upcase.1 * cs, 131072, HS);
    let fn_extend = fname(root_ref, "$Extend", 0, 0, HS | 0x1000_0000);
    let fn_quota = fname(extend_ref, "$Quota", 0, 0, 0x2000_0026);
    let fn_objid = fname(extend_ref, "$ObjId", 0, 0, 0x2000_0026);
    let fn_reparse = fname(extend_ref, "$Reparse", 0, 0, 0x2000_0026);

    // the root folder lists the system files (and itself), in up-case order
    let root_listing = {
        let mut v = vec![
            (0u64 | 1 << 48, fn_mft.clone()),
            (1 | 1 << 48, fn_mirr.clone()),
            (2 | 2 << 48, fn_log.clone()),
            (3 | 3 << 48, fn_vol.clone()),
            (4 | 4 << 48, fn_attrdef.clone()),
            (root_ref, fn_root.clone()),
            (6 | 6 << 48, fn_bitmap.clone()),
            (7 | 7 << 48, fn_boot.clone()),
            (8 | 8 << 48, fn_bad.clone()),
            (9 | 9 << 48, fn_secure.clone()),
            (10 | 10 << 48, fn_upcase.clone()),
            (extend_ref, fn_extend.clone()),
        ];
        let up = |k: &Vec<u8>| key_name(k).iter().map(|&c| upcase_table[c as usize]).collect::<Vec<u16>>();
        v.sort_by_key(|(_, k)| up(k));
        v.into_iter().map(|(mref, key)| IEntry { mref, key, sub: None }).collect::<Vec<_>>()
    };
    let extend_listing = vec![
        IEntry { mref: 25 | 1 << 48, key: fn_objid.clone(), sub: None },
        IEntry { mref: 24 | 1 << 48, key: fn_quota.clone(), sub: None },
        IEntry { mref: 26 | 1 << 48, key: fn_reparse.clone(), sub: None },
    ];
    let mut index_block = vec![0u8; ib as usize];
    {
        let uc = (ib / 512) as usize + 1;
        let eo = align8(0x28 + uc * 2);
        let ents = ser_entries(&root_listing, None);
        index_block[0..4].copy_from_slice(b"INDX");
        put16(&mut index_block, 4, 0x28);
        put16(&mut index_block, 6, uc as u16);
        put32(&mut index_block, 0x18, (eo - 0x18) as u32);
        put32(&mut index_block, 0x1C, (eo - 0x18 + ents.len()) as u32);
        put32(&mut index_block, 0x20, (ib - 0x18) as u32);
        index_block[eo..eo + ents.len()].copy_from_slice(&ents);
        fixup(&mut index_block, 1);
    }

    let i30 = name("$I30");
    let mut mft = vec![0u8; (mft_clusters * cs) as usize];
    let mut put_rec = |num: u64, b: Vec<u8>| {
        let o = (num * rs) as usize;
        mft[o..o + rs as usize].copy_from_slice(&b);
    };
    put_rec(0, record_bytes(rs, 0, 1, 1, 1, 4, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_mft, 2), nonres(AT_DATA, &[], (mft_lcn, mft_clusters), mft_bytes, mft_bytes, 1), nonres(AT_BITMAP, &[], (mftbmp_lcn, 1), mftbmp_bytes, mftbmp_bytes, 3)])?);
    put_rec(1, record_bytes(rs, 1, 1, 1, 1, 3, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_mirr, 2), nonres(AT_DATA, &[], (mirr_lcn, mirr_clusters), mirr_clusters * cs, mirr_clusters * cs, 1)])?);
    put_rec(2, record_bytes(rs, 2, 2, 1, 1, 3, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_log, 2), nonres(AT_DATA, &[], (log_lcn, log_clusters), log_size, log_size, 1)])?);
    let label_units: Vec<u16> = label.encode_utf16().take(32).collect();
    let label_bytes: Vec<u8> = label_units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let mut vinfo = vec![0u8; 12];
    vinfo[8] = 3;
    vinfo[9] = 1;
    put_rec(3, record_bytes(rs, 3, 3, 1, 1, 6, &[si(HS, 0), res(AT_FILE_NAME, &[], &fn_vol, 1), res(AT_SECURITY_DESCRIPTOR, &[], &rw_sd, 2), res(AT_VOLUME_NAME, &[], &label_bytes, 4), res(AT_VOLUME_INFORMATION, &[], &vinfo, 5), res(AT_DATA, &[], &[], 3)])?);
    put_rec(4, record_bytes(rs, 4, 4, 1, 1, 4, &[si(HS, 0), res(AT_FILE_NAME, &[], &fn_attrdef, 2), res(AT_SECURITY_DESCRIPTOR, &[], &read_sd, 3), nonres(AT_DATA, &[], attrdef, 2560, 2560, 1)])?);
    let mut idx_bitmap = vec![0u8; 8];
    idx_bitmap[0] = 1;
    let root_ir = index_root(AT_FILE_NAME, 1, ib, cs, &ser_entries(&[], Some(0)), true);
    put_rec(
        5,
        record_bytes(rs, 5, 5, MFT_RECORD_IN_USE | MFT_RECORD_IS_DIR, 1, 6, &[
            with_id(si(HS | 0x20, 0), 0),
            res(AT_FILE_NAME, &[], &fn_root, 1),
            res(AT_SECURITY_DESCRIPTOR, &[], &root_sd, 2),
            res(AT_INDEX_ROOT, &i30, &root_ir, 3),
            nonres(AT_INDEX_ALLOCATION, &i30, idx, ib, ib, 5),
            res(AT_BITMAP, &i30, &idx_bitmap, 4),
        ])?,
    );
    put_rec(6, record_bytes(rs, 6, 6, 1, 1, 3, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_bitmap, 2), nonres(AT_DATA, &[], bitmap, bitmap_bytes, bitmap_bytes, 1)])?);
    put_rec(7, record_bytes(rs, 7, 7, 1, 1, 4, &[si(HS, 0), res(AT_FILE_NAME, &[], &fn_boot, 2), res(AT_SECURITY_DESCRIPTOR, &[], &read_sd, 3), nonres(AT_DATA, &[], (0, boot_clusters), 8192, 8192, 1)])?);
    let bad = Attr::nonresident(AT_DATA, &name("$Bad"), &[Run { vcn: 0, len: clusters, lcn: None }], clusters * cs, clusters * cs, 0, 1);
    put_rec(8, record_bytes(rs, 8, 8, 1, 1, 4, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_bad, 3), res(AT_DATA, &[], &[], 2), bad])?);
    put_rec(
        9,
        record_bytes(rs, 9, 9, MFT_RECORD_IN_USE | 0x8, 1, 5, &[
            si(HS | 0x2000_0000, 0x101),
            res(AT_FILE_NAME, &[], &fn_secure, 1),
            nonres(AT_DATA, &name("$SDS"), sds, sds_size, sds_size, 2),
            res(AT_INDEX_ROOT, &name("$SDH"), &index_root(0, 0x12, ib, cs, &sdh_entries, false), 3),
            res(AT_INDEX_ROOT, &name("$SII"), &index_root(0, 0x10, ib, cs, &sii_entries, false), 4),
        ])?,
    );
    put_rec(10, record_bytes(rs, 10, 10, 1, 1, 4, &[si(HS, 0x100), res(AT_FILE_NAME, &[], &fn_upcase, 3), nonres(AT_DATA, &[], upcase, 131072, 131072, 1), res(AT_DATA, &name("$Info"), &up_info, 2)])?);
    put_rec(
        11,
        record_bytes(rs, 11, 11, MFT_RECORD_IN_USE | MFT_RECORD_IS_DIR, 1, 3, &[
            si(HS, 0x101),
            res(AT_FILE_NAME, &[], &fn_extend, 1),
            res(AT_INDEX_ROOT, &i30, &index_root(AT_FILE_NAME, 1, ib, cs, &ser_entries(&extend_listing, None), false), 2),
        ])?,
    );
    for n in 12..16u64 {
        put_rec(n, record_bytes(rs, n, n as u16, 1, 0, 3, &[si(HS, 0), res(AT_SECURITY_DESCRIPTOR, &[], &rw_sd, 2), res(AT_DATA, &[], &[], 1)])?);
    }
    for n in 16..24u64 {
        put_rec(n, record_bytes(rs, n, n as u16, 0, 0, 1, &[si(HS, 0)])?);
    }
    const VIEW: u16 = MFT_RECORD_IN_USE | 0x4 | 0x8;
    put_rec(
        24,
        record_bytes(rs, 24, 1, VIEW, 1, 4, &[
            si(0x2000_0026, 0x101),
            res(AT_FILE_NAME, &[], &fn_quota, 1),
            res(AT_INDEX_ROOT, &name("$O"), &index_root(0, 0x11, ib, cs, &o_entries, false), 3),
            res(AT_INDEX_ROOT, &name("$Q"), &index_root(0, 0x10, ib, cs, &q_entries, false), 2),
        ])?,
    );
    put_rec(25, record_bytes(rs, 25, 1, VIEW, 1, 3, &[si(0x2000_0026, 0x101), res(AT_FILE_NAME, &[], &fn_objid, 1), res(AT_INDEX_ROOT, &name("$O"), &index_root(0, 0x13, ib, cs, &end_entry(), false), 2)])?);
    put_rec(26, record_bytes(rs, 26, 1, VIEW, 1, 3, &[si(0x2000_0026, 0x101), res(AT_FILE_NAME, &[], &fn_reparse, 1), res(AT_INDEX_ROOT, &name("$R"), &index_root(0, 0x13, ib, cs, &end_entry(), false), 2)])?);
    for n in 27..mft_records {
        put_rec(n, record_bytes(rs, n, n as u16, 0, 0, 0, &[])?);
    }

    // the cluster bitmap: everything above, and the bits past the end of the volume
    let mut bits = vec![0u8; (bitmap.1 * cs) as usize];
    let mut mark = |(lcn, n): (u64, u64)| {
        for c in lcn..lcn + n {
            bits[(c / 8) as usize] |= 1 << (c % 8);
        }
    };
    mark((0, boot_clusters));
    mark((mftbmp_lcn, 1));
    mark((mft_lcn, mft_clusters));
    mark((mirr_lcn, mirr_clusters));
    mark((log_lcn, log_clusters));
    for p in [idx, attrdef, bitmap, sds, upcase] {
        mark(p);
    }
    mark((clusters, bitmap_bytes * 8 - clusters));
    let mut mft_bits = vec![0u8; cs as usize];
    for n in (0..16).chain(24..27) {
        mft_bits[n / 8] |= 1 << (n % 8);
    }

    // the boot sector: "NTFS", the geometry, and a few instructions that say it isn't bootable
    let mut boot = vec![0u8; (boot_clusters * cs) as usize];
    boot[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    boot[3..11].copy_from_slice(b"NTFS    ");
    put16(&mut boot, 0x0B, bps as u16);
    boot[0x0D] = if cs / bps <= 128 { (cs / bps) as u8 } else { (256 - (cs / bps).trailing_zeros()) as u8 };
    boot[0x15] = 0xF8;
    put16(&mut boot, 0x18, 63);
    put16(&mut boot, 0x1A, 255);
    put32(&mut boot, 0x1C, hidden);
    boot[0x24] = 0x80;
    boot[0x26] = 0x80;
    put64(&mut boot, 0x28, num_sectors);
    put64(&mut boot, 0x30, mft_lcn);
    put64(&mut boot, 0x38, mirr_lcn);
    boot[0x40] = (256 - 10) as u8; // 2^10-byte records
    boot[0x44] = if ib >= cs { (ib / cs) as u8 } else { (256 - ib.trailing_zeros()) as u8 };
    put64(&mut boot, 0x48, serial);
    // xor ax,ax; mov ds,ax; xor bx,bx; mov si,msg; next: lodsb; test al,al; jz hang;
    // mov ah,0Eh; int 10h; jmp next; hang: hlt; jmp hang
    let code = [0x31, 0xC0, 0x8E, 0xD8, 0x31, 0xDB, 0xBE, 0x6B, 0x7C, 0xAC, 0x84, 0xC0, 0x74, 0x06, 0xB4, 0x0E, 0xCD, 0x10, 0xEB, 0xF5, 0xF4, 0xEB, 0xFD];
    boot[0x54..0x54 + code.len()].copy_from_slice(&code);
    let msg = b"This disk holds NTFS data and can't start the computer.\r\n\0";
    boot[0x6B..0x6B + msg.len()].copy_from_slice(msg);
    boot[510] = 0x55;
    boot[511] = 0xAA;

    // out it goes: everything but $LogFile is small
    dev.write_at(0, &boot)?;
    dev.write_at(mftbmp_lcn * cs, &mft_bits)?;
    dev.write_at(mft_lcn * cs, &mft)?;
    dev.write_at(mirr_lcn * cs, &mft[..(mirr_clusters * cs) as usize])?;
    let ff = vec![0xFFu8; (1 << 20).min(log_size) as usize];
    let mut done = 0;
    while done < log_size {
        let n = (log_size - done).min(ff.len() as u64);
        dev.write_at(log_lcn * cs + done, &ff[..n as usize])?;
        done += n;
    }
    dev.write_at(idx.0 * cs, &index_block)?;
    let mut ad = attrdef_bytes;
    ad.resize((attrdef.1 * cs) as usize, 0);
    dev.write_at(attrdef.0 * cs, &ad)?;
    dev.write_at(bitmap.0 * cs, &bits)?;
    sds_data.resize((sds.1 * cs) as usize, 0);
    dev.write_at(sds.0 * cs, &sds_data)?;
    dev.write_at(upcase.0 * cs, &up_bytes)?;
    dev.write_at((sectors - 1) * bps, &boot[..512])?;
    dev.flush()
}
