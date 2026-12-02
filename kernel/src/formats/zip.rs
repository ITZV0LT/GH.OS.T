//! ZIP reader (stored + deflate, ZIP64 sizes) and writer (deflate).

use super::{ArcEntry, ArchiveReader, crc32, le16, le32};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

pub fn detect(d: &[u8]) -> bool {
    d.starts_with(b"PK\x03\x04") || d.starts_with(b"PK\x05\x06")
}

struct Zip {
    data: Vec<u8>,
    entries: Vec<ArcEntry>,
    /// (local header offset, method, crc)
    meta: Vec<(usize, u16, u32)>,
}

pub fn open(data: Vec<u8>) -> Result<Box<dyn ArchiveReader>, String> {
    // Find the End Of Central Directory record (search backwards over the comment).
    let n = data.len();
    if n < 22 {
        return Err("file too small for ZIP".into());
    }
    let lo = n.saturating_sub(22 + 65535);
    let eocd = (lo..=n - 22).rev().find(|&i| le32(&data, i) == 0x0605_4b50).ok_or("ZIP directory not found")?;
    let count = le16(&data, eocd + 10) as usize;
    let mut off = le32(&data, eocd + 16) as usize;
    let mut entries = Vec::new();
    let mut meta = Vec::new();
    for _ in 0..count {
        if le32(&data, off) != 0x0201_4b50 {
            return Err("corrupt ZIP central directory".into());
        }
        let method = le16(&data, off + 10);
        let crc = le32(&data, off + 16);
        let mut csize = le32(&data, off + 20) as u64;
        let mut usize_ = le32(&data, off + 24) as u64;
        let nlen = le16(&data, off + 28) as usize;
        let xlen = le16(&data, off + 30) as usize;
        let clen = le16(&data, off + 32) as usize;
        let mut local = le32(&data, off + 42) as u64;
        let name_bytes = data.get(off + 46..off + 46 + nlen).ok_or("truncated ZIP")?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        // ZIP64 extra field
        let mut x = off + 46 + nlen;
        let xend = x + xlen;
        while x + 4 <= xend {
            let id = le16(&data, x);
            let sz = le16(&data, x + 2) as usize;
            if id == 0x0001 {
                let mut p = x + 4;
                if usize_ == 0xFFFF_FFFF {
                    usize_ = le32(&data, p) as u64 | (le32(&data, p + 4) as u64) << 32;
                    p += 8;
                }
                if csize == 0xFFFF_FFFF {
                    csize = le32(&data, p) as u64 | (le32(&data, p + 4) as u64) << 32;
                    p += 8;
                }
                if local == 0xFFFF_FFFF {
                    local = le32(&data, p) as u64 | (le32(&data, p + 4) as u64) << 32;
                }
            }
            x += 4 + sz;
        }
        let method_name = match method {
            0 => "stored",
            8 => "deflate",
            9 => "deflate64",
            12 => "bzip2",
            14 => "lzma",
            93 => "zstd",
            99 => "AES-encrypted",
            _ => "unknown",
        };
        entries.push(ArcEntry { is_dir: name.ends_with('/'), path: name, size: usize_, packed: csize, method: method_name });
        meta.push((local as usize, method, crc));
        off += 46 + nlen + xlen + clen;
    }
    Ok(Box::new(Zip { data, entries, meta }))
}

impl ArchiveReader for Zip {
    fn format(&self) -> &'static str {
        "ZIP"
    }
    fn entries(&self) -> &[ArcEntry] {
        &self.entries
    }
    fn read(&self, i: usize, limit: usize) -> Result<Vec<u8>, String> {
        let (local, method, crc) = self.meta[i];
        let e = &self.entries[i];
        if le32(&self.data, local) != 0x0403_4b50 {
            return Err("bad local header".into());
        }
        if le16(&self.data, local + 6) & 1 != 0 {
            return Err("entry is encrypted (password support planned)".into());
        }
        let start = local + 30 + le16(&self.data, local + 26) as usize + le16(&self.data, local + 28) as usize;
        let end = start.checked_add(e.packed as usize).ok_or("bad size")?;
        let raw = self.data.get(start..end).ok_or("truncated entry")?;
        if e.size as usize > limit {
            return Err(alloc::format!("entry exceeds size limit ({} bytes)", e.size));
        }
        let out = match method {
            0 => raw.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(raw, limit).map_err(|_| String::from("deflate error or size limit hit"))?,
            _ => return Err(alloc::format!("compression method '{}' not supported yet", e.method)),
        };
        if crc32(&out) != crc {
            return Err("CRC mismatch - archive is damaged".into());
        }
        Ok(out)
    }
}

/// Build a ZIP from (path, data) pairs. Directories end with '/'.
pub fn write(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in files {
        let is_dir = name.ends_with('/');
        let crc = crc32(data);
        let packed = if is_dir { Vec::new() } else { miniz_oxide::deflate::compress_to_vec(data, 6) };
        let (method, body) = if !is_dir && packed.len() < data.len() { (8u16, packed) } else { (0u16, data.clone()) };
        let off = out.len() as u32;
        let nb = name.as_bytes();
        let mut h = Vec::new();
        h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        h.extend_from_slice(&20u16.to_le_bytes());
        h.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
        h.extend_from_slice(&method.to_le_bytes());
        h.extend_from_slice(&[0, 0, 0x21, 0x00]); // time/date (1980-01-01)
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&(body.len() as u32).to_le_bytes());
        h.extend_from_slice(&(data.len() as u32).to_le_bytes());
        h.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(nb);
        out.extend_from_slice(&body);
        let mut c = Vec::new();
        c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        c.extend_from_slice(&20u16.to_le_bytes());
        c.extend_from_slice(&h[4..]);
        c.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // comment len, disk, int attrs
        c.extend_from_slice(&(if is_dir { 0x10u32 } else { 0 }).to_le_bytes());
        c.extend_from_slice(&off.to_le_bytes());
        c.extend_from_slice(nb);
        central.extend_from_slice(&c);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
