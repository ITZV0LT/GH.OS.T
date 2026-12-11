//! UDF: the filesystem of DVDs, Blu-ray discs and Windows' install ISOs (read-only), versions
//! 1.02 to 2.60: physical and sparable partitions, and 2.50's metadata partition (where Blu-ray
//! keeps its files). Disc images written once in pieces (virtual partitions) aren't read.

use super::fat::ByteIo;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// Last modified, Unix seconds (UTC).
    pub mtime: u64,
    icb: Lb,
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

/// A logical block: partition reference and block number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lb {
    part: u16,
    block: u32,
}

/// A piece of a file: `len` bytes from `at`, or zeros (not recorded).
#[derive(Clone, Copy, Debug)]
struct Ext {
    len: u64,
    at: Option<Lb>,
}

/// A file entry, as far as reading goes.
struct Fe {
    is_dir: bool,
    size: u64,
    mtime: u64,
    /// The data, when it's kept inside the entry itself.
    embedded: Option<Vec<u8>>,
    exts: Vec<Ext>,
}

#[derive(Clone)]
enum Map {
    /// Blocks of a physical partition (type 1, and sparable partitions read as written).
    Physical { start: u64 },
    /// UDF 2.50's metadata partition: blocks of the metadata file, on partition `phys`.
    Metadata { phys: usize, exts: Vec<Ext> },
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A 12-byte UDF timestamp.
fn timestamp(d: &[u8]) -> u64 {
    let tz = le16(d, 0);
    let year = le16(d, 2) as i16 as i64;
    if year == 0 || d[4] == 0 || d[5] == 0 {
        return 0;
    }
    let local = days_from_civil(year, d[4] as i64, d[5] as i64) * 86400 + d[6] as i64 * 3600 + d[7] as i64 * 60 + d[8] as i64;
    // type 1: local time, with the offset from UTC in minutes (12-bit signed; -2047 = unknown)
    let off = ((tz << 4) as i16 >> 4) as i64;
    let off = if tz >> 12 == 1 && off != -2047 { off } else { 0 };
    (local - off * 60).max(0) as u64
}

/// OSTA compressed Unicode: an 8-bit or a UTF-16 name.
fn cs0(d: &[u8]) -> String {
    match d.first() {
        Some(8) => d[1..].iter().map(|&b| b as char).collect(),
        Some(16) => char::decode_utf16(d[1..].chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]]))).map(|r| r.unwrap_or('?')).collect(),
        _ => String::new(),
    }
}

/// A dstring field: CS0, with its used length in the last byte.
fn dstring(d: &[u8]) -> String {
    let n = (*d.last().unwrap_or(&0) as usize).min(d.len().saturating_sub(1));
    cs0(&d[..n])
}

/// A descriptor tag looks right: its checksum, and its id.
fn tag_ok(d: &[u8], id: u16) -> bool {
    if d.len() < 16 || le16(d, 0) != id {
        return false;
    }
    let sum = d[..16].iter().enumerate().filter(|(i, _)| *i != 4).fold(0u8, |s, (_, b)| s.wrapping_add(*b));
    sum == d[4]
}

pub struct Udf<D: ByteIo> {
    dev: D,
    bs: u64,
    maps: Vec<Map>,
    root: Lb,
    pub label: String,
    /// "UDF 2.50" and the like.
    pub version: String,
}

impl<D: ByteIo> Udf<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        // the anchor at sector 256 says the block size (2048 on discs, 512 or 4096 on drives)
        let mut found = None;
        for bs in [2048u64, 512, 4096, 1024] {
            if 257 * bs > dev.size() {
                continue;
            }
            let mut a = vec![0u8; 512];
            dev.read_at(256 * bs, &mut a)?;
            if tag_ok(&a, 2) && le32(&a, 12) == 256 {
                found = Some((bs, a));
                break;
            }
        }
        let (bs, avdp) = found.ok_or("not a UDF volume")?;
        let (vds_len, vds_at) = (le32(&avdp, 16) as u64, le32(&avdp, 20) as u64);
        let mut parts: Vec<(u16, u64)> = Vec::new(); // (number, start block)
        let mut lvd: Option<Vec<u8>> = None;
        let mut pvd_label = String::new();
        let mut blk = vec![0u8; bs as usize];
        for i in 0..(vds_len / bs).min(256) {
            dev.read_at((vds_at + i) * bs, &mut blk)?;
            match le16(&blk, 0) {
                1 if tag_ok(&blk, 1) => pvd_label = dstring(&blk[24..56]),
                5 if tag_ok(&blk, 5) => parts.push((le16(&blk, 22), le32(&blk, 188) as u64)),
                6 if tag_ok(&blk, 6) => lvd = Some(blk.clone()),
                8 => break,
                _ => {}
            }
        }
        let lvd = lvd.ok_or("UDF: no logical volume descriptor")?;
        if le32(&lvd, 212) as u64 != bs {
            return Err("UDF: unusual logical block size".into());
        }
        let rev = le16(&lvd, 216 + 24);
        let label = {
            let l = dstring(&lvd[84..212]);
            if l.is_empty() { pvd_label } else { l }
        };
        let fsd_at = Lb { block: le32(&lvd, 248 + 4), part: le16(&lvd, 248 + 8) };
        let nmaps = le32(&lvd, 268) as usize;
        let mut maps = Vec::new();
        let mut p = 440;
        let start_of = |n: u16| parts.iter().find(|(pn, _)| *pn == n).map(|(_, s)| *s).ok_or("UDF: a partition is missing");
        let mut metadata: Vec<(usize, u16, u32)> = Vec::new(); // (map index, physical partition, metadata file block)
        for _ in 0..nmaps {
            if p + 2 > lvd.len() {
                break;
            }
            let (ty, len) = (lvd[p], lvd[p + 1] as usize);
            match ty {
                1 => maps.push(Map::Physical { start: start_of(le16(&lvd, p + 4))? }),
                2 => {
                    let ident = &lvd[p + 5..p + 28];
                    let pn = le16(&lvd, p + 38);
                    if ident.starts_with(b"UDF Metadata Partition") {
                        metadata.push((maps.len(), pn, le32(&lvd, p + 40)));
                        maps.push(Map::Physical { start: 0 });
                    } else if ident.starts_with(b"UDF Sparable Partition") {
                        maps.push(Map::Physical { start: start_of(pn)? });
                    } else {
                        return Err("This disc was written in sessions (a UDF virtual partition), which GH.OS.T doesn't read yet.".into());
                    }
                }
                _ => return Err("UDF: unknown partition map".into()),
            }
            p += len.max(6);
        }
        let mut udf = Udf { dev, bs, maps, root: Lb { part: 0, block: 0 }, label, version: format!("UDF {}.{:02x}", rev >> 8, rev & 0xFF) };
        // the metadata partition's blocks are those of its metadata file
        for (mi, pn, block) in metadata {
            let phys = udf.maps.iter().position(|m| matches!(m, Map::Physical { start } if *start == start_of(pn).unwrap_or(u64::MAX))).ok_or("UDF: the metadata partition's partition is missing")?;
            let fe = udf.fe(Lb { part: phys as u16, block })?;
            udf.maps[mi] = Map::Metadata { phys, exts: fe.exts };
        }
        let mut fsd = vec![0u8; bs as usize];
        let at = udf.offset(fsd_at)?;
        udf.dev.read_at(at, &mut fsd)?;
        if !tag_ok(&fsd, 256) {
            return Err("UDF: the file set descriptor is missing".into());
        }
        udf.root = Lb { block: le32(&fsd, 400 + 4), part: le16(&fsd, 400 + 8) };
        Ok(udf)
    }

    /// Byte offset of a logical block.
    fn offset(&self, lb: Lb) -> Result<u64, String> {
        match self.maps.get(lb.part as usize).ok_or("UDF: bad partition reference")? {
            Map::Physical { start } => Ok((start + lb.block as u64) * self.bs),
            Map::Metadata { phys, exts } => {
                let mut want = lb.block as u64 * self.bs;
                for e in exts {
                    if want < e.len {
                        let at = e.at.ok_or("UDF: hole in the metadata file")?;
                        return Ok(self.offset(Lb { part: *phys as u16, block: at.block })? + want);
                    }
                    want -= e.len;
                }
                Err("UDF: block past the metadata file".into())
            }
        }
    }

    fn read_block(&mut self, lb: Lb) -> Result<Vec<u8>, String> {
        let at = self.offset(lb)?;
        let mut b = vec![0u8; self.bs as usize];
        self.dev.read_at(at, &mut b)?;
        Ok(b)
    }

    /// Allocation descriptors (short, long or extended) into extents; `part` is the partition
    /// short ones refer to. Continuation blocks are followed.
    fn ads(&mut self, area: &[u8], kind: u16, part: u16, out: &mut Vec<Ext>, depth: u32) -> Result<(), String> {
        let w = match kind {
            0 => 8,
            1 => 16,
            2 => 20,
            _ => return Err("UDF: unknown allocation descriptors".into()),
        };
        let mut p = 0;
        while p + w <= area.len() {
            let raw = le32(area, p);
            let (len, ty) = ((raw & 0x3FFF_FFFF) as u64, raw >> 30);
            if len == 0 {
                break;
            }
            let lb = match kind {
                0 => Lb { block: le32(area, p + 4), part },
                1 => Lb { block: le32(area, p + 4), part: le16(area, p + 8) },
                _ => Lb { block: le32(area, p + 12), part: le16(area, p + 16) },
            };
            if ty == 3 {
                // the rest of the descriptors are in another block
                if depth > 64 {
                    return Err("UDF: allocation descriptors loop".into());
                }
                let b = self.read_block(lb)?;
                if !tag_ok(&b, 258) {
                    return Err("UDF: damaged allocation extent".into());
                }
                let n = (le32(&b, 20) as usize).min(b.len() - 24);
                return self.ads(&b[24..24 + n], kind, part, out, depth + 1);
            }
            out.push(Ext { len, at: if ty == 0 { Some(lb) } else { None } });
            p += w;
        }
        Ok(())
    }

    fn fe(&mut self, icb: Lb) -> Result<Fe, String> {
        let b = self.read_block(icb)?;
        let (extended, ea, ad) = if tag_ok(&b, 261) {
            (false, 168, 172)
        } else if tag_ok(&b, 266) {
            (true, 208, 212)
        } else {
            return Err("UDF: damaged file entry".into());
        };
        let file_type = b[16 + 11];
        let flags = le16(&b, 16 + 18);
        let (l_ea, l_ad) = (le32(&b, ea) as usize, le32(&b, ad) as usize);
        let start = ad + 4 + l_ea;
        if start + l_ad > b.len() {
            return Err("UDF: damaged file entry".into());
        }
        let area = b[start..start + l_ad].to_vec();
        let size = le64(&b, 56);
        let mtime = timestamp(&b[if extended { 92 } else { 84 }..]);
        let mut fe = Fe { is_dir: file_type == 4, size, mtime, embedded: None, exts: Vec::new() };
        if flags & 7 == 3 {
            fe.embedded = Some(area[..(size as usize).min(area.len())].to_vec());
        } else {
            self.ads(&area, flags & 7, icb.part, &mut fe.exts, 0)?;
        }
        Ok(fe)
    }

    fn data(&mut self, fe: &Fe, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let want = (fe.size.saturating_sub(off) as usize).min(buf.len());
        if let Some(d) = &fe.embedded {
            let s = (off as usize).min(d.len());
            let n = want.min(d.len() - s);
            buf[..n].copy_from_slice(&d[s..s + n]);
            return Ok(n);
        }
        let mut done = 0usize;
        let mut base = 0u64;
        for e in &fe.exts {
            if done == want {
                break;
            }
            let pos = off + done as u64;
            if pos < base + e.len {
                let inside = pos - base;
                let n = ((e.len - inside) as usize).min(want - done);
                match e.at {
                    Some(lb) => {
                        let at = self.offset(lb)? + inside;
                        self.dev.read_at(at, &mut buf[done..done + n])?;
                    }
                    None => buf[done..done + n].fill(0),
                }
                done += n;
            }
            base += e.len;
        }
        if done < want {
            buf[done..want].fill(0);
        }
        Ok(want)
    }

    fn entries(&mut self, dir: Lb) -> Result<Vec<Entry>, String> {
        let fe = self.fe(dir)?;
        if !fe.is_dir {
            return Err("not a directory".into());
        }
        if fe.size > 64 << 20 {
            return Err("UDF: folder too large".into());
        }
        let mut raw = vec![0u8; fe.size as usize];
        self.data(&fe, 0, &mut raw)?;
        let mut out = Vec::new();
        let mut p = 0;
        while p + 38 <= raw.len() {
            if le16(&raw, p) != 257 {
                break;
            }
            let chars = raw[p + 18];
            let l_fi = raw[p + 19] as usize;
            let icb = Lb { block: le32(&raw, p + 20 + 4), part: le16(&raw, p + 20 + 8) };
            let l_iu = le16(&raw, p + 36) as usize;
            let name_at = p + 38 + l_iu;
            let total = (38 + l_iu + l_fi + 3) & !3;
            if name_at + l_fi > raw.len() {
                break;
            }
            // not deleted, not the parent
            if chars & 0x0C == 0 {
                let name = cs0(&raw[name_at..name_at + l_fi]);
                let child = self.fe(icb)?;
                out.push(Entry { name, is_dir: child.is_dir || chars & 0x02 != 0, size: if child.is_dir { 0 } else { child.size }, mtime: child.mtime, icb });
            }
            p += total;
        }
        Ok(out)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<Entry>, String> {
        let mut dir = self.root;
        let mut cur: Option<Entry> = None;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if let Some(e) = &cur {
                if !e.is_dir {
                    return Err("not a directory".into());
                }
                dir = e.icb;
            }
            let list = self.entries(dir)?;
            let found = list.iter().find(|e| e.name == part).or_else(|| list.iter().find(|e| e.name.eq_ignore_ascii_case(part)));
            cur = Some(found.cloned().ok_or("not found")?);
        }
        Ok(cur)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = match self.lookup(path)? {
            None => self.root,
            Some(e) if e.is_dir => e.icb,
            Some(_) => return Err("not a directory".into()),
        };
        self.entries(dir)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        Ok(self.lookup(path)?.unwrap_or(Entry { name: String::new(), is_dir: true, size: 0, mtime: 0, icb: self.root }))
    }

    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let e = self.lookup(path)?.ok_or("is a directory")?;
        if e.is_dir {
            return Err("is a directory".into());
        }
        let fe = self.fe(e.icb)?;
        self.data(&fe, off, buf)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let e = self.lookup(path)?.ok_or("is a directory")?;
        if e.is_dir {
            return Err("is a directory".into());
        }
        let fe = self.fe(e.icb)?;
        let mut out = vec![0u8; (fe.size as usize).min(max)];
        let n = self.data(&fe, 0, &mut out)?;
        out.truncate(n);
        Ok(out)
    }
}
