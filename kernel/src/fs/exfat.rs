//! exFAT (read-only for now). Self-contained like `fat.rs` so the host tool can test it.

// Shared with the host tool (tools/ghostimg), which uses parts the kernel does not.
#![allow(dead_code)]

use super::fat::ByteIo;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    cluster: u32,
    contiguous: bool,
}

pub struct ExFat<D: ByteIo> {
    dev: D,
    cluster_bytes: u64,
    fat_offset: u64,
    heap_offset: u64,
    clusters: u32,
    root_cluster: u32,
    pub label: String,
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

fn dos_to_epoch(ts: u32) -> u64 {
    let date = ts >> 16;
    let time = ts & 0xFFFF;
    let (y, m, d) = (1980 + (date >> 9) as i64, ((date >> 5) & 15) as i64, (date & 31) as i64);
    if m == 0 || d == 0 {
        return 0;
    }
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    (days * 86400 + ((time >> 11) * 3600 + ((time >> 5) & 63) * 60 + (time & 31) * 2) as i64).max(0) as u64
}

impl<D: ByteIo> ExFat<D> {
    pub fn open(mut dev: D) -> Result<Self, String> {
        let mut b = [0u8; 512];
        dev.read_at(0, &mut b)?;
        if &b[3..11] != b"EXFAT   " {
            return Err("not an exFAT volume".into());
        }
        let bps = 1u64 << b[108];
        let spc = 1u64 << b[109];
        let mut fs = ExFat {
            dev,
            cluster_bytes: bps * spc,
            fat_offset: le32(&b, 80) as u64 * bps,
            heap_offset: le32(&b, 88) as u64 * bps,
            clusters: le32(&b, 92),
            root_cluster: le32(&b, 96),
            label: String::new(),
        };
        let root = fs.read_chain(fs.root_cluster, None, false)?;
        for s in root.chunks(32) {
            if s[0] == 0 {
                break;
            }
            if s[0] == 0x83 {
                let n = (s[1] as usize).min(11);
                let units: Vec<u16> = (0..n).map(|i| le16(s, 2 + i * 2)).collect();
                fs.label = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
            }
        }
        Ok(fs)
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.heap_offset + (c as u64 - 2) * self.cluster_bytes
    }

    /// Read a cluster run. `len` limits the bytes; `contiguous` = NoFatChain.
    fn read_chain(&mut self, first: u32, len: Option<u64>, contiguous: bool) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        if first < 2 {
            return Ok(out);
        }
        if contiguous {
            let n = len.ok_or("contiguous run without length")?;
            let mut buf = vec![0u8; n as usize];
            self.dev.read_at(self.cluster_offset(first), &mut buf)?;
            return Ok(buf);
        }
        let mut c = first;
        let mut steps = 0;
        while c >= 2 && c < self.clusters + 2 {
            let mut buf = vec![0u8; self.cluster_bytes as usize];
            self.dev.read_at(self.cluster_offset(c), &mut buf)?;
            out.extend_from_slice(&buf);
            if len.is_some_and(|l| out.len() as u64 >= l) {
                break;
            }
            let mut e = [0u8; 4];
            self.dev.read_at(self.fat_offset + c as u64 * 4, &mut e)?;
            c = u32::from_le_bytes(e);
            steps += 1;
            if steps > self.clusters {
                return Err("cluster chain loops".into());
            }
        }
        if let Some(l) = len {
            out.truncate(l as usize);
        }
        Ok(out)
    }

    fn entries(&mut self, cluster: u32, len: Option<u64>, contiguous: bool) -> Result<Vec<Entry>, String> {
        let raw = self.read_chain(cluster, len, contiguous)?;
        let mut out = Vec::new();
        let slots: Vec<&[u8]> = raw.chunks(32).collect();
        let mut i = 0;
        while i < slots.len() {
            let s = slots[i];
            if s[0] == 0 {
                break;
            }
            if s[0] != 0x85 {
                i += 1;
                continue;
            }
            let secondary = s[1] as usize;
            let attrs = le16(s, 4);
            let mtime = dos_to_epoch(le32(s, 12));
            let Some(stream) = slots.get(i + 1).filter(|x| x[0] == 0xC0) else {
                i += 1;
                continue;
            };
            let name_len = stream[3] as usize;
            let mut units = Vec::with_capacity(name_len);
            for k in 0..secondary.saturating_sub(1) {
                let Some(n) = slots.get(i + 2 + k).filter(|x| x[0] == 0xC1) else { break };
                for j in 0..15 {
                    if units.len() < name_len {
                        units.push(le16(n, 2 + j * 2));
                    }
                }
            }
            out.push(Entry {
                name: char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect(),
                is_dir: attrs & 0x10 != 0,
                size: le64(stream, 24),
                mtime,
                cluster: le32(stream, 20),
                contiguous: stream[1] & 0x02 != 0,
            });
            i += 1 + secondary;
        }
        Ok(out)
    }

    fn lookup(&mut self, path: &str) -> Result<Option<Entry>, String> {
        let mut cur: Option<Entry> = None;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let list = match &cur {
                None => self.entries(self.root_cluster, None, false)?,
                Some(e) if e.is_dir => self.entries(e.cluster, Some(e.size), e.contiguous)?,
                _ => return Err("not a directory".into()),
            };
            cur = Some(list.into_iter().find(|e| e.name.eq_ignore_ascii_case(part)).ok_or_else(|| "not found".to_string())?);
        }
        Ok(cur)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        match self.lookup(path)? {
            None => self.entries(self.root_cluster, None, false),
            Some(e) if e.is_dir => self.entries(e.cluster, Some(e.size), e.contiguous),
            _ => Err("not a directory".into()),
        }
    }

    pub fn stat(&mut self, path: &str) -> Result<Entry, String> {
        Ok(self.lookup(path)?.unwrap_or(Entry { name: String::new(), is_dir: true, size: 0, mtime: 0, cluster: 0, contiguous: false }))
    }

    pub fn read(&mut self, path: &str) -> Result<Vec<u8>, String> {
        match self.lookup(path)? {
            Some(e) if !e.is_dir => self.read_chain(e.cluster, Some(e.size), e.contiguous),
            _ => Err("is a directory".into()),
        }
    }

    /// The first `max` bytes of a file (all of it if it is smaller).
    pub fn read_head(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        match self.lookup(path)? {
            Some(e) if !e.is_dir => self.read_chain(e.cluster, Some(e.size.min(max as u64)), e.contiguous),
            _ => Err("is a directory".into()),
        }
    }
}
