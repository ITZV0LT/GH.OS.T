//! FAT12 / FAT16 / FAT32 filesystem: read, write, long file names, format.
//!
//! This file is self-contained (only `alloc`), so the host tool `tools/ghostimg` compiles the
//! exact same code to build boot images and to run the FAT test-suite against `mkfs.vfat`.

// Shared with the host tool (tools/ghostimg), which uses parts the kernel does not.
#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Byte-addressed storage (a partition). Implementations handle sector alignment and caching.
pub trait ByteIo {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String>;
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String>;
    fn size(&self) -> u64;
    /// Make buffered writes durable. Called at the end of every filesystem operation.
    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// What a driver's check found: problems it couldn't fix (without `fix`: every problem it
/// saw), and what it put right.
#[derive(Default, Debug)]
pub struct Checked {
    pub problems: Vec<String>,
    pub fixed: Vec<String>,
}

/// "12.5 MiB" (for check reports; whole-number maths, no floats).
pub fn size_text(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut u = 0;
    let mut div = 1u64;
    while u < units.len() - 1 && n / div >= 1024 {
        div *= 1024;
        u += 1;
    }
    if u == 0 {
        return format!("{n} B");
    }
    let tenths = (n as u128 * 10 / div as u128) as u64;
    format!("{}.{} {}", tenths / 10, tenths % 10, units[u])
}

/// A boxed device works too (layers over layers: a logical volume in an encrypted one).
impl<T: ByteIo + ?Sized> ByteIo for alloc::boxed::Box<T> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        (**self).read_at(off, buf)
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        (**self).write_at(off, data)
    }
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn flush(&mut self) -> Result<(), String> {
        (**self).flush()
    }
}

/// A borrowed device works too (formatting runs a driver over the caller's device).
impl<T: ByteIo + ?Sized> ByteIo for &mut T {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        (**self).read_at(off, buf)
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        (**self).write_at(off, data)
    }
    fn size(&self) -> u64 {
        (**self).size()
    }
    fn flush(&mut self) -> Result<(), String> {
        (**self).flush()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Fat12,
    Fat16,
    Fat32,
}

/// Wall-clock time used for timestamps: (year, month, day, hour, minute, second).
pub type Clock = fn() -> (u32, u32, u32, u32, u32, u32);

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u32,
    pub cluster: u32,
    pub attr: u8,
    /// Seconds since 1970 (local time as stored on disk), 0 if unknown.
    pub mtime: u64,
    short: [u8; 11],
    /// First and last 32-byte slot of the entry set (LFN slots + short entry) in its directory.
    slot_first: usize,
    slot_last: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dir {
    /// FAT12/16 fixed root directory region.
    FixedRoot,
    Chain(u32),
}

pub struct FatFs<D: ByteIo> {
    dev: D,
    pub kind: Kind,
    bps: u32,
    cluster_bytes: u32,
    fat_offset: u64,
    fat_bytes: u64,
    nfats: u32,
    root_offset: u64,
    root_entries: u32,
    data_offset: u64,
    clusters: u32,
    root_cluster: u32,
    next_free: u32,
    pub label: String,
    pub read_only: bool,
    clock: Clock,
    /// Byte offset of the FAT32 FSInfo sector (0 = none), and whether its hints were reset.
    fsinfo: u64,
    fsinfo_reset: bool,
    /// Files being written in pieces: handle -> (path, clusters, size).
    pending: BTreeMap<u64, (String, Vec<u32>, u64)>,
    next_handle: u64,
    /// The last cluster chain read (first cluster, chain), so ranged reads don't re-walk the FAT.
    chain_cache: Option<(u32, Vec<u32>)>,
}

fn le16(d: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([d[o], d[o + 1]]) as u32
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

fn fat_time_to_epoch(date: u32, time: u32) -> u64 {
    if date == 0 {
        return 0;
    }
    let (y, m, d) = (1980 + (date >> 9) as i64, ((date >> 5) & 15) as i64, (date & 31) as i64);
    if m == 0 || d == 0 {
        return 0;
    }
    let secs = (time >> 11) * 3600 + ((time >> 5) & 63) * 60 + (time & 31) * 2;
    (days_from_civil(y, m, d) * 86400 + secs as i64).max(0) as u64
}

fn split(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty() && *s != ".").collect()
}

/// LFN checksum of an 11-byte short name.
fn lfn_checksum(short: &[u8; 11]) -> u8 {
    short.iter().fold(0u8, |s, &b| (s >> 1 | s << 7).wrapping_add(b))
}

const INVALID_SHORT: &[u8] = b"\"*+,./:;<=>?[\\]| ";

impl<D: ByteIo> FatFs<D> {
    pub fn open(mut dev: D, read_only: bool, clock: Clock) -> Result<Self, String> {
        let mut b = [0u8; 512];
        dev.read_at(0, &mut b)?;
        if b[510] != 0x55 || b[511] != 0xAA {
            return Err("no FAT boot signature".into());
        }
        let bps = le16(&b, 11);
        let spc = b[13] as u32;
        let reserved = le16(&b, 14);
        let nfats = b[16] as u32;
        let root_entries = le16(&b, 17);
        let total16 = le16(&b, 19);
        let fat16 = le16(&b, 22);
        let total32 = le32(&b, 32);
        let fat32 = le32(&b, 36);
        if !matches!(bps, 512 | 1024 | 2048 | 4096) || spc == 0 || !spc.is_power_of_two() || nfats == 0 || reserved == 0 {
            return Err("not a FAT volume".into());
        }
        let fat_sectors = if fat16 != 0 { fat16 } else { fat32 };
        let total = if total16 != 0 { total16 } else { total32 };
        let root_sectors = (root_entries * 32).div_ceil(bps);
        let data_start = reserved + nfats * fat_sectors + root_sectors;
        if total <= data_start {
            return Err("FAT geometry is invalid".into());
        }
        let clusters = (total - data_start) / spc;
        // A FAT32 header (no fixed root folder, a 32-bit FAT size) means FAT32 even below 65525
        // clusters: mkfs.vfat -F 32 makes such small volumes (Linux ESPs), and Linux and
        // Windows read them as FAT32 too.
        let kind = if root_entries == 0 && fat16 == 0 {
            Kind::Fat32
        } else if clusters < 4085 {
            Kind::Fat12
        } else if clusters < 65525 {
            Kind::Fat16
        } else {
            Kind::Fat32
        };
        let (label_off, root_cluster) = if kind == Kind::Fat32 { (71, le32(&b, 44)) } else { (43, 0) };
        let mut fs = FatFs {
            dev,
            kind,
            bps,
            cluster_bytes: bps * spc,
            fat_offset: reserved as u64 * bps as u64,
            fat_bytes: fat_sectors as u64 * bps as u64,
            nfats,
            root_offset: (reserved + nfats * fat_sectors) as u64 * bps as u64,
            root_entries,
            data_offset: data_start as u64 * bps as u64,
            clusters,
            root_cluster,
            next_free: 2,
            label: String::from_utf8_lossy(&b[label_off..label_off + 11]).trim().to_string(),
            read_only,
            clock,
            fsinfo: if kind == Kind::Fat32 && le16(&b, 48) != 0 && le16(&b, 48) != 0xFFFF { le16(&b, 48) as u64 * bps as u64 } else { 0 },
            fsinfo_reset: false,
            pending: BTreeMap::new(),
            next_handle: 1,
            chain_cache: None,
        };
        // Prefer the volume label stored in the root directory.
        if let Ok(raw) = fs.read_dir_raw(fs.root()) {
            for slot in raw.chunks(32) {
                if slot[0] == 0 {
                    break;
                }
                if slot[0] != 0xE5 && slot[11] & 0x08 != 0 && slot[11] != 0x0F {
                    fs.label = String::from_utf8_lossy(&slot[..11]).trim().to_string();
                }
            }
        }
        if fs.label == "NO NAME" {
            fs.label.clear();
        }
        Ok(fs)
    }

    pub fn into_inner(self) -> D {
        self.dev
    }

    fn root(&self) -> Dir {
        if self.kind == Kind::Fat32 { Dir::Chain(self.root_cluster) } else { Dir::FixedRoot }
    }

    fn eoc(&self) -> u32 {
        match self.kind {
            Kind::Fat12 => 0xFFF,
            Kind::Fat16 => 0xFFFF,
            Kind::Fat32 => 0x0FFF_FFFF,
        }
    }

    fn is_end(&self, v: u32) -> bool {
        match self.kind {
            Kind::Fat12 => v >= 0xFF8,
            Kind::Fat16 => v >= 0xFFF8,
            Kind::Fat32 => v & 0x0FFF_FFFF >= 0x0FFF_FFF8,
        }
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.data_offset + (c as u64 - 2) * self.cluster_bytes as u64
    }

    // ------------------------------------------------------------------ FAT table

    fn get_fat(&mut self, c: u32) -> Result<u32, String> {
        let mut b = [0u8; 4];
        match self.kind {
            Kind::Fat12 => {
                let off = c as u64 + c as u64 / 2;
                self.dev.read_at(self.fat_offset + off, &mut b[..2])?;
                let v = u16::from_le_bytes([b[0], b[1]]) as u32;
                Ok(if c & 1 == 1 { v >> 4 } else { v & 0xFFF })
            }
            Kind::Fat16 => {
                self.dev.read_at(self.fat_offset + c as u64 * 2, &mut b[..2])?;
                Ok(u16::from_le_bytes([b[0], b[1]]) as u32)
            }
            Kind::Fat32 => {
                self.dev.read_at(self.fat_offset + c as u64 * 4, &mut b)?;
                Ok(u32::from_le_bytes(b) & 0x0FFF_FFFF)
            }
        }
    }

    fn set_fat(&mut self, c: u32, v: u32) -> Result<(), String> {
        for copy in 0..self.nfats as u64 {
            let base = self.fat_offset + copy * self.fat_bytes;
            match self.kind {
                Kind::Fat12 => {
                    let off = base + c as u64 + c as u64 / 2;
                    let mut b = [0u8; 2];
                    self.dev.read_at(off, &mut b)?;
                    let old = u16::from_le_bytes(b);
                    let new = if c & 1 == 1 { (old & 0x000F) | ((v as u16) << 4) } else { (old & 0xF000) | (v as u16 & 0x0FFF) };
                    self.dev.write_at(off, &new.to_le_bytes())?;
                }
                Kind::Fat16 => self.dev.write_at(base + c as u64 * 2, &(v as u16).to_le_bytes())?,
                Kind::Fat32 => {
                    let off = base + c as u64 * 4;
                    let mut b = [0u8; 4];
                    self.dev.read_at(off, &mut b)?;
                    let keep = u32::from_le_bytes(b) & 0xF000_0000;
                    self.dev.write_at(off, &(keep | (v & 0x0FFF_FFFF)).to_le_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn chain(&mut self, start: u32) -> Result<Vec<u32>, String> {
        let mut out = Vec::new();
        let mut c = start;
        while c >= 2 && c < self.clusters + 2 {
            out.push(c);
            if out.len() > self.clusters as usize {
                return Err("cluster chain loops".into());
            }
            c = self.get_fat(c)?;
            if self.is_end(c) {
                break;
            }
        }
        Ok(out)
    }

    /// Find a free cluster, scanning the FAT in large chunks.
    fn find_free(&mut self) -> Result<u32, String> {
        let total = self.clusters + 2;
        let entry_bits = match self.kind {
            Kind::Fat12 => 12,
            Kind::Fat16 => 16,
            Kind::Fat32 => 32,
        };
        for pass in 0..2 {
            let start = if pass == 0 { self.next_free.max(2) } else { 2 };
            let end = if pass == 0 { total } else { self.next_free.max(2).min(total) };
            if self.kind == Kind::Fat12 {
                for c in start..end {
                    if self.get_fat(c)? == 0 {
                        self.next_free = c + 1;
                        return Ok(c);
                    }
                }
                continue;
            }
            let per_chunk = 1024u32; // 4 KiB of FAT: stays in the page cache
            let mut c = start;
            while c < end {
                let n = per_chunk.min(end - c);
                let bytes = (n * entry_bits / 8) as usize;
                let mut buf = vec![0u8; bytes];
                self.dev.read_at(self.fat_offset + c as u64 * entry_bits as u64 / 8, &mut buf)?;
                for i in 0..n as usize {
                    let v = if entry_bits == 16 { le16(&buf, i * 2) } else { le32(&buf, i * 4) & 0x0FFF_FFFF };
                    if v == 0 {
                        let found = c + i as u32;
                        self.next_free = found + 1;
                        return Ok(found);
                    }
                }
                c += n;
            }
        }
        Err("disk is full".into())
    }

    fn alloc_chain(&mut self, count: usize) -> Result<Vec<u32>, String> {
        self.chain_cache = None;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let c = match self.find_free() {
                Ok(c) => c,
                Err(e) => {
                    for &c in &out {
                        let _ = self.set_fat(c, 0);
                    }
                    return Err(e);
                }
            };
            self.set_fat(c, self.eoc())?; // reserve immediately
            if let Some(&prev) = out.last() {
                self.set_fat(prev, c)?;
            }
            out.push(c);
        }
        Ok(out)
    }

    fn free_chain(&mut self, start: u32) -> Result<(), String> {
        self.chain_cache = None;
        let chain = self.chain(start)?;
        for &c in &chain {
            self.set_fat(c, 0)?;
        }
        if let Some(&first) = chain.first() {
            self.next_free = self.next_free.min(first);
        }
        Ok(())
    }

    // ------------------------------------------------------------------ directories

    fn dir_slot_offsets(&mut self, dir: Dir) -> Result<Vec<u64>, String> {
        match dir {
            Dir::FixedRoot => Ok((0..self.root_entries as u64).map(|i| self.root_offset + i * 32).collect()),
            Dir::Chain(c) => {
                let per = (self.cluster_bytes / 32) as u64;
                let mut v = Vec::new();
                for cl in self.chain(c)? {
                    let base = self.cluster_offset(cl);
                    v.extend((0..per).map(|i| base + i * 32));
                }
                Ok(v)
            }
        }
    }

    fn read_dir_raw(&mut self, dir: Dir) -> Result<Vec<u8>, String> {
        match dir {
            Dir::FixedRoot => {
                let mut buf = vec![0u8; self.root_entries as usize * 32];
                self.dev.read_at(self.root_offset, &mut buf)?;
                Ok(buf)
            }
            Dir::Chain(c) => {
                let mut out = Vec::new();
                for cl in self.chain(c)? {
                    let mut buf = vec![0u8; self.cluster_bytes as usize];
                    self.dev.read_at(self.cluster_offset(cl), &mut buf)?;
                    out.extend_from_slice(&buf);
                }
                Ok(out)
            }
        }
    }

    /// Parse a directory, including "." and "..".
    fn entries(&mut self, dir: Dir) -> Result<Vec<Entry>, String> {
        let raw = self.read_dir_raw(dir)?;
        let mut out = Vec::new();
        let mut lfn: Vec<(u8, [u16; 13])> = Vec::new();
        let mut lfn_sum = 0u8;
        let mut lfn_start = 0usize;
        for (i, s) in raw.chunks(32).enumerate() {
            if s[0] == 0 {
                break;
            }
            if s[0] == 0xE5 {
                lfn.clear();
                continue;
            }
            let attr = s[11];
            if attr == 0x0F {
                if s[0] & 0x40 != 0 {
                    lfn.clear();
                    lfn_start = i;
                    lfn_sum = s[13];
                }
                let mut chars = [0u16; 13];
                let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                for (k, &p) in pos.iter().enumerate() {
                    chars[k] = le16(s, p) as u16;
                }
                lfn.push((s[0] & 0x1F, chars));
                continue;
            }
            if attr & 0x08 != 0 {
                lfn.clear();
                continue; // volume label
            }
            let mut short = [0u8; 11];
            short.copy_from_slice(&s[..11]);
            let mut name = String::new();
            let mut first = i;
            if !lfn.is_empty() && lfn_checksum(&short) == lfn_sum {
                lfn.sort_by_key(|(o, _)| *o);
                let units: Vec<u16> = lfn.iter().flat_map(|(_, c)| c.iter().copied()).take_while(|&u| u != 0 && u != 0xFFFF).collect();
                name = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
                first = lfn_start;
            }
            lfn.clear();
            if name.is_empty() {
                let lower_base = s[12] & 0x08 != 0;
                let lower_ext = s[12] & 0x10 != 0;
                let base: String = s[..8].iter().map(|&b| if b == 0x05 { 0xE5 } else { b }).map(|b| b as char).collect::<String>().trim_end().to_string();
                let ext: String = s[8..11].iter().map(|&b| b as char).collect::<String>().trim_end().to_string();
                let base = if lower_base { base.to_lowercase() } else { base };
                let ext = if lower_ext { ext.to_lowercase() } else { ext };
                name = if ext.is_empty() { base } else { format!("{base}.{ext}") };
            }
            let cluster = if self.kind == Kind::Fat32 { le16(s, 20) << 16 | le16(s, 26) } else { le16(s, 26) };
            out.push(Entry {
                short,
                name,
                is_dir: attr & 0x10 != 0,
                size: le32(s, 28),
                cluster,
                attr,
                mtime: fat_time_to_epoch(le16(s, 24), le16(s, 22)),
                slot_first: first,
                slot_last: i,
            });
        }
        Ok(out)
    }

    fn dir_of(&self, e: &Entry) -> Dir {
        if e.cluster == 0 { self.root() } else { Dir::Chain(e.cluster) }
    }

    /// Resolve a path to (parent directory, entry). The root has no entry.
    fn resolve(&mut self, path: &str) -> Result<(Dir, Option<Entry>), String> {
        let parts = split(path);
        let mut dir = self.root();
        let mut found = None;
        for (k, part) in parts.iter().enumerate() {
            let list = self.entries(dir)?;
            let e = list.into_iter().find(|e| e.name.eq_ignore_ascii_case(part)).ok_or_else(|| String::from("not found"))?;
            if k + 1 < parts.len() {
                if !e.is_dir {
                    return Err("not a directory".into());
                }
                dir = self.dir_of(&e);
            } else {
                found = Some(e);
            }
        }
        if parts.is_empty() {
            return Ok((self.root(), None));
        }
        Ok((dir, found))
    }

    fn resolve_dir(&mut self, path: &str) -> Result<Dir, String> {
        match self.resolve(path)? {
            (root, None) => Ok(root),
            (_, Some(e)) if e.is_dir => Ok(self.dir_of(&e)),
            _ => Err("not a directory".into()),
        }
    }

    // ------------------------------------------------------------------ public read API

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = self.resolve_dir(path)?;
        Ok(self.entries(dir)?.into_iter().filter(|e| e.name != "." && e.name != "..").collect())
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        match self.resolve(path)? {
            (_, Some(e)) => Ok(e),
            (_, None) => Ok(Entry { short: [b' '; 11], name: String::new(), is_dir: true, size: 0, cluster: 0, attr: 0x10, mtime: 0, slot_first: 0, slot_last: 0 }),
        }
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let e = match self.resolve(path)? {
            (_, Some(e)) => e,
            _ => return Err("is a directory".into()),
        };
        if e.is_dir {
            return Err("is a directory".into());
        }
        let mut left = (e.size as usize).min(max);
        let mut out = Vec::with_capacity(left);
        // Read runs of contiguous clusters in one I/O.
        let chain = if e.cluster >= 2 { self.chain(e.cluster)? } else { Vec::new() };
        let mut i = 0;
        while i < chain.len() && left > 0 {
            let mut run = 1;
            while i + run < chain.len() && chain[i + run] == chain[i] + run as u32 && run < 256 {
                run += 1;
            }
            let n = (run * self.cluster_bytes as usize).min(left);
            let mut buf = vec![0u8; n];
            self.dev.read_at(self.cluster_offset(chain[i]), &mut buf)?;
            out.extend_from_slice(&buf);
            left -= n;
            i += run;
        }
        if left > 0 {
            return Err("file is truncated (cluster chain too short)".into());
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ write helpers

    fn check_writable(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        // The FSInfo free-cluster count and next-free hint become stale as soon as we allocate.
        // Mark them "unknown" (0xFFFFFFFF) once, so other systems recount instead of trusting them.
        if self.fsinfo != 0 && !self.fsinfo_reset {
            let mut sig = [0u8; 4];
            self.dev.read_at(self.fsinfo, &mut sig)?;
            if u32::from_le_bytes(sig) == 0x4161_5252 {
                self.dev.write_at(self.fsinfo + 488, &[0xFF; 8])?;
            }
            self.fsinfo_reset = true;
        }
        Ok(())
    }

    fn now_fat(&self) -> (u16, u16) {
        let (y, mo, d, h, mi, s) = (self.clock)();
        let date = ((y.saturating_sub(1980)) << 9 | mo << 5 | d) as u16;
        let time = (h << 11 | mi << 5 | s / 2) as u16;
        (date, time)
    }

    /// Build an 8.3 short name unique within `existing`. Returns (name, needs_lfn).
    fn short_name(long: &str, existing: &[Entry]) -> ([u8; 11], bool) {
        let up = long.to_uppercase();
        let (base, ext) = match up.rfind('.') {
            Some(i) if i > 0 => (&up[..i], &up[i + 1..]),
            _ => (up.as_str(), ""),
        };
        let clean = |s: &str| -> (Vec<u8>, bool) {
            let mut lossy = false;
            let mut v = Vec::new();
            for ch in s.chars() {
                if ch == ' ' || ch == '.' {
                    lossy = true;
                    continue;
                }
                if !ch.is_ascii() || INVALID_SHORT.contains(&(ch as u8)) {
                    v.push(b'_');
                    lossy = true;
                } else {
                    v.push(ch as u8);
                }
            }
            (v, lossy)
        };
        let (b, lb) = clean(base);
        let (e, le) = clean(ext);
        let fits = !lb && !le && b.len() <= 8 && e.len() <= 3 && !b.is_empty() && long.matches('.').count() <= 1;
        let mut short = [b' '; 11];
        let exact = fits && long == up;
        if fits {
            short[..b.len()].copy_from_slice(&b);
            short[8..8 + e.len()].copy_from_slice(&e);
            if !existing.iter().any(|x| x.short == short) {
                return (short, !exact);
            }
        }
        let el = e.len().min(3);
        short[8..8 + el].copy_from_slice(&e[..el]);
        for n in 1..1_000_000u32 {
            let tail = format!("~{n}");
            let keep = (8 - tail.len()).min(b.len().max(1));
            let mut cand = [b' '; 11];
            cand[8..].copy_from_slice(&short[8..]);
            let base_part: Vec<u8> = if b.is_empty() { vec![b'_'] } else { b[..keep.min(b.len())].to_vec() };
            cand[..base_part.len()].copy_from_slice(&base_part);
            cand[base_part.len()..base_part.len() + tail.len()].copy_from_slice(tail.as_bytes());
            let as_str = {
                let bs: String = cand[..8].iter().map(|&c| c as char).collect::<String>().trim_end().to_string();
                let es: String = cand[8..].iter().map(|&c| c as char).collect::<String>().trim_end().to_string();
                if es.is_empty() { bs } else { format!("{bs}.{es}") }
            };
            if !existing.iter().any(|x| x.short == cand || x.name.eq_ignore_ascii_case(&as_str)) {
                return (cand, true);
            }
        }
        (short, true)
    }

    fn build_slots(&self, long: &str, short: [u8; 11], need_lfn: bool, attr: u8, cluster: u32, size: u32) -> Vec<[u8; 32]> {
        let mut slots = Vec::new();
        if need_lfn {
            let units: Vec<u16> = long.encode_utf16().collect();
            let n = units.len().div_ceil(13);
            let sum = lfn_checksum(&short);
            for k in (0..n).rev() {
                let mut s = [0u8; 32];
                s[0] = (k + 1) as u8 | if k + 1 == n { 0x40 } else { 0 };
                s[11] = 0x0F;
                s[13] = sum;
                let pos = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                for (j, &p) in pos.iter().enumerate() {
                    let idx = k * 13 + j;
                    let u = match idx.cmp(&units.len()) {
                        core::cmp::Ordering::Less => units[idx],
                        core::cmp::Ordering::Equal => 0,
                        _ => 0xFFFF,
                    };
                    s[p..p + 2].copy_from_slice(&u.to_le_bytes());
                }
                slots.push(s);
            }
        }
        let (date, time) = self.now_fat();
        let mut s = [0u8; 32];
        s[..11].copy_from_slice(&short);
        s[11] = attr;
        s[14..16].copy_from_slice(&time.to_le_bytes());
        s[16..18].copy_from_slice(&date.to_le_bytes());
        s[18..20].copy_from_slice(&date.to_le_bytes());
        s[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        s[22..24].copy_from_slice(&time.to_le_bytes());
        s[24..26].copy_from_slice(&date.to_le_bytes());
        s[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        s[28..32].copy_from_slice(&size.to_le_bytes());
        slots.push(s);
        slots
    }

    fn zero_cluster(&mut self, c: u32) -> Result<(), String> {
        let z = vec![0u8; self.cluster_bytes as usize];
        self.dev.write_at(self.cluster_offset(c), &z)
    }

    /// Write `slots` into `dir` at the first run of free slots, growing the directory if needed.
    fn insert_slots(&mut self, dir: Dir, slots: &[[u8; 32]]) -> Result<(), String> {
        loop {
            let raw = self.read_dir_raw(dir)?;
            let offs = self.dir_slot_offsets(dir)?;
            let n = raw.len() / 32;
            let mut run = 0;
            for i in 0..n {
                let b = raw[i * 32];
                if b == 0 || b == 0xE5 {
                    run += 1;
                    if run == slots.len() {
                        let start = i + 1 - run;
                        for (k, s) in slots.iter().enumerate() {
                            self.dev.write_at(offs[start + k], s)?;
                        }
                        return Ok(());
                    }
                } else {
                    run = 0;
                }
            }
            match dir {
                Dir::FixedRoot => return Err("root directory is full".into()),
                Dir::Chain(c) => {
                    let last = *self.chain(c)?.last().ok_or("empty directory chain")?;
                    let new = self.alloc_chain(1)?[0];
                    self.zero_cluster(new)?;
                    self.set_fat(last, new)?;
                }
            }
        }
    }

    fn delete_slots(&mut self, dir: Dir, e: &Entry) -> Result<(), String> {
        let offs = self.dir_slot_offsets(dir)?;
        for i in e.slot_first..=e.slot_last {
            self.dev.write_at(offs[i], &[0xE5])?;
        }
        Ok(())
    }

    fn create_entry(&mut self, dir: Dir, name: &str, attr: u8, cluster: u32, size: u32) -> Result<(), String> {
        if name.is_empty() || name.len() > 255 || name.chars().any(|c| "\\/:*?\"<>|".contains(c) || (c as u32) < 0x20) {
            return Err("invalid file name".into());
        }
        let existing = self.entries(dir)?;
        if existing.iter().any(|e| e.name.eq_ignore_ascii_case(name)) {
            return Err("already exists".into());
        }
        let (short, need_lfn) = Self::short_name(name, &existing);
        let slots = self.build_slots(name, short, need_lfn, attr, cluster, size);
        self.insert_slots(dir, &slots)
    }

    fn parent_and_name<'a>(&mut self, path: &'a str) -> Result<(Dir, &'a str), String> {
        let parts = split(path);
        let name = *parts.last().ok_or("invalid path")?;
        let parent = parts[..parts.len() - 1].join("/");
        Ok((self.resolve_dir(&parent)?, name))
    }

    // ------------------------------------------------------------------ public write API

    /// Create or replace a file with `data`.
    pub fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let h = self.create(path, data.len() as u64)?;
        if let Err(e) = self.write_at(h, 0, data) {
            self.abort(h);
            return Err(e);
        }
        self.close(h)
    }

    /// Start writing a file of `size` bytes in pieces (`write_at`, then `close`). Its clusters
    /// are set aside now; the folder entry appears (or the old contents go) only at `close`.
    pub fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
        self.check_writable()?;
        if size > u32::MAX as u64 {
            return Err("file too large for FAT (4 GiB limit)".into());
        }
        let (dir, name) = self.parent_and_name(path)?;
        if self.entries(dir)?.iter().any(|e| e.is_dir && e.name.eq_ignore_ascii_case(name)) {
            return Err("is a directory".into());
        }
        let n = (size as usize).div_ceil(self.cluster_bytes as usize);
        let chain = if n > 0 { self.alloc_chain(n)? } else { Vec::new() };
        self.dev.flush()?;
        let h = self.next_handle;
        self.next_handle += 1;
        self.pending.insert(h, (path.to_string(), chain, size));
        Ok(h)
    }

    /// Write part of a file started with `create`.
    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
        let (_, chain, size) = self.pending.get(&h).ok_or("no such file being written")?;
        if off + data.len() as u64 > *size {
            return Err("write past the end of the file".into());
        }
        let cb = self.cluster_bytes as u64;
        let chain = chain.clone();
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let i = (pos / cb) as usize;
            // as many bytes as the run of consecutive clusters from here holds
            let mut run = 1;
            while i + run < chain.len() && chain[i + run] == chain[i] + run as u32 && run < 256 {
                run += 1;
            }
            let room = run as u64 * cb - pos % cb;
            let n = (room as usize).min(data.len() - done);
            self.dev.write_at(self.cluster_offset(chain[i]) + pos % cb, &data[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    /// Give up a file started with `create`: its clusters are freed, nothing else changes.
    pub fn abort(&mut self, h: u64) {
        if let Some((_, chain, _)) = self.pending.remove(&h) {
            if let Some(&first) = chain.first() {
                let _ = self.free_chain(first);
                let _ = self.dev.flush();
            }
        }
    }

    /// Finish a file started with `create`: its entry is written (or updated, and the old
    /// contents freed).
    pub fn close(&mut self, h: u64) -> Result<(), String> {
        let (path, chain, size) = self.pending.remove(&h).ok_or("no such file being written")?;
        self.chain_cache = None;
        let r = self.close_inner(&path, &chain, size);
        if r.is_err() {
            if let Some(&first) = chain.first() {
                let _ = self.free_chain(first);
            }
        }
        let f = self.dev.flush();
        r.and(f)
    }

    fn close_inner(&mut self, path: &str, chain: &[u32], size: u64) -> Result<(), String> {
        // the rest of the last cluster is zeroed
        let cb = self.cluster_bytes as u64;
        if let Some(&last) = chain.last() {
            let used = size - (chain.len() as u64 - 1) * cb;
            if used < cb {
                self.dev.write_at(self.cluster_offset(last) + used, &vec![0u8; (cb - used) as usize])?;
            }
        }
        let first = chain.first().copied().unwrap_or(0);
        let (dir, name) = self.parent_and_name(path)?;
        let existing = self.entries(dir)?.into_iter().find(|e| e.name.eq_ignore_ascii_case(name));
        let data_len = size as u32;
        match existing {
            Some(e) if e.is_dir => Err("is a directory".into()),
            Some(e) => {
                let offs = self.dir_slot_offsets(dir)?;
                let off = offs[e.slot_last];
                let (date, time) = self.now_fat();
                let mut s = [0u8; 32];
                self.dev.read_at(off, &mut s)?;
                s[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
                s[26..28].copy_from_slice(&(first as u16).to_le_bytes());
                s[28..32].copy_from_slice(&data_len.to_le_bytes());
                s[22..24].copy_from_slice(&time.to_le_bytes());
                s[24..26].copy_from_slice(&date.to_le_bytes());
                s[18..20].copy_from_slice(&date.to_le_bytes());
                s[11] |= 0x20; // archive bit
                self.dev.write_at(off, &s)?;
                if e.cluster >= 2 {
                    self.free_chain(e.cluster)?;
                }
                Ok(())
            }
            None => self.create_entry(dir, name, 0x20, first, data_len),
        }
    }

    /// Change bytes inside a file without moving it (an attached disk image): the file's size
    /// and clusters stay as they are.
    pub fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
        self.check_writable()?;
        let e = match self.resolve(path)? {
            (_, Some(e)) if !e.is_dir => e,
            _ => return Err("is a directory".into()),
        };
        if off + data.len() as u64 > e.size as u64 {
            return Err("write past the end of the file".into());
        }
        if self.chain_cache.as_ref().is_none_or(|(f, _)| *f != e.cluster) {
            let c = self.chain(e.cluster)?;
            self.chain_cache = Some((e.cluster, c));
        }
        let chain = self.chain_cache.as_ref().unwrap().1.clone();
        let cb = self.cluster_bytes as u64;
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let i = (pos / cb) as usize;
            let c = *chain.get(i).ok_or("file is truncated (cluster chain too short)")?;
            let n = ((cb - pos % cb) as usize).min(data.len() - done);
            self.dev.write_at(self.cluster_offset(c) + pos % cb, &data[done..done + n])?;
            done += n;
        }
        self.dev.flush()
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let e = match self.resolve(path)? {
            (_, Some(e)) if !e.is_dir => e,
            _ => return Err("is a directory".into()),
        };
        let size = e.size as u64;
        if off >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        if self.chain_cache.as_ref().is_none_or(|(f, _)| *f != e.cluster) {
            let c = self.chain(e.cluster)?;
            self.chain_cache = Some((e.cluster, c));
        }
        let chain = self.chain_cache.as_ref().unwrap().1.clone();
        let cb = self.cluster_bytes as u64;
        let mut done = 0usize;
        while done < want {
            let pos = off + done as u64;
            let i = (pos / cb) as usize;
            let Some(&c) = chain.get(i) else { return Err("file is truncated (cluster chain too short)".into()) };
            let mut run = 1;
            while i + run < chain.len() && chain[i + run] == chain[i] + run as u32 && run < 256 {
                run += 1;
            }
            let n = ((run as u64 * cb - pos % cb) as usize).min(want - done);
            self.dev.read_at(self.cluster_offset(c) + pos % cb, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(want)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        let r = self.mkdir_inner(path);
        let f = self.dev.flush();
        r.and(f)
    }

    fn mkdir_inner(&mut self, path: &str) -> Result<(), String> {
        self.check_writable()?;
        let (dir, name) = self.parent_and_name(path)?;
        if self.entries(dir)?.iter().any(|e| e.name.eq_ignore_ascii_case(name)) {
            return Err("already exists".into());
        }
        let c = self.alloc_chain(1)?[0];
        self.zero_cluster(c)?;
        let parent_cluster = match dir {
            Dir::FixedRoot => 0,
            Dir::Chain(p) if p == self.root_cluster && self.kind == Kind::Fat32 => 0,
            Dir::Chain(p) => p,
        };
        let dot = self.build_slots(".", *b".          ", false, 0x10, c, 0);
        let dotdot = self.build_slots("..", *b"..         ", false, 0x10, parent_cluster, 0);
        let base = self.cluster_offset(c);
        self.dev.write_at(base, &dot[0])?;
        self.dev.write_at(base + 32, &dotdot[0])?;
        self.create_entry(dir, name, 0x10, c, 0).inspect_err(|_| {
            let _ = self.free_chain(c);
        })
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        let r = self.remove_inner(path);
        let f = self.dev.flush();
        r.and(f)
    }

    fn remove_inner(&mut self, path: &str) -> Result<(), String> {
        self.check_writable()?;
        let (dir, name) = self.parent_and_name(path)?;
        let e = self.entries(dir)?.into_iter().find(|e| e.name.eq_ignore_ascii_case(name)).ok_or("not found")?;
        if e.is_dir {
            let inner = self.entries(Dir::Chain(e.cluster))?;
            if inner.iter().any(|x| x.name != "." && x.name != "..") {
                return Err("directory not empty".into());
            }
        }
        self.delete_slots(dir, &e)?;
        if e.cluster >= 2 {
            self.free_chain(e.cluster)?;
        }
        Ok(())
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let r = self.rename_inner(from, to);
        let f = self.dev.flush();
        r.and(f)
    }

    fn rename_inner(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.check_writable()?;
        let (src_dir, src_name) = self.parent_and_name(from)?;
        let e = self.entries(src_dir)?.into_iter().find(|e| e.name.eq_ignore_ascii_case(src_name)).ok_or("not found")?;
        let (dst_dir, dst_name) = self.parent_and_name(to)?;
        self.delete_slots(src_dir, &e)?;
        if let Err(err) = self.create_entry(dst_dir, dst_name, e.attr, e.cluster, e.size) {
            // Put the original entry back.
            let _ = self.create_entry(src_dir, &e.name, e.attr, e.cluster, e.size);
            return Err(err);
        }
        if e.is_dir && src_dir != dst_dir {
            let parent_cluster = match dst_dir {
                Dir::FixedRoot => 0,
                Dir::Chain(p) if p == self.root_cluster && self.kind == Kind::Fat32 => 0,
                Dir::Chain(p) => p,
            };
            let off = self.cluster_offset(e.cluster) + 32;
            self.dev.write_at(off + 20, &((parent_cluster >> 16) as u16).to_le_bytes())?;
            self.dev.write_at(off + 26, &(parent_cluster as u16).to_le_bytes())?;
        }
        Ok(())
    }

    /// (total bytes, free bytes). Counting free clusters scans the whole FAT.
    pub fn usage(&mut self) -> Result<(u64, u64), String> {
        let total = self.clusters as u64 * self.cluster_bytes as u64;
        let mut free = 0u64;
        if self.kind == Kind::Fat12 {
            for c in 2..self.clusters + 2 {
                if self.get_fat(c)? == 0 {
                    free += 1;
                }
            }
        } else {
            let bits = if self.kind == Kind::Fat16 { 16 } else { 32 };
            let mut c = 2u32;
            while c < self.clusters + 2 {
                let n = 16384.min(self.clusters + 2 - c);
                let mut buf = vec![0u8; (n * bits / 8) as usize];
                self.dev.read_at(self.fat_offset + c as u64 * bits as u64 / 8, &mut buf)?;
                for i in 0..n as usize {
                    let v = if bits == 16 { le16(&buf, i * 2) } else { le32(&buf, i * 4) & 0x0FFF_FFFF };
                    if v == 0 {
                        free += 1;
                    }
                }
                c += n;
            }
        }
        Ok((total, free * self.cluster_bytes as u64))
    }

    pub fn bytes_per_sector(&self) -> u32 {
        self.bps
    }
}

/// Format `dev` as FAT32 (Microsoft cluster-size defaults). Needs at least ~33 MiB.
pub fn format_fat32<D: ByteIo>(dev: &mut D, label: &str, serial: u32) -> Result<(), String> {
    let bps = 512u64;
    let total = dev.size() / bps;
    if total < 66_600 {
        return Err("volume too small for FAT32 (minimum 33 MiB)".into());
    }
    let spc: u64 = match total {
        t if t <= 532_480 && t / 8 < 66_000 => 1,
        t if t <= 532_480 => 8,
        t if t <= 16_777_216 => 8,
        t if t <= 33_554_432 => 16,
        t if t <= 67_108_864 => 32,
        _ => 64,
    };
    let reserved = 32u64;
    let nfats = 2u64;
    // FAT size: solve total = reserved + nfats*fat + clusters*spc with 4 bytes per cluster.
    let mut fat = 1u64;
    loop {
        let clusters = (total - reserved - nfats * fat) / spc;
        let need = ((clusters + 2) * 4).div_ceil(bps);
        if need <= fat {
            break;
        }
        fat = need;
    }
    let mut lbl = [b' '; 11];
    for (i, b) in label.to_uppercase().bytes().filter(|b| b.is_ascii() && !INVALID_SHORT.contains(b) || *b == b' ').take(11).enumerate() {
        lbl[i] = b;
    }
    let mut bs = [0u8; 512];
    bs[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    bs[3..11].copy_from_slice(b"GHOSTOS ");
    bs[11..13].copy_from_slice(&(bps as u16).to_le_bytes());
    bs[13] = spc as u8;
    bs[14..16].copy_from_slice(&(reserved as u16).to_le_bytes());
    bs[16] = nfats as u8;
    bs[21] = 0xF8;
    bs[24..26].copy_from_slice(&63u16.to_le_bytes());
    bs[26..28].copy_from_slice(&255u16.to_le_bytes());
    bs[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    bs[36..40].copy_from_slice(&(fat as u32).to_le_bytes());
    bs[44..48].copy_from_slice(&2u32.to_le_bytes());
    bs[48..50].copy_from_slice(&1u16.to_le_bytes());
    bs[50..52].copy_from_slice(&6u16.to_le_bytes());
    bs[64] = 0x80;
    bs[66] = 0x29;
    bs[67..71].copy_from_slice(&serial.to_le_bytes());
    bs[71..82].copy_from_slice(&lbl);
    bs[82..90].copy_from_slice(b"FAT32   ");
    bs[510] = 0x55;
    bs[511] = 0xAA;
    let mut info = [0u8; 512];
    info[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    info[488..492].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    info[492..496].copy_from_slice(&3u32.to_le_bytes());
    info[510] = 0x55;
    info[511] = 0xAA;
    // Clear reserved area, FATs and the root cluster.
    let zero = vec![0u8; 64 * 1024];
    let clear_end = (reserved + nfats * fat + spc) * bps;
    let mut off = 0;
    while off < clear_end {
        let n = (clear_end - off).min(zero.len() as u64) as usize;
        dev.write_at(off, &zero[..n])?;
        off += n as u64;
    }
    dev.write_at(0, &bs)?;
    dev.write_at(bps, &info)?;
    dev.write_at(6 * bps, &bs)?;
    dev.write_at(7 * bps, &info)?;
    let mut fat0 = [0u8; 12];
    fat0[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
    fat0[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    fat0[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    for k in 0..nfats {
        dev.write_at((reserved + k * fat) * bps, &fat0)?;
    }
    if label.trim().is_empty() {
        return Ok(());
    }
    let mut vol = [0u8; 32];
    vol[..11].copy_from_slice(&lbl);
    vol[11] = 0x08;
    dev.write_at((reserved + nfats * fat) * bps, &vol)
}

/// Format `dev` as FAT16 (for small volumes such as the 8 MiB boot image inside the ISO).
pub fn format_fat16<D: ByteIo>(dev: &mut D, label: &str, serial: u32) -> Result<(), String> {
    let bps = 512u64;
    let total = dev.size() / bps;
    let mut spc = 1u64;
    while total / spc >= 65_000 && spc < 64 {
        spc *= 2;
    }
    let reserved = 4u64;
    let nfats = 2u64;
    let root_entries = 512u64;
    let root_sectors = root_entries * 32 / bps;
    let mut fat = 1u64;
    loop {
        let clusters = (total - reserved - nfats * fat - root_sectors) / spc;
        let need = ((clusters + 2) * 2).div_ceil(bps);
        if need <= fat {
            break;
        }
        fat = need;
    }
    let clusters = (total - reserved - nfats * fat - root_sectors) / spc;
    if !(4085..65525).contains(&clusters) {
        return Err("volume size is outside the FAT16 range".into());
    }
    let mut lbl = [b' '; 11];
    for (i, b) in label.to_uppercase().bytes().take(11).enumerate() {
        lbl[i] = b;
    }
    let mut bs = [0u8; 512];
    bs[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    bs[3..11].copy_from_slice(b"GHOSTOS ");
    bs[11..13].copy_from_slice(&(bps as u16).to_le_bytes());
    bs[13] = spc as u8;
    bs[14..16].copy_from_slice(&(reserved as u16).to_le_bytes());
    bs[16] = nfats as u8;
    bs[17..19].copy_from_slice(&(root_entries as u16).to_le_bytes());
    if total < 65536 {
        bs[19..21].copy_from_slice(&(total as u16).to_le_bytes());
    } else {
        bs[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    }
    bs[21] = 0xF8;
    bs[22..24].copy_from_slice(&(fat as u16).to_le_bytes());
    bs[24..26].copy_from_slice(&63u16.to_le_bytes());
    bs[26..28].copy_from_slice(&255u16.to_le_bytes());
    bs[36] = 0x80;
    bs[38] = 0x29;
    bs[39..43].copy_from_slice(&serial.to_le_bytes());
    bs[43..54].copy_from_slice(&lbl);
    bs[54..62].copy_from_slice(b"FAT16   ");
    bs[510] = 0x55;
    bs[511] = 0xAA;
    let zero = vec![0u8; 64 * 1024];
    let clear_end = (reserved + nfats * fat + root_sectors) * bps;
    let mut off = 0;
    while off < clear_end {
        let n = (clear_end - off).min(zero.len() as u64) as usize;
        dev.write_at(off, &zero[..n])?;
        off += n as u64;
    }
    dev.write_at(0, &bs)?;
    for k in 0..nfats {
        dev.write_at((reserved + k * fat) * bps, &[0xF8, 0xFF, 0xFF, 0xFF])?;
    }
    let mut vol = [0u8; 32];
    vol[..11].copy_from_slice(&lbl);
    vol[11] = 0x08;
    dev.write_at((reserved + nfats * fat) * bps, &vol)
}

// ---------------------------------------------------------------- shrinking

/// An entry pointing past the new end: where its 32 bytes are on the device, and the cluster.
struct Ref {
    at: u64,
    first: u32,
}

impl<D: ByteIo> FatFs<D> {
    /// The fewest clusters this kind of FAT can have (fewer would make it a smaller kind).
    fn min_clusters(&self) -> u32 {
        match self.kind {
            Kind::Fat12 => 16,
            Kind::Fat16 => 4085 + 16,
            // small FAT32 volumes exist (mkfs.vfat -F 32); they may stay small, not become small
            Kind::Fat32 if self.clusters >= 65525 => 65525 + 16,
            Kind::Fat32 => 16,
        }
    }

    /// The whole table in memory (index = cluster number).
    fn load_fat(&mut self) -> Result<Vec<u32>, String> {
        let total = self.clusters as usize + 2;
        let mut out = Vec::with_capacity(total);
        if self.kind == Kind::Fat12 {
            for c in 0..total as u32 {
                out.push(self.get_fat(c)?);
            }
            return Ok(out);
        }
        let w = if self.kind == Kind::Fat16 { 2 } else { 4 };
        let mut buf = vec![0u8; 256 * 1024];
        while out.len() < total {
            let n = (total - out.len()).min(buf.len() / w);
            self.dev.read_at(self.fat_offset + (out.len() * w) as u64, &mut buf[..n * w])?;
            for i in 0..n {
                out.push(if w == 2 { le16(&buf, i * 2) } else { le32(&buf, i * 4) & 0x0FFF_FFFF });
            }
        }
        Ok(out)
    }

    fn is_bad(&self, v: u32) -> bool {
        v == self.eoc() & !0x8 // ...FF7
    }

    /// How far the volume can shrink: (size now, bytes used, smallest size).
    pub fn shrink_info(&mut self) -> Result<(u64, u64, u64), String> {
        let fat = self.load_fat()?;
        let used = fat[2..].iter().filter(|&&v| v != 0 && !self.is_bad(v)).count() as u64;
        let cb = self.cluster_bytes as u64;
        let least = (used + used / 50 + 8).max(self.min_clusters() as u64).min(self.clusters as u64);
        Ok((self.data_offset + self.clusters as u64 * cb, self.data_offset + used * cb, self.data_offset + least * cb))
    }

    /// Shrink the volume to at most `new_size` bytes; returns its new size. Files past the new
    /// end are copied into free space first, and only then do the table and the folders point at
    /// the copies, so stopping halfway loses nothing (at worst some space until a check).
    /// `progress` hears (bytes moved, bytes to move).
    pub fn shrink(&mut self, new_size: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<u64, String> {
        self.check_writable()?;
        if !self.pending.is_empty() {
            return Err("files are still being written to this drive".into());
        }
        let cb = self.cluster_bytes as u64;
        let keep = (new_size.saturating_sub(self.data_offset) / cb).min(u32::MAX as u64 - 2) as u32;
        if keep >= self.clusters {
            return Ok(self.data_offset + self.clusters as u64 * cb);
        }
        if keep < self.min_clusters() {
            return Err("a FAT volume can't be that small".into());
        }
        let end = keep + 2; // the first cluster that goes
        let old_end = self.clusters + 2;
        let fat = self.load_fat()?;

        // ---- walk every folder: each file's chain checked, each entry pointing past the end noted
        let mut seen = vec![0u64; (old_end as usize).div_ceil(64)];
        let damaged = || String::from("this drive's file table is damaged; check and repair it in Windows or Linux first");
        let mut claim = |fs: &Self, first: u32| -> Result<Vec<u32>, String> {
            let mut out = Vec::new();
            let mut c = first;
            loop {
                if c < 2 || c >= old_end || fat[c as usize] == 0 || seen[c as usize / 64] >> (c % 64) & 1 == 1 {
                    return Err(damaged());
                }
                seen[c as usize / 64] |= 1 << (c % 64);
                out.push(c);
                let next = fat[c as usize];
                if fs.is_end(next) {
                    return Ok(out);
                }
                c = next;
            }
        };
        let mut refs: Vec<Ref> = Vec::new();
        let mut work: Vec<Vec<u32>> = Vec::new();
        if self.kind == Kind::Fat32 {
            work.push(claim(self, self.root_cluster)?);
        } else {
            work.push(Vec::new()); // the fixed root folder
        }
        while let Some(chain) = work.pop() {
            let spans: Vec<(u64, usize)> = if chain.is_empty() {
                vec![(self.root_offset, self.root_entries as usize * 32)]
            } else {
                chain.iter().map(|&c| (self.cluster_offset(c), cb as usize)).collect()
            };
            'folder: for (off, len) in spans {
                let mut raw = vec![0u8; len];
                self.dev.read_at(off, &mut raw)?;
                for (i, s) in raw.chunks(32).enumerate() {
                    if s[0] == 0 {
                        break 'folder;
                    }
                    if s[0] == 0xE5 || s[11] & 0x08 != 0 {
                        continue;
                    }
                    let hi = if self.kind == Kind::Fat32 { le16(s, 20) } else { 0 };
                    let first = le16(s, 26) | hi << 16;
                    if first == 0 {
                        continue; // an empty file, or ".." of a folder in the root
                    }
                    if first >= end {
                        refs.push(Ref { at: off + i as u64 * 32, first });
                    }
                    if s[0] == b'.' {
                        continue; // "." and "..": the folder itself and the one above it
                    }
                    let sub = claim(self, first)?;
                    if s[11] & 0x10 != 0 {
                        work.push(sub);
                    }
                }
            }
        }

        // ---- a new place for every cluster past the end
        let moving: Vec<u32> = (end..old_end).filter(|&c| fat[c as usize] != 0 && !self.is_bad(fat[c as usize])).collect();
        let mut free = (2..end).filter(|&c| fat[c as usize] == 0);
        let mut to: BTreeMap<u32, u32> = BTreeMap::new();
        for &c in &moving {
            to.insert(c, free.next().ok_or("not enough free space to move the files at its end")?);
        }
        let place = |c: u32| to.get(&c).copied().unwrap_or(c);
        let total = moving.len() as u64 * cb;

        // ---- 1: copy (runs that stay together in one go)
        let mut done = 0u64;
        let max_run = ((1 << 20) / cb).max(1) as usize;
        let mut i = 0;
        while i < moving.len() {
            let mut n = 1;
            while n < max_run && i + n < moving.len() && moving[i + n] == moving[i] + n as u32 && to[&moving[i + n]] == to[&moving[i]] + n as u32 {
                n += 1;
            }
            let mut buf = vec![0u8; n * cb as usize];
            self.dev.read_at(self.cluster_offset(moving[i]), &mut buf)?;
            self.dev.write_at(self.cluster_offset(to[&moving[i]]), &buf)?;
            i += n;
            done += n as u64 * cb;
            progress(done, total);
        }
        // the copies' own chains
        for &c in &moving {
            let v = fat[c as usize];
            let v = if self.is_end(v) { v } else { place(v) };
            self.set_fat(to[&c], v)?;
        }
        // ---- 2: entries inside copied folders say where things are now
        let where_is = |fs: &Self, at: u64| -> u64 {
            if at < fs.data_offset {
                return at;
            }
            let c = ((at - fs.data_offset) / cb) as u32 + 2;
            fs.cluster_offset(place(c)) + (at - fs.data_offset) % cb
        };
        let set_first = |fs: &mut Self, at: u64, first: u32| -> Result<(), String> {
            let n = place(first);
            fs.dev.write_at(at + 26, &(n as u16).to_le_bytes())?;
            if fs.kind == Kind::Fat32 {
                fs.dev.write_at(at + 20, &((n >> 16) as u16).to_le_bytes())?;
            }
            Ok(())
        };
        let (moved, still): (Vec<(u64, u32)>, Vec<(u64, u32)>) = {
            let (m, s): (Vec<&Ref>, Vec<&Ref>) = refs.iter().partition(|r| where_is(self, r.at) != r.at);
            (m.iter().map(|r| (where_is(self, r.at), r.first)).collect(), s.iter().map(|r| (r.at, r.first)).collect())
        };
        for (at, first) in moved {
            set_first(self, at, first)?;
        }
        self.dev.flush()?;
        // ---- 3: the files switch over to their copies
        for (at, first) in still {
            set_first(self, at, first)?;
        }
        for c in 2..end {
            let v = fat[c as usize];
            if v >= end && v < old_end && !self.is_end(v) && !self.is_bad(v) {
                self.set_fat(c, place(v))?;
            }
        }
        let mut b = vec![0u8; self.bps as usize];
        self.dev.read_at(0, &mut b)?;
        let backup = if self.kind == Kind::Fat32 { le16(&b, 50) } else { 0 };
        if self.kind == Kind::Fat32 && self.root_cluster >= end {
            self.root_cluster = place(self.root_cluster);
            b[44..48].copy_from_slice(&self.root_cluster.to_le_bytes());
            self.dev.write_at(0, &b)?;
        }
        self.dev.flush()?;
        // ---- 4: the space past the new end is let go, and the volume gets its new size
        self.clusters = keep;
        self.next_free = 2;
        self.chain_cache = None;
        for c in moving {
            self.set_fat(c, 0)?;
        }
        let sectors = (self.data_offset + keep as u64 * cb) / self.bps as u64;
        if le16(&b, 19) != 0 && sectors < 0x1_0000 {
            b[19..21].copy_from_slice(&(sectors as u16).to_le_bytes());
        } else {
            b[19..21].fill(0);
            b[32..36].copy_from_slice(&(sectors as u32).to_le_bytes());
        }
        self.dev.write_at(0, &b)?;
        if backup != 0 && backup != 0xFFFF {
            self.dev.write_at(backup as u64 * self.bps as u64, &b)?;
        }
        if self.fsinfo != 0 {
            let used = self.load_fat()?[2..].iter().filter(|&&v| v != 0).count() as u32;
            let mut fi = [0u8; 8];
            self.dev.read_at(self.fsinfo + 484, &mut fi[..4])?;
            if &fi[..4] == b"rrAa" {
                fi[..4].copy_from_slice(&(keep - used).to_le_bytes());
                fi[4..].copy_from_slice(&2u32.to_le_bytes());
                self.dev.write_at(self.fsinfo + 488, &fi)?;
            }
        }
        self.dev.flush()?;
        Ok(self.data_offset + keep as u64 * cb)
    }
}

