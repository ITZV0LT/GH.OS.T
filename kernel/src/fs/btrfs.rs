//! btrfs (read-only): Linux's copy-on-write filesystem, the default on Fedora and openSUSE and
//! common on Ubuntu, Arch and Steam Deck setups. Subvolumes and snapshots show as folders (from
//! the top level, so Fedora's "root" and "home" or Ubuntu's "@" and "@home" are all there);
//! files compressed with zlib, LZO or zstd (Fedora compresses with zstd by default) are
//! unpacked; holes, preallocated space and shared (reflinked) extents read as they should. A
//! volume spread over several drives is read where its data has a copy on this one (DUP,
//! RAID1); RAID5/6 isn't.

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
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn le64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

/// A tree key: (object id, item type, offset), in the order the trees sort them.
type Key = (u64, u8, u64);

fn key(d: &[u8], o: usize) -> Key {
    (le64(d, o), d[o + 8], le64(d, o + 9))
}

const INODE_ITEM: u8 = 1;
const DIR_INDEX: u8 = 96;
const EXTENT_DATA: u8 = 108;
const ROOT_ITEM: u8 = 132;
const ROOT_REF: u8 = 156;
const CHUNK_ITEM: u8 = 228;

/// The top-level subvolume's tree, and the folder every subvolume starts with.
const FS_TREE: u64 = 5;
const TOP_DIR: u64 = 256;
/// Inside a snapshot, a subvolume nested in the original shows as this empty folder.
const EMPTY_SUBVOL_DIR: u64 = 2;

const HEADER: usize = 0x65;

/// Chunk profiles.
const RAID0: u64 = 0x8;
const RAID10: u64 = 0x40;
const RAID5: u64 = 0x80;
const RAID6: u64 = 0x100;

/// Features GH.OS.T reads (incompat flags): mixed back references, a default subvolume, mixed
/// data and metadata, LZO and zstd, big metadata blocks, extended references, RAID5/6 (where
/// the data has a copy here), skinny metadata, no holes, a metadata UUID, RAID1C3/4, zoned
/// devices, simple quotas.
const INCOMPAT_KNOWN: u64 = 0x1FFF | 0x10000;

const MULTI: &str = "This btrfs volume spans several drives; GH.OS.T can only read the parts kept on this one.";

struct Chunk {
    logical: u64,
    length: u64,
    stripe_len: u64,
    kind: u64,
    sub_stripes: u64,
    /// (device id, byte offset on it).
    stripes: Vec<(u64, u64)>,
}

#[derive(Clone)]
struct DirEnt {
    name: String,
    /// Where it is: (subvolume tree, inode).
    tree: u64,
    ino: u64,
    /// The directory entry's file type (2 = folder).
    kind: u8,
}

#[derive(Clone, Copy)]
struct Inode {
    size: u64,
    mode: u32,
    mtime: u64,
}

impl Inode {
    fn is_dir(&self) -> bool {
        self.mode & 0xF000 == 0x4000
    }
}

/// A piece of a file: `len` bytes from file offset `off`.
#[derive(Clone)]
enum Piece {
    /// Stored inside the tree (already unpacked).
    Inline(Vec<u8>),
    /// On disk: `offset` bytes into the extent at `bytenr` (unpacked, if compressed).
    Disk { bytenr: u64, disk_len: u64, ram: u64, offset: u64, comp: u8 },
    /// A hole or preallocated space: zeros.
    Zero,
}

struct FileMap {
    size: u64,
    pieces: Vec<(u64, u64, Piece)>,
}

pub struct Btrfs<D: ByteIo> {
    dev: D,
    nodesize: u64,
    sectorsize: u64,
    devid: u64,
    chunks: Vec<Chunk>,
    root_tree: (u64, u8),
    /// Subvolume trees found: (id, (root node, level)).
    trees: Vec<(u64, (u64, u8))>,
    pub label: String,
    /// Recently read folders: ((tree, inode), entries).
    dirs: Vec<((u64, u64), Vec<DirEnt>)>,
    /// The last file read piece by piece: (path, its map).
    file: Option<(String, FileMap)>,
    /// The last compressed extent unpacked: (where it is, its bytes).
    unpacked: Option<(u64, Vec<u8>)>,
}

impl<D: ByteIo> Btrfs<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut sb = vec![0u8; 4096];
        dev.read_at(0x10000, &mut sb)?;
        if &sb[0x40..0x48] != b"_BHRfS_M" {
            return Err("not a btrfs volume".into());
        }
        let (sectorsize, nodesize) = (le32(&sb, 0x90) as u64, le32(&sb, 0x94) as u64);
        if !sectorsize.is_power_of_two() || !(4096..=65536).contains(&sectorsize) || !nodesize.is_power_of_two() || !(sectorsize..=65536).contains(&nodesize) {
            return Err("damaged btrfs superblock".into());
        }
        let incompat = le64(&sb, 0xBC);
        if incompat & !INCOMPAT_KNOWN != 0 {
            return Err(format!("This btrfs volume uses newer features (0x{:x}) GH.OS.T can't read yet.", incompat & !INCOMPAT_KNOWN));
        }
        let name_end = sb[0x12B..0x22B].iter().position(|&c| c == 0).unwrap_or(256);
        let mut fs = Btrfs {
            dev,
            nodesize,
            sectorsize,
            devid: le64(&sb, 0xC9),
            chunks: Vec::new(),
            root_tree: (le64(&sb, 0x50), sb[0xC6]),
            trees: Vec::new(),
            label: String::from_utf8_lossy(&sb[0x12B..0x12B + name_end]).into_owned(),
            dirs: Vec::new(),
            file: None,
            unpacked: None,
        };
        // the chunks holding the chunk tree are listed in the superblock itself
        let n = (le32(&sb, 0xA0) as usize).min(2048);
        let arr = &sb[0x32B..0x32B + n];
        let mut p = 0;
        while p + 17 + 48 <= arr.len() {
            let k = key(arr, p);
            let len = 48 + le16(arr, p + 17 + 44) as usize * 32;
            if k.1 != CHUNK_ITEM || p + 17 + len > arr.len() {
                return Err("damaged btrfs superblock".into());
            }
            fs.chunks.push(Self::chunk(k.2, &arr[p + 17..p + 17 + len]));
            p += 17 + len;
        }
        // then the chunk tree maps everything else
        let mut items = Vec::new();
        fs.range((le64(&sb, 0x58), sb[0xC7]), (256, CHUNK_ITEM, 0), (256, CHUNK_ITEM, u64::MAX), &mut items)?;
        for (k, d) in items {
            if d.len() >= 48 && d.len() >= 48 + le16(&d, 44) as usize * 32 && !fs.chunks.iter().any(|c| c.logical == k.2) {
                fs.chunks.push(Self::chunk(k.2, &d));
            }
        }
        fs.inode(FS_TREE, TOP_DIR)?;
        Ok(fs)
    }

    fn chunk(logical: u64, d: &[u8]) -> Chunk {
        let n = le16(d, 44) as usize;
        Chunk {
            logical,
            length: le64(d, 0),
            stripe_len: le64(d, 16).max(1),
            kind: le64(d, 24),
            sub_stripes: (le16(d, 46) as u64).max(1),
            stripes: (0..n).map(|i| (le64(d, 48 + i * 32), le64(d, 48 + i * 32 + 8))).collect(),
        }
    }

    /// Where a logical address is on this drive, and how many bytes follow it there.
    fn map(&self, logical: u64) -> Result<(u64, u64), String> {
        let c = self.chunks.iter().find(|c| c.logical <= logical && logical - c.logical < c.length).ok_or("damaged btrfs volume (address outside every chunk)")?;
        let off = logical - c.logical;
        if c.kind & (RAID5 | RAID6) != 0 {
            return Err("This btrfs volume uses RAID5/6 across several drives, which GH.OS.T can't read.".into());
        }
        if c.kind & (RAID0 | RAID10) != 0 {
            // striped: each stripe-length piece goes to the next stripe (or mirrored pair)
            let per = if c.kind & RAID10 != 0 { c.sub_stripes as usize } else { 1 };
            let groups = (c.stripes.len() / per).max(1) as u64;
            let (nr, within) = (off / c.stripe_len, off % c.stripe_len);
            let first = (nr % groups) as usize * per;
            let s = c.stripes.get(first..first + per).and_then(|g| g.iter().find(|s| s.0 == self.devid)).ok_or(MULTI)?;
            return Ok((s.1 + nr / groups * c.stripe_len + within, c.stripe_len - within));
        }
        // single, DUP, RAID1: every stripe is a whole copy
        let s = c.stripes.iter().find(|s| s.0 == self.devid).ok_or(MULTI)?;
        Ok((s.1 + off, c.length - off))
    }

    fn read_logical(&mut self, mut logical: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let (pos, run) = self.map(logical)?;
            let n = (run.min((buf.len() - done) as u64)) as usize;
            self.dev.read_at(pos, &mut buf[done..done + n])?;
            done += n;
            logical += n as u64;
        }
        Ok(())
    }

    fn node(&mut self, logical: u64) -> Result<Vec<u8>, String> {
        let mut b = vec![0u8; self.nodesize as usize];
        self.read_logical(logical, &mut b)?;
        if le64(&b, 0x30) != logical {
            return Err("damaged btrfs tree".into());
        }
        Ok(b)
    }

    /// Every item with a key from `min` to `max`, in order.
    fn range(&mut self, root: (u64, u8), min: Key, max: Key, out: &mut Vec<(Key, Vec<u8>)>) -> Result<(), String> {
        self.walk(root.0, root.1, min, max, out)
    }

    fn walk(&mut self, at: u64, level: u8, min: Key, max: Key, out: &mut Vec<(Key, Vec<u8>)>) -> Result<(), String> {
        let b = self.node(at)?;
        let n = le32(&b, 0x60) as usize;
        if b[0x64] != level || level > 7 {
            return Err("damaged btrfs tree".into());
        }
        if level == 0 {
            if HEADER + n * 25 > b.len() {
                return Err("damaged btrfs tree".into());
            }
            for i in 0..n {
                let p = HEADER + i * 25;
                let k = key(&b, p);
                if k < min {
                    continue;
                }
                if k > max {
                    break;
                }
                let (off, size) = (HEADER + le32(&b, p + 17) as usize, le32(&b, p + 21) as usize);
                let d = b.get(off..off + size).ok_or("damaged btrfs tree")?;
                out.push((k, d.to_vec()));
            }
        } else {
            if HEADER + n * 33 > b.len() {
                return Err("damaged btrfs tree".into());
            }
            for i in 0..n {
                let p = HEADER + i * 33;
                if key(&b, p) > max {
                    break;
                }
                // child i holds the keys below child i+1's first key
                if i + 1 < n && key(&b, p + 33) <= min {
                    continue;
                }
                self.walk(le64(&b, p + 17), level - 1, min, max, out)?;
            }
        }
        Ok(())
    }

    fn item(&mut self, root: (u64, u8), k: Key) -> Result<Option<Vec<u8>>, String> {
        let mut v = Vec::new();
        self.range(root, k, k, &mut v)?;
        Ok(v.pop().map(|x| x.1))
    }

    /// A subvolume's tree.
    fn tree(&mut self, id: u64) -> Result<(u64, u8), String> {
        if let Some((_, r)) = self.trees.iter().find(|(i, _)| *i == id) {
            return Ok(*r);
        }
        let mut v = Vec::new();
        self.range(self.root_tree, (id, ROOT_ITEM, 0), (id, ROOT_ITEM, u64::MAX), &mut v)?;
        let (_, d) = v.last().ok_or("not found")?;
        if d.len() < 239 {
            return Err("damaged btrfs volume".into());
        }
        let r = (le64(d, 176), d[238]);
        self.trees.push((id, r));
        Ok(r)
    }

    fn inode(&mut self, tree: u64, ino: u64) -> Result<Inode, String> {
        let root = self.tree(tree)?;
        match self.item(root, (ino, INODE_ITEM, 0))? {
            Some(d) if d.len() >= 160 => Ok(Inode { size: le64(&d, 16), mode: le32(&d, 52), mtime: (le64(&d, 136) as i64).max(0) as u64 }),
            Some(_) => Err("damaged btrfs volume".into()),
            None if ino == EMPTY_SUBVOL_DIR => Ok(Inode { size: 0, mode: 0x4000, mtime: 0 }),
            None => Err("not found".into()),
        }
    }

    /// A folder's entries; subvolumes in it lead to their own trees.
    fn dir(&mut self, tree: u64, ino: u64) -> Result<Vec<DirEnt>, String> {
        if let Some(i) = self.dirs.iter().position(|(k, _)| *k == (tree, ino)) {
            let d = self.dirs.remove(i);
            self.dirs.push(d.clone());
            return Ok(d.1);
        }
        let root = self.tree(tree)?;
        let mut items = Vec::new();
        self.range(root, (ino, DIR_INDEX, 0), (ino, DIR_INDEX, u64::MAX), &mut items)?;
        let mut out = Vec::new();
        for (_, d) in items {
            if d.len() < 30 {
                return Err("damaged btrfs folder".into());
            }
            let loc = key(&d, 0);
            let nl = le16(&d, 27) as usize;
            let name = d.get(30..30 + nl).ok_or("damaged btrfs folder")?;
            let name = String::from_utf8_lossy(name).into_owned();
            let (t, i) = if loc.1 != ROOT_ITEM {
                (tree, loc.0)
            } else if self.subvolume_here(tree, ino, loc.0, &name)? {
                (loc.0, TOP_DIR)
            } else {
                // a subvolume entered only where it was made: a snapshot of its parent copied
                // the entry, which shows as an empty folder (as Linux shows it)
                (tree, EMPTY_SUBVOL_DIR)
            };
            out.push(DirEnt { name, tree: t, ino: i, kind: d[29] });
        }
        if self.dirs.len() >= 8 {
            self.dirs.remove(0);
        }
        self.dirs.push(((tree, ino), out.clone()));
        Ok(out)
    }

    /// Subvolume `child` hangs from folder `dir` of tree `parent` under this name.
    fn subvolume_here(&mut self, parent: u64, dir: u64, child: u64, name: &str) -> Result<bool, String> {
        let r = self.item(self.root_tree, (parent, ROOT_REF, child))?;
        Ok(r.is_some_and(|d| d.len() >= 18 && le64(&d, 0) == dir && d.get(18..18 + le16(&d, 16) as usize) == Some(name.as_bytes())))
    }

    fn lookup(&mut self, path: &str) -> Result<(u64, u64, Inode), String> {
        let (mut tree, mut ino) = (FS_TREE, TOP_DIR);
        let mut node = self.inode(tree, ino)?;
        for part in path.split('/').filter(|s| !s.is_empty()) {
            if !node.is_dir() {
                return Err("not a directory".into());
            }
            let e = self.dir(tree, ino)?.into_iter().find(|e| e.name == part).ok_or("not found")?;
            (tree, ino) = (e.tree, e.ino);
            node = self.inode(tree, ino)?;
        }
        Ok((tree, ino, node))
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let (tree, ino, node) = self.lookup(path)?;
        if !node.is_dir() {
            return Err("not a directory".into());
        }
        let mut out = Vec::new();
        for e in self.dir(tree, ino)? {
            match self.inode(e.tree, e.ino) {
                Ok(n) => out.push(Entry { name: e.name, is_dir: n.is_dir(), size: if n.is_dir() { 0 } else { n.size }, mtime: n.mtime }),
                Err(_) => out.push(Entry { name: e.name, is_dir: e.kind == 2, size: 0, mtime: 0 }),
            }
        }
        Ok(out)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        let (_, _, n) = self.lookup(path)?;
        let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
        Ok(Entry { name, is_dir: n.is_dir(), size: if n.is_dir() { 0 } else { n.size }, mtime: n.mtime })
    }

    fn file_map(&mut self, tree: u64, ino: u64, size: u64) -> Result<FileMap, String> {
        let root = self.tree(tree)?;
        let mut items = Vec::new();
        self.range(root, (ino, EXTENT_DATA, 0), (ino, EXTENT_DATA, u64::MAX), &mut items)?;
        let mut pieces = Vec::new();
        for (k, d) in items {
            if d.len() < 21 {
                return Err("damaged btrfs file".into());
            }
            let (ram, comp, kind) = (le64(&d, 8), d[16], d[20]);
            if d[17] != 0 || le16(&d, 18) != 0 {
                return Err("This btrfs file is encrypted, which GH.OS.T can't read.".into());
            }
            match kind {
                0 => {
                    let data = if comp == 0 { d[21..].to_vec() } else { unpack(comp, &d[21..], ram as usize, self.sectorsize as usize)? };
                    pieces.push((k.2, data.len() as u64, Piece::Inline(data)));
                }
                1 | 2 if d.len() >= 53 => {
                    let (bytenr, disk_len, offset, num) = (le64(&d, 21), le64(&d, 29), le64(&d, 37), le64(&d, 45));
                    let p = if kind == 2 || bytenr == 0 { Piece::Zero } else { Piece::Disk { bytenr, disk_len, ram, offset, comp } };
                    pieces.push((k.2, num, p));
                }
                _ => return Err("damaged btrfs file".into()),
            }
        }
        Ok(FileMap { size, pieces })
    }

    /// Up to `buf.len()` bytes of a file from `off` (0 at the end). A symbolic link reads as
    /// the path it points to.
    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        if !matches!(&self.file, Some((p, _)) if p == path) {
            let (tree, ino, n) = self.lookup(path)?;
            if n.is_dir() {
                return Err("is a directory".into());
            }
            let map = self.file_map(tree, ino, n.size)?;
            self.file = Some((path.to_string(), map));
        }
        let (p, map) = self.file.take().unwrap();
        let r = self.read_mapped(&map, off, buf);
        self.file = Some((p, map));
        r
    }

    fn read_mapped(&mut self, map: &FileMap, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        if off >= map.size {
            return Ok(0);
        }
        let n = ((map.size - off) as usize).min(buf.len());
        let buf = &mut buf[..n];
        buf.fill(0);
        let end = off + n as u64;
        for (fo, len, piece) in &map.pieces {
            let (a, z) = ((*fo).max(off), (fo + len).min(end));
            if a >= z {
                continue;
            }
            let dst = &mut buf[(a - off) as usize..(z - off) as usize];
            match piece {
                Piece::Inline(d) => {
                    let s = ((a - fo) as usize).min(d.len());
                    let m = (d.len() - s).min(dst.len());
                    dst[..m].copy_from_slice(&d[s..s + m]);
                }
                Piece::Zero => {}
                Piece::Disk { bytenr, offset, comp: 0, .. } => self.read_logical(bytenr + offset + (a - fo), dst)?,
                Piece::Disk { bytenr, disk_len, ram, offset, comp } => {
                    if !matches!(&self.unpacked, Some((b, _)) if b == bytenr) {
                        let mut raw = vec![0u8; (*disk_len).min(1 << 20) as usize];
                        self.read_logical(*bytenr, &mut raw)?;
                        let data = unpack(*comp, &raw, (*ram).min(16 << 20) as usize, self.sectorsize as usize)?;
                        self.unpacked = Some((*bytenr, data));
                    }
                    let data = &self.unpacked.as_ref().unwrap().1;
                    let s = ((offset + (a - fo)) as usize).min(data.len());
                    let m = (data.len() - s).min(dst.len());
                    dst[..m].copy_from_slice(&data[s..s + m]);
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

/// A compressed extent's bytes, unpacked (`ram` bytes).
fn unpack(comp: u8, src: &[u8], ram: usize, sectorsize: usize) -> Result<Vec<u8>, String> {
    let mut out = match comp {
        1 => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, ram).map_err(|_| "damaged btrfs file (zlib)".to_string())?,
        2 => {
            // a total length, then pieces of up to a sector each, each with its length; a
            // length never straddles a sector boundary (zeros pad to the next sector)
            if src.len() < 4 {
                return Err("damaged btrfs file (LZO)".into());
            }
            let total = (le32(src, 0) as usize).min(src.len());
            let mut out = Vec::with_capacity(ram);
            let mut p = 4;
            while p + 4 <= total && out.len() < ram {
                if sectorsize - p % sectorsize < 4 {
                    p += sectorsize - p % sectorsize;
                    continue;
                }
                let n = le32(src, p) as usize;
                p += 4;
                let seg = src.get(p..p + n).ok_or("damaged btrfs file (LZO)")?;
                lzo1x(seg, &mut out, ram)?;
                p += n;
            }
            out
        }
        3 => {
            // one zstd frame (zeros pad the rest of the last sector)
            let mut d = ruzstd::decoding::FrameDecoder::new();
            let mut input = src;
            d.init(&mut input).map_err(|_| "damaged btrfs file (zstd)".to_string())?;
            d.decode_blocks(&mut input, ruzstd::decoding::BlockDecodingStrategy::All).map_err(|_| "damaged btrfs file (zstd)".to_string())?;
            d.collect().ok_or("damaged btrfs file (zstd)")?
        }
        c => return Err(format!("btrfs compression {c} isn't one GH.OS.T knows")),
    };
    out.resize(ram, 0);
    Ok(out)
}

/// LZO1X decompression (Linux's lzo1x_decompress_safe, which btrfs uses), appending to `out`,
/// which may grow to `limit` bytes. Matches reach back only into this piece's own output.
pub fn lzo1x(src: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<(), String> {
    let bad = || "damaged LZO data".to_string();
    let get = |i: usize| src.get(i).copied().map(|b| b as usize).ok_or_else(bad);
    // a long run: zero bytes each add 255, then a final byte
    let ext = |ip: &mut usize| -> Result<usize, String> {
        let mut zeros = 0;
        while get(*ip)? == 0 {
            zeros += 1;
            *ip += 1;
        }
        let v = get(*ip)?;
        *ip += 1;
        Ok(zeros * 255 + v)
    };
    let le16 = |ip: usize| -> Result<usize, String> { Ok(get(ip)? | get(ip + 1)? << 8) };
    let start = out.len();
    let mut ip = 0;
    // "lzo-rle" streams start with 17 and a version byte (btrfs writes plain LZO1X)
    let mut rle = false;
    if src.len() >= 5 && src[0] == 17 {
        rle = src[1] != 0;
        ip = 2;
    }
    let copy_lits = |ip: &mut usize, n: usize, out: &mut Vec<u8>| -> Result<(), String> {
        let s = src.get(*ip..*ip + n).ok_or_else(bad)?;
        if out.len() + n > limit {
            return Err(bad());
        }
        out.extend_from_slice(s);
        *ip += n;
        Ok(())
    };
    let mut state;
    let first = get(ip)?;
    if first > 17 {
        ip += 1;
        let t = first - 17;
        copy_lits(&mut ip, t, out)?;
        state = if t < 4 { t } else { 4 };
    } else {
        state = 0;
    }
    loop {
        let t = get(ip)?;
        ip += 1;
        let (dist, len, next);
        if t < 16 {
            if state == 0 {
                // a run of literals
                let n = if t == 0 { 15 + ext(&mut ip)? } else { t } + 3;
                copy_lits(&mut ip, n, out)?;
                state = 4;
                continue;
            }
            next = t & 3;
            if state != 4 {
                dist = 1 + (t >> 2) + (get(ip)? << 2);
                len = 2;
            } else {
                dist = 1 + 0x800 + (t >> 2) + (get(ip)? << 2);
                len = 3;
            }
            ip += 1;
        } else if t >= 64 {
            next = t & 3;
            dist = 1 + ((t >> 2) & 7) + (get(ip)? << 3);
            ip += 1;
            len = (t >> 5) + 1;
        } else if t >= 32 {
            let l = if t & 31 == 0 { 31 + ext(&mut ip)? } else { t & 31 };
            let n = le16(ip)?;
            ip += 2;
            dist = 1 + (n >> 2);
            next = n & 3;
            len = l + 2;
        } else {
            let n0 = le16(ip)?;
            if rle && n0 & 0xFFFC == 0xFFFC && t & 0xF8 == 0x18 {
                // a run of zeros
                let z = ((t & 7) | get(ip + 2)? << 3) + 4;
                if out.len() + z > limit {
                    return Err(bad());
                }
                out.resize(out.len() + z, 0);
                ip += 3;
                copy_lits(&mut ip, n0 & 3, out)?;
                state = n0 & 3;
                continue;
            }
            let (l, n) = if t & 7 == 0 {
                let l = 7 + ext(&mut ip)?;
                (l, le16(ip)?)
            } else {
                (t & 7, n0)
            };
            ip += 2;
            let d = ((t & 8) << 11) + (n >> 2);
            if d == 0 {
                return Ok(());
            }
            dist = d + 0x4000;
            next = n & 3;
            len = l + 2;
        }
        if dist > out.len() - start || out.len() + len > limit {
            return Err(bad());
        }
        for _ in 0..len {
            let b = out[out.len() - dist];
            out.push(b);
        }
        copy_lits(&mut ip, next, out)?;
        state = next;
    }
}
