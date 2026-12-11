//! XFS (read-only): Linux's big-volume filesystem, the default on Red Hat, Fedora Server, CentOS,
//! Rocky and Alma. Both on-disk versions (v4, and v5 with checksums), every directory form
//! (inline, block, leaf, node), extent lists and extent B+trees, sparse files and preallocated
//! (unwritten) space, inline and remote symbolic links, 64-bit extent counts and times past 2038
//! ("bigtime"). Files kept on a realtime device (a second disk) can't be read.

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

fn be16(d: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([d[o], d[o + 1]])
}
fn be32(d: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(d[o..o + 4].try_into().unwrap())
}
fn be64(d: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(d[o..o + 8].try_into().unwrap())
}

const S_IFMT: u16 = 0xF000;
const S_IFDIR: u16 = 0x4000;
const S_IFLNK: u16 = 0xA000;

/// Data fork formats.
const FMT_LOCAL: u8 = 1;
const FMT_EXTENTS: u8 = 2;
const FMT_BTREE: u8 = 3;

/// v5 features GH.OS.T reads: file types in directories, sparse inode chunks, a metadata UUID,
/// bigtime, needs-repair, 64-bit extent counts, file exchange, parent pointers, a metadata
/// directory tree, zoned realtime devices (and their gaps).
const INCOMPAT_KNOWN: u32 = 0x7FF;
const INCOMPAT_FTYPE: u32 = 1;

/// Directory data lives below this byte offset in a directory; the hash index above.
const DIR_LEAF_OFFSET: u64 = 32 << 30;

/// One mapping of a file: `len` blocks from file block `off` at filesystem block `block`.
#[derive(Clone, Copy, Debug)]
struct Ext {
    off: u64,
    block: u64,
    len: u64,
    /// Preallocated but never written: reads as zeros.
    unwritten: bool,
}

fn extent_rec(r: &[u8]) -> Ext {
    let (hi, lo) = (be64(r, 0), be64(r, 8));
    Ext { off: (hi >> 9) & ((1 << 54) - 1), block: (hi & 0x1FF) << 43 | lo >> 21, len: lo & ((1 << 21) - 1), unwritten: hi >> 63 != 0 }
}

#[derive(Clone)]
struct Inode {
    mode: u16,
    size: u64,
    mtime: u64,
    format: u8,
    /// On the realtime device.
    realtime: bool,
    nextents: u64,
    /// The data fork's bytes.
    fork: Vec<u8>,
}

impl Inode {
    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

pub struct Xfs<D: ByteIo> {
    dev: D,
    bs: u64,
    agblocks: u64,
    agblklog: u32,
    inodesize: u64,
    inopblog: u32,
    /// Directory block size (one or more filesystem blocks).
    dirblk: u64,
    root: u64,
    v5: bool,
    /// Directory entries carry the file's type.
    ftype: bool,
    /// Names compare ignoring ASCII case.
    ascii_ci: bool,
    pub label: String,
    /// Recently read directories: (inode, its entries as (name, inode)).
    dirs: Vec<(u64, Vec<(String, u64)>)>,
    /// The last file read: (path, inode, extents), for reading it piece by piece.
    file: Option<(String, Inode, Vec<Ext>)>,
}

impl<D: ByteIo> Xfs<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut sb = vec![0u8; 512];
        dev.read_at(0, &mut sb)?;
        if &sb[0..4] != b"XFSB" {
            return Err("not an XFS volume".into());
        }
        let bs = be32(&sb, 4) as u64;
        let versionnum = be16(&sb, 0x64);
        let version = versionnum & 0xF;
        let (blklog, inodelog, inopblog, agblklog) = (sb[0x78] as u32, sb[0x7A] as u32, sb[0x7B] as u32, sb[0x7C] as u32);
        let inodesize = be16(&sb, 0x68) as u64;
        let ok = (9..=16).contains(&blklog)
            && bs == 1 << blklog
            && (8..=11).contains(&inodelog)
            && inodesize == 1 << inodelog
            && inopblog + inodelog == blklog
            && (1..=31).contains(&agblklog);
        if !ok {
            return Err("damaged XFS superblock".into());
        }
        if version != 4 && version != 5 {
            return Err(format!("XFS version {version} isn't one GH.OS.T reads"));
        }
        if version == 4 && versionnum & 0x2000 == 0 {
            return Err("This XFS volume is from the 1990s (version 1 directories), which GH.OS.T can't read.".into());
        }
        if sb[0x7E] != 0 {
            return Err("This XFS volume was never finished (mkfs.xfs stopped).".into());
        }
        let features2 = if versionnum & 0x8000 != 0 { be32(&sb, 0xC8) } else { 0 };
        let incompat = if version == 5 { be32(&sb, 0xD8) } else { 0 };
        if incompat & !INCOMPAT_KNOWN != 0 {
            return Err(format!("This XFS volume uses newer features (0x{:x}) GH.OS.T can't read yet.", incompat & !INCOMPAT_KNOWN));
        }
        let name_end = sb[0x6C..0x78].iter().position(|&c| c == 0).unwrap_or(12);
        Ok(Xfs {
            dev,
            bs,
            agblocks: be32(&sb, 0x54) as u64,
            agblklog,
            inodesize,
            inopblog,
            dirblk: bs << sb[0xC0].min(8),
            root: be64(&sb, 0x38),
            v5: version == 5,
            ftype: if version == 5 { incompat & INCOMPAT_FTYPE != 0 } else { features2 & 0x200 != 0 },
            ascii_ci: versionnum & 0x4000 != 0,
            label: String::from_utf8_lossy(&sb[0x6C..0x6C + name_end]).into_owned(),
            dirs: Vec::new(),
            file: None,
        })
    }

    /// Byte position of a filesystem block number (allocation group and block in it).
    fn fsb_pos(&self, fsb: u64) -> u64 {
        ((fsb >> self.agblklog) * self.agblocks + (fsb & ((1 << self.agblklog) - 1))) * self.bs
    }

    fn inode(&mut self, ino: u64) -> Result<Inode, String> {
        let shift = self.agblklog + self.inopblog;
        let agno = ino >> shift;
        let agbno = (ino >> self.inopblog) & ((1 << self.agblklog) - 1);
        let pos = (agno * self.agblocks + agbno) * self.bs + (ino & ((1 << self.inopblog) - 1)) * self.inodesize;
        let mut b = vec![0u8; self.inodesize as usize];
        self.dev.read_at(pos, &mut b)?;
        if &b[0..2] != b"IN" {
            return Err("corrupt XFS inode".into());
        }
        let version = b[4];
        let lit = if version >= 3 { 176 } else { 100 };
        let forkoff = b[82] as usize * 8;
        let end = if forkoff != 0 { (lit + forkoff).min(b.len()) } else { b.len() };
        let flags2 = if version >= 3 { be64(&b, 120) } else { 0 };
        let nextents = if flags2 & 0x10 != 0 { be64(&b, 24) } else { be32(&b, 76) as u64 };
        let mtime = if flags2 & 0x8 != 0 {
            // bigtime: nanoseconds since the old 32-bit counter's start (December 1901)
            ((be64(&b, 40) / 1_000_000_000) as i64 - (1i64 << 31)).max(0) as u64
        } else {
            (be32(&b, 40) as i32).max(0) as u64
        };
        Ok(Inode {
            mode: be16(&b, 2),
            size: be64(&b, 56),
            mtime,
            format: b[5],
            realtime: be16(&b, 90) & 1 != 0,
            nextents,
            fork: b[lit.min(end)..end].to_vec(),
        })
    }

    /// A file's mappings, from the inode or its extent B+tree.
    fn extents(&mut self, ino: &Inode) -> Result<Vec<Ext>, String> {
        let f = &ino.fork;
        match ino.format {
            FMT_EXTENTS => {
                let n = (ino.nextents as usize).min(f.len() / 16);
                Ok((0..n).map(|i| extent_rec(&f[i * 16..])).collect())
            }
            FMT_BTREE => {
                if f.len() < 4 {
                    return Err("corrupt XFS file map".into());
                }
                let (level, n) = (be16(f, 0), be16(f, 2) as usize);
                let maxrecs = (f.len() - 4) / 16;
                if level == 0 || n > maxrecs {
                    return Err("corrupt XFS file map".into());
                }
                let ptrs: Vec<u64> = (0..n).map(|i| be64(f, 4 + maxrecs * 8 + i * 8)).collect();
                let mut out = Vec::new();
                for p in ptrs {
                    self.bmap_block(p, level - 1, &mut out)?;
                }
                Ok(out)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn bmap_block(&mut self, fsb: u64, level: u16, out: &mut Vec<Ext>) -> Result<(), String> {
        let mut b = vec![0u8; self.bs as usize];
        self.dev.read_at(self.fsb_pos(fsb), &mut b)?;
        if !matches!(&b[0..4], b"BMAP" | b"BMA3") || be16(&b, 4) != level {
            return Err("corrupt XFS file map".into());
        }
        let hdr = if self.v5 { 72 } else { 24 };
        let n = be16(&b, 6) as usize;
        let maxrecs = (b.len() - hdr) / 16;
        if n > maxrecs {
            return Err("corrupt XFS file map".into());
        }
        if level == 0 {
            out.extend((0..n).map(|i| extent_rec(&b[hdr + i * 16..])));
        } else {
            for i in 0..n {
                self.bmap_block(be64(&b, hdr + maxrecs * 8 + i * 8), level - 1, out)?;
            }
        }
        Ok(())
    }

    /// Bytes of a file at `off` (holes and unwritten space read as zeros).
    fn read_mapped(&mut self, exts: &[Ext], off: u64, buf: &mut [u8]) -> Result<(), String> {
        buf.fill(0);
        let end = off + buf.len() as u64;
        for e in exts.iter().filter(|e| !e.unwritten) {
            let (s, t) = (e.off * self.bs, (e.off + e.len) * self.bs);
            if t <= off || s >= end {
                continue;
            }
            let (a, z) = (s.max(off), t.min(end));
            let pos = self.fsb_pos(e.block) + (a - s);
            self.dev.read_at(pos, &mut buf[(a - off) as usize..(z - off) as usize])?;
        }
        Ok(())
    }

    /// A directory's entries ("." and ".." left out).
    fn dir(&mut self, dino: u64, ino: &Inode) -> Result<Vec<(String, u64)>, String> {
        if let Some(i) = self.dirs.iter().position(|(d, _)| *d == dino) {
            let d = self.dirs.remove(i);
            self.dirs.push(d.clone());
            return Ok(d.1);
        }
        let mut out = Vec::new();
        let bad = || "corrupt XFS directory".to_string();
        if ino.format == FMT_LOCAL {
            // short form: entries inside the inode
            let f = &ino.fork;
            if f.len() < 2 {
                return Err(bad());
            }
            let (count, i8count) = (f[0] as usize, f[1]);
            let isz = if i8count > 0 { 8 } else { 4 };
            let mut p = 2 + isz;
            for _ in 0..count {
                let nl = *f.get(p).ok_or_else(bad)? as usize;
                let q = p + 3 + nl + self.ftype as usize;
                if q + isz > f.len() {
                    return Err(bad());
                }
                let name = String::from_utf8_lossy(&f[p + 3..p + 3 + nl]).into_owned();
                let child = if isz == 8 { be64(f, q) } else { be32(f, q) as u64 };
                out.push((name, child));
                p = q + isz;
            }
        } else {
            let exts = self.extents(ino)?;
            // the directory's data blocks (the hash index above DIR_LEAF_OFFSET isn't needed)
            let mut blocks: Vec<u64> = Vec::new();
            for e in &exts {
                let (s, t) = (e.off * self.bs, ((e.off + e.len) * self.bs).min(DIR_LEAF_OFFSET));
                let mut d = s / self.dirblk;
                while d * self.dirblk < t {
                    if blocks.last() != Some(&d) {
                        blocks.push(d);
                    }
                    d += 1;
                }
            }
            blocks.sort_unstable();
            blocks.dedup();
            let mut b = vec![0u8; self.dirblk as usize];
            for d in blocks {
                self.read_mapped(&exts, d * self.dirblk, &mut b)?;
                let len = b.len();
                let (start, end) = match &b[0..4] {
                    b"XD2D" => (16, len),
                    b"XDD3" => (64, len),
                    // a single-block directory: its hash index fills the block's end
                    b"XD2B" | b"XDB3" => {
                        let count = be32(&b, len - 8) as usize;
                        (if &b[0..4] == b"XDB3" { 64 } else { 16 }, len.checked_sub(8 + count * 8).ok_or_else(bad)?)
                    }
                    _ => return Err(bad()),
                };
                let mut p = start;
                while p + 11 <= end {
                    if be16(&b, p) == 0xFFFF {
                        let l = be16(&b, p + 2) as usize;
                        if l < 8 || l % 8 != 0 {
                            return Err(bad());
                        }
                        p += l;
                        continue;
                    }
                    let child = be64(&b, p);
                    let nl = b[p + 8] as usize;
                    let size = (8 + 1 + nl + self.ftype as usize + 2 + 7) & !7;
                    if nl == 0 || p + size > end {
                        return Err(bad());
                    }
                    let name = &b[p + 9..p + 9 + nl];
                    if name != b"." && name != b".." {
                        out.push((String::from_utf8_lossy(name).into_owned(), child));
                    }
                    p += size;
                }
            }
        }
        if self.dirs.len() >= 8 {
            self.dirs.remove(0);
        }
        self.dirs.push((dino, out.clone()));
        Ok(out)
    }

    fn same_name(&self, a: &str, b: &str) -> bool {
        if self.ascii_ci { a.eq_ignore_ascii_case(b) } else { a == b }
    }

    fn lookup(&mut self, path: &str) -> Result<(u64, Inode), String> {
        let mut n = self.root;
        let mut ino = self.inode(n)?;
        for part in path.split('/').filter(|s| !s.is_empty()) {
            if !ino.is_dir() {
                return Err("not a directory".into());
            }
            let ents = self.dir(n, &ino)?;
            n = ents.iter().find(|(name, _)| self.same_name(name, part)).ok_or("not found")?.1;
            ino = self.inode(n)?;
        }
        Ok((n, ino))
    }

    fn entry(name: String, ino: &Inode) -> Entry {
        Entry { name, is_dir: ino.is_dir(), size: if ino.is_dir() { 0 } else { ino.size }, mtime: ino.mtime }
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let (n, ino) = self.lookup(path)?;
        if !ino.is_dir() {
            return Err("not a directory".into());
        }
        let mut out = Vec::new();
        for (name, child) in self.dir(n, &ino)? {
            match self.inode(child) {
                Ok(c) => out.push(Self::entry(name, &c)),
                Err(_) => out.push(Entry { name, is_dir: false, size: 0, mtime: 0 }),
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let (_, ino) = self.lookup(path)?;
        let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        Ok(Self::entry(name, &ino))
    }

    /// Up to `buf.len()` bytes of a file from `off` (0 at the end). A symbolic link reads as
    /// the path it points to.
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let cached = matches!(&self.file, Some((p, _, _)) if p == path);
        if !cached {
            let (_, ino) = self.lookup(path)?;
            if ino.is_dir() {
                return Err("is a directory".into());
            }
            if ino.realtime {
                return Err("This file is on the XFS volume's realtime device (a second disk), which GH.OS.T can't read.".into());
            }
            let exts = self.extents(&ino)?;
            self.file = Some((path.to_string(), ino, exts));
        }
        let (_, ino, exts) = self.file.take().unwrap();
        let r = self.read_file(&ino, &exts, off, buf);
        self.file = Some((path.to_string(), ino, exts));
        r
    }

    fn read_file(&mut self, ino: &Inode, exts: &[Ext], off: u64, buf: &mut [u8]) -> Result<usize, String> {
        if off >= ino.size {
            return Ok(0);
        }
        let n = ((ino.size - off) as usize).min(buf.len());
        let buf = &mut buf[..n];
        match ino.format {
            FMT_LOCAL => {
                let s = (off as usize).min(ino.fork.len());
                let m = (ino.fork.len() - s).min(n);
                buf.fill(0);
                buf[..m].copy_from_slice(&ino.fork[s..s + m]);
            }
            FMT_EXTENTS | FMT_BTREE if ino.mode & S_IFMT == S_IFLNK && self.v5 => {
                // a long link's blocks each start with a 56-byte header
                let per = self.bs - 56;
                let mut b = vec![0u8; self.bs as usize];
                let mut done = 0;
                while done < n {
                    let at = off + done as u64;
                    self.read_mapped(exts, at / per * self.bs, &mut b)?;
                    if &b[0..4] != b"XSLM" {
                        return Err("corrupt XFS symbolic link".into());
                    }
                    let s = 56 + (at % per) as usize;
                    let m = (b.len() - s).min(n - done);
                    buf[done..done + m].copy_from_slice(&b[s..s + m]);
                    done += m;
                }
            }
            FMT_EXTENTS | FMT_BTREE => self.read_mapped(exts, off, buf)?,
            // devices, pipes and sockets have nothing to read
            _ => buf.fill(0),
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
