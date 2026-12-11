//! Files macOS compressed (decmpfs), for the HFS+ and APFS drivers. A 16-byte header in the
//! "com.apple.decmpfs" extended attribute gives the method and the real size. Small files keep
//! their data right after it; bigger ones keep it in the resource fork, in pieces that each
//! unpack to 64 KiB. Methods: zlib, LZVN, LZFSE, stored as is, or all zeros. LZBITMAP (some
//! newer system files) isn't known yet.

use super::lzfse;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const CHUNK: u64 = 65536;

fn le32(d: &[u8], o: usize) -> usize {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap()) as usize
}

fn bad() -> String {
    "damaged compressed file".into()
}

/// The size a compressed file really has, from its header.
pub fn size(header: &[u8]) -> Option<u64> {
    (header.len() >= 16 && &header[0..4] == b"fpmc").then(|| u64::from_le_bytes(header[8..16].try_into().unwrap()))
}

/// Unpack one piece (all of a small file, or one 64 KiB piece) of at most `max` bytes. Each
/// method marks a piece kept uncompressed with its own first byte.
fn piece(method: u32, d: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let first = d.first().copied();
    let raw = |d: &[u8]| Ok(d[1..d.len().min(max + 1)].to_vec());
    match method {
        3 | 4 if first.is_some_and(|b| b & 0x0F == 0x0F) => raw(d),
        3 | 4 => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(d, max).map_err(|_| bad()),
        7 | 8 if first == Some(0x06) => raw(d),
        7 | 8 => {
            let mut out = Vec::new();
            lzfse::lzvn(d, &mut out, 0, max)?;
            Ok(out)
        }
        11 | 12 if first == Some(0xFF) => raw(d),
        11 | 12 => {
            let mut out = Vec::new();
            lzfse::lzfse(d, &mut out, max)?;
            Ok(out)
        }
        10 if first == Some(0xCC) => raw(d),
        _ => Err(bad()),
    }
}

/// Bytes `off..off + len` of a compressed file (fewer at its end). `rsrc` gives its resource
/// fork, fetched only when the data is there.
pub fn read(header: &[u8], rsrc: impl FnOnce() -> Result<Option<Vec<u8>>, String>, off: u64, len: usize) -> Result<Vec<u8>, String> {
    let size = size(header).ok_or("damaged compressed file header")?;
    let method = le32(header, 4) as u32;
    if off >= size || len == 0 {
        return Ok(Vec::new());
    }
    let end = off.saturating_add(len as u64).min(size);
    let data = &header[16..];
    let whole = match method {
        // in the attribute
        1 | 9 => Some(if data.len() as u64 == size + 1 && data[0] == 0xCC { data[1..].to_vec() } else { data.to_vec() }),
        3 | 7 | 11 => Some(piece(method, data, size.min(1 << 31) as usize)?),
        5 => return Ok(vec![0; (end - off) as usize]),
        4 | 8 | 10 | 12 => None,
        13 | 14 => return Err("this file is compressed with LZBITMAP, which GH.OS.T can't open yet".into()),
        m => return Err(format!("this file uses macOS compression method {m}, which GH.OS.T can't open yet")),
    };
    if let Some(all) = whole {
        let s = (off as usize).min(all.len());
        return Ok(all[s..(end as usize).min(all.len())].to_vec());
    }
    // in the resource fork: where each 64 KiB piece is
    let r = rsrc()?.ok_or("compressed file without its data")?;
    let pieces: Vec<(usize, usize)> = if method == 4 {
        // a resource fork header (big-endian), then a table of (offset, length) after its
        // data offset
        if r.len() < 0x104 + 4 {
            return Err(bad());
        }
        let base = u32::from_be_bytes(r[0..4].try_into().unwrap()) as usize + 4;
        if base + 4 > r.len() {
            return Err(bad());
        }
        let count = le32(&r, base);
        (0..count).map_while(|i| (base + 12 + i * 8 <= r.len()).then(|| (base + le32(&r, base + 4 + i * 8), le32(&r, base + 8 + i * 8)))).collect()
    } else {
        // a table of offsets, one more than there are pieces (the first says how long it is)
        let first = if r.len() >= 4 { le32(&r, 0) } else { 0 };
        if first < 8 || first % 4 != 0 || first > r.len() {
            return Err(bad());
        }
        let offs: Vec<usize> = (0..first / 4).map(|i| le32(&r, i * 4)).collect();
        offs.windows(2).map(|w| (w[0], w[1].saturating_sub(w[0]))).collect()
    };
    let mut out = Vec::with_capacity((end - off) as usize);
    for i in off / CHUNK..=(end - 1) / CHUNK {
        let &(s, n) = pieces.get(i as usize).ok_or_else(bad)?;
        let d = r.get(s..s + n).ok_or_else(bad)?;
        let p = piece(method, d, CHUNK as usize)?;
        // the part of this piece that was asked for
        let at = i * CHUNK;
        let (a, z) = (off.max(at) - at, (end - at).min(p.len() as u64));
        if a < z {
            out.extend_from_slice(&p[a as usize..z as usize]);
        }
        if (p.len() as u64) < CHUNK && i < (end - 1) / CHUNK {
            return Err(bad());
        }
    }
    Ok(out)
}
