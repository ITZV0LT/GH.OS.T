//! ISO 9660: the CD, DVD and disc-image filesystem (read-only), with the Rock Ridge extensions
//! (Unix names, symbolic links, times, folders nested deeper than 8 levels) and Joliet
//! (Windows' Unicode names). Rock Ridge names win, then Joliet's, then the plain ISO names
//! ("README.TXT;1" shown as "README.TXT"). Files over 4 GiB, recorded as several extents, are
//! joined.

use super::fat::ByteIo;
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
    /// Where the data is: (byte offset, length) for each extent.
    extents: Vec<(u64, u64)>,
    /// A Rock Ridge symbolic link's target.
    pub symlink: Option<String>,
}

fn le16(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([d[o], d[o + 1]])
}
fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// A directory record's 7-byte date: years since 1900, month, day, hour, minute, second, and the
/// offset from UTC in 15-minute steps.
fn record_time(d: &[u8]) -> u64 {
    if d[1] == 0 || d[2] == 0 {
        return 0;
    }
    let days = days_from_civil(1900 + d[0] as i64, d[1] as i64, d[2] as i64);
    let local = days * 86400 + d[3] as i64 * 3600 + d[4] as i64 * 60 + d[5] as i64;
    (local - (d[6] as i8) as i64 * 15 * 60).max(0) as u64
}

/// Rock Ridge's "TF" times may be in the 17-byte volume descriptor format instead.
fn long_time(d: &[u8]) -> u64 {
    let n = |a: usize, b: usize| d[a..b].iter().fold(0i64, |v, c| v * 10 + c.wrapping_sub(b'0') as i64);
    let y = n(0, 4);
    if y == 0 {
        return 0;
    }
    let days = days_from_civil(y, n(4, 6), n(6, 8));
    let local = days * 86400 + n(8, 10) * 3600 + n(10, 12) * 60 + n(12, 14);
    (local - (d[16] as i8) as i64 * 15 * 60).max(0) as u64
}

/// Which names a volume's directories are read with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Names {
    Plain,
    Joliet,
    /// Rock Ridge, with this many bytes skipped at the start of each System Use area.
    RockRidge(usize),
}

pub struct Iso<D: ByteIo> {
    dev: D,
    /// Bytes of the disc before this volume's start: hybrid USB images often have a partition
    /// that starts 32 KiB in, at the volume descriptors themselves.
    shift: u64,
    bs: u64,
    root: (u64, u64),
    names: Names,
    pub label: String,
    /// "ISO 9660", "ISO 9660 + Joliet" or "ISO 9660 + Rock Ridge".
    pub flavor: &'static str,
}

impl<D: ByteIo> Iso<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut id = [0u8; 6];
        let shift = if dev.size() > 32774 && dev.read_at(32768, &mut id).is_ok() && &id[1..6] == b"CD001" {
            0
        } else if dev.read_at(0, &mut id).is_ok() && &id[1..6] == b"CD001" {
            32768
        } else {
            return Err("not an ISO 9660 volume".into());
        };
        let mut pvd: Option<Vec<u8>> = None;
        let mut svd: Option<Vec<u8>> = None;
        for i in 16..16 + 64u64 {
            if (i + 1) * 2048 > dev.size() + shift {
                break;
            }
            let mut d = vec![0u8; 2048];
            dev.read_at(i * 2048 - shift, &mut d)?;
            if &d[1..6] != b"CD001" {
                break;
            }
            match d[0] {
                1 if pvd.is_none() => pvd = Some(d),
                // Joliet: a supplementary descriptor whose escape sequence names UCS-2
                2 if matches!(&d[88..91], b"%/@" | b"%/C" | b"%/E") => svd = Some(d),
                255 => break,
                _ => {}
            }
        }
        let pvd = pvd.ok_or("not an ISO 9660 volume")?;
        let bs = (le16(&pvd, 128) as u64).clamp(512, 2048);
        let rec = |d: &[u8]| (le32(d, 156 + 2) as u64, le32(d, 156 + 10) as u64);
        let label = |d: &[u8], ucs2: bool| -> String {
            let s = if ucs2 {
                let units: Vec<u16> = d[40..72].chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect::<String>()
            } else {
                String::from_utf8_lossy(&d[40..72]).into_owned()
            };
            String::from(s.trim_end_matches(['\0', ' ']))
        };
        let mut iso = Iso { dev, shift, bs, root: rec(&pvd), names: Names::Plain, label: label(&pvd, false), flavor: "ISO 9660" };
        // Rock Ridge: the root's "." record starts its System Use area with "SP"
        if let Some(skip) = iso.rock_ridge_skip() {
            iso.names = Names::RockRidge(skip);
            iso.flavor = "ISO 9660 + Rock Ridge";
        } else if let Some(s) = &svd {
            iso.names = Names::Joliet;
            iso.flavor = "ISO 9660 + Joliet";
            iso.root = rec(s);
            let l = label(s, true);
            if !l.is_empty() {
                iso.label = l;
            }
        }
        Ok(iso)
    }

    /// Read at an offset on the disc.
    fn rd(&mut self, at: u64, buf: &mut [u8]) -> Result<(), String> {
        self.dev.read_at(at.checked_sub(self.shift).ok_or("corrupt ISO 9660: data before the volume")?, buf)
    }

    fn rock_ridge_skip(&mut self) -> Option<usize> {
        let mut d = vec![0u8; self.bs as usize];
        self.rd(self.root.0 * self.bs, &mut d).ok()?;
        let len = d[0] as usize;
        let su = 33 + d[32] as usize + (d[32] as usize + 1) % 2;
        if len < su + 7 || &d[su..su + 2] != b"SP" || d[su + 4] != 0xBE || d[su + 5] != 0xEF {
            return None;
        }
        Some(d[su + 6] as usize)
    }

    /// The System Use entries of a record (following continuation areas).
    fn susp(&mut self, rec: &[u8], skip: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let start = 33 + rec[32] as usize + (rec[32] as usize + 1) % 2 + skip;
        let mut area = if start < rec.len() { rec[start..].to_vec() } else { Vec::new() };
        for _ in 0..16 {
            let mut next = None;
            let mut p = 0;
            while p + 4 <= area.len() {
                let l = area[p + 2] as usize;
                if l < 4 || p + l > area.len() {
                    break;
                }
                let e = area[p..p + l].to_vec();
                if &e[..2] == b"CE" && l >= 28 {
                    next = Some((le32(&e, 4) as u64, le32(&e, 12) as u64, le32(&e, 20) as u64));
                } else if &e[..2] == b"ST" {
                    break;
                }
                out.push(e);
                p += l;
            }
            let Some((lba, off, len)) = next else { break };
            let mut a = vec![0u8; len.min(64 * 1024) as usize];
            if self.rd(lba * self.bs + off, &mut a).is_err() {
                break;
            }
            area = a;
        }
        out
    }

    fn entries(&mut self, dir: (u64, u64)) -> Result<Vec<Entry>, String> {
        let (lba, len) = dir;
        if len > 64 << 20 {
            return Err("corrupt ISO 9660: folder too large".into());
        }
        let mut buf = vec![0u8; len as usize];
        self.rd(lba * self.bs, &mut buf)?;
        let mut out: Vec<Entry> = Vec::new();
        let mut pos = 0usize;
        let mut continuing = false;
        while pos < buf.len() {
            let rlen = buf[pos] as usize;
            if rlen == 0 {
                // records don't cross sectors: the rest of this one is padding
                pos = (pos / self.bs as usize + 1) * self.bs as usize;
                continue;
            }
            if rlen < 34 || pos + rlen > buf.len() {
                break;
            }
            let rec = buf[pos..pos + rlen].to_vec();
            pos += rlen;
            let name_len = rec[32] as usize;
            if 33 + name_len > rec.len() {
                continue;
            }
            let raw = &rec[33..33 + name_len];
            if name_len == 1 && raw[0] <= 1 {
                continue; // "." and ".."
            }
            let flags = rec[25];
            let extent = (le32(&rec, 2) as u64 * self.bs, le32(&rec, 10) as u64);
            if continuing {
                // the next extent of a file recorded in pieces
                if let Some(last) = out.last_mut() {
                    last.extents.push(extent);
                    last.size += extent.1;
                }
                continuing = flags & 0x80 != 0;
                continue;
            }
            continuing = flags & 0x80 != 0;
            let mut name = match self.names {
                Names::Joliet => {
                    let units: Vec<u16> = raw.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                    char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect::<String>()
                }
                _ => String::from_utf8_lossy(raw).into_owned(),
            };
            let mut from_rr = false;
            let mut e = Entry { name: String::new(), is_dir: flags & 0x02 != 0, size: extent.1, mtime: record_time(&rec[18..25]), extents: vec![extent], symlink: None };
            if let Names::RockRidge(skip) = self.names {
                let mut nm = String::new();
                let mut hidden = false;
                for s in self.susp(&rec, skip) {
                    match &s[..2] {
                        b"NM" if s.len() >= 5 => {
                            if s[4] & 0x6 == 0 {
                                nm.push_str(&String::from_utf8_lossy(&s[5..]));
                            }
                        }
                        b"RE" => hidden = true,
                        b"CL" if s.len() >= 12 => {
                            // a folder moved elsewhere to stay within 8 levels
                            let at = le32(&s, 4) as u64;
                            let mut d = vec![0u8; self.bs as usize];
                            self.rd(at * self.bs, &mut d)?;
                            e.is_dir = true;
                            e.extents = vec![(at * self.bs, le32(&d, 10) as u64)];
                            e.size = le32(&d, 10) as u64;
                        }
                        b"SL" if s.len() >= 5 => {
                            let target = e.symlink.get_or_insert_with(String::new);
                            let mut p = 5;
                            while p + 2 <= s.len() {
                                let (cf, cl) = (s[p], s[p + 1] as usize);
                                if p + 2 + cl > s.len() {
                                    break;
                                }
                                if !target.is_empty() && !target.ends_with('/') {
                                    target.push('/');
                                }
                                match cf & 0x0E {
                                    0x02 => target.push('.'),
                                    0x04 => target.push_str(".."),
                                    0x08 => target.push('/'),
                                    _ => target.push_str(&String::from_utf8_lossy(&s[p + 2..p + 2 + cl])),
                                }
                                p += 2 + cl;
                            }
                        }
                        b"TF" if s.len() >= 5 => {
                            // creation, modification, ... in the order of the flag bits
                            let f = s[4];
                            let w = if f & 0x80 != 0 { 17 } else { 7 };
                            let mut p = 5;
                            if f & 0x01 != 0 {
                                p += w;
                            }
                            if f & 0x02 != 0 && p + w <= s.len() {
                                e.mtime = if w == 17 { long_time(&s[p..p + 17]) } else { record_time(&s[p..p + 7]) };
                            }
                        }
                        _ => {}
                    }
                }
                if hidden {
                    continue;
                }
                if !nm.is_empty() {
                    name = nm;
                    from_rr = true;
                }
            }
            if !from_rr {
                // plain and Joliet names carry a version ("README.TXT;1"), and files without an
                // extension a trailing dot
                if let Some(i) = name.rfind(';') {
                    if name[i + 1..].bytes().all(|b| b.is_ascii_digit()) {
                        name.truncate(i);
                    }
                }
                if !e.is_dir {
                    while name.ends_with('.') {
                        name.pop();
                    }
                }
            }
            if e.symlink.is_some() {
                e.size = 0;
            }
            e.name = name;
            out.push(e);
        }
        Ok(out)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<Entry>, String> {
        let mut dir = self.root;
        let mut cur: Option<Entry> = None;
        let exact = matches!(self.names, Names::RockRidge(_));
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if let Some(e) = &cur {
                if !e.is_dir {
                    return Err("not a directory".into());
                }
                dir = e.extents[0];
                dir.0 /= self.bs;
            }
            let list = self.entries(dir)?;
            let found = list.iter().find(|e| e.name == part).or_else(|| if exact { None } else { list.iter().find(|e| e.name.eq_ignore_ascii_case(part)) });
            cur = Some(found.cloned().ok_or("not found")?);
        }
        Ok(cur)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let dir = match self.lookup(path)? {
            None => self.root,
            Some(e) if e.is_dir => (e.extents[0].0 / self.bs, e.extents[0].1),
            Some(_) => return Err("not a directory".into()),
        };
        self.entries(dir)
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        Ok(self.lookup(path)?.unwrap_or(Entry { name: String::new(), is_dir: true, size: 0, mtime: 0, extents: vec![(self.root.0 * self.bs, self.root.1)], symlink: None }))
    }

    pub fn read_at(&mut self, path: &str, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let e = self.lookup(path)?.ok_or("is a directory")?;
        if e.is_dir {
            return Err("is a directory".into());
        }
        let mut done = 0usize;
        let mut base = 0u64;
        for &(at, len) in &e.extents {
            let want = off + done as u64;
            if done == buf.len() {
                break;
            }
            if want < base + len {
                let inside = want - base;
                let n = ((len - inside) as usize).min(buf.len() - done);
                self.rd(at + inside, &mut buf[done..done + n])?;
                done += n;
            }
            base += len;
        }
        Ok(done)
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        self.read_head(path, usize::MAX)
    }

    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let e = self.lookup(path)?.ok_or("is a directory")?;
        if e.is_dir {
            return Err("is a directory".into());
        }
        if let Some(t) = e.symlink {
            return Ok(t.into_bytes());
        }
        let n = (e.size as usize).min(max);
        let mut out = vec![0u8; n];
        let got = self.read_at(path, 0, &mut out)?;
        out.truncate(got);
        Ok(out)
    }
}
