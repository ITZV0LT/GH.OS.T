//! TAR reader (ustar, pax/GNU long names) and writer (ustar).

use super::{ArcEntry, ArchiveReader};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

pub fn detect(d: &[u8]) -> bool {
    d.len() >= 512 && &d[257..262] == b"ustar"
}

fn octal(field: &[u8]) -> u64 {
    // GNU base-256 for large sizes
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        return field[1..].iter().fold(0u64, |a, &b| (a << 8) | b as u64);
    }
    // (older archives pad with spaces in front)
    field.iter().skip_while(|&&b| b == b' ').take_while(|&&b| b != 0 && b != b' ').fold(0u64, |a, &b| if b.is_ascii_digit() { a * 8 + (b - b'0') as u64 } else { a })
}

fn cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

pub struct Tar {
    data: Vec<u8>,
    entries: Vec<ArcEntry>,
    offsets: Vec<usize>,
}

pub fn parse(data: Vec<u8>, format: &'static str) -> Result<Tar, String> {
    let mut entries = Vec::new();
    let mut offsets = Vec::new();
    let mut off = 0;
    let mut long_name: Option<String> = None;
    while off + 512 <= data.len() {
        let h = &data[off..off + 512];
        if h.iter().all(|&b| b == 0) {
            break;
        }
        let size = octal(&h[124..136]) as usize;
        let kind = h[156];
        let body = off + 512;
        let next = body + size.div_ceil(512) * 512;
        if body + size > data.len() {
            return Err("truncated TAR".into());
        }
        match kind {
            b'L' => {
                long_name = Some(cstr(&data[body..body + size]));
            }
            b'x' => {
                // pax header: look for "path=" record
                let text = String::from_utf8_lossy(&data[body..body + size]).into_owned();
                for rec in text.lines() {
                    if let Some(i) = rec.find(" path=") {
                        long_name = Some(String::from(&rec[i + 6..]));
                    }
                }
            }
            b'g' => {}
            _ => {
                let name = long_name.take().unwrap_or_else(|| {
                    let prefix = cstr(&h[345..500]);
                    let n = cstr(&h[0..100]);
                    if prefix.is_empty() { n } else { alloc::format!("{prefix}/{n}") }
                });
                let is_dir = kind == b'5' || name.ends_with('/');
                let method = match kind {
                    b'2' => "symlink",
                    b'1' => "hardlink",
                    _ => format,
                };
                entries.push(ArcEntry { path: name, size: size as u64, packed: size as u64, is_dir, method });
                offsets.push(body);
            }
        }
        off = next;
    }
    Ok(Tar { data, entries, offsets })
}

pub fn open(data: Vec<u8>) -> Result<Box<dyn ArchiveReader>, String> {
    Ok(Box::new(parse(data, "stored")?))
}

pub fn open_boxed(t: Tar) -> Box<dyn ArchiveReader> {
    Box::new(t)
}

impl ArchiveReader for Tar {
    fn format(&self) -> &'static str {
        "TAR"
    }
    fn entries(&self) -> &[ArcEntry] {
        &self.entries
    }
    fn read(&self, i: usize, limit: usize) -> Result<Vec<u8>, String> {
        let e = &self.entries[i];
        if e.size as usize > limit {
            return Err("entry exceeds size limit".into());
        }
        let o = self.offsets[i];
        Ok(self.data[o..o + e.size as usize].to_vec())
    }
}

/// Build a ustar archive from (path, data) pairs. Directories end with '/'.
pub fn write(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in files {
        let mut h = [0u8; 512];
        let nb = name.as_bytes();
        let n = nb.len().min(99);
        h[..n].copy_from_slice(&nb[..n]);
        let is_dir = name.ends_with('/');
        let mode: &[u8] = if is_dir { b"0000755\0" } else { b"0000644\0" };
        h[100..108].copy_from_slice(mode);
        h[108..116].copy_from_slice(b"0001750\0");
        h[116..124].copy_from_slice(b"0001750\0");
        let size = alloc::format!("{:011o}\0", if is_dir { 0 } else { data.len() });
        h[124..136].copy_from_slice(size.as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = if is_dir { b'5' } else { b'0' };
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[265..270].copy_from_slice(b"ghost");
        h[297..302].copy_from_slice(b"ghost");
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        let ck = alloc::format!("{:06o}\0 ", sum);
        h[148..156].copy_from_slice(ck.as_bytes());
        out.extend_from_slice(&h);
        if !is_dir {
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(512) * 512, 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    out
}
