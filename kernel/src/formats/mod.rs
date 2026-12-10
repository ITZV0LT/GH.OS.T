//! Format handlers: archive readers/writers and image decoders.
//!
//! Like drivers, each handler is independent and listed in a registry, so formats can be
//! added, disabled or (later) installed as modules without touching the rest of the system.

pub mod gif;
pub mod gzip;
pub mod image;
pub mod jpegenc;
pub mod tiff;
pub mod tar;
pub mod zip;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub struct ArcEntry {
    pub path: String,
    pub size: u64,
    pub packed: u64,
    pub is_dir: bool,
    pub method: &'static str,
}

pub trait ArchiveReader {
    fn format(&self) -> &'static str;
    fn entries(&self) -> &[ArcEntry];
    /// Extract one entry. `limit` caps output size (zip-bomb protection).
    fn read(&self, index: usize, limit: usize) -> Result<Vec<u8>, String>;
}

pub struct ArchiveHandler {
    #[allow(dead_code)] // used by the module installer (Phase 4)
    pub id: &'static str,
    pub name: &'static str,
    pub detect: fn(&[u8]) -> bool,
    pub open: fn(Vec<u8>) -> Result<Box<dyn ArchiveReader>, String>,
}

/// Installed archive handlers. Add a format by adding a line here.
pub static ARCHIVE_HANDLERS: &[ArchiveHandler] = &[
    ArchiveHandler { id: "zip", name: "ZIP (stored, deflate)", detect: zip::detect, open: zip::open },
    ArchiveHandler { id: "tar", name: "TAR (ustar, GNU long names)", detect: tar::detect, open: tar::open },
    ArchiveHandler { id: "gzip", name: "gzip / tar.gz", detect: gzip::detect, open: gzip::open },
];

/// Formats recognized but not yet extractable, shown honestly in the UI.
pub const PLANNED_ARCHIVES: &[&str] = &["7z", "RAR", "XZ", "bzip2", "Zstandard", "CAB", "ISO 9660", "cpio", "LZ4"];

pub fn open_archive(data: Vec<u8>) -> Result<Box<dyn ArchiveReader>, String> {
    for h in ARCHIVE_HANDLERS {
        if (h.detect)(&data) {
            return (h.open)(data);
        }
    }
    let t = crate::fs::magic::identify(&data);
    Err(alloc::format!("No handler installed for {} yet", t.name))
}

pub fn crc32(data: &[u8]) -> u32 {
    static TABLE: spin::Once<[u32; 256]> = spin::Once::new();
    let table = TABLE.call_once(|| {
        let mut t = [0u32; 256];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            t[i as usize] = c;
        }
        t
    });
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = table[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

pub(crate) fn le16(d: &[u8], o: usize) -> u16 {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0)
}

pub(crate) fn le32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}

pub(crate) fn be32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}

/// Reject absolute paths and `..` components (path traversal / "zip slip").
pub fn safe_path(p: &str) -> Option<String> {
    let mut parts = Vec::new();
    for seg in p.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => return None,
            s if s.contains(':') => return None,
            s => parts.push(s),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}
