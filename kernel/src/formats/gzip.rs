//! gzip: single compressed file, or a .tar.gz which is unpacked as a TAR.

use super::{ArcEntry, ArchiveReader, crc32, le32};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

pub fn detect(d: &[u8]) -> bool {
    d.len() > 18 && d[0] == 0x1F && d[1] == 0x8B && d[2] == 8
}

/// Max size we inflate a gzip stream to (raised per-entry limits still apply).
const MAX: usize = 512 * 1024 * 1024;

pub fn decompress(d: &[u8], limit: usize) -> Result<(Vec<u8>, String), String> {
    let flags = d[3];
    let mut p = 10;
    if flags & 4 != 0 {
        p += 2 + (d[p] as usize | (d[p + 1] as usize) << 8);
    }
    let mut name = String::new();
    if flags & 8 != 0 {
        let end = d[p..].iter().position(|&b| b == 0).ok_or("bad gzip header")?;
        name = String::from_utf8_lossy(&d[p..p + end]).into_owned();
        p += end + 1;
    }
    if flags & 16 != 0 {
        let end = d[p..].iter().position(|&b| b == 0).ok_or("bad gzip header")?;
        p += end + 1;
    }
    if flags & 2 != 0 {
        p += 2;
    }
    let body = d.get(p..d.len().saturating_sub(8)).ok_or("truncated gzip")?;
    let out = miniz_oxide::inflate::decompress_to_vec_with_limit(body, limit).map_err(|_| String::from("inflate failed or size limit hit"))?;
    if crc32(&out) != le32(d, d.len() - 8) {
        return Err("gzip CRC mismatch".into());
    }
    Ok((out, name))
}

struct Single {
    entries: Vec<ArcEntry>,
    data: Vec<u8>,
}

pub fn open(data: Vec<u8>) -> Result<Box<dyn ArchiveReader>, String> {
    let packed = data.len() as u64;
    let (out, name) = decompress(&data, MAX)?;
    if super::tar::detect(&out) {
        return Ok(super::tar::open_boxed(super::tar::parse(out, "tar.gz")?));
    }
    let name = if name.is_empty() { String::from("contents") } else { name };
    let entries = alloc::vec![ArcEntry { path: name, size: out.len() as u64, packed, is_dir: false, method: "deflate" }];
    Ok(Box::new(Single { entries, data: out }))
}

impl ArchiveReader for Single {
    fn format(&self) -> &'static str {
        "gzip"
    }
    fn entries(&self) -> &[ArcEntry] {
        &self.entries
    }
    fn read(&self, _i: usize, limit: usize) -> Result<Vec<u8>, String> {
        if self.data.len() > limit {
            return Err("exceeds size limit".into());
        }
        Ok(self.data.clone())
    }
}
