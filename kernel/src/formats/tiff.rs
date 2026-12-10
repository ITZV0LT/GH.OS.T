//! TIFF (first page): little and big endian, strips and tiles, uncompressed, LZW, PackBits,
//! Deflate and JPEG compression, the horizontal predictor, bilevel / gray / palette / RGB / CMYK /
//! YCbCr (JPEG) pictures at 1, 2, 4, 8 and 16 bits, with alpha. Written from TIFF 6.0.

use super::image::Image;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

pub fn detect(d: &[u8]) -> bool {
    d.starts_with(b"II*\0") || d.starts_with(b"MM\0*")
}

struct Tiff<'a> {
    d: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn u16(&self, o: usize) -> Option<u16> {
        let b = self.d.get(o..o + 2)?;
        Some(if self.le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) })
    }
    fn u32(&self, o: usize) -> Option<u32> {
        let b = self.d.get(o..o + 4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
    /// A tag's values (SHORT or LONG; BYTE too), inline or at the offset.
    fn values(&self, entry: usize) -> Vec<u32> {
        let (Some(typ), Some(count)) = (self.u16(entry + 2), self.u32(entry + 4)) else { return Vec::new() };
        let size = match typ {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 => 4,
            _ => return Vec::new(),
        };
        let count = count.min(1 << 20) as usize;
        let base = if size * count <= 4 { entry + 8 } else { self.u32(entry + 8).unwrap_or(0) as usize };
        (0..count)
            .map_while(|i| {
                let o = base + i * size;
                match size {
                    1 => self.d.get(o).map(|&b| b as u32),
                    2 => self.u16(o).map(|v| v as u32),
                    _ => self.u32(o),
                }
            })
            .collect()
    }
}

/// TIFF's LZW: MSB-first codes of 9 to 12 bits, widening one code early.
fn lzw(src: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit.min(1 << 24));
    let mut table: Vec<(u16, u8, u8)> = Vec::with_capacity(4096); // (prefix, last byte, first byte)
    let reset = |t: &mut Vec<(u16, u8, u8)>| {
        t.clear();
        for i in 0..256u16 {
            t.push((u16::MAX, i as u8, i as u8));
        }
        t.push((0, 0, 0)); // 256 clear
        t.push((0, 0, 0)); // 257 end
    };
    reset(&mut table);
    let mut width = 9u32;
    let (mut acc, mut nbits, mut pos) = (0u32, 0u32, 0usize);
    let mut prev: Option<u16> = None;
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let emit = |table: &Vec<(u16, u8, u8)>, mut c: u16, buf: &mut Vec<u8>| {
        buf.clear();
        while c != u16::MAX && (c as usize) < table.len() && buf.len() < 4096 {
            buf.push(table[c as usize].1);
            c = table[c as usize].0;
        }
        buf.reverse();
    };
    while out.len() < limit {
        while nbits < width {
            let Some(&b) = src.get(pos) else { return out };
            acc = acc << 8 | b as u32;
            nbits += 8;
            pos += 1;
        }
        let code = ((acc >> (nbits - width)) & ((1 << width) - 1)) as u16;
        nbits -= width;
        if code == 256 {
            reset(&mut table);
            width = 9;
            prev = None;
            continue;
        }
        if code == 257 {
            break;
        }
        match prev {
            None => {
                if code > 255 {
                    break;
                }
                out.push(code as u8);
            }
            Some(p) => {
                if (code as usize) < table.len() {
                    emit(&table, code, &mut buf);
                    let first = buf[0];
                    out.extend_from_slice(&buf);
                    if table.len() < 4096 {
                        let pf = table[p as usize].2;
                        table.push((p, first, pf));
                    }
                } else if code as usize == table.len() {
                    emit(&table, p, &mut buf);
                    let first = buf[0];
                    buf.push(first);
                    out.extend_from_slice(&buf);
                    if table.len() < 4096 {
                        let pf = table[p as usize].2;
                        table.push((p, first, pf));
                    }
                } else {
                    break;
                }
            }
        }
        prev = Some(code);
        // early change: widen when the table is one entry short of the current limit
        if table.len() + 1 >= 1 << width && width < 12 {
            width += 1;
        }
    }
    out
}

fn packbits(src: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit.min(1 << 24));
    let mut i = 0;
    while i < src.len() && out.len() < limit {
        let n = src[i] as i8;
        i += 1;
        if n >= 0 {
            let len = n as usize + 1;
            out.extend_from_slice(&src[i..(i + len).min(src.len())]);
            i += len;
        } else if n != -128 {
            let len = (1 - n as i32) as usize;
            if let Some(&b) = src.get(i) {
                out.extend(core::iter::repeat_n(b, len));
            }
            i += 1;
        }
    }
    out
}

pub fn decode(d: &[u8]) -> Result<Image, String> {
    if !detect(d) {
        return Err("not a TIFF".into());
    }
    let t = Tiff { d, le: d[0] == b'I' };
    let ifd = t.u32(4).ok_or("TIFF: truncated")? as usize;
    let n = t.u16(ifd).ok_or("TIFF: bad directory")? as usize;
    let tag = |id: u16| -> Vec<u32> {
        (0..n).map(|i| ifd + 2 + i * 12).find(|&e| t.u16(e) == Some(id)).map(|e| t.values(e)).unwrap_or_default()
    };
    let one = |v: &Vec<u32>, def: u32| v.first().copied().unwrap_or(def);
    let w = one(&tag(256), 0);
    let h = one(&tag(257), 0);
    if w == 0 || h == 0 || w as u64 * h as u64 > 40_000_000 {
        return Err("TIFF: image dimensions out of range".into());
    }
    let bits = one(&tag(258), 1);
    let compression = one(&tag(259), 1);
    let photometric = one(&tag(262), if bits == 1 { 0 } else { 1 });
    let spp = one(&tag(277), 1).clamp(1, 8);
    let planar = one(&tag(284), 1);
    let predictor = one(&tag(317), 1);
    let colormap = tag(320);
    let extra = tag(338);
    let orientation = one(&tag(274), 1);
    let jpeg_tables = {
        let e = (0..n).map(|i| ifd + 2 + i * 12).find(|&e| t.u16(e) == Some(347));
        e.and_then(|e| {
            let count = t.u32(e + 4)? as usize;
            let off = t.u32(e + 8)? as usize;
            d.get(off..off + count).map(|s| s.to_vec())
        })
    };
    if planar == 2 && spp > 1 {
        return Err("TIFF: separate color planes aren't supported yet".into());
    }
    // strips or tiles: (offsets, byte counts, block width, block height)
    let tw = one(&tag(322), 0);
    let (offsets, counts, bw, bh) = if tw > 0 {
        (tag(324), tag(325), tw, one(&tag(323), 0).max(1))
    } else {
        let rps = one(&tag(278), h).min(h).max(1);
        (tag(273), tag(279), w, rps)
    };
    if offsets.is_empty() {
        return Err("TIFF: no image data".into());
    }
    let bpp = bits * spp; // bits per pixel
    let row_bytes = (bw * bpp).div_ceil(8) as usize;
    let mut px = vec![0xFF00_0000u32; (w * h) as usize];
    let across = w.div_ceil(bw);
    let alpha = !extra.is_empty() && (extra[0] == 1 || extra[0] == 2);
    for (i, &off) in offsets.iter().enumerate() {
        let len = counts.get(i).copied().unwrap_or(0) as usize;
        let Some(src) = d.get(off as usize..(off as usize + len).min(d.len())) else { continue };
        let (bx, by) = ((i as u32 % across) * bw, (i as u32 / across) * bh);
        if by >= h {
            break;
        }
        let rows = if tw > 0 { bh } else { bh.min(h - by) };
        let want = row_bytes * rows as usize;
        if compression == 7 {
            // JPEG: each block is a JPEG stream, sharing the tables in tag 347
            let mut stream = Vec::with_capacity(src.len() + 1024);
            stream.extend_from_slice(&[0xFF, 0xD8]);
            if photometric == 2 {
                // RGB stored as is: an Adobe marker with "no color transform" says so
                stream.extend_from_slice(&[0xFF, 0xEE, 0, 14, b'A', b'd', b'o', b'b', b'e', 0, 100, 0, 0, 0, 0, 0]);
            }
            match &jpeg_tables {
                Some(tb) if tb.len() > 4 => {
                    stream.extend_from_slice(&tb[2..tb.len() - 2]); // tables without SOI and EOI
                    stream.extend_from_slice(src.get(2..).unwrap_or(&[])); // block without SOI
                }
                _ => stream.extend_from_slice(src.get(2..).unwrap_or(&[])),
            }
            let img = super::image::decode(&stream).map_err(|e| alloc::format!("TIFF JPEG block: {e}"))?;
            for y in 0..img.h.min(rows) {
                for x in 0..img.w.min(bw) {
                    let (gx, gy) = (bx + x, by + y);
                    if gx < w && gy < h {
                        px[(gy * w + gx) as usize] = img.px[(y * img.w + x) as usize];
                    }
                }
            }
            continue;
        }
        let mut data = match compression {
            1 => src.to_vec(),
            5 => lzw(src, want),
            8 | 32946 => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, want + 16).map_err(|_| String::from("TIFF: bad Deflate data"))?,
            32773 => packbits(src, want),
            c => return Err(alloc::format!("TIFF: compression {c} isn't supported")),
        };
        data.resize(want, 0);
        if predictor == 2 && bits == 8 {
            let s = spp as usize;
            for row in data.chunks_mut(row_bytes) {
                for x in s..row.len() {
                    row[x] = row[x].wrapping_add(row[x - s]);
                }
            }
        } else if predictor == 2 && bits == 16 {
            let s = spp as usize * 2;
            for row in data.chunks_mut(row_bytes) {
                for x in (s..row.len().saturating_sub(1)).step_by(2) {
                    let (a, b) = if t.le { (u16::from_le_bytes([row[x - s], row[x - s + 1]]), u16::from_le_bytes([row[x], row[x + 1]])) } else { (u16::from_be_bytes([row[x - s], row[x - s + 1]]), u16::from_be_bytes([row[x], row[x + 1]])) };
                    let v = a.wrapping_add(b);
                    let bb = if t.le { v.to_le_bytes() } else { v.to_be_bytes() };
                    row[x] = bb[0];
                    row[x + 1] = bb[1];
                }
            }
        }
        // one sample, scaled to 0..255
        let sample = |row: &[u8], x: u32, s: u32| -> u32 {
            let idx = x * spp + s;
            match bits {
                8 => row.get(idx as usize).copied().unwrap_or(0) as u32,
                16 => {
                    let o = idx as usize * 2;
                    (if t.le { row.get(o + 1) } else { row.get(o) }).copied().unwrap_or(0) as u32
                }
                1 | 2 | 4 => {
                    let bit = idx * bits;
                    let byte = row.get((bit / 8) as usize).copied().unwrap_or(0) as u32;
                    let v = (byte >> (8 - bits - bit % 8)) & ((1 << bits) - 1);
                    v * 255 / ((1 << bits) - 1)
                }
                _ => 0,
            }
        };
        let raw_index = |row: &[u8], x: u32| -> usize {
            match bits {
                8 => row.get(x as usize).copied().unwrap_or(0) as usize,
                16 => (if t.le { u16::from_le_bytes([row.get(x as usize * 2).copied().unwrap_or(0), row.get(x as usize * 2 + 1).copied().unwrap_or(0)]) } else { u16::from_be_bytes([row.get(x as usize * 2).copied().unwrap_or(0), row.get(x as usize * 2 + 1).copied().unwrap_or(0)]) }) as usize,
                _ => {
                    let bit = x * bits;
                    let byte = row.get((bit / 8) as usize).copied().unwrap_or(0) as u32;
                    ((byte >> (8 - bits - bit % 8)) & ((1 << bits) - 1)) as usize
                }
            }
        };
        for y in 0..rows {
            let gy = by + y;
            if gy >= h {
                break;
            }
            let row = &data[y as usize * row_bytes..(y as usize + 1) * row_bytes];
            for x in 0..bw {
                let gx = bx + x;
                if gx >= w {
                    break;
                }
                let c = match photometric {
                    0 | 1 => {
                        let mut v = sample(row, x, 0);
                        if photometric == 0 {
                            v = 255 - v;
                        }
                        let a = if alpha && spp > 1 { sample(row, x, 1) } else { 255 };
                        a << 24 | v << 16 | v << 8 | v
                    }
                    2 => {
                        let (r, g, b) = (sample(row, x, 0), sample(row, x, 1.min(spp - 1)), sample(row, x, 2.min(spp - 1)));
                        let a = if alpha && spp > 3 { sample(row, x, 3) } else { 255 };
                        a << 24 | r << 16 | g << 8 | b
                    }
                    3 => {
                        let i = raw_index(row, x);
                        let n = colormap.len() / 3;
                        if n == 0 || i >= n {
                            0xFF00_0000
                        } else {
                            let (r, g, b) = (colormap[i] >> 8, colormap[n + i] >> 8, colormap[2 * n + i] >> 8);
                            0xFF00_0000 | r << 16 | g << 8 | b
                        }
                    }
                    5 if spp >= 4 => {
                        let (c, m, ye, k) = (sample(row, x, 0), sample(row, x, 1), sample(row, x, 2), sample(row, x, 3));
                        let f = |v: u32| (255 - v) * (255 - k) / 255;
                        0xFF00_0000 | f(c) << 16 | f(m) << 8 | f(ye)
                    }
                    p => return Err(alloc::format!("TIFF: color model {p} isn't supported")),
                };
                px[(gy * w + gx) as usize] = c;
            }
        }
    }
    Ok(super::image::orient(Image { w, h, px }, orientation as u8))
}
