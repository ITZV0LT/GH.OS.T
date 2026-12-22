//! exFAT, read and write. Self-contained like `fat.rs` so host tools can test it.
//!
//! Follows Microsoft's exFAT specification: the allocation bitmap decides which clusters are in
//! use; a file is one contiguous run (NoFatChain) or a FAT chain; every file is a directory
//! entry set (file, stream extension, names) carrying a checksum and a hash of its up-cased
//! name. VolumeDirty is set while a change is under way. A volume found dirty (pulled out
//! without being ejected) or using TexFAT's second FAT is only read.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::{size_text, ByteIo, Checked};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Wall clock: (UTC Unix seconds, local offset from UTC in minutes). exFAT stores local time
/// plus the offset.
pub type Clock = fn() -> (u64, i32);

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Last modified, Unix seconds (UTC).
    pub mtime: u64,
    cluster: u32,
    contiguous: bool,
    valid: u64,
    /// Index of the file entry (0x85) in its directory, and the whole set's bytes.
    slot: usize,
    set: Vec<u8>,
}

/// Where a directory's entries live.
#[derive(Clone, Copy, Debug)]
struct DirRef {
    first: u32,
    contiguous: bool,
    /// Bytes; None = follow the FAT chain to its end (the root directory).
    len: Option<u64>,
}

/// A directory and, unless it is the root, the entry set that describes it in its parent.
#[derive(Clone)]
struct Dir {
    r: DirRef,
    owner: Option<(DirRef, usize, Vec<u8>)>,
}

const EOC: u32 = 0xFFFF_FFFF;
const ATTR_DIR: u16 = 0x10;
const ATTR_ARCHIVE: u16 = 0x20;
const FLAG_DIRTY: u16 = 0x2;

pub struct ExFat<D: ByteIo> {
    dev: D,
    cluster_bytes: u64,
    fat_offset: u64,
    heap_offset: u64,
    clusters: u32,
    root_cluster: u32,
    pub label: String,
    clock: Clock,
    upcase: Vec<u16>,
    flags: u16,
    /// Why this volume may only be read (None = writing is allowed).
    refusal: Option<String>,
    /// The volume has an up-case table (without one, names compare by ASCII only).
    has_upcase: bool,
    pub read_only: bool,
    bitmap_first: u32,
    bitmap_len: u64,
    /// Loaded on the first change.
    bitmap: Vec<u8>,
    bitmap_clusters: Vec<u32>,
    bitmap_dirty: Option<(usize, usize)>,
    used: u32,
    /// A write to the device failed during this change: leave VolumeDirty set.
    broken: bool,
    /// Changes under way (files being written in pieces count until they're closed): the
    /// volume is clean again only when none are left.
    changes: u32,
    /// Files being written in pieces: handle -> (path, clusters, size).
    pending: BTreeMap<u64, (String, Vec<u32>, u64)>,
    next_handle: u64,
    /// The last FAT chain read for a ranged read: (first cluster, chain).
    chain_cache: Option<(u32, Vec<u32>)>,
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
fn put16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(d: &mut [u8], o: usize, v: u64) {
    d[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// DOS date/time (local) to seconds since 1970 in that same local time.
fn dos_to_epoch(ts: u32) -> u64 {
    let date = ts >> 16;
    let time = ts & 0xFFFF;
    let (y, m, d) = (1980 + (date >> 9) as i64, ((date >> 5) & 15) as i64, (date & 31) as i64);
    if m == 0 || d == 0 || m > 12 {
        return 0;
    }
    (days_from_civil(y, m, d) * 86400 + ((time >> 11) * 3600 + ((time >> 5) & 63) * 60 + (time & 31) * 2) as i64).max(0) as u64
}

fn epoch_to_dos(t: u64) -> u32 {
    let days = (t / 86400) as i64;
    let s = (t % 86400) as u32;
    let (y, m, d) = civil_from_days(days);
    let y = y.clamp(1980, 2107) as u32;
    ((y - 1980) << 25) | (m << 21) | (d << 16) | ((s / 3600) << 11) | (((s / 60) % 60) << 5) | ((s % 60) / 2)
}

/// The entry set checksum (bytes 2-3 of the first entry are the checksum itself).
fn set_checksum(set: &[u8]) -> u16 {
    let mut sum: u16 = 0;
    for (i, &b) in set.iter().enumerate() {
        if i == 2 || i == 3 {
            continue;
        }
        sum = sum.rotate_right(1).wrapping_add(b as u16);
    }
    sum
}

/// Decompress an up-case table: 0xFFFF followed by n means "the next n characters map to
/// themselves".
fn load_upcase(raw: &[u8]) -> Vec<u16> {
    let mut t: Vec<u16> = Vec::with_capacity(65536);
    let n = raw.len() / 2;
    let mut i = 0;
    while i < n && t.len() < 65536 {
        let v = le16(raw, i * 2);
        if v == 0xFFFF && i + 1 < n {
            let run = le16(raw, i * 2 + 2) as usize;
            for _ in 0..run {
                if t.len() >= 65536 {
                    break;
                }
                let c = t.len() as u16;
                t.push(c);
            }
            i += 2;
        } else {
            t.push(v);
            i += 1;
        }
    }
    while t.len() < 65536 {
        let c = t.len() as u16;
        t.push(c);
    }
    t
}

/// The recommended up-case table of Microsoft's exFAT specification, in its compressed form.
static UPCASE: &[u8] = include_bytes!("exfat_upcase.bin");

/// That table, expanded (NTFS's format starts from it).
pub fn recommended_upcase() -> Vec<u16> {
    load_upcase(UPCASE)
}

/// The boot region checksum (bytes 106, 107 and 112 of the boot sector don't count).
fn boot_checksum(sectors: &[u8]) -> u32 {
    let mut c: u32 = 0;
    for (i, &b) in sectors.iter().enumerate() {
        if i == 106 || i == 107 || i == 112 {
            continue;
        }
        c = c.rotate_right(1).wrapping_add(b as u32);
    }
    c
}

/// Make an empty exFAT volume filling the device (Windows' cluster sizes: 4 KiB up to
/// 256 MiB, 32 KiB up to 32 GiB, 128 KiB above).
pub fn format<D: ByteIo>(dev: &mut D, label: &str, serial: u32) -> Result<(), String> {
    let size = dev.size();
    if size < 4 << 20 {
        return Err("too small for exFAT (it needs at least 4 MiB)".into());
    }
    let bps = 512u64;
    let sectors = size / bps;
    let cluster: u64 = if size <= 256 << 20 { 4096 } else if size <= 32 << 30 { 32768 } else { 131072 };
    let spc = cluster / bps;
    let fat_off: u64 = if size < 1 << 30 { 128 } else { 2048 };
    let max_clusters = (sectors - fat_off) / spc;
    let fat_len = ((max_clusters + 2) * 4).div_ceil(bps);
    let heap = (fat_off + fat_len).div_ceil(spc) * spc;
    let clusters = ((sectors - heap) / spc) as u32;
    let bitmap_len = (clusters as u64).div_ceil(8);
    let n_bitmap = bitmap_len.div_ceil(cluster) as u32;
    let n_upcase = (UPCASE.len() as u64).div_ceil(cluster) as u32;
    let (c_bitmap, c_upcase) = (2u32, 2 + n_bitmap);
    let c_root = c_upcase + n_upcase;
    let used = n_bitmap + n_upcase + 1;
    let off = |c: u32| heap * bps + (c as u64 - 2) * cluster;
    // FAT: the two reserved entries, then a chain for each of bitmap, up-case table and root
    let mut fat = vec![0u8; (fat_len * bps) as usize];
    put32(&mut fat, 0, 0xFFFF_FFF8);
    put32(&mut fat, 4, 0xFFFF_FFFF);
    for (first, n) in [(c_bitmap, n_bitmap), (c_upcase, n_upcase), (c_root, 1)] {
        for k in 0..n {
            let c = first + k;
            put32(&mut fat, c as usize * 4, if k + 1 == n { 0xFFFF_FFFF } else { c + 1 });
        }
    }
    dev.write_at(fat_off * bps, &fat)?;
    // allocation bitmap
    let mut bm = vec![0u8; (n_bitmap as u64 * cluster) as usize];
    for i in 0..used {
        bm[(i / 8) as usize] |= 1 << (i % 8);
    }
    dev.write_at(off(c_bitmap), &bm)?;
    // up-case table
    let mut up = UPCASE.to_vec();
    up.resize((n_upcase as u64 * cluster) as usize, 0);
    dev.write_at(off(c_upcase), &up)?;
    let up_sum = UPCASE.iter().fold(0u32, |c, &b| c.rotate_right(1).wrapping_add(b as u32));
    // root folder: label, bitmap and up-case entries
    let mut root = vec![0u8; cluster as usize];
    let units: Vec<u16> = label.encode_utf16().take(11).collect();
    root[0] = if units.is_empty() { 0x03 } else { 0x83 };
    root[1] = units.len() as u8;
    for (i, &u) in units.iter().enumerate() {
        put16(&mut root, 2 + i * 2, u);
    }
    root[32] = 0x81;
    put32(&mut root, 32 + 20, c_bitmap);
    put64(&mut root, 32 + 24, bitmap_len);
    root[64] = 0x82;
    put32(&mut root, 64 + 4, up_sum);
    put32(&mut root, 64 + 20, c_upcase);
    put64(&mut root, 64 + 24, UPCASE.len() as u64);
    dev.write_at(off(c_root), &root)?;
    // boot region: boot sector, 8 extended boot sectors, OEM and reserved sectors, checksum
    let mut region = vec![0u8; 12 * 512];
    {
        let b = &mut region[..512];
        b[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        b[3..11].copy_from_slice(b"EXFAT   ");
        put64(b, 72, sectors);
        put32(b, 80, fat_off as u32);
        put32(b, 84, fat_len as u32);
        put32(b, 88, heap as u32);
        put32(b, 92, clusters);
        put32(b, 96, c_root);
        put32(b, 100, serial);
        put16(b, 104, 0x0100);
        b[108] = 9;
        b[109] = spc.trailing_zeros() as u8;
        b[110] = 1;
        b[111] = 0x80;
        b[112] = (used as u64 * 100 / clusters.max(1) as u64) as u8;
        b[120..510].fill(0xF4);
        b[510] = 0x55;
        b[511] = 0xAA;
    }
    for s in 1..9 {
        region[s * 512 + 510] = 0x55;
        region[s * 512 + 511] = 0xAA;
    }
    let sum = boot_checksum(&region[..11 * 512]);
    for i in 0..128 {
        put32(&mut region, 11 * 512 + i * 4, sum);
    }
    dev.write_at(0, &region)?;
    dev.write_at(12 * 512, &region)?;
    dev.flush()
}

fn split(path: &str) -> Result<(String, String), String> {
    let p = path.trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => Ok((parent.to_string(), name.to_string())),
        None if !p.is_empty() => Ok((String::new(), p.to_string())),
        _ => Err("invalid name".into()),
    }
}

impl<D: ByteIo> ExFat<D> {
    /// Open read-only; `set_read_only(false)` asks for write access.
    pub fn open(mut dev: D, clock: Clock) -> Result<Self, String> {
        let mut b = [0u8; 512];
        dev.read_at(0, &mut b)?;
        if &b[3..11] != b"EXFAT   " {
            return Err("not an exFAT volume".into());
        }
        let (bps_shift, spc_shift) = (b[108] as u32, b[109] as u32);
        if !(9..=12).contains(&bps_shift) || bps_shift + spc_shift > 25 {
            return Err("unsupported exFAT geometry".into());
        }
        let bps = 1u64 << bps_shift;
        let mut fs = ExFat {
            dev,
            cluster_bytes: bps << spc_shift,
            fat_offset: le32(&b, 80) as u64 * bps,
            heap_offset: le32(&b, 88) as u64 * bps,
            clusters: le32(&b, 92),
            root_cluster: le32(&b, 96),
            label: String::new(),
            clock,
            upcase: Vec::new(),
            flags: le16(&b, 106),
            refusal: None,
            has_upcase: false,
            read_only: true,
            bitmap_first: 0,
            bitmap_len: 0,
            bitmap: Vec::new(),
            bitmap_clusters: Vec::new(),
            bitmap_dirty: None,
            used: 0,
            broken: false,
            changes: 0,
            pending: BTreeMap::new(),
            next_handle: 1,
            chain_cache: None,
        };
        if fs.heap_offset + fs.clusters as u64 * fs.cluster_bytes > fs.dev.size() {
            return Err("exFAT volume is larger than its partition".into());
        }
        let (_, root) = fs.dir_raw(fs.root_ref())?;
        let mut upcase = None;
        for s in root.chunks(32) {
            match s[0] {
                0 => break,
                0x83 => {
                    let n = (s[1] as usize).min(11);
                    let units: Vec<u16> = (0..n).map(|i| le16(s, 2 + i * 2)).collect();
                    fs.label = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
                }
                0x81 if fs.bitmap_first == 0 => {
                    fs.bitmap_first = le32(s, 20);
                    fs.bitmap_len = le64(s, 24);
                }
                0x82 => upcase = Some((le32(s, 20), le64(s, 24))),
                _ => {}
            }
        }
        match upcase {
            Some((c, len)) if len <= 256 * 1024 => {
                let cl = fs.chain(c, Some(len), false)?;
                let raw = fs.read_clusters(&cl, Some(len))?;
                fs.upcase = load_upcase(&raw);
            }
            _ => {
                fs.upcase = (0..=0xFFFFu32).map(|c| if (b'a' as u32..=b'z' as u32).contains(&c) { c as u16 - 32 } else { c as u16 }).collect();
            }
        }
        fs.has_upcase = upcase.is_some();
        fs.refusal = fs.why_read_only(&b);
        Ok(fs)
    }

    fn why_read_only(&self, b: &[u8]) -> Option<String> {
        if self.flags & FLAG_DIRTY != 0 {
            Some("This drive wasn't removed safely last time, so GH.OS.T only reads it. Check it in Disk Manager (or let Windows scan and fix it), then GH.OS.T can write to it.".into())
        } else if b[110] != 1 {
            Some("This drive uses TexFAT (two FATs), which GH.OS.T reads but doesn't write.".into())
        } else if self.flags & 0x4 != 0 {
            Some("This drive has recorded media failures, so GH.OS.T only reads it.".into())
        } else if b[105] != 1 {
            Some("This exFAT version is newer than GH.OS.T knows, so it only reads it.".into())
        } else if self.bitmap_first < 2 || self.bitmap_len < (self.clusters as u64).div_ceil(8) || !self.has_upcase {
            Some("This exFAT volume is missing its allocation bitmap or up-case table, so GH.OS.T only reads it.".into())
        } else {
            None
        }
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

    // ------------------------------------------------------------ checking

    /// Check every folder, file and the allocation bitmap. With `fix`, put right what can be:
    /// entry checksums, clusters the bitmap has wrong, the in-use figure and, when nothing is
    /// left wrong, the "not removed safely" flag (so GH.OS.T can write to the drive again).
    pub fn check(&mut self, fix: bool) -> Result<Checked, String> {
        if !self.pending.is_empty() || self.changes > 0 {
            return Err("files are still being written".into());
        }
        let mut out = Checked::default();
        let n = self.clusters as usize;
        let cb = self.cluster_bytes;
        let mut seen = vec![0u8; n.div_ceil(8)];
        // mark clusters as claimed; how many were claimed already
        fn claim(seen: &mut [u8], cl: &[u32]) -> usize {
            let mut again = 0;
            for &c in cl {
                let i = (c - 2) as usize;
                if seen[i / 8] & (1 << (i % 8)) != 0 {
                    again += 1;
                }
                seen[i / 8] |= 1 << (i % 8);
            }
            again
        }
        let shown = |p: &str| if p.is_empty() { String::from("the top folder") } else { format!("\"{p}\"") };
        let mut sums: Vec<(u64, u16, String)> = Vec::new();
        let mut stack = vec![(self.root_ref(), String::new())];
        while let Some((d, path)) = stack.pop() {
            let (cl, raw) = match self.dir_raw(d) {
                Ok(x) => x,
                Err(e) => {
                    out.problems.push(format!("{}: {e}", shown(&path)));
                    continue;
                }
            };
            if claim(&mut seen, &cl) > 0 {
                out.problems.push(format!("{} shares clusters with another file", shown(&path)));
            }
            let count = raw.len() / 32;
            let mut i = 0;
            while i < count {
                let s = &raw[i * 32..i * 32 + 32];
                match s[0] {
                    0 => break,
                    0x81 | 0x82 if path.is_empty() => {
                        let what = if s[0] == 0x81 { "the allocation bitmap" } else { "the up-case table" };
                        match self.chain(le32(s, 20), Some(le64(s, 24)), false) {
                            Ok(c) if claim(&mut seen, &c) > 0 => out.problems.push(format!("{what} shares clusters with a file")),
                            Ok(_) => {}
                            Err(e) => out.problems.push(format!("{what}: {e}")),
                        }
                        i += 1;
                    }
                    0x85 => {
                        let sec = s[1] as usize;
                        let stream_ok = sec >= 2 && i + sec < count && raw[(i + 1) * 32] == 0xC0;
                        if !stream_ok {
                            out.problems.push(format!("{}: a damaged entry", shown(&path)));
                            i += 1;
                            continue;
                        }
                        let set = &raw[i * 32..(i + 1 + sec) * 32];
                        let stream = &set[32..64];
                        let name_len = stream[3] as usize;
                        let mut units = Vec::new();
                        for e in set[64..].chunks(32).take_while(|e| e[0] == 0xC1) {
                            units.extend((0..15).map(|j| le16(e, 2 + j * 2)));
                        }
                        units.truncate(name_len);
                        let name: String = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
                        let full = if path.is_empty() { name } else { format!("{path}/{name}") };
                        let sum = set_checksum(set);
                        if sum != le16(set, 2) {
                            sums.push((self.entry_offset(&cl, i * 32) + 2, sum, full.clone()));
                        }
                        let (first, size, valid) = (le32(stream, 20), le64(stream, 24), le64(stream, 8));
                        let contiguous = stream[1] & 0x02 != 0;
                        let is_dir = le16(set, 4) & ATTR_DIR != 0;
                        if valid > size {
                            out.problems.push(format!("{}: more valid data than its size", shown(&full)));
                        }
                        if size > 0 && first == 0 {
                            out.problems.push(format!("{} has a size but no clusters", shown(&full)));
                        } else if size > 0 && !is_dir {
                            // (a folder's clusters are counted when it is walked)
                            match self.chain(first, Some(size), contiguous) {
                                Ok(c) => {
                                    if (c.len() as u64) < size.div_ceil(cb) {
                                        out.problems.push(format!("{} is shorter than its size", shown(&full)));
                                    }
                                    if claim(&mut seen, &c) > 0 {
                                        out.problems.push(format!("{} shares clusters with another file (cross-linked)", shown(&full)));
                                    }
                                }
                                Err(e) => out.problems.push(format!("{}: {e}", shown(&full))),
                            }
                        }
                        if is_dir && size > 0 && first != 0 {
                            stack.push((DirRef { first, contiguous, len: Some(size) }, full));
                        }
                        i += 1 + sec;
                    }
                    _ => i += 1,
                }
            }
        }
        // the bitmap against what the files use
        let bcl = self.chain(self.bitmap_first, Some(self.bitmap_len), false)?;
        let bitmap = self.read_clusters(&bcl, Some(self.bitmap_len))?;
        let mut good = bitmap.clone();
        let (mut unmarked, mut lost) = (0u64, 0u64);
        for c in 0..n {
            let used = bitmap[c / 8] & (1 << (c % 8)) != 0;
            let claimed = seen[c / 8] & (1 << (c % 8)) != 0;
            if claimed && !used {
                unmarked += 1;
                good[c / 8] |= 1 << (c % 8);
            } else if used && !claimed {
                lost += 1;
                good[c / 8] &= !(1 << (c % 8));
            }
        }
        let unfixable = !out.problems.is_empty();
        // with damage elsewhere, a damaged file's clusters look lost: they stay marked in use
        if unfixable {
            for c in 0..n {
                good[c / 8] |= bitmap[c / 8] & (1 << (c % 8));
            }
        }
        let human = |k: u64| size_text(k * cb);
        let mut fixable: Vec<(String, String)> = Vec::new();
        for (_, _, f) in &sums {
            fixable.push((format!("{}: wrong entry checksum", shown(f)), format!("{}: entry checksum corrected", shown(f))));
        }
        if unmarked > 0 {
            fixable.push((
                format!("{} used by files were marked free (new files could overwrite them)", human(unmarked)),
                format!("{} used by files marked in use again", human(unmarked)),
            ));
        }
        if lost > 0 && !unfixable {
            fixable.push((format!("{} marked in use belong to no file", human(lost)), format!("{} of lost space freed", human(lost))));
        }
        let dirty = self.flags & FLAG_DIRTY != 0;
        if !fix {
            out.problems.extend(fixable.into_iter().map(|(p, _)| p));
            if dirty && out.problems.is_empty() {
                out.problems.push("The drive is marked as not removed safely (nothing else is wrong)".into());
            }
            return Ok(out);
        }
        self.broken = false;
        for (off, sum, _) in &sums {
            self.put(*off, &sum.to_le_bytes())?;
        }
        if good != bitmap {
            for (k, &c) in bcl.iter().enumerate() {
                let s = k * cb as usize;
                let e = (s + cb as usize).min(good.len());
                if s < e && good[s..e] != bitmap[s..e] {
                    let off = self.cluster_offset(c);
                    let bytes = good[s..e].to_vec();
                    self.put(off, &bytes)?;
                }
            }
        }
        let used = (0..n).filter(|&c| good[c / 8] & (1 << (c % 8)) != 0).count() as u64;
        self.put(112, &[(used * 100 / n.max(1) as u64) as u8])?;
        self.dev.flush()?;
        out.fixed.extend(fixable.into_iter().map(|(_, f)| f));
        if out.problems.is_empty() && dirty {
            self.set_flags(self.flags & !FLAG_DIRTY)?;
            self.dev.flush()?;
            out.fixed.push("Marked as removed safely: GH.OS.T can write to it again".into());
        }
        // the bitmap is read again on the next change
        self.bitmap = Vec::new();
        self.bitmap_dirty = None;
        self.chain_cache = None;
        let mut b = [0u8; 512];
        self.dev.read_at(0, &mut b)?;
        self.refusal = self.why_read_only(&b);
        Ok(out)
    }

    // ------------------------------------------------------------ clusters

    fn root_ref(&self) -> DirRef {
        DirRef { first: self.root_cluster, contiguous: false, len: None }
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.heap_offset + (c as u64 - 2) * self.cluster_bytes
    }

    fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c < self.clusters + 2
    }

    fn fat_entry(&mut self, c: u32) -> Result<u32, String> {
        let mut e = [0u8; 4];
        self.dev.read_at(self.fat_offset + c as u64 * 4, &mut e)?;
        Ok(u32::from_le_bytes(e))
    }

    /// The clusters of a run: `len` bytes of it (None = the whole FAT chain).
    fn chain(&mut self, first: u32, len: Option<u64>, contiguous: bool) -> Result<Vec<u32>, String> {
        if first == 0 {
            return Ok(Vec::new());
        }
        if !self.valid_cluster(first) {
            return Err("corrupt exFAT: bad cluster number".into());
        }
        let want = len.map(|l| l.div_ceil(self.cluster_bytes) as usize);
        if contiguous {
            let n = want.ok_or("contiguous run without length")? as u32;
            if first as u64 + n as u64 > self.clusters as u64 + 2 {
                return Err("corrupt exFAT: file runs past the end".into());
            }
            return Ok((first..first + n).collect());
        }
        let mut out = Vec::new();
        let mut c = first;
        while self.valid_cluster(c) {
            out.push(c);
            if want.is_some_and(|w| out.len() >= w) || out.len() > self.clusters as usize {
                break;
            }
            c = self.fat_entry(c)?;
        }
        if out.len() > self.clusters as usize {
            return Err("cluster chain loops".into());
        }
        Ok(out)
    }

    /// Read clusters (consecutive ones in one go); `len` bytes, or all of them.
    fn read_clusters(&mut self, cl: &[u32], len: Option<u64>) -> Result<Vec<u8>, String> {
        let cb = self.cluster_bytes as usize;
        let total = len.map(|l| l as usize).unwrap_or(cl.len() * cb).min(cl.len() * cb);
        let mut out = vec![0u8; total];
        let mut i = 0;
        while i < cl.len() && i * cb < total {
            let mut j = i;
            while j + 1 < cl.len() && cl[j + 1] == cl[j] + 1 && (j + 1) * cb < total {
                j += 1;
            }
            let (s, e) = (i * cb, ((j + 1) * cb).min(total));
            let off = self.cluster_offset(cl[i]);
            self.dev.read_at(off, &mut out[s..e])?;
            i = j + 1;
        }
        Ok(out)
    }

    // ------------------------------------------------------------ directories

    fn dir_raw(&mut self, d: DirRef) -> Result<(Vec<u32>, Vec<u8>), String> {
        let cl = self.chain(d.first, d.len, d.contiguous)?;
        let raw = self.read_clusters(&cl, None)?;
        Ok((cl, raw))
    }

    fn parse(&self, raw: &[u8]) -> Vec<Entry> {
        let n = raw.len() / 32;
        let mut out = Vec::new();
        let mut i = 0;
        while i < n {
            let s = &raw[i * 32..i * 32 + 32];
            if s[0] == 0 {
                break;
            }
            let sec = s[1] as usize;
            if s[0] != 0x85 || sec < 2 || i + 1 + sec > n || raw[(i + 1) * 32] != 0xC0 {
                i += 1;
                continue;
            }
            let stream = &raw[(i + 1) * 32..(i + 2) * 32];
            let name_len = stream[3] as usize;
            let mut units = Vec::with_capacity(name_len);
            for k in 2..=sec {
                let e = &raw[(i + k) * 32..(i + k + 1) * 32];
                if e[0] != 0xC1 {
                    break;
                }
                for j in 0..15 {
                    if units.len() < name_len {
                        units.push(le16(e, 2 + j * 2));
                    }
                }
            }
            out.push(Entry {
                name: char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect(),
                is_dir: le16(s, 4) & ATTR_DIR != 0,
                size: le64(stream, 24),
                mtime: self.stamp_to_utc(le32(s, 12), s[21], s[23]),
                cluster: le32(stream, 20),
                contiguous: stream[1] & 0x02 != 0,
                valid: le64(stream, 8),
                slot: i,
                set: raw[i * 32..(i + 1 + sec) * 32].to_vec(),
            });
            i += 1 + sec;
        }
        out
    }

    fn upcased(&self, s: &str) -> Vec<u16> {
        s.encode_utf16().map(|c| self.upcase[c as usize]).collect()
    }

    fn name_eq(&self, a: &str, b: &str) -> bool {
        a.len() == b.len() && a.eq_ignore_ascii_case(b) || self.upcased(a) == self.upcased(b)
    }

    fn dir_ref(e: &Entry) -> DirRef {
        DirRef { first: e.cluster, contiguous: e.contiguous, len: Some(e.size) }
    }

    /// The entry for a path and the directory holding it (None for the root).
    fn lookup(&mut self, path: &str) -> Result<Option<(DirRef, Entry)>, String> {
        let mut dir = self.root_ref();
        let mut cur: Option<(DirRef, Entry)> = None;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if let Some((_, e)) = &cur {
                if !e.is_dir {
                    return Err("not a directory".into());
                }
                dir = Self::dir_ref(e);
            }
            let (_, raw) = self.dir_raw(dir)?;
            let e = self.parse(&raw).into_iter().find(|e| self.name_eq(&e.name, part)).ok_or_else(|| "not found".to_string())?;
            cur = Some((dir, e));
        }
        Ok(cur)
    }

    /// A directory by path, with the entry that owns it.
    fn dir_of(&mut self, path: &str) -> Result<Dir, String> {
        match self.lookup(path)? {
            None => Ok(Dir { r: self.root_ref(), owner: None }),
            Some((parent, e)) if e.is_dir => Ok(Dir { r: Self::dir_ref(&e), owner: Some((parent, e.slot, e.set.clone())) }),
            _ => Err("not a directory".into()),
        }
    }

    // ------------------------------------------------------------ reading

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let d = self.dir_of(path)?;
        let (_, raw) = self.dir_raw(d.r)?;
        Ok(self.parse(&raw))
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        Ok(self.lookup(path)?.map(|(_, e)| e).unwrap_or(Entry {
            name: String::new(),
            is_dir: true,
            size: 0,
            mtime: 0,
            cluster: self.root_cluster,
            contiguous: false,
            valid: 0,
            slot: 0,
            set: Vec::new(),
        }))
    }

    fn data(&mut self, e: &Entry, max: u64) -> Result<Vec<u8>, String> {
        let len = e.size.min(max);
        let valid = e.valid.min(len);
        let cl = self.chain(e.cluster, Some(valid), e.contiguous)?;
        let mut out = self.read_clusters(&cl, Some(valid))?;
        if (out.len() as u64) < valid {
            return Err("corrupt exFAT: file is shorter than its size".into());
        }
        // past ValidDataLength reads as zeros
        out.resize(len as usize, 0);
        Ok(out)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        match self.lookup(path)? {
            Some((_, e)) if !e.is_dir => self.data(&e, u64::MAX),
            _ => Err("is a directory".into()),
        }
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        match self.lookup(path)? {
            Some((_, e)) if !e.is_dir => self.data(&e, max as u64),
            _ => Err("is a directory".into()),
        }
    }

    // ------------------------------------------------------------ time

    /// (DOS timestamp, 10 ms increment, UTC offset byte) for now.
    fn now_stamp(&self) -> (u32, u8, u8) {
        let (utc, off) = (self.clock)();
        let local = (utc as i64 + off as i64 * 60).max(0) as u64;
        let q = (off / 15).clamp(-64, 63) as i8 as u8 & 0x7F;
        (epoch_to_dos(local), ((local % 2) * 100) as u8, 0x80 | q)
    }

    fn stamp_to_utc(&self, ts: u32, tenms: u8, off: u8) -> u64 {
        let local = dos_to_epoch(ts) + (tenms.min(199) / 100) as u64;
        if local == 0 {
            return 0;
        }
        let minutes = if off & 0x80 != 0 {
            // 7-bit signed count of 15-minute steps
            (((off << 1) as i8) >> 1) as i64 * 15
        } else {
            (self.clock)().1 as i64
        };
        (local as i64 - minutes * 60).max(0) as u64
    }

    // ------------------------------------------------------------ writing: plumbing

    fn put(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        self.dev.write_at(off, data).inspect_err(|_| self.broken = true)
    }

    fn set_flags(&mut self, f: u16) -> Result<(), String> {
        self.flags = f;
        // VolumeFlags isn't covered by the boot checksum; only the main boot sector has it
        self.put(106, &f.to_le_bytes())
    }

    /// Start a change: load the bitmap, mark the volume dirty.
    fn begin(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        if self.bitmap.is_empty() {
            let cl = self.chain(self.bitmap_first, Some(self.bitmap_len), false)?;
            self.bitmap = self.read_clusters(&cl, Some(self.bitmap_len))?;
            self.bitmap_clusters = cl;
            self.used = (0..self.clusters).filter(|&i| self.bitmap[(i / 8) as usize] & (1 << (i % 8)) != 0).count() as u32;
        }
        self.changes += 1;
        if self.changes > 1 {
            return Ok(());
        }
        self.broken = false;
        self.set_flags(self.flags | FLAG_DIRTY)?;
        self.dev.flush()
    }

    /// End a change: bitmap and usage out, flushed, then the volume is clean again.
    fn finish(&mut self, r: Result<(), String>) -> Result<(), String> {
        let tail = (|| {
            self.flush_bitmap()?;
            let pct = (self.used as u64 * 100 / self.clusters.max(1) as u64) as u8;
            self.put(112, &[pct])?;
            self.dev.flush()?;
            self.changes = self.changes.saturating_sub(1);
            if self.changes == 0 && !self.broken {
                self.set_flags(self.flags & !FLAG_DIRTY)?;
                self.dev.flush()?;
            }
            Ok(())
        })();
        r.and(tail)
    }

    fn is_free(&self, c: u32) -> bool {
        let i = (c - 2) as usize;
        self.bitmap[i / 8] & (1 << (i % 8)) == 0
    }

    fn mark(&mut self, c: u32, used: bool) {
        let i = (c - 2) as usize;
        let was = self.bitmap[i / 8] & (1 << (i % 8)) != 0;
        if was == used {
            return;
        }
        if used {
            self.bitmap[i / 8] |= 1 << (i % 8);
            self.used += 1;
        } else {
            self.bitmap[i / 8] &= !(1 << (i % 8));
            self.used -= 1;
        }
        let b = i / 8;
        self.bitmap_dirty = Some(match self.bitmap_dirty {
            None => (b, b + 1),
            Some((lo, hi)) => (lo.min(b), hi.max(b + 1)),
        });
    }

    fn flush_bitmap(&mut self) -> Result<(), String> {
        let Some((lo, hi)) = self.bitmap_dirty.take() else { return Ok(()) };
        let cb = self.cluster_bytes as usize;
        let mut p = lo;
        while p < hi {
            let ci = p / cb;
            let end = ((ci + 1) * cb).min(hi);
            let off = self.cluster_offset(self.bitmap_clusters[ci]) + (p % cb) as u64;
            let bytes = self.bitmap[p..end].to_vec();
            self.put(off, &bytes)?;
            p = end;
        }
        Ok(())
    }

    /// n free clusters: one contiguous run if there is one, otherwise scattered.
    fn alloc(&mut self, n: usize) -> Result<Vec<u32>, String> {
        if n == 0 {
            return Ok(Vec::new());
        }
        if n as u64 > (self.clusters - self.used) as u64 {
            return Err("disk full".into());
        }
        let mut run = 0usize;
        let mut found = None;
        let mut c = 2u32;
        while c < self.clusters + 2 {
            let i = (c - 2) as usize;
            // skip whole used bytes quickly
            if i % 8 == 0 && self.bitmap[i / 8] == 0xFF && c + 8 <= self.clusters + 2 {
                run = 0;
                c += 8;
                continue;
            }
            if self.is_free(c) {
                run += 1;
                if run == n {
                    found = Some(c + 1 - n as u32);
                    break;
                }
            } else {
                run = 0;
            }
            c += 1;
        }
        let out: Vec<u32> = match found {
            Some(s) => (s..s + n as u32).collect(),
            None => (2..self.clusters + 2).filter(|&c| self.is_free(c)).take(n).collect(),
        };
        if out.len() < n {
            return Err("disk full".into());
        }
        for &c in &out {
            self.mark(c, true);
        }
        Ok(out)
    }

    fn free(&mut self, cl: &[u32]) {
        self.chain_cache = None;
        for &c in cl {
            if self.valid_cluster(c) {
                self.mark(c, false);
            }
        }
    }

    /// Write the FAT chain for clusters (consecutive FAT slots in one write).
    fn link(&mut self, cl: &[u32]) -> Result<(), String> {
        self.chain_cache = None;
        let mut i = 0;
        while i < cl.len() {
            let mut buf = Vec::new();
            let mut j = i;
            loop {
                let next = if j + 1 < cl.len() { cl[j + 1] } else { EOC };
                buf.extend_from_slice(&next.to_le_bytes());
                if j + 1 < cl.len() && next == cl[j] + 1 {
                    j += 1;
                } else {
                    break;
                }
            }
            self.put(self.fat_offset + cl[i] as u64 * 4, &buf)?;
            i = j + 1;
        }
        Ok(())
    }

    /// Write data into clusters; the rest of the last cluster is zeroed.
    fn write_data(&mut self, cl: &[u32], data: &[u8]) -> Result<(), String> {
        let cb = self.cluster_bytes as usize;
        let mut i = 0;
        while i < cl.len() {
            let mut j = i;
            while j + 1 < cl.len() && cl[j + 1] == cl[j] + 1 {
                j += 1;
            }
            let (s, e) = (i * cb, (j + 1) * cb);
            let off = self.cluster_offset(cl[i]);
            if e <= data.len() {
                self.put(off, &data[s..e])?;
            } else {
                let have = data.len().saturating_sub(s);
                if have > 0 {
                    self.put(off, &data[s..s + have])?;
                }
                self.put(off + have as u64, &vec![0u8; e - s - have])?;
            }
            i = j + 1;
        }
        Ok(())
    }

    fn is_run(cl: &[u32]) -> bool {
        cl.windows(2).all(|w| w[1] == w[0] + 1)
    }

    // ------------------------------------------------------------ writing: entry sets

    fn check_name(name: &str) -> Result<Vec<u16>, String> {
        let units: Vec<u16> = name.encode_utf16().collect();
        if units.is_empty() || units.len() > 255 || name == "." || name == ".." || units.iter().any(|&c| c < 0x20 || b"\"*/:<>?\\|".contains(&(c.min(0xFF) as u8)) && c < 0x80) {
            return Err("invalid name".into());
        }
        Ok(units)
    }

    fn name_hash(&self, units: &[u16]) -> u16 {
        let mut h: u16 = 0;
        for &c in units {
            let u = self.upcase[c as usize];
            for b in [u as u8, (u >> 8) as u8] {
                h = h.rotate_right(1).wrapping_add(b as u16);
            }
        }
        h
    }

    /// A file entry set. Times come from `old` (rename keeps them all, rewriting keeps the
    /// creation time) or from now.
    fn make_set(&self, units: &[u16], attrs: u16, first: u32, len: u64, contiguous: bool, old: Option<&[u8]>, keep_mtime: bool) -> Vec<u8> {
        let names = units.len().div_ceil(15).max(1);
        let mut s = vec![0u8; 32 * (2 + names)];
        s[0] = 0x85;
        s[1] = (1 + names) as u8;
        put16(&mut s, 4, attrs);
        let (ts, ten, off) = self.now_stamp();
        match old {
            Some(o) if o.len() >= 32 => {
                s[8..12].copy_from_slice(&o[8..12]);
                s[20] = o[20];
                s[22] = o[22];
            }
            _ => {
                put32(&mut s, 8, ts);
                s[20] = ten;
                s[22] = off;
            }
        }
        match old {
            Some(o) if keep_mtime && o.len() >= 32 => {
                s[12..20].copy_from_slice(&o[12..20]);
                s[21] = o[21];
                s[23] = o[23];
                s[24] = o[24];
            }
            _ => {
                put32(&mut s, 12, ts);
                s[21] = ten;
                s[23] = off;
                put32(&mut s, 16, ts);
                s[24] = off;
            }
        }
        {
            let st = &mut s[32..64];
            st[0] = 0xC0;
            st[1] = 0x01 | if contiguous && first != 0 { 0x02 } else { 0 };
            st[3] = units.len() as u8;
            put64(st, 8, len);
            put32(st, 20, first);
            put64(st, 24, len);
        }
        let h = self.name_hash(units);
        put16(&mut s, 36, h);
        for k in 0..names {
            let e = &mut s[64 + k * 32..96 + k * 32];
            e[0] = 0xC1;
            for j in 0..15 {
                if let Some(&c) = units.get(k * 15 + j) {
                    put16(e, 2 + j * 2, c);
                }
            }
        }
        let sum = set_checksum(&s);
        put16(&mut s, 2, sum);
        s
    }

    fn entry_offset(&self, cl: &[u32], pos: usize) -> u64 {
        let cb = self.cluster_bytes as usize;
        self.cluster_offset(cl[pos / cb]) + (pos % cb) as u64
    }

    fn put_set(&mut self, cl: &[u32], slot: usize, set: &[u8]) -> Result<(), String> {
        let cb = self.cluster_bytes as usize;
        let mut k = 0;
        while k < set.len() {
            // as many entries as stay in this cluster
            let pos = slot * 32 + k;
            let n = (cb - pos % cb).min(set.len() - k);
            let off = self.entry_offset(cl, pos);
            self.put(off, &set[k..k + n])?;
            k += n;
        }
        Ok(())
    }

    /// Mark entries deleted (clear the in-use bit of each type byte).
    fn delete_slots(&mut self, cl: &[u32], slot: usize, count: usize, raw: &[u8]) -> Result<(), String> {
        for k in slot..slot + count {
            let t = raw.get(k * 32).copied().unwrap_or(0) & 0x7F;
            let off = self.entry_offset(cl, k * 32);
            self.put(off, &[t])?;
        }
        Ok(())
    }

    /// Rewrite a directory's own stream entry (its size grew, or it became a FAT chain).
    fn update_owner(&mut self, owner: &(DirRef, usize, Vec<u8>), first: u32, len: u64, contiguous: bool) -> Result<(), String> {
        let (parent, slot, set) = owner;
        let mut s = set.clone();
        s[33] = 0x01 | if contiguous { 0x02 } else { 0 };
        put64(&mut s, 40, len);
        put32(&mut s, 52, first);
        put64(&mut s, 56, len);
        let sum = set_checksum(&s);
        put16(&mut s, 2, sum);
        let (pcl, _) = self.dir_raw(*parent)?;
        self.put_set(&pcl, *slot, &s)
    }

    /// Put an entry set into a directory, growing it by a cluster if it is full.
    fn insert(&mut self, dir: &mut Dir, set: &[u8]) -> Result<(), String> {
        let k = set.len() / 32;
        let (mut cl, mut raw) = self.dir_raw(dir.r)?;
        loop {
            let mut run = 0;
            let mut at = None;
            for i in 0..raw.len() / 32 {
                if raw[i * 32] < 0x80 {
                    run += 1;
                    if run == k {
                        at = Some(i + 1 - k);
                        break;
                    }
                } else {
                    run = 0;
                }
            }
            if let Some(slot) = at {
                return self.put_set(&cl, slot, set);
            }
            // full: one more (zeroed) cluster, next to the last one if possible
            if cl.len() * self.cluster_bytes as usize >= 256 << 20 {
                return Err("directory is full".into());
            }
            let last = *cl.last().ok_or("corrupt exFAT: empty directory")?;
            let new = if self.valid_cluster(last + 1) && self.is_free(last + 1) {
                self.mark(last + 1, true);
                last + 1
            } else {
                self.alloc(1)?[0]
            };
            self.write_data(&[new], &[])?;
            cl.push(new);
            let contiguous = dir.r.contiguous && new == last + 1;
            if !contiguous {
                self.link(&cl[if dir.r.contiguous { 0 } else { cl.len() - 2 }..])?;
            }
            let len = cl.len() as u64 * self.cluster_bytes;
            dir.r.contiguous = contiguous;
            if dir.r.len.is_some() {
                dir.r.len = Some(len);
            }
            if let Some(o) = dir.owner.clone() {
                self.update_owner(&o, dir.r.first, len, contiguous)?;
                // the owner's set changed: keep our copy current for a second growth
                if let Some((p, s, _)) = dir.owner.take() {
                    let (_, praw) = self.dir_raw(p)?;
                    let n = (praw[s * 32 + 1] as usize + 1) * 32;
                    dir.owner = Some((p, s, praw[s * 32..s * 32 + n].to_vec()));
                }
            }
            raw.resize(raw.len() + self.cluster_bytes as usize, 0);
        }
    }

    // ------------------------------------------------------------ writing: operations

    pub fn write(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let h = self.create(path, data.len() as u64)?;
        if let Err(e) = self.write_at(h, 0, data) {
            self.abort(h);
            return Err(e);
        }
        self.close(h)
    }

    /// Start writing a file of `size` bytes in pieces (`write_at`, then `close`). Its clusters
    /// are set aside now; the entry appears (or the old contents go) only at `close`, so the old
    /// file survives anything that goes wrong before then.
    pub fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (parent, name) = split(path)?;
        Self::check_name(&name)?;
        let dir = self.dir_of(&parent)?;
        let (_, raw) = self.dir_raw(dir.r)?;
        if self.parse(&raw).iter().any(|e| e.is_dir && self.name_eq(&e.name, &name)) {
            return Err("is a directory".into());
        }
        self.begin()?;
        let n = size.div_ceil(self.cluster_bytes) as usize;
        let cl = match self.alloc(n) {
            Ok(cl) => cl,
            Err(e) => {
                let _ = self.finish(Ok(()));
                return Err(e);
            }
        };
        if let Err(e) = (|| {
            if !Self::is_run(&cl) {
                self.link(&cl)?;
            }
            self.flush_bitmap()
        })() {
            self.free(&cl);
            let _ = self.finish(Ok(()));
            return Err(e);
        }
        let h = self.next_handle;
        self.next_handle += 1;
        self.pending.insert(h, (path.to_string(), cl, size));
        Ok(h)
    }

    /// Write part of a file started with `create`.
    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
        let (_, cl, size) = self.pending.get(&h).ok_or("no such file being written")?;
        if off + data.len() as u64 > *size {
            return Err("write past the end of the file".into());
        }
        let cl = cl.clone();
        let cb = self.cluster_bytes;
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let i = (pos / cb) as usize;
            let mut run = 1;
            while i + run < cl.len() && cl[i + run] == cl[i] + run as u32 {
                run += 1;
            }
            let n = ((run as u64 * cb - pos % cb) as usize).min(data.len() - done);
            let at = self.cluster_offset(cl[i]) + pos % cb;
            self.put(at, &data[done..done + n])?;
            done += n;
        }
        Ok(())
    }

    /// Give up a file started with `create`: its clusters are freed, nothing else changes.
    pub fn abort(&mut self, h: u64) {
        if let Some((_, cl, _)) = self.pending.remove(&h) {
            self.free(&cl);
            let _ = self.finish(Ok(()));
        }
    }

    /// Finish a file started with `create`: its entry set is written (or updated, and the old
    /// clusters freed).
    pub fn close(&mut self, h: u64) -> Result<(), String> {
        let (path, cl, size) = self.pending.remove(&h).ok_or("no such file being written")?;
        let r = self.close_inner(&path, &cl, size);
        if r.is_err() {
            self.free(&cl);
        }
        self.finish(r)
    }

    fn close_inner(&mut self, path: &str, cl: &[u32], size: u64) -> Result<(), String> {
        // the rest of the last cluster is zeroed
        let cb = self.cluster_bytes;
        if let Some(&last) = cl.last() {
            let used = size - (cl.len() as u64 - 1) * cb;
            if used < cb {
                let at = self.cluster_offset(last) + used;
                self.put(at, &vec![0u8; (cb - used) as usize])?;
            }
        }
        let (parent, name) = split(path)?;
        let units = Self::check_name(&name)?;
        let mut dir = self.dir_of(&parent)?;
        let (_, raw) = self.dir_raw(dir.r)?;
        let existing = self.parse(&raw).into_iter().find(|e| self.name_eq(&e.name, &name));
        if existing.as_ref().is_some_and(|e| e.is_dir) {
            return Err("is a directory".into());
        }
        let contiguous = Self::is_run(cl);
        let first = cl.first().copied().unwrap_or(0);
        match &existing {
            Some(e) => {
                let old_cl = self.chain(e.cluster, Some(e.size), e.contiguous)?;
                let keep: Vec<u16> = e.name.encode_utf16().collect();
                let set = self.make_set(&keep, le16(&e.set, 4) | ATTR_ARCHIVE, first, size, contiguous, Some(&e.set), false);
                let (dcl, draw) = self.dir_raw(dir.r)?;
                let old_count = e.set.len() / 32;
                if set.len() / 32 <= old_count {
                    self.put_set(&dcl, e.slot, &set)?;
                    let extra = old_count - set.len() / 32;
                    if extra > 0 {
                        self.delete_slots(&dcl, e.slot + set.len() / 32, extra, &draw)?;
                    }
                } else {
                    self.delete_slots(&dcl, e.slot, old_count, &draw)?;
                    self.insert(&mut dir, &set)?;
                }
                let oc: Vec<u32> = old_cl.into_iter().filter(|c| !cl.contains(c)).collect();
                self.free(&oc);
            }
            None => {
                let set = self.make_set(&units, ATTR_ARCHIVE, first, size, contiguous, None, false);
                self.insert(&mut dir, &set)?;
            }
        }
        Ok(())
    }

    /// Change bytes inside a file without moving it (an attached disk image).
    pub fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let e = match self.lookup(path)? {
            Some((_, e)) if !e.is_dir => e,
            _ => return Err("is a directory".into()),
        };
        if off + data.len() as u64 > e.valid.min(e.size) {
            return Err("write past the written part of the file".into());
        }
        let cl = self.chain(e.cluster, Some(e.size), e.contiguous)?;
        let cb = self.cluster_bytes;
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let c = *cl.get((pos / cb) as usize).ok_or("corrupt exFAT: file is shorter than its size")?;
            let n = ((cb - pos % cb) as usize).min(data.len() - done);
            let at = self.cluster_offset(c) + pos % cb;
            self.put(at, &data[done..done + n])?;
            done += n;
        }
        self.dev.flush()
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let e = match self.lookup(path)? {
            Some((_, e)) if !e.is_dir => e,
            _ => return Err("is a directory".into()),
        };
        if off >= e.size || buf.is_empty() {
            return Ok(0);
        }
        let want = (e.size - off).min(buf.len() as u64) as usize;
        let valid = e.valid.min(e.size);
        let cb = self.cluster_bytes;
        let cl = if e.contiguous {
            Vec::new()
        } else {
            if self.chain_cache.as_ref().is_none_or(|(f, _)| *f != e.cluster) {
                let c = self.chain(e.cluster, Some(e.size), false)?;
                self.chain_cache = Some((e.cluster, c));
            }
            self.chain_cache.as_ref().unwrap().1.clone()
        };
        let mut done = 0usize;
        while done < want {
            let pos = off + done as u64;
            if pos >= valid {
                // past ValidDataLength: zeros
                buf[done..want].fill(0);
                break;
            }
            let i = (pos / cb) as usize;
            let (c, run) = if e.contiguous {
                (e.cluster + i as u32, (e.size.div_ceil(cb) as usize).saturating_sub(i))
            } else {
                let Some(&c) = cl.get(i) else { return Err("corrupt exFAT: file is shorter than its size".into()) };
                let mut run = 1;
                while i + run < cl.len() && cl[i + run] == cl[i] + run as u32 {
                    run += 1;
                }
                (c, run)
            };
            let n = ((run as u64 * cb - pos % cb) as usize).min(want - done).min((valid - pos) as usize);
            self.dev.read_at(self.cluster_offset(c) + pos % cb, &mut buf[done..done + n])?;
            done += n;
        }
        Ok(want)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (parent, name) = split(path)?;
        let units = Self::check_name(&name)?;
        let mut dir = self.dir_of(&parent)?;
        let (_, raw) = self.dir_raw(dir.r)?;
        if self.parse(&raw).iter().any(|e| self.name_eq(&e.name, &name)) {
            return Err("already exists".into());
        }
        self.begin()?;
        let r = (|| {
            let c = self.alloc(1)?[0];
            self.write_data(&[c], &[])?;
            self.flush_bitmap()?;
            let set = self.make_set(&units, ATTR_DIR, c, self.cluster_bytes, true, None, false);
            self.insert(&mut dir, &set)
        })();
        self.finish(r)
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let Some((parent, e)) = self.lookup(path)? else { return Err("can't remove the root".into()) };
        if e.is_dir {
            let (_, raw) = self.dir_raw(Self::dir_ref(&e))?;
            if !self.parse(&raw).is_empty() {
                return Err("directory not empty".into());
            }
        }
        self.begin()?;
        let r = (|| {
            let (cl, raw) = self.dir_raw(parent)?;
            self.delete_slots(&cl, e.slot, e.set.len() / 32, &raw)?;
            let oc = self.chain(e.cluster, Some(e.size), e.contiguous)?;
            self.free(&oc);
            Ok(())
        })();
        self.finish(r)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let Some((src_dir, e)) = self.lookup(from)? else { return Err("can't rename the root".into()) };
        let (to_parent, to_name) = split(to)?;
        let units = Self::check_name(&to_name)?;
        let norm = |p: &str| p.split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("/").to_lowercase();
        if e.is_dir && (norm(to) + "/").starts_with(&(norm(from) + "/")) && norm(to) != norm(from) {
            return Err("can't move a folder into itself".into());
        }
        let mut dir = self.dir_of(&to_parent)?;
        let (_, traw) = self.dir_raw(dir.r)?;
        let same_dir = dir.r.first == src_dir.first;
        if let Some(t) = self.parse(&traw).into_iter().find(|t| self.name_eq(&t.name, &to_name)) {
            if !(same_dir && t.slot == e.slot) {
                return Err("already exists".into());
            }
        }
        self.begin()?;
        let r = (|| {
            let set = self.make_set(&units, le16(&e.set, 4), e.cluster, e.size, e.contiguous, Some(&e.set), true);
            // keep the stream's own flags, ValidDataLength and size exactly
            let mut set = set;
            set[32..64].copy_from_slice(&e.set[32..64]);
            set[35] = units.len() as u8;
            let h = self.name_hash(&units);
            put16(&mut set, 36, h);
            let sum = set_checksum(&set);
            put16(&mut set, 2, sum);
            let old_count = e.set.len() / 32;
            if same_dir && set.len() / 32 <= old_count {
                let (cl, raw) = self.dir_raw(src_dir)?;
                self.put_set(&cl, e.slot, &set)?;
                let extra = old_count - set.len() / 32;
                if extra > 0 {
                    self.delete_slots(&cl, e.slot + set.len() / 32, extra, &raw)?;
                }
                return Ok(());
            }
            self.insert(&mut dir, &set)?;
            // the source directory may be the one that just grew
            let src = if same_dir { dir.r } else { src_dir };
            let (cl, raw) = self.dir_raw(src)?;
            self.delete_slots(&cl, e.slot, old_count, &raw)
        })();
        self.finish(r)
    }
}

// ---------------------------------------------------------------- shrinking

/// Something with clusters of its own, met while walking a volume that shrinks.
struct Owned {
    clusters: Vec<u32>,
    contiguous: bool,
    /// Its entry set: where each 32-byte entry is on the device, and the entries. None = the
    /// root folder (the boot sector points at it).
    set: Option<(Vec<u64>, Vec<u8>)>,
}

impl<D: ByteIo> ExFat<D> {
    /// How far the volume can shrink: (size now, bytes used, smallest size).
    pub fn shrink_info(&mut self) -> Result<(u64, u64, u64), String> {
        let cl = self.chain(self.bitmap_first, Some(self.bitmap_len), false)?;
        let map = self.read_clusters(&cl, Some(self.bitmap_len))?;
        let used = (0..self.clusters).filter(|&i| map[(i / 8) as usize] & (1 << (i % 8)) != 0).count() as u64;
        let cb = self.cluster_bytes;
        let least = (used + used / 50 + 8).min(self.clusters as u64);
        // (Windows wants at least 1 MiB of volume)
        Ok((self.heap_offset + self.clusters as u64 * cb, self.heap_offset + used * cb, (self.heap_offset + least * cb).max(4 << 20)))
    }

    /// Everything on the volume that has clusters: the root folder, the allocation bitmap, the
    /// up-case table, every folder and file.
    fn owned(&mut self) -> Result<Vec<Owned>, String> {
        let damaged = |what: &str| format!("this drive is damaged ({what}); check it in Disk Manager first");
        let mut out = Vec::new();
        let root = self.chain(self.root_cluster, None, false)?;
        out.push(Owned { clusters: root.clone(), contiguous: false, set: None });
        let mut work = vec![root];
        while let Some(cl) = work.pop() {
            let raw = self.read_clusters(&cl, None)?;
            let n = raw.len() / 32;
            let mut i = 0;
            while i < n {
                let t = raw[i * 32];
                if t == 0 {
                    break;
                }
                if t == 0x81 || t == 0x82 {
                    let s = &raw[i * 32..i * 32 + 32];
                    let clusters = self.chain(le32(s, 20), Some(le64(s, 24)), false)?;
                    out.push(Owned { clusters, contiguous: false, set: Some((vec![self.entry_offset(&cl, i * 32)], s.to_vec())) });
                    i += 1;
                    continue;
                }
                let sec = raw[i * 32 + 1] as usize;
                if t != 0x85 || i + 1 + sec > n {
                    if t & 0xC0 == 0x80 && t != 0x83 && t != 0xA0 {
                        return Err(damaged("an unknown entry"));
                    }
                    i += 1;
                    continue;
                }
                let set = raw[i * 32..(i + 1 + sec) * 32].to_vec();
                if sec < 2 || set[32] != 0xC0 || set.chunks(32).any(|e| e[0] == 0xE1) {
                    return Err(damaged("an entry GH.OS.T doesn't know"));
                }
                let (first, len, contiguous) = (le32(&set, 52), le64(&set, 56), set[33] & 0x02 != 0);
                if first != 0 && len != 0 {
                    let clusters = self.chain(first, Some(len), contiguous)?;
                    if clusters.len() as u64 != len.div_ceil(self.cluster_bytes) {
                        return Err(damaged("a file with missing pieces"));
                    }
                    if le16(&set, 4) & ATTR_DIR != 0 {
                        work.push(clusters.clone());
                    }
                    let at = (i..i + 1 + sec).map(|k| self.entry_offset(&cl, k * 32)).collect();
                    out.push(Owned { clusters, contiguous, set: Some((at, set)) });
                }
                i += 1 + sec;
            }
        }
        Ok(out)
    }

    /// Shrink the volume to at most `new_size` bytes; returns its new size. What lies past the
    /// new end is copied into free space first; then entries and chains point at the copies.
    /// `progress` hears (bytes moved, bytes to move).
    pub fn shrink(&mut self, new_size: u64, progress: &mut dyn FnMut(u64, u64)) -> Result<u64, String> {
        if self.read_only {
            return Err(self.refusal.clone().unwrap_or_else(|| "read-only filesystem".into()));
        }
        if !self.pending.is_empty() || self.changes > 0 {
            return Err("files are still being written to this drive".into());
        }
        let keep = (new_size.saturating_sub(self.heap_offset) / self.cluster_bytes).min(u32::MAX as u64 - 16) as u32;
        if keep >= self.clusters {
            return Ok(self.heap_offset + self.clusters as u64 * self.cluster_bytes);
        }
        if self.heap_offset + (keep as u64) * self.cluster_bytes < 1 << 20 {
            return Err("an exFAT volume can't be that small".into());
        }
        let found = self.check(false)?;
        if let Some(p) = found.problems.first() {
            return Err(format!("this drive has errors ({p}); check and repair it in Disk Manager first"));
        }
        self.begin()?;
        let r = self.shrink_inner(keep, progress);
        self.finish(r)?;
        Ok(self.heap_offset + self.clusters as u64 * self.cluster_bytes)
    }

    fn shrink_inner(&mut self, keep: u32, progress: &mut dyn FnMut(u64, u64)) -> Result<(), String> {
        let end = keep + 2; // the first cluster that goes
        let cb = self.cluster_bytes;
        let mut all = self.owned()?;
        let total: u64 = all.iter().map(|o| o.clusters.iter().filter(|&&c| c >= end).count() as u64).sum::<u64>() * cb;
        let free_below = (2..end).filter(|&c| self.is_free(c)).count() as u64;
        if free_below * cb < total {
            return Err("not enough free space to move the files at its end".into());
        }
        // ---- 1: copy, and note each cluster's new place
        let mut to: BTreeMap<u32, u32> = BTreeMap::new();
        let mut old: Vec<u32> = Vec::new();
        let mut done = 0u64;
        // big things first: they are likeliest to find a stretch that keeps them in one piece
        let mut order: Vec<usize> = (0..all.len()).filter(|&i| all[i].clusters.iter().any(|&c| c >= end)).collect();
        order.sort_by_key(|&i| core::cmp::Reverse(all[i].clusters.len()));
        let mut from = 2u32;
        for &i in &order {
            let tail: Vec<usize> = (0..all[i].clusters.len()).filter(|&k| all[i].clusters[k] >= end).collect();
            let new = self.free_below(end, tail.len(), &mut from)?;
            let before = all[i].clusters.clone();
            let mut k = 0;
            while k < tail.len() {
                let mut n = 1;
                while (n as u64) < ((1 << 20) / cb).max(1) && k + n < tail.len() && before[tail[k + n]] == before[tail[k]] + n as u32 && new[k + n] == new[k] + n as u32 {
                    n += 1;
                }
                let mut buf = vec![0u8; n * cb as usize];
                self.dev.read_at(self.cluster_offset(before[tail[k]]), &mut buf)?;
                self.put(self.cluster_offset(new[k]), &buf)?;
                k += n;
                done += n as u64 * cb;
                progress(done, total);
            }
            for (k, &at) in tail.iter().enumerate() {
                to.insert(before[at], new[k]);
                old.push(before[at]);
                all[i].clusters[at] = new[k];
            }
        }
        // entries inside folders that moved are changed in the copy
        let heap = self.heap_offset;
        let moved_to = |at: u64| -> u64 {
            let c = ((at - heap) / cb) as u32 + 2;
            heap + (to.get(&c).copied().unwrap_or(c) as u64 - 2) * cb + (at - heap) % cb
        };
        let copies: alloc::collections::BTreeSet<u32> = to.values().copied().collect();
        // ---- 2: chains of what moved: the new clusters' own links first, then the whole chain
        for &i in &order {
            let o = &mut all[i];
            let cl = o.clusters.clone();
            o.contiguous = o.contiguous && Self::is_run(&cl);
            if o.contiguous {
                continue;
            }
            self.link_new(&cl, &copies)?;
        }
        self.flush_bitmap()?;
        self.dev.flush()?;
        for &i in &order {
            if !all[i].contiguous {
                let cl = all[i].clusters.clone();
                self.link(&cl)?;
            }
        }
        // the bitmap covers fewer clusters now: its file loses what it doesn't need
        let new_len = (keep as u64).div_ceil(8);
        for i in 0..all.len() {
            let is_bitmap = all[i].set.as_ref().is_some_and(|(_, s)| s[0] == 0x81);
            if !is_bitmap && !order.contains(&i) {
                continue;
            }
            let first = all[i].clusters.first().copied().unwrap_or(0);
            let contiguous = all[i].contiguous;
            match &mut all[i].set {
                None => self.root_cluster = first,
                Some((at, s)) => {
                    if s[0] == 0x81 || s[0] == 0x82 {
                        s[20..24].copy_from_slice(&first.to_le_bytes());
                        if s[0] == 0x81 {
                            put64(s, 24, new_len);
                        }
                    } else {
                        s[33] = s[33] & !0x02 | if contiguous { 0x02 } else { 0 };
                        put32(s, 52, first);
                        let sum = set_checksum(s);
                        put16(s, 2, sum);
                    }
                    let (at, s) = (at.clone(), s.clone());
                    for (k, &a) in at.iter().enumerate() {
                        self.put(moved_to(a), &s[k * 32..k * 32 + 32])?;
                    }
                }
            }
            if is_bitmap {
                // from here on the bitmap is written where it is now, at its new length
                let n = new_len.div_ceil(cb) as usize;
                let extra = all[i].clusters.split_off(n);
                self.bitmap_first = first;
                self.bitmap_clusters = all[i].clusters.clone();
                old.extend(extra.iter().filter(|&&c| c < end));
                let cl = self.bitmap_clusters.clone();
                self.link(&cl)?;
            }
        }
        // ---- 3: the clusters that were left are free; the volume gets its new size
        for c in old {
            self.mark(c, false);
        }
        self.bitmap.truncate(new_len as usize);
        if keep % 8 != 0 {
            let last = self.bitmap.len() - 1;
            self.bitmap[last] &= (1 << (keep % 8)) - 1;
        }
        self.bitmap_len = new_len;
        self.clusters = keep;
        self.used = (0..keep).filter(|&i| self.bitmap[(i / 8) as usize] & (1 << (i % 8)) != 0).count() as u32;
        self.bitmap_dirty = Some((0, self.bitmap.len()));
        self.chain_cache = None;
        self.flush_bitmap()?;
        self.dev.flush()?;
        self.write_boot(keep)
    }

    /// Free clusters below `end` for `n` moved ones: a stretch if there is one, else the first
    /// free ones. They're marked used.
    fn free_below(&mut self, end: u32, n: usize, from: &mut u32) -> Result<Vec<u32>, String> {
        let mut run = 0usize;
        let mut c = 2;
        let mut found = None;
        while c < end && n > 1 {
            run = if self.is_free(c) { run + 1 } else { 0 };
            if run == n {
                found = Some(c + 1 - n as u32);
                break;
            }
            c += 1;
        }
        let out: Vec<u32> = match found {
            Some(s) => (s..s + n as u32).collect(),
            None => {
                let v: Vec<u32> = (*from..end).filter(|&c| self.is_free(c)).take(n).collect();
                if let Some(&l) = v.last() {
                    *from = l + 1; // everything before it is taken now
                }
                v
            }
        };
        if out.len() < n {
            return Err("not enough free space to move the files at its end".into());
        }
        for &c in &out {
            self.mark(c, true);
        }
        Ok(out)
    }

    /// Write the chain links of the clusters in `cl` that are copies (not live yet).
    fn link_new(&mut self, cl: &[u32], copies: &alloc::collections::BTreeSet<u32>) -> Result<(), String> {
        for (k, c) in cl.iter().enumerate().filter(|(_, c)| copies.contains(c)) {
            let next = cl.get(k + 1).copied().unwrap_or(EOC);
            self.put(self.fat_offset + *c as u64 * 4, &next.to_le_bytes())?;
        }
        Ok(())
    }

    /// Both boot regions with the volume's size and root folder as they are now (the backup
    /// first, so one good copy exists at every moment).
    fn write_boot(&mut self, clusters: u32) -> Result<(), String> {
        let mut b = [0u8; 512];
        self.dev.read_at(0, &mut b)?;
        let bps = 1u64 << b[108];
        let mut region = vec![0u8; 11 * bps as usize];
        self.dev.read_at(0, &mut region)?;
        put64(&mut region, 72, (self.heap_offset + clusters as u64 * self.cluster_bytes) / bps);
        put32(&mut region, 92, clusters);
        put32(&mut region, 96, self.root_cluster);
        let sum = boot_checksum(&region);
        let sums: Vec<u8> = (0..bps / 4).flat_map(|_| sum.to_le_bytes()).collect();
        for base in [12 * bps, 0] {
            let mut r = region.clone();
            if base != 0 {
                // the backup's flags don't track the volume's state
                put16(&mut r, 106, 0);
            }
            self.put(base, &r)?;
            self.put(base + 11 * bps, &sums)?;
            self.dev.flush()?;
        }
        Ok(())
    }
}
