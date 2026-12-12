//! ReFS (read-only): Windows' Resilient File System (Windows Server, Windows 11 Dev Drives),
//! format 3.x (Windows 10 1803's 3.4 to Windows 11 24H2's 3.14). Written after the forefst
//! project's on-disk reference (github.com/xbqt/forefst).
//!
//! The boot sector gives the cluster size; the superblock at cluster 30 names two checkpoints, and
//! the newer one names the system tables. Metadata lives in B+-trees of 16 KiB (or 64 KiB) pages
//! addressed by virtual cluster numbers, which the Container Table maps to the disk; the Object
//! Table finds each folder's own tree. A folder's rows are its entries: a file's record sits in its
//! name row, or (after a move or a hard link) in a backing row in the folder it was created in. A
//! file's data is inline in its record (small files, 3.11 and later) or in runs listed by an
//! extent map. Compressed containers and encrypted files are refused with a message.

use super::fat::ByteIo;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Last modified, Unix seconds (UTC).
    pub mtime: u64,
}

fn le16(d: &[u8], o: usize) -> u16 {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0)
}
fn le32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).unwrap_or(0)
}
fn le64(d: &[u8], o: usize) -> u64 {
    d.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0)
}

fn bad() -> String {
    "damaged ReFS volume".into()
}

/// FILETIME (100 ns since 1601) to Unix seconds.
fn unix(ft: u64) -> u64 {
    (ft / 10_000_000).saturating_sub(11_644_473_600)
}

fn utf16(b: &[u8]) -> String {
    let u: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    char::decode_utf16(u).map(|c| c.unwrap_or('\u{FFFD}')).collect()
}

const ROOT_DIR: u64 = 0x600;
const VOLUME_INFO: u64 = 0x500;
const ATTR_DIRECTORY: u32 = 0x1000_0000;
const ATTR_ENCRYPTED: u32 = 0x4000;

/// A page reference's four cluster numbers.
type Lcns = [u64; 4];

fn lcns(d: &[u8], o: usize) -> Lcns {
    [le64(d, o), le64(d, o + 8), le64(d, o + 16), le64(d, o + 24)]
}

#[derive(Clone)]
enum What {
    Dir(u64),
    /// The file's record (its name row holds it).
    Record(Vec<u8>),
    /// The record is a backing row in another folder: (that folder, the file's ordinal there).
    Link(u64, u64),
}

#[derive(Clone)]
struct DirEnt {
    name: String,
    what: What,
    mtime: u64,
    /// The size the name row caches (the record's `$DATA` is authoritative).
    size: u64,
}

struct Folder {
    entries: Vec<DirEnt>,
    /// Records of files whose names were split off: (ordinal, record).
    backings: Vec<(u64, Vec<u8>)>,
}

/// A run of a file: `len` clusters from file cluster `vcn` at virtual cluster `vlcn`; `read`
/// false for holes and space allocated but never written (zeros).
#[derive(Clone, Copy)]
struct Run {
    vcn: u64,
    vlcn: u64,
    len: u64,
    read: bool,
}

#[derive(Clone)]
enum Data {
    Inline(Vec<u8>),
    Runs(u64, Vec<Run>),
}

impl Data {
    fn size(&self) -> u64 {
        match self {
            Data::Inline(d) => d.len() as u64,
            Data::Runs(s, _) => *s,
        }
    }
}

pub struct Refs<D: ByteIo> {
    dev: D,
    cluster: u64,
    page: u64,
    /// Container id -> physical start, and how a virtual cluster splits into (id, offset).
    containers: Vec<(u64, u64)>,
    refused: Vec<u64>,
    shift: u32,
    mask: u64,
    /// Object id -> its tree's root page.
    objects: Vec<(u64, Lcns)>,
    pub label: String,
    pub version: (u8, u8),
    folders: Vec<(u64, Folder)>,
    file: Option<(String, Data)>,
}

impl<D: ByteIo> Refs<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut vbr = vec![0u8; 512];
        dev.read_at(0, &mut vbr)?;
        if &vbr[3..11] != b"ReFS\0\0\0\0" || &vbr[0x10..0x14] != b"FSRS" {
            return Err("not a ReFS volume".into());
        }
        let cluster = le32(&vbr, 0x20) as u64 * le32(&vbr, 0x24) as u64;
        let version = (vbr[0x28], vbr[0x29]);
        if !matches!(cluster, 4096 | 65536) {
            return Err(format!("ReFS with {cluster}-byte clusters isn't one GH.OS.T reads"));
        }
        if version.0 != 3 {
            return Err(format!("ReFS {}.{} isn't one GH.OS.T reads (it reads 3.x)", version.0, version.1));
        }
        let container_bytes = match le64(&vbr, 0x40) {
            0 => 64 << 20,
            n => n,
        };
        let mut fs = Refs {
            dev,
            cluster,
            page: if cluster == 4096 { 16384 } else { 65536 },
            containers: Vec::new(),
            refused: Vec::new(),
            shift: 0,
            mask: 0,
            objects: Vec::new(),
            label: String::new(),
            version,
            folders: Vec::new(),
            file: None,
        };
        let cpc = container_bytes / cluster;
        fs.shift = 64 - cpc.leading_zeros();
        fs.mask = cpc - 1;

        // the superblock (or a backup near the end) names the two checkpoints
        let total = le64(&vbr, 0x18) * le32(&vbr, 0x20) as u64 / cluster;
        let mut supb = None;
        for lcn in [30, total.saturating_sub(2), total.saturating_sub(3)] {
            let b = fs.cluster_at(lcn)?;
            if &b[0..4] == b"SUPB" && le32(&b, 0x74) == 2 {
                supb = Some(b);
                break;
            }
        }
        let supb = supb.ok_or("damaged ReFS volume (no superblock)")?;
        let at = le32(&supb, 0x70) as usize;
        let mut best: Option<Vec<u8>> = None;
        for i in 0..2 {
            let Ok(c) = fs.cluster_at(le64(&supb, at + i * 8)) else { continue };
            if &c[0..4] == b"CHKP" && best.as_ref().is_none_or(|b| le64(&c, 0x60) > le64(b, 0x60)) {
                best = Some(c);
            }
        }
        let chkp = best.ok_or("damaged ReFS volume (no checkpoint)")?;
        let n = le32(&chkp, 0x90) as usize;
        if !(5..=64).contains(&n) {
            return Err(bad());
        }
        let table = if le32(&chkp, 0x78) & 0x200 != 0 { le32(&chkp, 0x94) as usize } else { 0x94 };
        let root = |i: usize| lcns(&chkp, le32(&chkp, table + i * 4) as usize);

        // the Container Table (roots 7 and 8, its copy) is addressed physically
        let mut rows = Vec::new();
        if fs.table(root(7), false, &mut rows).is_err() || rows.is_empty() {
            rows.clear();
            fs.table(root(8), false, &mut rows)?;
        }
        for (_, v) in &rows {
            let count = le32(v, 0x4C) as usize;
            let k = (v.len() / 16).saturating_sub(5 + count);
            let id = le64(v, 0);
            if count == 0 || le32(v, 0x14) & 0xA != 0 {
                fs.refused.push(id);
                continue;
            }
            fs.containers.push((id, le64(v, 0x50 + 16 * k)));
        }
        fs.containers.sort_unstable();
        // the Object Table (root 0, or its copy at root 5)
        rows.clear();
        if fs.table(root(0), true, &mut rows).is_err() || rows.is_empty() {
            rows.clear();
            fs.table(root(5), true, &mut rows)?;
        }
        for (k, v) in &rows {
            let r = le32(v, 8) as usize + 8;
            fs.objects.push((le64(k, 8), lcns(v, r)));
        }
        fs.objects.sort_unstable_by_key(|o| o.0);
        if fs.object(ROOT_DIR).is_none() {
            return Err("damaged ReFS volume (no root folder)".into());
        }
        // the label: key 0x510 of the volume information table
        if let Some(l) = fs.object(VOLUME_INFO) {
            let mut rows = Vec::new();
            if fs.table(l, true, &mut rows).is_ok() {
                if let Some((_, v)) = rows.iter().find(|(k, _)| le16(k, 0) == 0x510) {
                    fs.label = utf16(v);
                }
            }
        }
        Ok(fs)
    }

    fn cluster_at(&mut self, lcn: u64) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; self.cluster as usize];
        self.dev.read_at(lcn * self.cluster, &mut b)?;
        Ok(b)
    }

    /// A virtual cluster's place on the disk.
    fn physical(&self, vlcn: u64) -> Result<u64, String> {
        let id = vlcn >> self.shift;
        match self.containers.binary_search_by_key(&id, |c| c.0) {
            Ok(i) => Ok(self.containers[i].1 + (vlcn & self.mask)),
            Err(_) if self.refused.contains(&id) => Err("This ReFS volume keeps data in a compressed area, which GH.OS.T can't read yet.".into()),
            Err(_) => Err(bad()),
        }
    }

    fn object(&self, oid: u64) -> Option<Lcns> {
        self.objects.binary_search_by_key(&oid, |o| o.0).ok().map(|i| self.objects[i].1)
    }

    /// One metadata page; `virt`: its clusters are virtual.
    fn page_at(&mut self, l: Lcns, virt: bool) -> Result<Vec<u8>, String> {
        let per = (self.page / self.cluster) as usize;
        let mut p = vec![0u8; self.page as usize];
        for (i, &c) in l.iter().take(per).enumerate() {
            let at = if virt { self.physical(c)? } else { c };
            let cs = self.cluster as usize;
            self.dev.read_at(at * self.cluster, &mut p[i * cs..(i + 1) * cs])?;
        }
        if &p[0..4] != b"MSB+" || le64(&p, 0x20) != l[0] {
            return Err(bad());
        }
        Ok(p)
    }

    /// Every row of the table whose root page is at `root`, in key order.
    fn table(&mut self, root: Lcns, virt: bool, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), String> {
        let p = self.page_at(root, virt)?;
        let h = 0x50 + le32(&p, 0x50) as usize;
        self.node(&p, h, virt, out, 0)
    }

    /// The rows of the node whose header is at `h` in `b` (a page, or a record holding a small
    /// table of its own), descending into child pages.
    fn node(&mut self, b: &[u8], h: usize, virt: bool, out: &mut Vec<(Vec<u8>, Vec<u8>)>, depth: u32) -> Result<(), String> {
        if depth > 8 || h + 0x28 > b.len() {
            return Err(bad());
        }
        let level = b[h + 0x0C];
        let (start, count, end) = (le32(b, h + 0x10) as usize, le32(b, h + 0x14) as usize, le32(b, h + 0x20) as usize);
        if end < start || (end - start) / 4 < count || h + end > b.len() {
            return Err(bad());
        }
        for i in 0..count {
            let r = h + le16(b, h + start + i * 4) as usize;
            if r + 0x10 > b.len() {
                return Err(bad());
            }
            let flags = le16(b, r + 8);
            let (key, val) = if flags & 0x40 != 0 {
                // the short form of an extent map's leaf row: the row is its value
                let n = le16(b, r + 0x0A) as usize;
                (b.get(r + 0x0C..r + 0x18).ok_or_else(bad)?, b.get(r..r + n).ok_or_else(bad)?)
            } else {
                let (ko, kl, vo, vl) = (le16(b, r + 4) as usize, le16(b, r + 6) as usize, le16(b, r + 0x0A) as usize, le32(b, r + 0x0C) as usize);
                (b.get(r + ko..r + ko + kl).ok_or_else(bad)?, b.get(r + vo..r + vo + vl).ok_or_else(bad)?)
            };
            if level == 0 {
                out.push((key.to_vec(), val.to_vec()));
            } else {
                let child = self.page_at(lcns(val, 0), virt)?;
                let ch = 0x50 + le32(&child, 0x50) as usize;
                self.node(&child, ch, virt, out, depth + 1)?;
            }
        }
        Ok(())
    }

    /// A folder's entries (and the records of its split-off files).
    fn folder(&mut self, oid: u64) -> Result<usize, String> {
        if let Some(i) = self.folders.iter().position(|(o, _)| *o == oid) {
            return Ok(i);
        }
        let root = self.object(oid).ok_or("not found")?;
        let mut rows = Vec::new();
        self.table(root, true, &mut rows)?;
        let mut f = Folder { entries: Vec::new(), backings: Vec::new() };
        for (k, v) in rows {
            if le32(&k, 0) == 0x8000_0040 {
                f.backings.push((le64(&k, 8), v));
                continue;
            }
            if le16(&k, 0) != 0x30 || k.len() < 4 {
                continue;
            }
            let name = utf16(&k[4..]);
            let e = match le16(&k, 2) {
                1 => DirEnt { name, mtime: unix(le64(&v, 0x30)), size: le64(&v, 0x58), what: What::Record(v) },
                2 if le32(&v, 0x40) & ATTR_DIRECTORY != 0 => DirEnt { name, mtime: unix(le64(&v, 0x18)), size: 0, what: What::Dir(le64(&v, 8)) },
                2 => DirEnt { name, mtime: unix(le64(&v, 0x18)), size: le64(&v, 0x38), what: What::Link(le64(&v, 8), le64(&v, 0)) },
                _ => continue,
            };
            f.entries.push(e);
        }
        if self.folders.len() >= 8 {
            self.folders.remove(0);
        }
        self.folders.push((oid, f));
        Ok(self.folders.len() - 1)
    }

    /// A file's record: its name row's, or its backing's.
    fn record(&mut self, e: &DirEnt) -> Result<Vec<u8>, String> {
        match &e.what {
            What::Record(r) => Ok(r.clone()),
            What::Link(home, ord) => {
                let i = self.folder(*home)?;
                let f = &self.folders[i].1;
                f.backings.iter().find(|(o, _)| o == ord).map(|(_, r)| r.clone()).ok_or_else(bad)
            }
            What::Dir(_) => Err("is a directory".into()),
        }
    }

    /// Where a file's main data stream is.
    fn data(&mut self, rec: &[u8]) -> Result<Data, String> {
        if le32(rec, 0x48) & ATTR_ENCRYPTED != 0 {
            return Err("This file is encrypted (EFS), so it can only be read on the Windows account that encrypted it.".into());
        }
        let mut rows = Vec::new();
        self.node(rec, le32(rec, 0) as usize, true, &mut rows, 0)?;
        // the live stream (sub-stream 0x1000) and any stream snapshots (0x1001 on, newest last)
        let mut live: Option<(u64, Vec<Run>)> = None;
        let mut snaps: Vec<(u64, Vec<Run>)> = Vec::new();
        for (k, v) in &rows {
            if le32(k, 8) == 0x8000_0001 && le16(k, 0x0C) == 0x80 {
                // inline (3.11 and later)
                let size = le64(v, 0x20) as usize;
                return Ok(Data::Inline(v.get(0x3C..0x3C + size).ok_or_else(bad)?.to_vec()));
            }
            let (sub, size, flags) = if le32(k, 8) == 0x8000_0002 && le32(k, 0x0C) == 0x000E_0080 && le64(k, 0x10) >= 0x1000 {
                (le64(k, 0x10), le64(v, 0x38), le32(v, 0x50))
            } else if k.len() == 14 && le16(k, 8) == 0x80 {
                // format 3.4: no instance marker, the sizes 4 bytes on
                (0x1000, le64(v, 0x3C), le32(v, 0x28))
            } else {
                continue;
            };
            if flags & 0x4000_0000 != 0 {
                return Err("This file is encrypted (EFS), so it can only be read on the Windows account that encrypted it.".into());
            }
            let mut ext = Vec::new();
            self.node(v, le32(v, 0) as usize, true, &mut ext, 0)?;
            let runs: Vec<Run> = ext
                .iter()
                .map(|(_, r)| {
                    let f = le16(r, 8);
                    Run { vlcn: le64(r, 0), vcn: le64(r, 0x0C), len: le32(r, 0x14) as u64, read: f == 0 || (f & 0x10 != 0 && f & 0x20 == 0) }
                })
                .collect();
            if sub == 0x1000 {
                live = Some((size, runs));
            } else {
                snaps.push((sub, runs));
            }
        }
        let Some((size, mut runs)) = live else {
            // no data stream: an empty file
            return Ok(Data::Inline(Vec::new()));
        };
        // snapshots are copy-on-write: what the live stream doesn't list itself (all of it, when it
        // hasn't changed since) is the newest snapshot's that holds it
        snaps.sort_unstable_by_key(|s| core::cmp::Reverse(s.0));
        for (_, sr) in snaps {
            let mut covered: Vec<(u64, u64)> = runs.iter().map(|r| (r.vcn, r.vcn + r.len)).collect();
            covered.sort_unstable();
            for r in sr {
                let mut at = r.vcn;
                let end = r.vcn + r.len;
                for &(cs, ce) in covered.iter().filter(|c| c.1 > r.vcn && c.0 < end) {
                    if cs > at {
                        runs.push(Run { vcn: at, vlcn: r.vlcn + (at - r.vcn), len: cs - at, read: r.read });
                    }
                    at = at.max(ce);
                }
                if at < end {
                    runs.push(Run { vcn: at, vlcn: r.vlcn + (at - r.vcn), len: end - at, read: r.read });
                }
            }
        }
        runs.sort_unstable_by_key(|r| r.vcn);
        Ok(Data::Runs(size, runs))
    }

    fn same(a: &str, b: &str) -> bool {
        a.chars().flat_map(char::to_lowercase).eq(b.chars().flat_map(char::to_lowercase))
    }

    /// The folder entry at `path` (None for the root).
    fn lookup(&mut self, path: &str) -> Result<Option<DirEnt>, String> {
        let mut cur: Option<DirEnt> = None;
        for part in path.split('/').filter(|s| !s.is_empty()) {
            let oid = match &cur {
                None => ROOT_DIR,
                Some(DirEnt { what: What::Dir(o), .. }) => *o,
                Some(_) => return Err("not a directory".into()),
            };
            let i = self.folder(oid)?;
            // names ignore case, except in a folder made case-sensitive, where both can exist
            let es = &self.folders[i].1.entries;
            cur = Some(es.iter().find(|e| e.name == part).or_else(|| es.iter().find(|e| Self::same(&e.name, part))).cloned().ok_or("not found")?);
        }
        Ok(cur)
    }

    fn entry_of(&mut self, e: &DirEnt) -> Entry {
        match e.what {
            What::Dir(_) => Entry { name: e.name.clone(), is_dir: true, size: 0, mtime: e.mtime },
            _ => {
                let size = self.record(e).and_then(|r| self.data(&r)).map(|d| d.size()).unwrap_or(e.size);
                Entry { name: e.name.clone(), is_dir: false, size, mtime: e.mtime }
            }
        }
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let oid = match self.lookup(path)? {
            None => ROOT_DIR,
            Some(DirEnt { what: What::Dir(o), .. }) => o,
            Some(_) => return Err("not a directory".into()),
        };
        let i = self.folder(oid)?;
        let entries = self.folders[i].1.entries.clone();
        Ok(entries.iter().map(|e| self.entry_of(e)).collect())
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        match self.lookup(path)? {
            None => Ok(Entry { name: String::new(), is_dir: true, size: 0, mtime: 0 }),
            Some(e) => Ok(self.entry_of(&e)),
        }
    }

    /// Up to `buf.len()` bytes of a file from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        if !matches!(&self.file, Some((p, _)) if p == path) {
            let e = self.lookup(path)?.ok_or("is a directory")?;
            let rec = self.record(&e)?;
            let d = self.data(&rec)?;
            self.file = Some((path.to_string(), d));
        }
        let (p, d) = self.file.take().unwrap();
        let r = self.read_data(&d, off, buf);
        self.file = Some((p, d));
        r
    }

    fn read_data(&mut self, d: &Data, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let size = d.size();
        if off >= size {
            return Ok(0);
        }
        let n = ((size - off) as usize).min(buf.len());
        let buf = &mut buf[..n];
        buf.fill(0);
        match d {
            Data::Inline(b) => buf.copy_from_slice(&b[off as usize..off as usize + n]),
            Data::Runs(_, runs) => {
                let end = off + n as u64;
                for r in runs.iter().filter(|r| r.read) {
                    let (s, t) = (r.vcn * self.cluster, (r.vcn + r.len) * self.cluster);
                    let (mut a, z) = (s.max(off), t.min(end));
                    // a run can cross from one container into the next
                    while a < z {
                        let vlcn = r.vlcn + (a - s) / self.cluster;
                        let within = (a - s) % self.cluster;
                        let room = ((self.mask + 1) - (vlcn & self.mask)) * self.cluster - within;
                        let m = (z - a).min(room);
                        let at = self.physical(vlcn)? * self.cluster + within;
                        self.dev.read_at(at, &mut buf[(a - off) as usize..(a - off + m) as usize])?;
                        a += m;
                    }
                }
            }
        }
        Ok(n)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let e = self.stat(path)?;
        if e.is_dir {
            return Err("is a directory".into());
        }
        let mut v = vec![0u8; (e.size as usize).min(max)];
        let n = self.read_at(path, 0, &mut v)?;
        v.truncate(n);
        Ok(v)
    }
}
