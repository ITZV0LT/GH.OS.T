//! Disk image files attached as drives: raw images and ISOs, VHD (fixed and dynamic), VHDX and
//! macOS .dmg (UDIF). An attached image is an ordinary disk to the rest of GH.OS.T: its
//! partitions are found, the pop-up asks how to open them, Disk Manager lists it.
//!
//! The image is read through the filesystem driver of the drive it is on (ranged reads), so a
//! 50 GB image costs no memory. Raw, fixed-VHD and fully allocated VHDX images can be written in
//! place; dynamic VHD, sparse VHDX and DMG images attach read-only. A file in the RAM
//! filesystem (a live session) is attached from a copy in memory.

use super::{BlockDevice, Bus, DiskInfo};
use crate::fs::diskfs::Shared;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

/// Where the image's bytes come from.
#[derive(Clone)]
enum Source {
    /// A file on a disk volume: (the volume, path inside it).
    Volume(Shared, String),
    /// A copy in memory (files in the RAM filesystem).
    Memory(Arc<Mutex<Vec<u8>>>),
}

impl Source {
    fn read(&self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        match self {
            Source::Volume(fs, path) => {
                let mut done = 0;
                while done < buf.len() {
                    let n = crate::task::lock(fs).fs().read_at(path, off + done as u64, &mut buf[done..])?;
                    if n == 0 {
                        // past the end of the file: zeros (images may be shorter than they say)
                        buf[done..].fill(0);
                        break;
                    }
                    done += n;
                }
                Ok(())
            }
            Source::Memory(m) => {
                let m = m.lock();
                let s = (off as usize).min(m.len());
                let n = (m.len() - s).min(buf.len());
                buf[..n].copy_from_slice(&m[s..s + n]);
                buf[n..].fill(0);
                Ok(())
            }
        }
    }

    fn write(&self, off: u64, data: &[u8]) -> Result<(), String> {
        match self {
            Source::Volume(fs, path) => crate::task::lock(fs).fs().write_in_place(path, off, data),
            Source::Memory(m) => {
                let mut m = m.lock();
                let end = off as usize + data.len();
                if end > m.len() {
                    return Err("write past the end of the image".into());
                }
                m[off as usize..end].copy_from_slice(data);
                Ok(())
            }
        }
    }
}

/// How virtual-disk offsets map to the file.
enum Layout {
    /// Byte for byte (raw images, ISOs, fixed VHDs).
    Flat,
    /// VHD dynamic: blocks of `block` bytes; `bat` holds each block's sector in the file
    /// (u32::MAX = never written, reads as zeros), data after a `bitmap`-byte sector bitmap.
    Vhd { block: u64, bitmap: u64, bat: Vec<u32> },
    /// VHDX: blocks of `block` bytes at the file offsets in `bat` (None = reads as zeros).
    Vhdx { block: u64, bat: Vec<Option<u64>> },
    /// DMG: chunks covering the disk, decompressed on demand.
    Dmg { chunks: Vec<Chunk>, cache: Option<(usize, Vec<u8>)> },
}

#[derive(Clone, Debug)]
struct Chunk {
    kind: u32,
    /// First sector and sector count on the virtual disk.
    sector: u64,
    count: u64,
    /// Where its (compressed) data is in the file.
    off: u64,
    len: u64,
}

pub struct ImageDisk {
    src: Source,
    layout: Layout,
    size: u64,
    sector: u32,
    name: String,
    writable: bool,
    /// The file it came from, shown in Disk Manager and used to detach.
    pub path: String,
}

// Reads past the end give 0: an image file is untrusted input and must never stop the system.
fn be32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}
fn be64(d: &[u8], o: usize) -> u64 {
    (be32(d, o) as u64) << 32 | be32(d, o + 4) as u64
}
fn le32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

/// A Windows-format GUID ("2DC27766-F623-4200-9D64-115E9BFD4A08") as stored on disk.
fn guid(s: &str) -> [u8; 16] {
    let h: Vec<u8> = s.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    let byte = |i: usize| -> u8 {
        let v = |c: u8| if c.is_ascii_digit() { c - b'0' } else { (c | 0x20) - b'a' + 10 };
        v(h[i * 2]) << 4 | v(h[i * 2 + 1])
    };
    let mut g = [0u8; 16];
    // the first three fields are little-endian
    let order = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    for (k, &i) in order.iter().enumerate() {
        g[k] = byte(i);
    }
    g
}

fn base64(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for &c in s {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// Apple Data Compression (old .dmg images).
fn adc(src: &[u8], want: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(want);
    let mut i = 0;
    while i < src.len() && out.len() < want {
        let b = src[i];
        if b & 0x80 != 0 {
            let n = (b & 0x7F) as usize + 1;
            out.extend_from_slice(src.get(i + 1..i + 1 + n).ok_or("corrupt ADC data")?);
            i += 1 + n;
            continue;
        }
        let (len, dist, step) = if b & 0x40 != 0 {
            ((b & 0x3F) as usize + 4, (*src.get(i + 1).ok_or("corrupt ADC data")? as usize) << 8 | *src.get(i + 2).ok_or("corrupt ADC data")? as usize, 3)
        } else {
            (((b >> 2) & 0x0F) as usize + 3, ((b & 3) as usize) << 8 | *src.get(i + 1).ok_or("corrupt ADC data")? as usize, 2)
        };
        if dist + 1 > out.len() {
            return Err("corrupt ADC data".into());
        }
        for _ in 0..len {
            let c = out[out.len() - dist - 1];
            out.push(c);
        }
        i += step;
    }
    Ok(out)
}

impl ImageDisk {
    fn open(src: Source, file_size: u64, path: &str, can_write: bool) -> Result<ImageDisk, String> {
        let name = crate::fs::file_name(path).to_string();
        let mut head = [0u8; 512];
        src.read(0, &mut head)?;
        let mut tail = [0u8; 512];
        if file_size >= 512 {
            src.read(file_size - 512, &mut tail)?;
        }
        let mk = |layout, size, sector, writable| ImageDisk { src: src.clone(), layout, size, sector, name: name.clone(), writable, path: path.to_string() };
        // VHDX
        if &head[0..8] == b"vhdxfile" {
            return Self::vhdx(&src, path).map(|(layout, size, sector, writable)| mk(layout, size, sector, writable && can_write));
        }
        // VHD: the footer at the end (and a copy at the start of dynamic ones)
        if &tail[0..8] == b"conectix" || (file_size % 512 == 511 && &head[0..8] == b"conectix") {
            let footer = if &tail[0..8] == b"conectix" { tail } else { head };
            let size = be64(&footer, 48);
            return match be32(&footer, 60) {
                2 => Ok(mk(Layout::Flat, size, 512, can_write)),
                3 => {
                    let dh = be64(&footer, 16);
                    let mut h = [0u8; 1024];
                    src.read(dh, &mut h)?;
                    if &h[0..8] != b"cxsparse" {
                        return Err("damaged VHD (no dynamic header)".into());
                    }
                    let (bat_off, entries, block) = (be64(&h, 16), be32(&h, 28) as usize, be32(&h, 32) as u64);
                    if block == 0 || entries > 1 << 24 {
                        return Err("damaged VHD".into());
                    }
                    let mut raw = vec![0u8; entries * 4];
                    src.read(bat_off, &mut raw)?;
                    let bat = (0..entries).map(|i| be32(&raw, i * 4)).collect();
                    let bitmap = (block / 512).div_ceil(8).div_ceil(512) * 512;
                    Ok(mk(Layout::Vhd { block, bitmap, bat }, size, 512, false))
                }
                4 => Err("this is a differencing VHD (it needs its parent disk); GH.OS.T can't attach those yet".into()),
                t => Err(format!("unknown VHD type {t}")),
            };
        }
        // DMG: the koly trailer
        if &tail[0..4] == b"koly" {
            return Self::dmg(&src, &tail).map(|(layout, size)| mk(layout, size, 512, false));
        }
        if file_size < 512 {
            return Err("too small to be a disk image".into());
        }
        // raw: an ISO uses 2048-byte sectors when it is only a CD (no partition table)
        let cd = {
            let mut pvd = [0u8; 8];
            src.read(0x8001, &mut pvd)?;
            &pvd[0..5] == b"CD001" && head[510..512] != [0x55, 0xAA]
        };
        Ok(mk(Layout::Flat, file_size, if cd { 2048 } else { 512 }, can_write && !cd))
    }

    fn vhdx(src: &Source, _path: &str) -> Result<(Layout, u64, u32, bool), String> {
        // the newer of the two headers
        let mut best: Option<(u64, [u8; 4096])> = None;
        for off in [64 * 1024u64, 128 * 1024] {
            let mut h = [0u8; 4096];
            src.read(off, &mut h)?;
            if &h[0..4] == b"head" && best.as_ref().is_none_or(|(s, _)| le64(&h, 8) > *s) {
                best = Some((le64(&h, 8), h));
            }
        }
        let (_, h) = best.ok_or("damaged VHDX (no header)")?;
        if h[48..64].iter().any(|&b| b != 0) {
            return Err("this VHDX has changes waiting in its log. Open it once in Windows (or Hyper-V) so they're applied, then attach it here.".into());
        }
        let mut regions = [0u8; 4096];
        src.read(192 * 1024, &mut regions)?;
        if &regions[0..4] != b"regi" {
            return Err("damaged VHDX (no region table)".into());
        }
        let (bat_guid, meta_guid) = (guid("2DC27766-F623-4200-9D64-115E9BFD4A08"), guid("8B7CA206-4790-4B9A-B8FE-575F050F886E"));
        let (mut bat_at, mut meta_at) = (None, None);
        for i in 0..(le32(&regions, 8) as usize).min(127) {
            let e = 16 + i * 32;
            let Some(g) = regions.get(e..e + 16) else { break };
            let (off, len) = (le64(&regions, e + 16), le32(&regions, e + 24) as u64);
            if g == bat_guid {
                bat_at = Some((off, len));
            } else if g == meta_guid {
                meta_at = Some((off, len));
            }
        }
        let (bat_off, bat_len) = bat_at.ok_or("damaged VHDX (no block table)")?;
        let (meta_off, meta_len) = meta_at.ok_or("damaged VHDX (no metadata)")?;
        let mut meta = vec![0u8; meta_len.clamp(64 * 1024, 4 << 20) as usize];
        src.read(meta_off, &mut meta)?;
        if &meta[0..8] != b"metadata" {
            return Err("damaged VHDX (bad metadata)".into());
        }
        let item = |g: [u8; 16]| -> Option<usize> {
            let n = u16::from_le_bytes([meta[10], meta[11]]) as usize;
            (0..n.min(2047)).map(|i| 32 + i * 32).find(|&e| meta.get(e..e + 16) == Some(&g[..])).map(|e| le32(&meta, e + 16) as usize)
        };
        let params = item(guid("CAA16737-FA36-4D43-B3B6-33F0AA44E76B")).ok_or("damaged VHDX (no parameters)")?;
        let block = le32(&meta, params) as u64;
        if le32(&meta, params + 4) & 2 != 0 {
            return Err("this is a differencing VHDX (it needs its parent disk); GH.OS.T can't attach those yet".into());
        }
        let size = le64(&meta, item(guid("2FA54224-CD1B-4876-B211-5DBED83BF4B8")).ok_or("damaged VHDX (no size)")?);
        let sector = item(guid("8141BF1D-A96F-4709-BA47-F233A8FAAB5F")).map(|o| le32(&meta, o)).unwrap_or(512);
        if block == 0 || !(512..=4096).contains(&sector) {
            return Err("damaged VHDX".into());
        }
        let chunk_ratio = ((1u64 << 23) * sector as u64) / block;
        let blocks = size.div_ceil(block);
        let mut raw = vec![0u8; bat_len.min(256 << 20) as usize];
        src.read(bat_off, &mut raw)?;
        let mut bat = Vec::with_capacity(blocks as usize);
        let mut full = true;
        for b in 0..blocks {
            let i = (b + b / chunk_ratio.max(1)) as usize;
            let e = if i * 8 + 8 <= raw.len() { le64(&raw, i * 8) } else { 0 };
            match e & 7 {
                6 => bat.push(Some((e >> 20) << 20)),
                7 => return Err("this VHDX depends on a parent disk; GH.OS.T can't attach it yet".into()),
                _ => {
                    full = false;
                    bat.push(None);
                }
            }
        }
        Ok((Layout::Vhdx { block, bat }, size, sector, full))
    }

    fn dmg(src: &Source, koly: &[u8]) -> Result<(Layout, u64), String> {
        let data_off = be64(koly, 0x18);
        let (xml_off, xml_len) = (be64(koly, 0xD8), be64(koly, 0xE0));
        if xml_len == 0 || xml_len > 64 << 20 {
            return Err("this .dmg has no block table GH.OS.T understands".into());
        }
        let mut xml = vec![0u8; xml_len as usize];
        src.read(xml_off, &mut xml)?;
        // every <data> of the "blkx" array is a block table ("mish")
        let start = xml.windows(15).position(|w| w == b"<key>blkx</key>").ok_or("this .dmg has no block table")?;
        let mut chunks = Vec::new();
        let mut p = start;
        while let Some(s) = xml[p..].windows(6).position(|w| w == b"<data>") {
            let s = p + s + 6;
            let Some(e) = xml[s..].windows(7).position(|w| w == b"</data>") else { break };
            let mish = base64(&xml[s..s + e]);
            p = s + e;
            if mish.len() < 0xCC || &mish[0..4] != b"mish" {
                continue;
            }
            let first = be64(&mish, 8);
            let base = be64(&mish, 0x18);
            for k in 0..be32(&mish, 0xC8) as usize {
                let c = 0xCC + k * 40;
                if c + 40 > mish.len() {
                    break;
                }
                let kind = be32(&mish, c);
                if kind == 0xFFFF_FFFF || kind == 0x7FFF_FFFE {
                    continue;
                }
                chunks.push(Chunk { kind, sector: first + be64(&mish, c + 8), count: be64(&mish, c + 16), off: data_off + base + be64(&mish, c + 24), len: be64(&mish, c + 32) });
            }
        }
        chunks.retain(|c| c.count > 0);
        chunks.sort_by_key(|c| c.sector);
        let size = chunks.last().map(|c| (c.sector + c.count) * 512).ok_or("this .dmg is empty")?;
        if let Some(c) = chunks.iter().find(|c| matches!(c.kind, 0x8000_0006 | 0x8000_0008)) {
            let what = if c.kind == 0x8000_0006 { "bzip2" } else { "LZMA" };
            return Err(format!("this .dmg is compressed with {what}; GH.OS.T opens raw, zlib, LZFSE and ADC images so far"));
        }
        Ok((Layout::Dmg { chunks, cache: None }, size))
    }

    /// Read `buf.len()` bytes of the virtual disk from `off`.
    fn read_disk(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        match &mut self.layout {
            Layout::Flat => self.src.read(off, buf),
            Layout::Vhd { block, bitmap, bat } => {
                let mut done = 0;
                while done < buf.len() {
                    let pos = off + done as u64;
                    let (b, inb) = (pos / *block, pos % *block);
                    let n = ((*block - inb) as usize).min(buf.len() - done);
                    match bat.get(b as usize).copied() {
                        Some(s) if s != u32::MAX => self.src.read(s as u64 * 512 + *bitmap + inb, &mut buf[done..done + n])?,
                        _ => buf[done..done + n].fill(0),
                    }
                    done += n;
                }
                Ok(())
            }
            Layout::Vhdx { block, bat } => {
                let mut done = 0;
                while done < buf.len() {
                    let pos = off + done as u64;
                    let (b, inb) = (pos / *block, pos % *block);
                    let n = ((*block - inb) as usize).min(buf.len() - done);
                    match bat.get(b as usize).copied().flatten() {
                        Some(at) => self.src.read(at + inb, &mut buf[done..done + n])?,
                        None => buf[done..done + n].fill(0),
                    }
                    done += n;
                }
                Ok(())
            }
            Layout::Dmg { chunks, cache } => {
                let mut done = 0;
                while done < buf.len() {
                    let pos = off + done as u64;
                    let sector = pos / 512;
                    let i = chunks.partition_point(|c| c.sector + c.count <= sector);
                    let Some(c) = chunks.get(i).cloned() else {
                        buf[done..].fill(0);
                        break;
                    };
                    let start = c.sector * 512;
                    let end = (c.sector + c.count) * 512;
                    let n = ((end - pos) as usize).min(buf.len() - done);
                    if pos < start {
                        buf[done..done + n].fill(0);
                        done += n;
                        continue;
                    }
                    let at = (pos - start) as usize;
                    match c.kind {
                        0 | 2 => buf[done..done + n].fill(0),
                        1 => self.src.read(c.off + at as u64, &mut buf[done..done + n])?,
                        _ => {
                            if cache.as_ref().is_none_or(|(k, _)| *k != i) {
                                let mut z = vec![0u8; c.len as usize];
                                self.src.read(c.off, &mut z)?;
                                let want = (c.count * 512) as usize;
                                let mut d = match c.kind {
                                    0x8000_0005 => miniz_oxide::inflate::decompress_to_vec_zlib(&z).map_err(|_| "corrupt .dmg data".to_string())?,
                                    0x8000_0004 => adc(&z, want)?,
                                    0x8000_0007 => {
                                        let mut d = Vec::with_capacity(want);
                                        crate::fs::lzfse::lzfse(&z, &mut d, want).map_err(|_| "corrupt .dmg data".to_string())?;
                                        d
                                    }
                                    k => return Err(format!("unsupported .dmg chunk type {k:#x}")),
                                };
                                d.resize(want, 0);
                                *cache = Some((i, d));
                            }
                            let d = &cache.as_ref().unwrap().1;
                            buf[done..done + n].copy_from_slice(&d[at..at + n]);
                        }
                    }
                    done += n;
                }
                Ok(())
            }
        }
    }

    fn write_disk(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        if !self.writable {
            return Err("this disk image is read-only".into());
        }
        match &self.layout {
            Layout::Flat => self.src.write(off, data),
            Layout::Vhdx { block, bat } => {
                let mut done = 0;
                while done < data.len() {
                    let pos = off + done as u64;
                    let (b, inb) = (pos / *block, pos % *block);
                    let n = ((*block - inb) as usize).min(data.len() - done);
                    let at = bat.get(b as usize).copied().flatten().ok_or("this part of the virtual disk isn't allocated")?;
                    self.src.write(at + inb, &data[done..done + n])?;
                    done += n;
                }
                Ok(())
            }
            _ => Err("this disk image is read-only".into()),
        }
    }
}

impl BlockDevice for ImageDisk {
    fn info(&self) -> DiskInfo {
        DiskInfo {
            model: self.name.clone(),
            serial: format!("image:{}", self.path),
            sectors: self.size / self.sector as u64,
            sector_size: self.sector,
            bus: Bus::Image,
            removable: true,
            write_protected: !self.writable,
            driver: "image",
        }
    }
    fn read(&mut self, lba: u64, count: u32, buf: &mut [u8]) -> Result<(), String> {
        let ss = self.sector as u64;
        self.read_disk(lba * ss, &mut buf[..(count as u64 * ss) as usize])
    }
    fn write(&mut self, lba: u64, count: u32, buf: &[u8]) -> Result<(), String> {
        let ss = self.sector as u64;
        self.write_disk(lba * ss, &buf[..(count as u64 * ss) as usize])
    }
    fn max_sectors(&self) -> u32 {
        256
    }
}

/// Attached images: (disk id, image file path, the volume holding it (0 = memory)).
static ATTACHED: Mutex<Vec<(u32, String, usize)>> = Mutex::new(Vec::new());

/// The disk id of an attached image file.
pub fn attached_id(path: &str) -> Option<u32> {
    ATTACHED.lock().iter().find(|(_, p, _)| p == path).map(|(i, _, _)| *i)
}

/// Images stored on a volume (by its shared driver's address).
pub fn backed_by(volume: usize) -> Vec<u32> {
    ATTACHED.lock().iter().filter(|(_, _, b)| *b == volume && volume != 0).map(|(i, _, _)| *i).collect()
}

/// Attach the disk image at `path` (a VFS path) as a drive; returns its disk id.
pub fn attach(vfs: &crate::fs::Vfs, path: &str) -> Result<u32, String> {
    let path = crate::fs::normalize(path);
    if let Some(id) = attached_id(&path) {
        return Ok(id);
    }
    let size = vfs.stat(&path).map_err(|e| e.msg())?.size;
    let (fs_type, ro, point) = vfs.fs_info(&path);
    let _ = fs_type;
    let src = match vfs.mounts.iter().find(|m| m.point == point).and_then(|m| m.fs.shared()) {
        Some((shared, prefix)) => {
            let rel = if point == "/" { path.clone() } else { crate::fs::normalize(&path[point.len()..]) };
            Source::Volume(shared, crate::fs::normalize(&format!("{prefix}/{rel}")))
        }
        None => {
            if size > 1 << 30 {
                return Err("images over 1 GiB need to be on a drive, not in memory".into());
            }
            Source::Memory(Arc::new(Mutex::new(vfs.read(&path).map_err(|e| e.msg())?)))
        }
    };
    let backing = match &src {
        Source::Volume(s, _) => Arc::as_ptr(s) as usize,
        Source::Memory(_) => 0,
    };
    let img = ImageDisk::open(src, size, &path, !ro)?;
    crate::klog!("image: attaching {path} ({}, {})", crate::fs::human_size(img.size), if img.writable { "read-write" } else { "read-only" });
    let id = super::register(Box::new(img));
    ATTACHED.lock().push((id, path, backing));
    Ok(id)
}

/// Detach an attached image (its volumes must be unmounted first).
pub fn detach(id: u32) {
    ATTACHED.lock().retain(|(i, _, _)| *i != id);
    super::unregister(id);
}
