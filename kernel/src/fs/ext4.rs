//! ext2 / ext3 / ext4. Reads all three (extents, block maps, 64-bit, flex_bg, meta_bg; htree
//! folders are read linearly). Writes ext4 (extents) volumes: create, overwrite, mkdir,
//! delete, rename and move, keeping metadata checksums (crc32c) or uninit_bg checksums right.
//! Self-contained like `fat.rs` so host tools can test it.
//!
//! GH.OS.T doesn't replay or write the journal. It only writes a volume Linux unmounted
//! cleanly (nothing waiting in the journal, no errors, no orphans), marks the volume "not
//! clean" while a change is under way, and leaves volumes with features it doesn't write
//! read-only. Adding a name to an indexed (htree) folder turns it into a plain folder, which
//! Linux and e2fsck read the same way.

// Shared with host tools, which use parts the kernel does not.
#![allow(dead_code)]

use super::fat::{ByteIo, Checked};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Wall clock for timestamps: Unix seconds (UTC).
pub type Now = fn() -> u64;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub inode: u32,
}

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn put16(d: &mut [u8], o: usize, v: u16) {
    d[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(d: &mut [u8], o: usize, v: u32) {
    d[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

const fn crc32c_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0x82F6_3B78 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC32C: [u32; 256] = crc32c_table();

/// crc32c as ext4 uses it: no inversion before or after.
fn crc32c(mut crc: u32, d: &[u8]) -> u32 {
    for &b in d {
        crc = CRC32C[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

const fn crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u16;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xA001 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC16: [u16; 256] = crc16_table();

fn crc16(mut crc: u16, d: &[u8]) -> u16 {
    for &b in d {
        crc = (crc >> 8) ^ CRC16[((crc ^ b as u16) & 0xFF) as usize];
    }
    crc
}

// feature bits
const COMPAT_JOURNAL: u32 = 0x4;
const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_RECOVER: u32 = 0x4;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_CSUM_SEED: u32 = 0x2000;
const RO_SPARSE_SUPER: u32 = 0x1;
const RO_GDT_CSUM: u32 = 0x10;
const RO_DIR_NLINK: u32 = 0x20;
const RO_METADATA_CSUM: u32 = 0x400;
const COMPAT_ORPHAN_FILE: u32 = 0x1000;
/// The orphan file may list inodes (set while Linux has the volume mounted).
const RO_ORPHAN_PRESENT: u32 = 0x10000;
/// incompat features GH.OS.T writes around: filetype, extents, flex_bg, 64bit, meta_bg,
/// csum_seed, largedir (the rest stay read-only).
const INCOMPAT_WRITABLE: u32 = 0x2 | 0x10 | 0x40 | 0x80 | 0x200 | 0x2000 | 0x4000;
/// ro_compat: sparse_super, large_file, btree_dir, huge_file, gdt_csum, dir_nlink,
/// extra_isize, metadata_csum, project.
const RO_WRITABLE: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x400 | 0x2000;

// inode flags
const FL_INDEX: u32 = 0x1000;
const FL_HUGE_FILE: u32 = 0x40000;
const FL_EXTENTS: u32 = 0x80000;
const FL_INLINE: u32 = 0x1000_0000;

// group descriptor flags
const BG_INODE_UNINIT: u16 = 0x1;
const BG_BLOCK_UNINIT: u16 = 0x2;

const S_IFDIR: u16 = 0x4000;
const S_IFREG: u16 = 0x8000;
const S_IFLNK: u16 = 0xA000;
const MAX_FILE: u64 = 1 << 31;
const EXT_MAX_LEN: u64 = 32768;
const JBD2_MAGIC: u32 = 0xC03B_3998;
/// Journal features GH.OS.T replays: revoke, 64-bit, async commit, checksums v2 and v3 (not fast
/// commits).
const JBD2_INCOMPAT_KNOWN: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10;

#[derive(Clone)]
struct Inode {
    ino: u32,
    raw: Vec<u8>,
}

impl Inode {
    fn mode(&self) -> u16 {
        le16(&self.raw, 0)
    }
    fn is_dir(&self) -> bool {
        self.mode() & 0xF000 == S_IFDIR
    }
    fn size(&self) -> u64 {
        le32(&self.raw, 4) as u64 | (le32(&self.raw, 108) as u64) << 32
    }
    fn set_size(&mut self, s: u64) {
        put32(&mut self.raw, 4, s as u32);
        put32(&mut self.raw, 108, (s >> 32) as u32);
    }
    fn extra(&self) -> usize {
        if self.raw.len() > 128 { le16(&self.raw, 0x80) as usize } else { 0 }
    }
    fn mtime(&self) -> u64 {
        let base = le32(&self.raw, 16) as u64;
        if self.extra() >= 12 { base + (((le32(&self.raw, 0x88) & 3) as u64) << 32) } else { base }
    }
    fn flags(&self) -> u32 {
        le32(&self.raw, 32)
    }
    fn set_flags(&mut self, f: u32) {
        put32(&mut self.raw, 32, f);
    }
    fn links(&self) -> u16 {
        le16(&self.raw, 26)
    }
    fn set_links(&mut self, n: u16) {
        put16(&mut self.raw, 26, n);
    }
    fn generation(&self) -> u32 {
        le32(&self.raw, 100)
    }
    fn iblock(&self) -> &[u8] {
        &self.raw[40..100]
    }
    fn set_blocks(&mut self, sectors: u64) {
        put32(&mut self.raw, 28, sectors as u32);
        put16(&mut self.raw, 0x74, (sectors >> 32) as u16);
    }
    fn file_acl(&self) -> u64 {
        le32(&self.raw, 104) as u64 | (le16(&self.raw, 0x76) as u64) << 32
    }
    /// ctime and mtime (and atime) to now.
    fn touch(&mut self, now: u64) {
        for o in [8, 12, 16] {
            put32(&mut self.raw, o, now as u32);
        }
        let epoch = ((now >> 32) & 3) as u32;
        for (o, need) in [(0x84, 8), (0x88, 12), (0x8C, 16)] {
            if self.extra() >= need {
                put32(&mut self.raw, o, epoch);
            }
        }
    }
}

/// One extent: `len` blocks of the file from `logical`, stored from `phys`.
#[derive(Clone, Copy, Debug)]
struct Ext {
    logical: u32,
    phys: u64,
    len: u16,
    unwritten: bool,
}

pub struct Ext4<D: ByteIo> {
    dev: D,
    sb: Vec<u8>,
    bs: u64,
    groups: u32,
    bpg: u32,
    ipg: u32,
    inode_size: u64,
    desc_size: u64,
    first_data: u64,
    blocks_count: u64,
    itb_per_group: u64,
    gd: Vec<Vec<u8>>,
    gd_dirty: BTreeSet<u32>,
    bb: BTreeMap<u32, Vec<u8>>,
    ib: BTreeMap<u32, Vec<u8>>,
    bitmaps_dirty: BTreeSet<(bool, u32)>,
    csum: bool,
    gdt_csum: bool,
    seed: u32,
    free_blocks: u64,
    free_inodes: u64,
    next_gen: u32,
    now: Now,
    pub label: String,
    pub version: &'static str,
    refusal: Option<String>,
    pub read_only: bool,
    broken: bool,
    /// Changes under way (files being written in pieces count until closed).
    changes: u32,
    /// Files being written in pieces: handle -> (path, block runs, size).
    pending: BTreeMap<u64, (String, Vec<(u64, u64)>, u64)>,
    next_handle: u64,
    /// The last file mapped for ranged reads: (inode, generation, extents).
    map_cache: Option<(u32, u32, Vec<(u64, u64, u64)>)>,
}

fn split(path: &str) -> Result<(String, String), String> {
    let p = path.trim_end_matches('/');
    match p.rsplit_once('/') {
        Some((parent, name)) if !name.is_empty() => Ok((parent.to_string(), name.to_string())),
        None if !p.is_empty() => Ok((String::new(), p.to_string())),
        _ => Err("invalid name".into()),
    }
}

fn rec_size(name_len: usize) -> usize {
    (8 + name_len + 3) & !3
}

impl<D: ByteIo> Ext4<D> {
    /// Open read-only; `set_read_only(false)` asks for write access.
    pub fn open(mut dev: D, now: Now) -> Result<Self, String> {
        let mut sb = vec![0u8; 1024];
        dev.read_at(1024, &mut sb)?;
        if le16(&sb, 56) != 0xEF53 {
            return Err("not an ext2/3/4 volume".into());
        }
        let log = le32(&sb, 24);
        if log > 6 {
            return Err("unsupported ext block size".into());
        }
        let bs = 1024u64 << log;
        let rev = le32(&sb, 76);
        let inode_size = if rev >= 1 { le16(&sb, 88) as u64 } else { 128 };
        let compat = le32(&sb, 92);
        let incompat = le32(&sb, 96);
        let ro = le32(&sb, 100);
        let desc_size = if incompat & INCOMPAT_64BIT != 0 { (le16(&sb, 254) as u64).max(32) } else { 32 };
        let blocks_count = le32(&sb, 4) as u64 | if incompat & INCOMPAT_64BIT != 0 { (le32(&sb, 336) as u64) << 32 } else { 0 };
        let first_data = le32(&sb, 20) as u64;
        let bpg = le32(&sb, 32);
        let ipg = le32(&sb, 40);
        if bpg == 0 || ipg == 0 || inode_size < 128 || desc_size > bs || blocks_count <= first_data {
            return Err("corrupt ext superblock".into());
        }
        let groups = (blocks_count - first_data).div_ceil(bpg as u64) as u32;
        let name_end = sb[120..136].iter().position(|&b| b == 0).unwrap_or(16);
        let version = if incompat & (INCOMPAT_EXTENTS | INCOMPAT_64BIT | 0x200) != 0 {
            "ext4"
        } else if compat & COMPAT_JOURNAL != 0 {
            "ext3"
        } else {
            "ext2"
        };
        let csum = ro & RO_METADATA_CSUM != 0;
        let seed = if incompat & INCOMPAT_CSUM_SEED != 0 { le32(&sb, 0x270) } else { crc32c(!0, &sb[104..120]) };
        let mut fs = Ext4 {
            dev,
            bs,
            groups,
            bpg,
            ipg,
            inode_size,
            desc_size,
            first_data,
            blocks_count,
            itb_per_group: (ipg as u64 * inode_size).div_ceil(bs),
            gd: Vec::new(),
            gd_dirty: BTreeSet::new(),
            bb: BTreeMap::new(),
            ib: BTreeMap::new(),
            bitmaps_dirty: BTreeSet::new(),
            csum,
            gdt_csum: ro & RO_GDT_CSUM != 0,
            seed,
            free_blocks: 0,
            free_inodes: 0,
            next_gen: 0,
            now,
            label: String::from_utf8_lossy(&sb[120..120 + name_end]).into_owned(),
            version,
            refusal: None,
            read_only: true,
            broken: false,
            changes: 0,
            pending: BTreeMap::new(),
            next_handle: 1,
            map_cache: None,
            sb,
        };
        // every group descriptor, kept in memory
        let mut gd = Vec::with_capacity(groups as usize);
        let per_block = bs / desc_size;
        let mut g = 0u32;
        while g < groups {
            let n = (per_block as u32).min(groups - g);
            let mut buf = vec![0u8; (n as u64 * desc_size) as usize];
            fs.dev.read_at(fs.gd_offset(g), &mut buf)?;
            for k in 0..n as usize {
                gd.push(buf[k * desc_size as usize..(k + 1) * desc_size as usize].to_vec());
            }
            g += n;
        }
        fs.gd = gd;
        fs.refusal = fs.check_writable();
        Ok(fs)
    }

    /// Why this volume may only be read (None = writing is allowed).
    fn check_writable(&mut self) -> Option<String> {
        let incompat = le32(&self.sb, 96);
        let ro = le32(&self.sb, 100);
        let state = le16(&self.sb, 58);
        if incompat & INCOMPAT_RECOVER != 0 || self.journal_has_changes() {
            return Some("Linux didn't shut down cleanly: its journal still has changes to replay. Start Linux once (or run e2fsck), then GH.OS.T can write to this drive.".into());
        }
        if state & 1 == 0 || state & 2 != 0 || le32(&self.sb, 232) != 0 || ro & 0x10000 != 0 {
            return Some("This drive has errors or unfinished deletes from Linux. Run e2fsck on it, then GH.OS.T can write to it.".into());
        }
        if incompat & INCOMPAT_EXTENTS == 0 {
            return Some(format!("GH.OS.T writes ext4; this volume is {} (read-only).", self.version));
        }
        let names_in = [(0x1, "compression"), (0x8, "an external journal"), (0x100, "multi-mount protection"), (0x400, "large extended attributes"), (0x1000, "dirdata"), (0x8000, "inline data"), (0x10000, "encryption"), (0x20000, "case-insensitive folders")];
        let names_ro = [(0x80, "snapshots"), (0x100, "quotas"), (0x200, "bigalloc"), (0x800, "replicas"), (0x1000, "the read-only flag"), (0x4000, "shared blocks"), (0x8000, "verity")];
        if incompat & !INCOMPAT_WRITABLE != 0 || ro & !RO_WRITABLE != 0 {
            let what: Vec<&str> = names_in.iter().filter(|(b, _)| incompat & b != 0).chain(names_ro.iter().filter(|(b, _)| ro & b != 0)).map(|(_, n)| *n).collect();
            let what = if what.is_empty() { "features GH.OS.T doesn't know".to_string() } else { what.join(", ") };
            return Some(format!("This ext4 volume uses {what}, which GH.OS.T reads but doesn't write."));
        }
        if incompat & INCOMPAT_FILETYPE == 0 || le32(&self.sb, 76) < 1 {
            return Some("This ext volume's format is too old for GH.OS.T to write.".into());
        }
        None
    }

    /// The journal superblock says there are transactions waiting to be replayed.
    fn journal_has_changes(&mut self) -> bool {
        if le32(&self.sb, 92) & COMPAT_JOURNAL == 0 {
            return false;
        }
        let jino = le32(&self.sb, 224);
        if jino == 0 {
            return true; // external journal: can't check it
        }
        let Ok(j) = self.inode(jino) else { return true };
        let Ok(first) = self.first_block(&j) else { return true };
        let mut b = [0u8; 32];
        if first == 0 || self.dev.read_at(first * self.bs, &mut b).is_err() {
            return true;
        }
        let be = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        be(0) != 0xC03B_3998 || be(28) != 0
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

    // ------------------------------------------------------------ geometry

    fn has_super(&self, g: u32) -> bool {
        if g == 0 {
            return true;
        }
        if le32(&self.sb, 92) & COMPAT_SPARSE_SUPER2 != 0 {
            return g == le32(&self.sb, 0x24C) || g == le32(&self.sb, 0x250);
        }
        if le32(&self.sb, 100) & RO_SPARSE_SUPER == 0 || g == 1 {
            return true;
        }
        for b in [3u64, 5, 7] {
            let mut p = b;
            while p < g as u64 {
                p *= b;
            }
            if p == g as u64 {
                return true;
            }
        }
        false
    }

    fn group_first(&self, g: u32) -> u64 {
        self.first_data + g as u64 * self.bpg as u64
    }

    fn blocks_in_group(&self, g: u32) -> u64 {
        (self.blocks_count - self.group_first(g)).min(self.bpg as u64)
    }

    fn gd_offset(&self, g: u32) -> u64 {
        let per_block = self.bs / self.desc_size;
        let nr = g as u64 / per_block;
        let meta_bg = le32(&self.sb, 96) & INCOMPAT_META_BG != 0;
        let blk = if !meta_bg || nr < le32(&self.sb, 260) as u64 {
            self.first_data + 1 + nr
        } else {
            let bg = (nr * per_block) as u32;
            self.group_first(bg) + self.has_super(bg) as u64
        };
        blk * self.bs + (g as u64 % per_block) * self.desc_size
    }

    /// Blocks at the start of a group taken by the superblock copy and descriptor tables.
    fn base_meta_blocks(&self, g: u32) -> u64 {
        let per_block = self.bs / self.desc_size;
        let meta_bg = le32(&self.sb, 96) & INCOMPAT_META_BG != 0;
        let first_meta_bg = le32(&self.sb, 260) as u64;
        let has = self.has_super(g) as u64;
        if !meta_bg || (g as u64) < first_meta_bg * per_block {
            if has == 0 {
                return 0;
            }
            let gdb = if meta_bg { first_meta_bg } else { (self.groups as u64).div_ceil(per_block) };
            has + gdb + le16(&self.sb, 206) as u64
        } else {
            let r = g as u64 % per_block;
            has + (r == 0 || r == 1 || r == per_block - 1) as u64
        }
    }

    fn gd_get(&self, g: u32, lo: usize, hi: usize, w: usize) -> u64 {
        let d = &self.gd[g as usize];
        let get = |o: usize| if w == 4 { le32(d, o) as u64 } else { le16(d, o) as u64 };
        let v = get(lo);
        if self.desc_size >= 64 { v | get(hi) << (w * 8) } else { v }
    }

    fn gd_set(&mut self, g: u32, lo: usize, hi: usize, w: usize, v: u64) {
        let big = self.desc_size >= 64;
        let d = &mut self.gd[g as usize];
        if w == 4 {
            put32(d, lo, v as u32);
            if big {
                put32(d, hi, (v >> 32) as u32);
            }
        } else {
            put16(d, lo, v as u16);
            if big {
                put16(d, hi, (v >> 16) as u16);
            }
        }
        self.gd_dirty.insert(g);
    }

    fn bb_loc(&self, g: u32) -> u64 {
        self.gd_get(g, 0x00, 0x20, 4)
    }
    fn ib_loc(&self, g: u32) -> u64 {
        self.gd_get(g, 0x04, 0x24, 4)
    }
    fn it_loc(&self, g: u32) -> u64 {
        self.gd_get(g, 0x08, 0x28, 4)
    }
    fn gd_flags(&self, g: u32) -> u16 {
        le16(&self.gd[g as usize], 0x12)
    }
    fn set_gd_flags(&mut self, g: u32, f: u16) {
        put16(&mut self.gd[g as usize], 0x12, f);
        self.gd_dirty.insert(g);
    }

    // ------------------------------------------------------------ inodes and blocks (read)

    fn read_block(&mut self, b: u64, buf: &mut [u8]) -> Result<(), String> {
        if b >= self.blocks_count {
            return Err("corrupt ext: block number past the end".into());
        }
        self.dev.read_at(b * self.bs, buf)
    }

    fn inode_offset(&self, ino: u32) -> Result<u64, String> {
        if ino == 0 || ino as u64 > self.groups as u64 * self.ipg as u64 {
            return Err("bad inode".into());
        }
        let g = (ino - 1) / self.ipg;
        let i = (ino - 1) % self.ipg;
        Ok(self.it_loc(g) * self.bs + i as u64 * self.inode_size)
    }

    fn inode(&mut self, ino: u32) -> Result<Inode, String> {
        let off = self.inode_offset(ino)?;
        let mut raw = vec![0u8; self.inode_size as usize];
        self.dev.read_at(off, &mut raw)?;
        Ok(Inode { ino, raw })
    }

    /// Physical block for each logical block of the file (0 = hole / unwritten).
    fn block_map(&mut self, ino: &Inode) -> Result<Vec<u64>, String> {
        let nblocks = ino.size().div_ceil(self.bs) as usize;
        let mut map = vec![0u64; nblocks];
        if ino.flags() & FL_EXTENTS != 0 {
            let mut exts = Vec::new();
            self.walk_extents(ino.iblock(), &mut exts, None, 0)?;
            for e in exts {
                for k in 0..e.len as usize {
                    if let Some(m) = map.get_mut(e.logical as usize + k) {
                        *m = if e.unwritten { 0 } else { e.phys + k as u64 };
                    }
                }
            }
        } else {
            let mut pos = 0usize;
            for i in 0..12 {
                if pos < nblocks {
                    map[pos] = le32(ino.iblock(), i * 4) as u64;
                }
                pos += 1;
            }
            for (k, depth) in [(12, 1), (13, 2), (14, 3)] {
                if pos >= nblocks {
                    break;
                }
                let b = le32(ino.iblock(), k * 4) as u64;
                self.walk_indirect(b, depth, &mut map, &mut pos, None)?;
            }
        }
        Ok(map)
    }

    /// The first data block of a file (for the journal superblock).
    fn first_block(&mut self, ino: &Inode) -> Result<u64, String> {
        if ino.flags() & FL_EXTENTS != 0 {
            let mut exts = Vec::new();
            self.walk_extents(ino.iblock(), &mut exts, None, 0)?;
            Ok(exts.iter().find(|e| e.logical == 0).map(|e| e.phys).unwrap_or(0))
        } else {
            Ok(le32(ino.iblock(), 0) as u64)
        }
    }

    fn walk_indirect(&mut self, b: u64, depth: u32, map: &mut [u64], pos: &mut usize, mut meta: Option<&mut Vec<u64>>) -> Result<(), String> {
        let per = (self.bs / 4) as usize;
        if b == 0 {
            *pos += per.pow(depth);
            return Ok(());
        }
        if let Some(m) = meta.as_deref_mut() {
            m.push(b);
        }
        let mut buf = vec![0u8; self.bs as usize];
        self.read_block(b, &mut buf)?;
        for i in 0..per {
            if *pos >= map.len() {
                return Ok(());
            }
            let child = le32(&buf, i * 4) as u64;
            if depth == 1 {
                map[*pos] = child;
                *pos += 1;
            } else {
                self.walk_indirect(child, depth - 1, map, pos, meta.as_deref_mut())?;
            }
        }
        Ok(())
    }

    /// Every extent of a tree; `meta` collects the tree's own blocks.
    fn walk_extents(&mut self, node: &[u8], out: &mut Vec<Ext>, mut meta: Option<&mut Vec<u64>>, level: u32) -> Result<(), String> {
        if le16(node, 0) != 0xF30A || level > 8 {
            return Err("corrupt extent tree".into());
        }
        let entries = le16(node, 2) as usize;
        let depth = le16(node, 6);
        if 12 + entries * 12 > node.len() {
            return Err("corrupt extent tree".into());
        }
        for i in 0..entries {
            let e = &node[12 + i * 12..24 + i * 12];
            if depth == 0 {
                let mut len = le16(e, 4);
                let unwritten = len > 32768;
                if unwritten {
                    len -= 32768;
                }
                out.push(Ext { logical: le32(e, 0), phys: (le16(e, 6) as u64) << 32 | le32(e, 8) as u64, len, unwritten });
            } else {
                let leaf = (le16(e, 8) as u64) << 32 | le32(e, 4) as u64;
                if let Some(m) = meta.as_deref_mut() {
                    m.push(leaf);
                }
                let mut buf = vec![0u8; self.bs as usize];
                self.read_block(leaf, &mut buf)?;
                self.walk_extents(&buf, out, meta.as_deref_mut(), level + 1)?;
            }
        }
        Ok(())
    }

    fn data(&mut self, ino: &Inode, max: u64) -> Result<Vec<u8>, String> {
        let size = ino.size();
        if ino.flags() & FL_INLINE != 0 || (ino.mode() & 0xF000 == S_IFLNK && size < 60 && ino.flags() & FL_EXTENTS == 0) {
            // inline data / fast symlink
            return Ok(ino.iblock()[..size.min(60).min(max) as usize].to_vec());
        }
        let size = size.min(max);
        if size > MAX_FILE {
            return Err("file too large to open in one piece yet".into());
        }
        let mut probe = ino.clone();
        probe.set_size(size);
        let map = self.block_map(&probe)?;
        let mut out = vec![0u8; size as usize];
        let bs = self.bs as usize;
        let mut i = 0;
        while i < map.len() {
            if map[i] == 0 {
                i += 1;
                continue;
            }
            let mut run = 1;
            while i + run < map.len() && map[i + run] == map[i] + run as u64 && run < 256 {
                run += 1;
            }
            let start = i * bs;
            if start >= out.len() {
                break;
            }
            let end = ((i + run) * bs).min(out.len());
            let mut buf = vec![0u8; run * bs];
            self.read_block(map[i], &mut buf)?;
            out[start..end].copy_from_slice(&buf[..end - start]);
            i += run;
        }
        Ok(out)
    }

    fn rec_len(&self, raw: u16) -> usize {
        if self.bs >= 65536 && (raw == 0 || raw == 65535) { self.bs as usize } else { raw as usize }
    }

    fn rec_len_raw(&self, len: usize) -> u16 {
        if len >= 65536 { 65535 } else { len as u16 }
    }

    /// (name, inode, is_dir) for every entry but "." and "..".
    fn dir_entries(&mut self, ino: u32) -> Result<Vec<(String, u32, bool)>, String> {
        let inode = self.inode(ino)?;
        if !inode.is_dir() {
            return Err("not a directory".into());
        }
        let data = self.data(&inode, u64::MAX)?;
        let mut out = Vec::new();
        for blk in data.chunks(self.bs as usize) {
            let mut p = 0;
            while p + 8 <= blk.len() {
                let child = le32(blk, p);
                let rec = self.rec_len(le16(blk, p + 4));
                let nlen = blk[p + 6] as usize;
                if rec < 8 {
                    break;
                }
                if child != 0 && nlen > 0 && p + 8 + nlen <= blk.len() {
                    let name = String::from_utf8_lossy(&blk[p + 8..p + 8 + nlen]).into_owned();
                    if name != "." && name != ".." {
                        out.push((name, child, blk[p + 7] == 2));
                    }
                }
                p += rec;
            }
        }
        Ok(out)
    }

    fn lookup(&mut self, path: &str) -> Result<u32, String> {
        let mut ino = 2;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let list = self.dir_entries(ino)?;
            ino = list.into_iter().find(|(n, _, _)| n == part).map(|(_, i, _)| i).ok_or_else(|| "not found".to_string())?;
        }
        Ok(ino)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = self.lookup(path)?;
        let mut out = Vec::new();
        for (name, ino, _) in self.dir_entries(dir)? {
            if let Ok(i) = self.inode(ino) {
                out.push(Entry { name, is_dir: i.is_dir(), size: i.size(), mtime: i.mtime(), inode: ino });
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        let name = path.rsplit('/').next().unwrap_or("").to_string();
        Ok(Entry { name, is_dir: i.is_dir(), size: i.size(), mtime: i.mtime(), inode: ino })
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        if i.is_dir() {
            return Err("is a directory".into());
        }
        self.data(&i, u64::MAX)
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        if i.is_dir() {
            return Err("is a directory".into());
        }
        self.data(&i, max as u64)
    }

    /// Read the superblock and group descriptors again and forget cached bitmaps (after the
    /// journal changed blocks under us).
    fn reload(&mut self) -> Result<(), String> {
        let mut sb = vec![0u8; 1024];
        self.dev.read_at(1024, &mut sb)?;
        if le16(&sb, 56) != 0xEF53 {
            return Err("the superblock is damaged".into());
        }
        self.sb = sb;
        let per_block = self.bs / self.desc_size;
        let mut gd = Vec::with_capacity(self.groups as usize);
        let mut g = 0u32;
        while g < self.groups {
            let n = (per_block as u32).min(self.groups - g);
            let mut buf = vec![0u8; (n as u64 * self.desc_size) as usize];
            self.dev.read_at(self.gd_offset(g), &mut buf)?;
            for k in 0..n as usize {
                gd.push(buf[k * self.desc_size as usize..(k + 1) * self.desc_size as usize].to_vec());
            }
            g += n;
        }
        self.gd = gd;
        self.gd_dirty.clear();
        self.bb.clear();
        self.ib.clear();
        self.bitmaps_dirty.clear();
        self.map_cache = None;
        self.refusal = self.check_writable();
        Ok(())
    }

    // ------------------------------------------------------------ the journal

    /// Block `p` of the journal.
    fn jblock(&mut self, map: &[u64], p: u32, buf: &mut [u8]) -> Result<(), String> {
        let b = *map.get(p as usize).ok_or("the journal is damaged (block past its end)")?;
        self.read_block(b, buf)
    }

    /// Replay what Linux's journal holds, as Linux does when it mounts a drive it couldn't
    /// unmount: committed transactions are copied to their places (revoked blocks skipped), then
    /// the journal is marked empty and the volume no longer needs recovery. With `dry`, only
    /// counts the transactions waiting.
    fn replay_journal(&mut self, dry: bool) -> Result<u32, String> {
        let jino = le32(&self.sb, 224);
        if jino == 0 {
            return Err("This volume's journal is on another device, which GH.OS.T can't replay.".into());
        }
        let j = self.inode(jino)?;
        let map = self.block_map(&j)?;
        let bs = self.bs as usize;
        let be = |d: &[u8], o: usize| u32::from_be_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]]);
        let mut jsb = vec![0u8; bs];
        self.jblock(&map, 0, &mut jsb)?;
        if be(&jsb, 0) != JBD2_MAGIC || !matches!(be(&jsb, 4), 3 | 4) || be(&jsb, 12) as usize != bs {
            return Err("Linux's journal on this drive is damaged. Run e2fsck from Linux.".into());
        }
        let v2 = be(&jsb, 4) == 4;
        let (maxlen, first, seq0, start) = (be(&jsb, 16).min(map.len() as u32), be(&jsb, 20), be(&jsb, 24), be(&jsb, 28));
        let incompat = if v2 { be(&jsb, 40) } else { 0 };
        if start == 0 {
            return Ok(0);
        }
        if incompat & !JBD2_INCOMPAT_KNOWN != 0 {
            return Err("Linux's journal on this drive uses fast commits, which GH.OS.T can't replay. Start Linux with the drive once.".into());
        }
        if first == 0 || first >= maxlen || start < first || start >= maxlen {
            return Err("Linux's journal on this drive is damaged. Run e2fsck from Linux.".into());
        }
        let b64 = incompat & 0x2 != 0;
        let (csum2, csum3) = (incompat & 0x8 != 0, incompat & 0x10 != 0);
        let tag_bytes = if csum3 { 16 } else { 8 + if b64 { 4 } else { 0 } + if csum2 { 2 } else { 0 } };
        let tail = if csum2 || csum3 { 4 } else { 0 };
        let next = |p: u32| if p + 1 >= maxlen { first } else { p + 1 };
        // a is before b, with sequence numbers wrapping
        let before = |a: u32, b: u32| (a.wrapping_sub(b) as i32) < 0;
        let mut blk = vec![0u8; bs];
        let mut data = vec![0u8; bs];
        let mut end_seq = seq0;
        let mut revoked: BTreeMap<u64, u32> = BTreeMap::new();
        let mut replayed = 0u32;
        // pass 0 finds the last committed transaction, 1 collects revokes, 2 replays
        for pass in 0..3 {
            if pass > 0 && (dry || !before(seq0, end_seq)) {
                break;
            }
            let (mut pos, mut seq) = (start, seq0);
            for _ in 0..maxlen {
                if pass > 0 && !before(seq, end_seq) {
                    break;
                }
                self.jblock(&map, pos, &mut blk)?;
                if be(&blk, 0) != JBD2_MAGIC || be(&blk, 8) != seq {
                    break;
                }
                match be(&blk, 4) {
                    1 => {
                        // a descriptor: the blocks that follow it, and where they belong
                        let mut tags: Vec<(u64, u32)> = Vec::new();
                        let mut off = 12;
                        while off + tag_bytes <= bs - tail {
                            let lo = be(&blk, off) as u64;
                            let flags = if csum3 { be(&blk, off + 4) } else { u16::from_be_bytes([blk[off + 6], blk[off + 7]]) as u32 };
                            let hi = if b64 { be(&blk, off + 8) as u64 } else { 0 };
                            tags.push((lo | hi << 32, flags));
                            off += tag_bytes + if flags & 0x2 == 0 { 16 } else { 0 };
                            if flags & 0x8 != 0 {
                                break;
                            }
                        }
                        for (target, flags) in tags {
                            pos = next(pos);
                            let skip = revoked.get(&target).is_some_and(|&r| !before(r, seq));
                            if pass == 2 && !skip && flags & 0x4 == 0 {
                                self.jblock(&map, pos, &mut data)?;
                                if flags & 0x1 != 0 {
                                    // the block began with the journal's magic number, escaped
                                    data[..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
                                }
                                self.put_block(target, &data)?;
                            }
                        }
                        pos = next(pos);
                    }
                    2 => {
                        seq = seq.wrapping_add(1);
                        if pass == 0 {
                            end_seq = seq;
                            replayed += 1;
                        }
                        pos = next(pos);
                    }
                    5 => {
                        if pass == 1 {
                            let used = (be(&blk, 12) as usize).min(bs - tail);
                            let w = if b64 { 8 } else { 4 };
                            let mut off = 16;
                            while off + w <= used {
                                let b = if b64 { (be(&blk, off) as u64) << 32 | be(&blk, off + 4) as u64 } else { be(&blk, off) as u64 };
                                let e = revoked.entry(b).or_insert(seq);
                                if before(*e, seq) {
                                    *e = seq;
                                }
                                off += w;
                            }
                        }
                        pos = next(pos);
                    }
                    _ => break,
                }
            }
        }
        if dry {
            return Ok(replayed);
        }
        self.dev.flush()?;
        // the journal is empty now, and the next transaction continues the numbering
        jsb[28..32].fill(0);
        jsb[24..28].copy_from_slice(&end_seq.to_be_bytes());
        if v2 && (csum2 || csum3) {
            jsb[0xFC..0x100].fill(0);
            let c = crc32c(!0, &jsb[..1024]);
            jsb[0xFC..0x100].copy_from_slice(&c.to_be_bytes());
        }
        let b0 = map[0];
        self.put(b0 * self.bs, &jsb[..1024])?;
        self.dev.flush()?;
        // the superblock as the journal left it, no longer needing recovery
        self.reload()?;
        let incompat = le32(&self.sb, 96);
        put32(&mut self.sb, 96, incompat & !INCOMPAT_RECOVER);
        self.put_sb_as_is()?;
        Ok(replayed)
    }

    /// Write the superblock as it is in memory (checksum updated), then read everything again.
    fn put_sb_as_is(&mut self) -> Result<(), String> {
        if self.csum {
            let c = crc32c(!0, &self.sb[..0x3FC]);
            put32(&mut self.sb, 0x3FC, c);
        }
        let sb = self.sb.clone();
        self.put(1024, &sb)?;
        self.dev.flush()?;
        self.reload()
    }

    /// Inodes Linux was still deleting or truncating (files open when it stopped): in the old
    /// orphan list, or in the orphan file.
    fn orphans_waiting(&mut self) -> Result<usize, String> {
        let mut n = (le32(&self.sb, 232) != 0) as usize;
        if le32(&self.sb, 92) & COMPAT_ORPHAN_FILE != 0 && le32(&self.sb, 100) & RO_ORPHAN_PRESENT != 0 {
            let ino = le32(&self.sb, 0x280);
            if ino == 0 {
                return Err("the orphan file is missing".into());
            }
            let f = self.inode(ino)?;
            let map = self.block_map(&f)?;
            let mut blk = vec![0u8; self.bs as usize];
            let per = (self.bs as usize - 8) / 4;
            for b in map {
                if b == 0 {
                    continue;
                }
                self.read_block(b, &mut blk)?;
                n += (0..per).filter(|&i| le32(&blk, i * 4) != 0).count();
            }
        }
        Ok(n)
    }

    // ------------------------------------------------------------ checking

    /// Look at the journal and at what Linux recorded about the volume; with `fix`, replay the
    /// journal (so a drive pulled out of a Linux computer can be written again).
    pub fn check(&mut self, fix: bool) -> Result<Checked, String> {
        if self.changes > 0 || !self.pending.is_empty() {
            return Err("files are still being written".into());
        }
        let mut out = Checked::default();
        let needs = le32(&self.sb, 96) & INCOMPAT_RECOVER != 0 || self.journal_has_changes();
        if needs {
            match self.replay_journal(!fix) {
                Ok(n) if fix => out.fixed.push(match n {
                    0 => "Marked as not needing recovery (Linux's journal was empty)".into(),
                    1 => "Replayed 1 unfinished change from Linux's journal".into(),
                    n => format!("Replayed {n} unfinished changes from Linux's journal"),
                }),
                Ok(n) => out.problems.push(match n {
                    0 => "Linux didn't finish with this drive (its journal is empty, so nothing is lost)".into(),
                    1 => "Linux's journal has 1 change that never reached its place".into(),
                    n => format!("Linux's journal has {n} changes that never reached their places"),
                }),
                Err(e) => out.problems.push(e),
            }
        }
        if le16(&self.sb, 58) & 2 != 0 || le32(&self.sb, 0x194) != 0 {
            out.problems.push("Linux recorded errors on this drive. Run e2fsck from Linux to repair them.".into());
        }
        let present = le32(&self.sb, 100) & RO_ORPHAN_PRESENT != 0;
        if le32(&self.sb, 232) != 0 || present {
            match self.orphans_waiting() {
                Ok(0) if fix => {
                    let ro = le32(&self.sb, 100);
                    put32(&mut self.sb, 100, ro & !RO_ORPHAN_PRESENT);
                    self.put_sb_as_is()?;
                    out.fixed.push("Cleared the list of open files Linux left behind (it was empty)".into());
                }
                Ok(0) => out.problems.push("Linux left its list of open files behind (it's empty, so nothing is lost)".into()),
                Ok(_) => out.problems.push("Linux was deleting or shortening files that were still open when it stopped. Start Linux with the drive once (or run e2fsck).".into()),
                Err(e) => out.problems.push(e),
            }
        }
        Ok(out)
    }

    // ------------------------------------------------------------ checksums

    fn inode_seed(&self, ino: u32, generation: u32) -> u32 {
        crc32c(crc32c(self.seed, &ino.to_le_bytes()), &generation.to_le_bytes())
    }

    fn put_inode(&mut self, i: &mut Inode) -> Result<(), String> {
        if self.csum {
            let has_hi = i.extra() >= 4;
            let mut tmp = i.raw.clone();
            put16(&mut tmp, 0x7C, 0);
            if has_hi {
                put16(&mut tmp, 0x82, 0);
            }
            let c = crc32c(self.inode_seed(i.ino, i.generation()), &tmp);
            put16(&mut i.raw, 0x7C, c as u16);
            if has_hi {
                put16(&mut i.raw, 0x82, (c >> 16) as u16);
            }
        }
        let off = self.inode_offset(i.ino)?;
        let raw = i.raw.clone();
        self.put(off, &raw)
    }

    /// A directory leaf block's checksum tail.
    fn seal_dir_block(&self, dir: &Inode, blk: &mut [u8]) {
        if !self.csum {
            return;
        }
        let n = blk.len() - 12;
        blk[n..n + 12].fill(0);
        put16(blk, n + 4, 12);
        blk[n + 7] = 0xDE;
        let c = crc32c(self.inode_seed(dir.ino, dir.generation()), &blk[..n]);
        put32(blk, n + 8, c);
    }

    fn seal_extent_block(&self, owner: &Inode, blk: &mut [u8]) {
        if !self.csum {
            return;
        }
        let end = 12 + 12 * le16(blk, 4) as usize;
        if end + 4 <= blk.len() {
            let c = crc32c(self.inode_seed(owner.ino, owner.generation()), &blk[..end]);
            put32(blk, end, c);
        }
    }

    fn gd_checksum(&self, g: u32) -> u16 {
        let d = &self.gd[g as usize];
        let ds = self.desc_size as usize;
        if self.csum {
            let mut c = crc32c(self.seed, &g.to_le_bytes());
            c = crc32c(c, &d[..0x1E]);
            c = crc32c(c, &[0, 0]);
            if ds > 0x20 {
                c = crc32c(c, &d[0x20..ds]);
            }
            c as u16
        } else if self.gdt_csum {
            let mut c = crc16(0xFFFF, &self.sb[104..120]);
            c = crc16(c, &g.to_le_bytes());
            c = crc16(c, &d[..0x1E]);
            if ds > 0x20 {
                c = crc16(c, &d[0x20..ds]);
            }
            c
        } else {
            0
        }
    }

    // ------------------------------------------------------------ writing: plumbing

    fn put(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        self.dev.write_at(off, data).inspect_err(|_| self.broken = true)
    }

    fn put_block(&mut self, b: u64, data: &[u8]) -> Result<(), String> {
        if b < self.first_data || b >= self.blocks_count {
            self.broken = true;
            return Err("internal error: writing outside the volume".into());
        }
        self.put(b * self.bs, data)
    }

    fn write_sb(&mut self) -> Result<(), String> {
        let fb = self.free_blocks;
        put32(&mut self.sb, 12, fb as u32);
        if le32(&self.sb, 96) & INCOMPAT_64BIT != 0 {
            put32(&mut self.sb, 344, (fb >> 32) as u32);
        }
        put32(&mut self.sb, 16, self.free_inodes as u32);
        put32(&mut self.sb, 48, (self.now)() as u32);
        if self.csum {
            let c = crc32c(!0, &self.sb[..0x3FC]);
            put32(&mut self.sb, 0x3FC, c);
        }
        let sb = self.sb.clone();
        self.put(1024, &sb)
    }

    /// Start a change: the volume is marked not clean until `finish`.
    fn begin(&mut self) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        self.map_cache = None;
        self.changes += 1;
        if self.changes > 1 {
            return Ok(());
        }
        self.broken = false;
        self.free_blocks = (0..self.groups).map(|g| self.gd_get(g, 0x0C, 0x2C, 2)).sum();
        self.free_inodes = (0..self.groups).map(|g| self.gd_get(g, 0x0E, 0x2E, 2)).sum();
        let st = le16(&self.sb, 58);
        put16(&mut self.sb, 58, st & !1);
        self.write_sb()?;
        self.dev.flush()
    }

    /// End a change: bitmaps, descriptors and superblock out, then the volume is clean again.
    fn finish(&mut self, r: Result<(), String>) -> Result<(), String> {
        let tail = (|| {
            for (inode_map, g) in core::mem::take(&mut self.bitmaps_dirty) {
                if inode_map {
                    let bm = self.ib[&g].clone();
                    let c = crc32c(self.seed, &bm[..(self.ipg / 8) as usize]);
                    if self.csum {
                        self.gd_set(g, 0x1A, 0x3A, 2, c as u64);
                    }
                    let loc = self.ib_loc(g);
                    self.put_block(loc, &bm)?;
                } else {
                    let bm = self.bb[&g].clone();
                    let c = crc32c(self.seed, &bm[..(self.bpg / 8) as usize]);
                    if self.csum {
                        self.gd_set(g, 0x18, 0x38, 2, c as u64);
                    }
                    let loc = self.bb_loc(g);
                    self.put_block(loc, &bm)?;
                }
            }
            for g in core::mem::take(&mut self.gd_dirty) {
                let c = self.gd_checksum(g);
                put16(&mut self.gd[g as usize], 0x1E, c);
                let (off, d) = (self.gd_offset(g), self.gd[g as usize].clone());
                self.put(off, &d)?;
            }
            self.dev.flush()?;
            self.changes = self.changes.saturating_sub(1);
            if self.changes == 0 && !self.broken {
                let st = le16(&self.sb, 58);
                put16(&mut self.sb, 58, st | 1);
            }
            self.write_sb()?;
            self.dev.flush()
        })();
        r.and(tail)
    }

    fn load_bb(&mut self, g: u32) -> Result<(), String> {
        if self.bb.contains_key(&g) {
            return Ok(());
        }
        let bs = self.bs as usize;
        let bm = if self.gd_flags(g) & BG_BLOCK_UNINIT != 0 {
            // never written: only the group's own metadata is in use
            let mut bm = vec![0u8; bs];
            let start = self.group_first(g);
            let mut set = |b: u64| {
                if b >= start && b < start + self.blocks_in_group(g) {
                    let i = (b - start) as usize;
                    bm[i / 8] |= 1 << (i % 8);
                }
            };
            for k in 0..self.base_meta_blocks(g) {
                set(start + k);
            }
            set(self.bb_loc(g));
            set(self.ib_loc(g));
            for k in 0..self.itb_per_group {
                set(self.it_loc(g) + k);
            }
            for i in self.blocks_in_group(g) as usize..bs * 8 {
                bm[i / 8] |= 1 << (i % 8);
            }
            bm
        } else {
            let mut bm = vec![0u8; bs];
            let loc = self.bb_loc(g);
            self.read_block(loc, &mut bm)?;
            bm
        };
        self.bb.insert(g, bm);
        Ok(())
    }

    fn load_ib(&mut self, g: u32) -> Result<(), String> {
        if self.ib.contains_key(&g) {
            return Ok(());
        }
        let bs = self.bs as usize;
        let mut bm = vec![0u8; bs];
        if self.gd_flags(g) & BG_INODE_UNINIT != 0 {
            for i in self.ipg as usize..bs * 8 {
                bm[i / 8] |= 1 << (i % 8);
            }
        } else {
            let loc = self.ib_loc(g);
            self.read_block(loc, &mut bm)?;
        }
        self.ib.insert(g, bm);
        Ok(())
    }

    /// Mark blocks [start, start + n) of one group used or free.
    fn mark_blocks(&mut self, start: u64, n: u64, used: bool) -> Result<(), String> {
        let g = ((start - self.first_data) / self.bpg as u64) as u32;
        self.load_bb(g)?;
        let base = self.group_first(g);
        let mut changed = 0u64;
        {
            let bm = self.bb.get_mut(&g).unwrap();
            for b in start..start + n {
                let i = (b - base) as usize;
                let was = bm[i / 8] & (1 << (i % 8)) != 0;
                if was != used {
                    bm[i / 8] ^= 1 << (i % 8);
                    changed += 1;
                }
            }
        }
        if changed == 0 {
            return Ok(());
        }
        let f = self.gd_flags(g);
        if f & BG_BLOCK_UNINIT != 0 {
            self.set_gd_flags(g, f & !BG_BLOCK_UNINIT);
        }
        let free = self.gd_get(g, 0x0C, 0x2C, 2);
        let free = if used { free - changed } else { free + changed };
        self.gd_set(g, 0x0C, 0x2C, 2, free);
        if used {
            self.free_blocks -= changed;
        } else {
            self.free_blocks += changed;
        }
        self.bitmaps_dirty.insert((false, g));
        Ok(())
    }

    /// n blocks, in as few runs as possible, starting the search in group `goal`.
    fn alloc_blocks(&mut self, n: u64, goal: u32) -> Result<Vec<(u64, u64)>, String> {
        if n == 0 {
            return Ok(Vec::new());
        }
        let reserved = le32(&self.sb, 8) as u64 | if le32(&self.sb, 96) & INCOMPAT_64BIT != 0 { (le32(&self.sb, 340) as u64) << 32 } else { 0 };
        if self.free_blocks < n + reserved {
            return Err("disk full".into());
        }
        let goal = goal % self.groups;
        // one run in one group if there is one
        if n <= self.bpg as u64 {
            for k in 0..self.groups {
                let g = (goal + k) % self.groups;
                if self.gd_get(g, 0x0C, 0x2C, 2) < n {
                    continue;
                }
                self.load_bb(g)?;
                if let Some(s) = self.find_run(g, n, true) {
                    let start = self.group_first(g) + s;
                    self.mark_blocks(start, n, true)?;
                    return Ok(vec![(start, n)]);
                }
            }
        }
        let mut out = Vec::new();
        let mut left = n;
        for k in 0..self.groups {
            let g = (goal + k) % self.groups;
            while left > 0 && self.gd_get(g, 0x0C, 0x2C, 2) > 0 {
                self.load_bb(g)?;
                let Some(s) = self.find_run(g, left, false) else { break };
                let len = self.run_len(g, s).min(left);
                let start = self.group_first(g) + s;
                self.mark_blocks(start, len, true)?;
                out.push((start, len));
                left -= len;
            }
            if left == 0 {
                return Ok(out);
            }
        }
        for (s, l) in out {
            self.mark_blocks(s, l, false)?;
        }
        Err("disk full".into())
    }

    fn bit(bm: &[u8], i: u64) -> bool {
        bm[(i / 8) as usize] & (1 << (i % 8)) != 0
    }

    /// Start of the first free run of `n` blocks in a group (or, if `whole` is false, of the
    /// first free block).
    fn find_run(&self, g: u32, n: u64, whole: bool) -> Option<u64> {
        let bm = &self.bb[&g];
        let count = self.blocks_in_group(g);
        let mut i = 0;
        while i < count {
            if i % 8 == 0 && bm[(i / 8) as usize] == 0xFF {
                i += 8;
                continue;
            }
            if !Self::bit(bm, i) {
                if !whole {
                    return Some(i);
                }
                let mut j = i;
                while j < count && j - i < n && !Self::bit(bm, j) {
                    j += 1;
                }
                if j - i >= n {
                    return Some(i);
                }
                i = j;
            }
            i += 1;
        }
        None
    }

    fn run_len(&self, g: u32, s: u64) -> u64 {
        let bm = &self.bb[&g];
        let count = self.blocks_in_group(g);
        let mut j = s;
        while j < count && !Self::bit(bm, j) {
            j += 1;
        }
        j - s
    }

    fn free_blocks_list(&mut self, blocks: &[u64]) -> Result<(), String> {
        let mut v: Vec<u64> = blocks.iter().copied().filter(|&b| b >= self.first_data && b < self.blocks_count).collect();
        v.sort_unstable();
        v.dedup();
        let mut i = 0;
        while i < v.len() {
            let g = (v[i] - self.first_data) / self.bpg as u64;
            let mut j = i;
            while j + 1 < v.len() && v[j + 1] == v[j] + 1 && (v[j + 1] - self.first_data) / self.bpg as u64 == g {
                j += 1;
            }
            self.mark_blocks(v[i], (j - i + 1) as u64, false)?;
            i = j + 1;
        }
        Ok(())
    }

    fn alloc_inode(&mut self, dir: bool, near: u32) -> Result<u32, String> {
        if self.free_inodes == 0 {
            return Err("no free inodes left".into());
        }
        let first_ino = le32(&self.sb, 84).max(11);
        for k in 0..self.groups {
            let g = (near + k) % self.groups;
            if self.gd_get(g, 0x0E, 0x2E, 2) == 0 {
                continue;
            }
            self.load_ib(g)?;
            let found = {
                let bm = &self.ib[&g];
                (0..self.ipg as u64).find(|&i| !Self::bit(bm, i) && g as u64 * self.ipg as u64 + i + 1 >= first_ino as u64)
            };
            let Some(i) = found else { continue };
            self.ib.get_mut(&g).unwrap()[(i / 8) as usize] |= 1 << (i % 8);
            self.bitmaps_dirty.insert((true, g));
            let mut f = self.gd_flags(g);
            if f & BG_INODE_UNINIT != 0 {
                f &= !BG_INODE_UNINIT;
                self.set_gd_flags(g, f);
            }
            if f & BG_BLOCK_UNINIT != 0 {
                // like Linux: a group with inodes in use gets a real block bitmap
                self.load_bb(g)?;
                self.set_gd_flags(g, f & !BG_BLOCK_UNINIT);
                self.bitmaps_dirty.insert((false, g));
            }
            let free = self.gd_get(g, 0x0E, 0x2E, 2);
            self.gd_set(g, 0x0E, 0x2E, 2, free - 1);
            if dir {
                let d = self.gd_get(g, 0x10, 0x30, 2);
                self.gd_set(g, 0x10, 0x30, 2, d + 1);
            }
            if self.csum || self.gdt_csum {
                let unused = self.gd_get(g, 0x1C, 0x32, 2);
                let used_upto = self.ipg as u64 - unused;
                if i >= used_upto {
                    self.gd_set(g, 0x1C, 0x32, 2, self.ipg as u64 - i - 1);
                }
            }
            self.free_inodes -= 1;
            return Ok(g * self.ipg + i as u32 + 1);
        }
        Err("no free inodes left".into())
    }

    fn free_inode(&mut self, ino: u32, dir: bool) -> Result<(), String> {
        let g = (ino - 1) / self.ipg;
        let i = ((ino - 1) % self.ipg) as u64;
        self.load_ib(g)?;
        let bm = self.ib.get_mut(&g).unwrap();
        if bm[(i / 8) as usize] & (1 << (i % 8)) == 0 {
            return Ok(());
        }
        bm[(i / 8) as usize] &= !(1 << (i % 8));
        self.bitmaps_dirty.insert((true, g));
        let free = self.gd_get(g, 0x0E, 0x2E, 2);
        self.gd_set(g, 0x0E, 0x2E, 2, free + 1);
        if dir {
            let d = self.gd_get(g, 0x10, 0x30, 2);
            self.gd_set(g, 0x10, 0x30, 2, d.saturating_sub(1));
        }
        self.free_inodes += 1;
        Ok(())
    }

    // ------------------------------------------------------------ writing: extents

    /// A file's blocks: data, and the tree's own blocks (extent index or indirect blocks).
    fn file_blocks(&mut self, ino: &Inode) -> Result<(Vec<u64>, Vec<u64>), String> {
        let m = ino.mode() & 0xF000;
        if ino.flags() & FL_INLINE != 0 || (m == S_IFLNK && ino.size() < 60 && ino.flags() & FL_EXTENTS == 0) || !(m == S_IFREG || m == S_IFDIR || m == S_IFLNK) {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut meta = Vec::new();
        let mut data = Vec::new();
        if ino.flags() & FL_EXTENTS != 0 {
            let mut exts = Vec::new();
            self.walk_extents(ino.iblock(), &mut exts, Some(&mut meta), 0)?;
            for e in exts {
                data.extend((0..e.len as u64).map(|k| e.phys + k));
            }
        } else {
            let nblocks = ino.size().div_ceil(self.bs) as usize;
            let mut map = vec![0u64; nblocks];
            let mut pos = 0;
            for i in 0..12 {
                if pos < nblocks {
                    map[pos] = le32(ino.iblock(), i * 4) as u64;
                }
                pos += 1;
            }
            for (k, depth) in [(12, 1), (13, 2), (14, 3)] {
                if pos >= nblocks {
                    break;
                }
                let b = le32(ino.iblock(), k * 4) as u64;
                self.walk_indirect(b, depth, &mut map, &mut pos, Some(&mut meta))?;
            }
            data = map.into_iter().filter(|&b| b != 0).collect();
        }
        Ok((data, meta))
    }

    /// Give an inode this extent list: builds the tree (index blocks as needed), sets the
    /// extents flag and i_blocks. Returns the tree blocks it allocated.
    fn set_extents(&mut self, ino: &mut Inode, exts: &[Ext], goal: u32) -> Result<Vec<u64>, String> {
        let per_block = ((self.bs - 12) / 12) as usize;
        let mut level: Vec<[u8; 12]> = exts
            .iter()
            .map(|e| {
                let mut x = [0u8; 12];
                put32(&mut x, 0, e.logical);
                put16(&mut x, 4, e.len + if e.unwritten { 32768 } else { 0 });
                put16(&mut x, 6, (e.phys >> 32) as u16);
                put32(&mut x, 8, e.phys as u32);
                x
            })
            .collect();
        let firsts: Vec<u32> = exts.iter().map(|e| e.logical).collect();
        let mut level_first = firsts;
        let mut depth = 0u16;
        let mut tree = Vec::new();
        while level.len() > 4 {
            let chunks: Vec<(Vec<[u8; 12]>, u32)> = level.chunks(per_block).zip(level_first.chunks(per_block)).map(|(c, f)| (c.to_vec(), f[0])).collect();
            let need = chunks.len() as u64;
            let runs = self.alloc_blocks(need, goal)?;
            let blocks: Vec<u64> = runs.iter().flat_map(|&(s, l)| s..s + l).collect();
            let mut next = Vec::new();
            let mut next_first = Vec::new();
            for ((items, first), &b) in chunks.iter().zip(blocks.iter()) {
                let mut blk = vec![0u8; self.bs as usize];
                put16(&mut blk, 0, 0xF30A);
                put16(&mut blk, 2, items.len() as u16);
                put16(&mut blk, 4, per_block as u16);
                put16(&mut blk, 6, depth);
                for (k, it) in items.iter().enumerate() {
                    blk[12 + k * 12..24 + k * 12].copy_from_slice(it);
                }
                self.seal_extent_block(ino, &mut blk);
                self.put_block(b, &blk)?;
                let mut x = [0u8; 12];
                put32(&mut x, 0, *first);
                put32(&mut x, 4, b as u32);
                put16(&mut x, 8, (b >> 32) as u16);
                next.push(x);
                next_first.push(*first);
                tree.push(b);
            }
            level = next;
            level_first = next_first;
            depth += 1;
        }
        let ib = &mut ino.raw[40..100];
        ib.fill(0);
        put16(ib, 0, 0xF30A);
        put16(ib, 2, level.len() as u16);
        put16(ib, 4, 4);
        put16(ib, 6, depth);
        for (k, it) in level.iter().enumerate() {
            ib[12 + k * 12..24 + k * 12].copy_from_slice(it);
        }
        let data_blocks: u64 = exts.iter().map(|e| e.len as u64).sum();
        let xattr = (ino.file_acl() != 0) as u64;
        let f = ino.flags();
        ino.set_flags((f | FL_EXTENTS) & !(FL_HUGE_FILE | FL_INLINE));
        ino.set_blocks((data_blocks + tree.len() as u64 + xattr) * (self.bs / 512));
        Ok(tree)
    }

    fn runs_to_extents(runs: &[(u64, u64)], mut logical: u32) -> Vec<Ext> {
        let mut out = Vec::new();
        for &(s, l) in runs {
            let mut done = 0;
            while done < l {
                let n = (l - done).min(EXT_MAX_LEN);
                out.push(Ext { logical, phys: s + done, len: n as u16, unwritten: false });
                logical += n as u32;
                done += n;
            }
        }
        out
    }

    fn write_runs(&mut self, runs: &[(u64, u64)], data: &[u8]) -> Result<(), String> {
        let bs = self.bs as usize;
        let mut pos = 0usize;
        for &(s, l) in runs {
            let len = l as usize * bs;
            let end = (pos + len).min(data.len());
            if end > pos {
                self.put_block(s, &data[pos..end])?;
            }
            if pos + len > end {
                // zero the rest of the last block
                let pad = pos + len - end.max(pos);
                let at = s * self.bs + (end.max(pos) - pos) as u64;
                self.put(at, &vec![0u8; pad])?;
            }
            pos += len;
        }
        Ok(())
    }

    // ------------------------------------------------------------ writing: directories

    fn new_inode(&mut self, mode: u16, parent: &Inode, dir: bool) -> Result<Inode, String> {
        let pg = (parent.ino - 1) / self.ipg;
        let ino = self.alloc_inode(dir, pg)?;
        let mut i = self.blank_inode(ino, mode);
        // owner and group come from the folder it is made in
        i.raw[2..4].copy_from_slice(&parent.raw[2..4]);
        i.raw[24..26].copy_from_slice(&parent.raw[24..26]);
        i.raw[0x78..0x7C].copy_from_slice(&parent.raw[0x78..0x7C]);
        self.next_gen = self.next_gen.wrapping_add(0x9E37_79B9) ^ (self.now)() as u32;
        put32(&mut i.raw, 100, self.next_gen);
        Ok(i)
    }

    /// A fresh inode (owned by root, generation 0), timestamped now.
    fn blank_inode(&mut self, ino: u32, mode: u16) -> Inode {
        let mut raw = vec![0u8; self.inode_size as usize];
        put16(&mut raw, 0, mode);
        if self.inode_size > 128 {
            let want = le16(&self.sb, 350).max(le16(&self.sb, 348)).max(32).min((self.inode_size - 128) as u16) & !3;
            put16(&mut raw, 0x80, want);
        }
        let mut i = Inode { ino, raw };
        let now = (self.now)();
        i.touch(now);
        if i.extra() >= 24 {
            put32(&mut i.raw, 0x90, now as u32);
            put32(&mut i.raw, 0x94, ((now >> 32) & 3) as u32);
        }
        i
    }

    /// Rewrite an indexed folder as a plain one (htree index blocks become empty leaves).
    fn unindex(&mut self, d: &mut Inode) -> Result<(), String> {
        if d.flags() & FL_INDEX == 0 {
            return Ok(());
        }
        let map = self.block_map(d)?;
        let bs = self.bs as usize;
        let root_phys = *map.first().ok_or("corrupt ext: empty folder")?;
        let mut root = vec![0u8; bs];
        self.read_block(root_phys, &mut root)?;
        let levels = root[0x1E];
        // index blocks below the root
        let mut nodes = Vec::new();
        let mut frontier: Vec<u64> = (0..le16(&root, 0x22) as usize).map(|k| (le32(&root, 0x24 + k * 8) & 0x0FFF_FFFF) as u64).collect();
        for _ in 0..levels {
            let mut next = Vec::new();
            for lb in frontier {
                let Some(&pb) = map.get(lb as usize) else { continue };
                nodes.push(pb);
                let mut n = vec![0u8; bs];
                self.read_block(pb, &mut n)?;
                next.extend((0..le16(&n, 0x0A) as usize).map(|k| (le32(&n, 0x0C + k * 8) & 0x0FFF_FFFF) as u64));
            }
            frontier = next;
        }
        let tail = if self.csum { 12 } else { 0 };
        let parent = le32(&root, 12);
        let mut blk = vec![0u8; bs];
        put32(&mut blk, 0, d.ino);
        put16(&mut blk, 4, 12);
        blk[6] = 1;
        blk[7] = 2;
        blk[8] = b'.';
        put32(&mut blk, 12, parent);
        let rl = self.rec_len_raw(bs - 12 - tail);
        put16(&mut blk, 16, rl);
        blk[18] = 2;
        blk[19] = 2;
        blk[20] = b'.';
        blk[21] = b'.';
        self.seal_dir_block(d, &mut blk);
        self.put_block(root_phys, &blk)?;
        for pb in nodes {
            let mut e = vec![0u8; bs];
            let rl = self.rec_len_raw(bs - tail);
            put16(&mut e, 4, rl);
            self.seal_dir_block(d, &mut e);
            self.put_block(pb, &e)?;
        }
        let f = d.flags();
        d.set_flags(f & !FL_INDEX);
        self.put_inode(d)
    }

    fn ftype(mode: u16) -> u8 {
        match mode & 0xF000 {
            0x8000 => 1,
            0x4000 => 2,
            0x2000 => 3,
            0x6000 => 4,
            0x1000 => 5,
            0xC000 => 6,
            0xA000 => 7,
            _ => 0,
        }
    }

    /// Add a name to a folder, growing it by a block if no block has room.
    fn dir_add(&mut self, d: &mut Inode, name: &str, child: u32, ftype: u8) -> Result<(), String> {
        self.unindex(d)?;
        let nb = name.as_bytes();
        let need = rec_size(nb.len());
        let bs = self.bs as usize;
        let tail = if self.csum { 12 } else { 0 };
        let map = self.block_map(d)?;
        let write_entry = |blk: &mut [u8], p: usize, rec: usize, rl: u16| {
            put32(blk, p, child);
            put16(blk, p + 4, rl);
            blk[p + 6] = nb.len() as u8;
            blk[p + 7] = ftype;
            blk[p + 8..p + 8 + nb.len()].copy_from_slice(nb);
            for b in &mut blk[p + 8 + nb.len()..p + rec.min(need)] {
                *b = 0;
            }
        };
        for &pb in &map {
            if pb == 0 {
                continue;
            }
            let mut blk = vec![0u8; bs];
            self.read_block(pb, &mut blk)?;
            let mut p = 0;
            while p + 8 <= bs - tail {
                let ino = le32(&blk, p);
                let rec = self.rec_len(le16(&blk, p + 4));
                if rec < 8 || p + rec > bs {
                    return Err("corrupt ext folder".into());
                }
                let used = if ino == 0 { 0 } else { rec_size(blk[p + 6] as usize) };
                if rec - used >= need {
                    if ino == 0 {
                        let rl = le16(&blk, p + 4);
                        write_entry(&mut blk, p, rec, rl);
                    } else {
                        let rl = self.rec_len_raw(used);
                        put16(&mut blk, p + 4, rl);
                        let rl2 = self.rec_len_raw(rec - used);
                        write_entry(&mut blk, p + used, rec - used, rl2);
                    }
                    self.seal_dir_block(d, &mut blk);
                    self.put_block(pb, &blk)?;
                    d.touch((self.now)());
                    return self.put_inode(d);
                }
                p += rec;
            }
        }
        // no room: one more block
        if d.flags() & FL_EXTENTS == 0 {
            return Err("this folder is in an old format GH.OS.T can't grow".into());
        }
        let goal = ((map.last().copied().unwrap_or(0).saturating_sub(self.first_data)) / self.bpg as u64) as u32;
        let (newb, _) = self.alloc_blocks(1, goal)?[0];
        let mut blk = vec![0u8; bs];
        let rl = self.rec_len_raw(bs - tail);
        write_entry(&mut blk, 0, bs - tail, rl);
        self.seal_dir_block(d, &mut blk);
        self.put_block(newb, &blk)?;
        let mut exts = Vec::new();
        let mut old_meta = Vec::new();
        let ib = d.iblock().to_vec();
        self.walk_extents(&ib, &mut exts, Some(&mut old_meta), 0)?;
        let logical = map.len() as u32;
        match exts.last_mut() {
            Some(e) if !e.unwritten && e.logical + e.len as u32 == logical && e.phys + e.len as u64 == newb && (e.len as u64) < EXT_MAX_LEN => e.len += 1,
            _ => exts.push(Ext { logical, phys: newb, len: 1, unwritten: false }),
        }
        self.set_extents(d, &exts, goal)?;
        self.free_blocks_list(&old_meta)?;
        let size = d.size() + self.bs;
        d.set_size(size);
        d.touch((self.now)());
        self.put_inode(d)
    }

    /// Remove a name from a folder; returns the inode it named.
    fn dir_remove(&mut self, d: &mut Inode, name: &str) -> Result<u32, String> {
        let nb = name.as_bytes();
        let bs = self.bs as usize;
        let tail = if self.csum { 12 } else { 0 };
        let map = self.block_map(d)?;
        for &pb in &map {
            if pb == 0 {
                continue;
            }
            let mut blk = vec![0u8; bs];
            self.read_block(pb, &mut blk)?;
            let mut p = 0;
            let mut prev: Option<usize> = None;
            while p + 8 <= bs - tail {
                let ino = le32(&blk, p);
                let rec = self.rec_len(le16(&blk, p + 4));
                if rec < 8 || p + rec > bs {
                    break;
                }
                let nlen = blk[p + 6] as usize;
                if ino != 0 && nlen == nb.len() && &blk[p + 8..p + 8 + nlen] == nb {
                    match prev {
                        Some(q) => {
                            let merged = self.rec_len(le16(&blk, q + 4)) + rec;
                            let rl = self.rec_len_raw(merged);
                            put16(&mut blk, q + 4, rl);
                        }
                        None => put32(&mut blk, p, 0),
                    }
                    // seal only real leaf blocks (an htree root keeps its own checksum)
                    if d.flags() & FL_INDEX == 0 || pb != map[0] {
                        self.seal_dir_block(d, &mut blk);
                    }
                    self.put_block(pb, &blk)?;
                    d.touch((self.now)());
                    self.put_inode(d)?;
                    return Ok(ino);
                }
                prev = Some(p);
                p += rec;
            }
        }
        Err("not found".into())
    }

    fn find_in(&mut self, dir: u32, name: &str) -> Result<Option<(u32, bool)>, String> {
        Ok(self.dir_entries(dir)?.into_iter().find(|(n, _, _)| n == name).map(|(_, i, d)| (i, d)))
    }

    fn check_name(name: &str) -> Result<(), String> {
        if name.is_empty() || name.len() > 255 || name == "." || name == ".." || name.contains('\0') || name.contains('/') {
            return Err("invalid name".into());
        }
        Ok(())
    }

    fn links_add(&self, i: &mut Inode, delta: i32) {
        let n = i.links();
        let nlink = le32(&self.sb, 100) & RO_DIR_NLINK != 0;
        if n == 1 && i.is_dir() && delta > 0 && nlink {
            return; // already "many"
        }
        let v = (n as i32 + delta).max(0);
        let v = if v >= 65000 && i.is_dir() && nlink { 1 } else { v.min(65000) };
        i.set_links(v as u16);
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

    /// The parent folder (inode number and inode) and existing file for a path being written.
    fn write_target(&mut self, path: &str) -> Result<(u32, Inode, String, Option<Inode>), String> {
        let (parent, name) = split(path)?;
        Self::check_name(&name)?;
        let pino = self.lookup(&parent)?;
        let pdir = self.inode(pino)?;
        if !pdir.is_dir() {
            return Err("not a directory".into());
        }
        let existing = self.find_in(pino, &name)?;
        if existing.is_some_and(|(_, d)| d) {
            return Err("is a directory".into());
        }
        let old = match existing {
            Some((ino, _)) => Some(self.inode(ino)?),
            None => None,
        };
        if old.as_ref().is_some_and(|o| o.mode() & 0xF000 != S_IFREG) {
            return Err("only regular files can be overwritten".into());
        }
        Ok((pino, pdir, name, old))
    }

    /// Start writing a file of `size` bytes in pieces (`write_at`, then `close`). Its blocks are
    /// set aside now; the file appears (or the old contents go) only at `close`.
    pub fn create(&mut self, path: &str, size: u64) -> Result<u64, String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (pino, _, _, _) = self.write_target(path)?;
        self.begin()?;
        let goal = (pino - 1) / self.ipg;
        let runs = match self.alloc_blocks(size.div_ceil(self.bs), goal) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.finish(Ok(()));
                return Err(e);
            }
        };
        let h = self.next_handle;
        self.next_handle += 1;
        self.pending.insert(h, (path.to_string(), runs, size));
        Ok(h)
    }

    /// Write part of a file started with `create`.
    pub fn write_at(&mut self, h: u64, off: u64, data: &[u8]) -> Result<(), String> {
        let (_, runs, size) = self.pending.get(&h).ok_or("no such file being written")?;
        if off + data.len() as u64 > *size {
            return Err("write past the end of the file".into());
        }
        let runs = runs.clone();
        let mut done = 0usize;
        let mut base = 0u64; // first file byte of the current run
        for (s, l) in runs {
            let len = l * self.bs;
            while done < data.len() {
                let pos = off + done as u64;
                if pos >= base + len {
                    break;
                }
                let n = ((base + len - pos) as usize).min(data.len() - done);
                self.put(s * self.bs + (pos - base), &data[done..done + n])?;
                done += n;
            }
            base += len;
            if done == data.len() {
                break;
            }
        }
        Ok(())
    }

    /// Give up a file started with `create`: its blocks are freed, nothing else changes.
    pub fn abort(&mut self, h: u64) {
        if let Some((_, runs, _)) = self.pending.remove(&h) {
            let blocks: Vec<u64> = runs.iter().flat_map(|&(s, l)| s..s + l).collect();
            let _ = self.free_blocks_list(&blocks);
            let _ = self.finish(Ok(()));
        }
    }

    /// Finish a file started with `create`: the inode and folder entry are written (or the old
    /// inode gets the new blocks, and its old ones are freed).
    pub fn close(&mut self, h: u64) -> Result<(), String> {
        let (path, runs, size) = self.pending.remove(&h).ok_or("no such file being written")?;
        let blocks: Vec<u64> = runs.iter().flat_map(|&(s, l)| s..s + l).collect();
        // once an inode holds the new blocks they are its to keep (or to free)
        let mut taken = false;
        let r = (|| {
            // the rest of the last block is zeroed
            if let Some(&(s, l)) = runs.last() {
                let used = size % self.bs;
                if used != 0 {
                    self.put((s + l - 1) * self.bs + used, &vec![0u8; (self.bs - used) as usize])?;
                }
            }
            let (pino, mut pdir, name, old) = self.write_target(&path)?;
            let goal = (pino - 1) / self.ipg;
            let exts = Self::runs_to_extents(&runs, 0);
            let made = match &old {
                Some(f) => {
                    let mut f = f.clone();
                    let (od, om) = self.file_blocks(&f)?;
                    self.set_extents(&mut f, &exts, goal)?;
                    f.set_size(size);
                    f.touch((self.now)());
                    self.put_inode(&mut f)?;
                    taken = true;
                    self.free_blocks_list(&od)?;
                    self.free_blocks_list(&om)?;
                    None
                }
                None => {
                    let mut f = self.new_inode(S_IFREG | 0o644, &pdir, false)?;
                    f.set_links(1);
                    if let Err(e) = self.set_extents(&mut f, &exts, goal) {
                        self.free_inode(f.ino, false)?;
                        return Err(e);
                    }
                    f.set_size(size);
                    self.put_inode(&mut f)?;
                    taken = true;
                    Some(f)
                }
            };
            if let Some(mut f) = made {
                if let Err(e) = self.dir_add(&mut pdir, &name, f.ino, 1) {
                    // the inode goes, and with it the blocks it now holds
                    self.discard(&mut f, false)?;
                    return Err(e);
                }
            }
            Ok(())
        })();
        if r.is_err() && !taken {
            let _ = self.free_blocks_list(&blocks);
        }
        self.map_cache = None;
        self.finish(r)
    }

    /// A file's extents as (first logical block, first physical block or 0 for a hole, blocks).
    fn extent_map(&mut self, ino: &Inode) -> Result<Vec<(u64, u64, u64)>, String> {
        if let Some((n, g, m)) = &self.map_cache {
            if *n == ino.ino && *g == ino.generation() {
                return Ok(m.clone());
            }
        }
        let mut out: Vec<(u64, u64, u64)> = Vec::new();
        if ino.flags() & FL_EXTENTS != 0 {
            let mut exts = Vec::new();
            let ib = ino.iblock().to_vec();
            self.walk_extents(&ib, &mut exts, None, 0)?;
            exts.sort_by_key(|e| e.logical);
            for e in exts {
                out.push((e.logical as u64, if e.unwritten { 0 } else { e.phys }, e.len as u64));
            }
        } else {
            let map = self.block_map(ino)?;
            for (i, &b) in map.iter().enumerate() {
                match out.last_mut() {
                    Some(l) if l.1 != 0 && b == l.1 + l.2 && l.0 + l.2 == i as u64 => l.2 += 1,
                    _ => out.push((i as u64, b, 1)),
                }
            }
        }
        self.map_cache = Some((ino.ino, ino.generation(), out.clone()));
        Ok(out)
    }

    /// Change bytes inside a file without moving it (an attached disk image). Holes and
    /// unwritten extents are refused: filling them would need new blocks.
    pub fn write_in_place(&mut self, path: &str, off: u64, data: &[u8]) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        if i.is_dir() {
            return Err("is a directory".into());
        }
        if off + data.len() as u64 > i.size() {
            return Err("write past the end of the file".into());
        }
        let map = self.extent_map(&i)?;
        let mut done = 0usize;
        while done < data.len() {
            let pos = off + done as u64;
            let lb = pos / self.bs;
            let Some(&(l0, pb, n)) = map.iter().find(|&&(l, _, n)| lb >= l && lb < l + n) else {
                return Err("that part of the file has no blocks yet".into());
            };
            if pb == 0 {
                return Err("that part of the file has no blocks yet".into());
            }
            let end = (l0 + n) * self.bs;
            let len = ((end - pos) as usize).min(data.len() - done);
            self.put((pb + lb - l0) * self.bs + pos % self.bs, &data[done..done + len])?;
            done += len;
        }
        self.dev.flush()
    }

    /// Read part of a file: up to `buf.len()` bytes from `off` (0 at the end).
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let ino = self.lookup(path)?;
        let i = self.inode(ino)?;
        if i.is_dir() {
            return Err("is a directory".into());
        }
        let size = i.size();
        if off >= size || buf.is_empty() {
            return Ok(0);
        }
        let want = (size - off).min(buf.len() as u64) as usize;
        if i.flags() & FL_INLINE != 0 || (i.mode() & 0xF000 == S_IFLNK && size < 60 && i.flags() & FL_EXTENTS == 0) {
            let d = self.data(&i, u64::MAX)?;
            buf[..want].copy_from_slice(&d[off as usize..off as usize + want]);
            return Ok(want);
        }
        let map = self.extent_map(&i)?;
        buf[..want].fill(0); // holes and unwritten extents read as zeros
        for (lb, pb, n) in map {
            let (s, e) = (lb * self.bs, (lb + n) * self.bs);
            let (a, b) = (s.max(off), e.min(off + want as u64));
            if a >= b || pb == 0 {
                continue;
            }
            let at = pb * self.bs + (a - s);
            self.dev.read_at(at, &mut buf[(a - off) as usize..(b - off) as usize])?;
        }
        Ok(want)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (parent, name) = split(path)?;
        Self::check_name(&name)?;
        let pino = self.lookup(&parent)?;
        let mut pdir = self.inode(pino)?;
        if !pdir.is_dir() {
            return Err("not a directory".into());
        }
        if self.find_in(pino, &name)?.is_some() {
            return Err("already exists".into());
        }
        self.begin()?;
        let r = (|| {
            let mode = 0x4000 | 0o755 | (pdir.mode() & 0o2000);
            let mut d = self.new_inode(mode, &pdir, true)?;
            d.set_links(2);
            let goal = (d.ino - 1) / self.ipg;
            let (b, _) = self.alloc_blocks(1, goal)?[0];
            let bs = self.bs as usize;
            let tail = if self.csum { 12 } else { 0 };
            let mut blk = vec![0u8; bs];
            put32(&mut blk, 0, d.ino);
            put16(&mut blk, 4, 12);
            blk[6] = 1;
            blk[7] = 2;
            blk[8] = b'.';
            put32(&mut blk, 12, pino);
            let rl = self.rec_len_raw(bs - 12 - tail);
            put16(&mut blk, 16, rl);
            blk[18] = 2;
            blk[19] = 2;
            blk[20] = b'.';
            blk[21] = b'.';
            self.seal_dir_block(&d, &mut blk);
            self.put_block(b, &blk)?;
            self.set_extents(&mut d, &[Ext { logical: 0, phys: b, len: 1, unwritten: false }], goal)?;
            d.set_size(self.bs);
            self.put_inode(&mut d)?;
            if let Err(e) = self.dir_add(&mut pdir, &name, d.ino, 2) {
                self.discard(&mut d, true)?;
                return Err(e);
            }
            let mut pdir = self.inode(pino)?;
            self.links_add(&mut pdir, 1);
            self.put_inode(&mut pdir)
        })();
        self.finish(r)
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (parent, name) = split(path)?;
        let pino = self.lookup(&parent)?;
        let Some((ino, _)) = self.find_in(pino, &name)? else { return Err("not found".into()) };
        let mut f = self.inode(ino)?;
        let is_dir = f.is_dir();
        if is_dir && !self.dir_entries(ino)?.is_empty() {
            return Err("directory not empty".into());
        }
        self.begin()?;
        let r = (|| {
            let mut pdir = self.inode(pino)?;
            self.dir_remove(&mut pdir, &name)?;
            if is_dir {
                self.links_add(&mut pdir, -1);
                self.put_inode(&mut pdir)?;
            }
            let left = if is_dir { 0 } else { f.links().saturating_sub(1) };
            if left > 0 {
                f.set_links(left);
                let now = (self.now)() as u32;
                put32(&mut f.raw, 12, now);
                return self.put_inode(&mut f);
            }
            self.discard(&mut f, is_dir)
        })();
        self.finish(r)
    }

    /// An inode with no names left: its blocks, extended attribute block and the inode go.
    fn discard(&mut self, f: &mut Inode, is_dir: bool) -> Result<(), String> {
        let (d, m) = self.file_blocks(f)?;
        let acl = f.file_acl();
        f.set_links(0);
        put32(&mut f.raw, 20, (self.now)() as u32);
        self.put_inode(f)?;
        self.free_inode(f.ino, is_dir)?;
        self.free_blocks_list(&d)?;
        self.free_blocks_list(&m)?;
        if acl != 0 {
            self.release_xattr_block(acl)?;
        }
        Ok(())
    }

    /// Drop one reference to a shared extended attribute block; free it at zero.
    fn release_xattr_block(&mut self, b: u64) -> Result<(), String> {
        let mut blk = vec![0u8; self.bs as usize];
        self.read_block(b, &mut blk)?;
        if le32(&blk, 0) != 0xEA02_0000 {
            return Ok(()); // not one: leave it alone rather than free something else
        }
        let refs = le32(&blk, 4);
        if refs <= 1 {
            return self.free_blocks_list(&[b]);
        }
        put32(&mut blk, 4, refs - 1);
        if self.csum {
            let mut c = crc32c(self.seed, &b.to_le_bytes());
            c = crc32c(c, &blk[..0x10]);
            c = crc32c(c, &[0, 0, 0, 0]);
            c = crc32c(c, &blk[0x14..]);
            put32(&mut blk, 0x10, c);
        }
        self.put_block(b, &blk)
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        if self.read_only {
            return Err("read-only filesystem".into());
        }
        let (fparent, fname) = split(from)?;
        let (tparent, tname) = split(to)?;
        Self::check_name(&tname)?;
        let fpino = self.lookup(&fparent)?;
        let Some((ino, is_dir)) = self.find_in(fpino, &fname)? else { return Err("not found".into()) };
        let tpino = self.lookup(&tparent)?;
        if !self.inode(tpino)?.is_dir() {
            return Err("not a directory".into());
        }
        if fpino == tpino && fname == tname {
            return Ok(());
        }
        if self.find_in(tpino, &tname)?.is_some() {
            return Err("already exists".into());
        }
        if is_dir {
            // not into itself: walk up from the target folder
            let mut cur = tpino;
            for _ in 0..4096 {
                if cur == ino {
                    return Err("can't move a folder into itself".into());
                }
                if cur == 2 {
                    break;
                }
                cur = self.parent_of(cur).unwrap_or(2);
            }
        }
        let mode = self.inode(ino)?.mode();
        self.begin()?;
        let r = (|| {
            let mut tdir = self.inode(tpino)?;
            self.dir_add(&mut tdir, &tname, ino, Self::ftype(mode))?;
            let mut fdir = self.inode(fpino)?;
            self.dir_remove(&mut fdir, &fname)?;
            let mut f = self.inode(ino)?;
            put32(&mut f.raw, 12, (self.now)() as u32);
            if is_dir && fpino != tpino {
                // ".." now names the new parent
                self.unindex(&mut f)?;
                let map = self.block_map(&f)?;
                let first = *map.first().ok_or("corrupt ext: empty folder")?;
                let mut blk = vec![0u8; self.bs as usize];
                self.read_block(first, &mut blk)?;
                put32(&mut blk, 12, tpino);
                self.seal_dir_block(&f, &mut blk);
                self.put_block(first, &blk)?;
                let mut fdir = self.inode(fpino)?;
                self.links_add(&mut fdir, -1);
                self.put_inode(&mut fdir)?;
                let mut tdir = self.inode(tpino)?;
                self.links_add(&mut tdir, 1);
                self.put_inode(&mut tdir)?;
            }
            self.put_inode(&mut f)
        })();
        self.finish(r)
    }

    /// A folder's parent from its ".." entry.
    fn parent_of(&mut self, dir: u32) -> Option<u32> {
        let d = self.inode(dir).ok()?;
        let first = *self.block_map(&d).ok()?.first()?;
        let mut blk = vec![0u8; self.bs as usize];
        self.read_block(first, &mut blk).ok()?;
        Some(le32(&blk, 12))
    }
}

/// Splitmix64, for the new volume's UUID and folder hash seed.
fn mix(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Make an empty ext4 volume filling the device, much as mke2fs does by default: 4 KiB blocks,
/// 256-byte inodes, an internal journal, metadata checksums and 64-bit block numbers. There is
/// no flex_bg or resize inode, so each group keeps its own bitmaps and inode table. Groups past
/// the first are left uninitialised, as Linux does, so only group 0's inode table is zeroed.
pub fn format<D: ByteIo>(dev: &mut D, label: &str, seed: u64, now: Now) -> Result<(), String> {
    let bs: u64 = 4096;
    let bpg: u64 = 32768;
    let isz: u64 = 256;
    let mut total = dev.size() / bs;
    if total < 2048 {
        return Err("too small for ext4 (8 MiB at least)".into());
    }
    if total > 1 << 34 {
        return Err("too large to format as ext4 here (64 TiB at most)".into());
    }
    let sparse = |g: u64| {
        g <= 1
            || [3u64, 5, 7].iter().any(|&b| {
                let mut p = b;
                while p < g {
                    p *= b;
                }
                p == g
            })
    };
    let ratio = if total * bs >= 512 << 20 { 16384 } else { 4096 };
    // the last group is dropped if it can't hold its own metadata and some data
    let (groups, ipg) = loop {
        let groups = total.div_ceil(bpg);
        let ipg = ((total * bs / ratio).div_ceil(groups).div_ceil(16) * 16).clamp(16, bpg).min(u32::MAX as u64 / groups / 16 * 16);
        let gdt = (groups * 64).div_ceil(bs);
        let meta = if sparse(groups - 1) { 1 + gdt } else { 0 } + 2 + ipg * isz / bs;
        if total - (groups - 1) * bpg >= meta + 64 {
            break (groups, ipg);
        }
        if groups == 1 {
            return Err("too small for ext4".into());
        }
        total = (groups - 1) * bpg;
    };
    let mut r = seed;
    let mut uuid = [0u8; 16];
    uuid[..8].copy_from_slice(&mix(&mut r).to_le_bytes());
    uuid[8..].copy_from_slice(&mix(&mut r).to_le_bytes());
    uuid[6] = (uuid[6] & 0x0F) | 0x40;
    uuid[8] = (uuid[8] & 0x3F) | 0x80;
    let t = now() as u32;
    let mut sb = vec![0u8; 1024];
    put32(&mut sb, 0, (ipg * groups) as u32);
    put32(&mut sb, 4, total as u32);
    put32(&mut sb, 336, (total >> 32) as u32);
    put32(&mut sb, 24, 2); // 4 KiB blocks
    put32(&mut sb, 28, 2);
    put32(&mut sb, 32, bpg as u32);
    put32(&mut sb, 36, bpg as u32);
    put32(&mut sb, 40, ipg as u32);
    put32(&mut sb, 48, t);
    put16(&mut sb, 54, 0xFFFF); // no checks forced by mount count
    put16(&mut sb, 56, 0xEF53);
    put16(&mut sb, 58, 1); // clean
    put16(&mut sb, 60, 1); // on errors: continue
    put32(&mut sb, 64, t);
    put32(&mut sb, 76, 1); // dynamic inode sizes
    put32(&mut sb, 84, 11);
    put16(&mut sb, 88, isz as u16);
    put32(&mut sb, 92, 0x8 | 0x20); // extended attributes, hashed folders (the journal comes later)
    put32(&mut sb, 96, INCOMPAT_FILETYPE | INCOMPAT_EXTENTS | INCOMPAT_64BIT);
    // sparse superblocks, large files, huge files, many subfolders, big inodes, checksums
    put32(&mut sb, 100, RO_SPARSE_SUPER | 0x2 | 0x8 | RO_DIR_NLINK | 0x40 | RO_METADATA_CSUM);
    sb[104..120].copy_from_slice(&uuid);
    let mut n = label.len().min(16);
    while !label.is_char_boundary(n) {
        n -= 1;
    }
    sb[120..120 + n].copy_from_slice(&label.as_bytes()[..n]);
    for k in 0..4 {
        put32(&mut sb, 236 + 4 * k, mix(&mut r) as u32);
    }
    sb[252] = 1; // half-MD4 folder hashes
    put16(&mut sb, 254, 64);
    put32(&mut sb, 256, 0x0C); // user_xattr, acl
    put32(&mut sb, 264, t);
    put16(&mut sb, 348, 32);
    put16(&mut sb, 350, 32);
    put32(&mut sb, 352, 1); // signed folder hashes, as mke2fs on x86
    sb[0x175] = 1; // crc32c
    let c = crc32c(!0, &sb[..0x3FC]);
    put32(&mut sb, 0x3FC, c);
    // old boot sectors and signatures at either end go, so nothing else is found here
    dev.write_at(0, &vec![0u8; bs as usize])?;
    let end = dev.size();
    dev.write_at(end - 65536, &vec![0u8; 65536])?;
    dev.write_at(bs, &vec![0u8; ((groups * 64).div_ceil(bs) * bs) as usize])?;
    dev.write_at(1024, &sb)?;
    dev.flush()?;

    // the driver does the rest, so every checksum comes from one place
    let mut fs = Ext4::open(&mut *dev, now)?;
    if !fs.set_read_only(false) {
        return Err(fs.refusal.unwrap_or_default());
    }
    for g in 0..fs.groups {
        let meta = fs.base_meta_blocks(g);
        let bb = fs.group_first(g) + meta;
        fs.gd_set(g, 0x00, 0x20, 4, bb);
        fs.gd_set(g, 0x04, 0x24, 4, bb + 1);
        fs.gd_set(g, 0x08, 0x28, 4, bb + 2);
        let free = fs.blocks_in_group(g) - meta - 2 - fs.itb_per_group;
        fs.gd_set(g, 0x0C, 0x2C, 2, free);
        fs.gd_set(g, 0x0E, 0x2E, 2, ipg);
        fs.gd_set(g, 0x1C, 0x32, 2, ipg);
        fs.set_gd_flags(g, BG_BLOCK_UNINIT | BG_INODE_UNINIT);
    }
    // the first and last groups get real block bitmaps (as mke2fs does), the first an inode
    // bitmap with inodes 1-10 reserved and a zeroed inode table
    for g in [0, fs.groups - 1] {
        fs.load_bb(g)?;
        let f = fs.gd_flags(g);
        fs.set_gd_flags(g, f & !BG_BLOCK_UNINIT);
        fs.bitmaps_dirty.insert((false, g));
    }
    fs.load_ib(0)?;
    if let Some(bm) = fs.ib.get_mut(&0) {
        bm[0] = 0xFF;
        bm[1] |= 0x03;
    }
    fs.bitmaps_dirty.insert((true, 0));
    let f = fs.gd_flags(0);
    fs.set_gd_flags(0, (f & !BG_INODE_UNINIT) | 0x4);
    fs.gd_set(0, 0x0E, 0x2E, 2, ipg - 10);
    fs.gd_set(0, 0x1C, 0x32, 2, ipg - 10);
    fs.gd_set(0, 0x10, 0x30, 2, 1);
    let it = fs.it_loc(0);
    let table = vec![0u8; (fs.itb_per_group * bs) as usize];
    fs.put(it * bs, &table)?;
    drop(table);

    fs.begin()?;
    let res = (|| -> Result<(), String> {
        // the root folder
        let mut root = fs.blank_inode(2, S_IFDIR | 0o755);
        root.set_links(2);
        let (b, _) = fs.alloc_blocks(1, 0)?[0];
        let tail = if fs.csum { 12 } else { 0 };
        let mut blk = vec![0u8; bs as usize];
        put32(&mut blk, 0, 2);
        put16(&mut blk, 4, 12);
        blk[6] = 1;
        blk[7] = 2;
        blk[8] = b'.';
        put32(&mut blk, 12, 2);
        let rl = fs.rec_len_raw(bs as usize - 12 - tail);
        put16(&mut blk, 16, rl);
        blk[18] = 2;
        blk[19] = 2;
        blk[20] = b'.';
        blk[21] = b'.';
        fs.seal_dir_block(&root, &mut blk);
        fs.put_block(b, &blk)?;
        fs.set_extents(&mut root, &[Ext { logical: 0, phys: b, len: 1, unwritten: false }], 0)?;
        root.set_size(bs);
        fs.put_inode(&mut root)?;
        // lost+found, for e2fsck
        fs.mkdir("lost+found")?;
        let lf = fs.lookup("lost+found")?;
        let mut i = fs.inode(lf)?;
        put16(&mut i.raw, 0, S_IFDIR | 0o700);
        fs.put_inode(&mut i)?;
        // the journal (sized as mke2fs does, up to 128 MiB): zeroed, its superblock first
        let n: u64 = match total {
            ..32768 => 1024,
            ..262_144 => 4096,
            ..524_288 => 8192,
            ..4_194_304 => 16384,
            _ => 32768,
        };
        let goal = fs.groups / 2;
        let runs = fs.alloc_blocks(n, goal)?;
        let zero = vec![0u8; 1 << 20];
        for &(s, l) in &runs {
            let mut done = 0;
            while done < l * bs {
                let k = (l * bs - done).min(zero.len() as u64);
                fs.put(s * bs + done, &zero[..k as usize])?;
                done += k;
            }
        }
        let mut js = vec![0u8; 1024];
        let be = |d: &mut [u8], o: usize, v: u32| d[o..o + 4].copy_from_slice(&v.to_be_bytes());
        be(&mut js, 0, 0xC03B_3998);
        be(&mut js, 4, 4); // superblock v2
        be(&mut js, 12, bs as u32);
        be(&mut js, 16, n as u32);
        be(&mut js, 20, 1); // first log block
        be(&mut js, 24, 1); // first transaction
        js[48..64].copy_from_slice(&uuid);
        be(&mut js, 64, 1); // one user: this volume
        fs.put(runs[0].0 * bs, &js)?;
        let mut j = fs.blank_inode(8, S_IFREG | 0o600);
        j.set_links(1);
        let exts = Ext4::<&mut D>::runs_to_extents(&runs, 0);
        fs.set_extents(&mut j, &exts, goal)?;
        j.set_size(n * bs);
        fs.put_inode(&mut j)?;
        let compat = le32(&fs.sb, 92);
        put32(&mut fs.sb, 92, compat | COMPAT_JOURNAL);
        put32(&mut fs.sb, 224, 8);
        // a copy of the journal's block map, for when its inode is damaged
        fs.sb[253] = 1;
        fs.sb[268..328].copy_from_slice(&j.raw[40..100]);
        put32(&mut fs.sb, 328, ((n * bs) >> 32) as u32);
        put32(&mut fs.sb, 332, (n * bs) as u32);
        fs.gd_dirty.extend(0..fs.groups);
        Ok(())
    })();
    fs.finish(res)?;
    // copies of the superblock and descriptors in group 1 and the powers of 3, 5 and 7
    let gdt: Vec<u8> = fs.gd.concat();
    for g in 1..fs.groups {
        if !fs.has_super(g) {
            continue;
        }
        let mut s = fs.sb.clone();
        put16(&mut s, 90, g as u16);
        let c = crc32c(!0, &s[..0x3FC]);
        put32(&mut s, 0x3FC, c);
        let start = fs.group_first(g);
        fs.put(start * bs, &s)?;
        fs.put((start + 1) * bs, &gdt)?;
    }
    fs.dev.flush()
}
