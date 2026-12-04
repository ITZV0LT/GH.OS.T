//! Image decoders: PNG, BMP, QOI, PPM/PGM. Plus a small PNG encoder.

use super::{be32, crc32, le16, le32};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Decoded image, pixels as 0xAARRGGBB.
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
}

pub const DECODERS: &[(&str, &str)] = &[
    ("png", "PNG (all color types, non-interlaced)"),
    ("jpg", "JPEG (baseline and progressive)"),
    ("bmp", "BMP (8/24/32-bit)"),
    ("qoi", "QOI"),
    ("ppm", "PPM / PGM (binary)"),
];
pub const PLANNED_IMAGES: &[&str] = &["GIF", "WebP", "TIFF", "ICO"];

const MAX_PIXELS: u64 = 40_000_000;

pub fn can_decode(d: &[u8]) -> bool {
    d.starts_with(b"\x89PNG") || d.starts_with(&[0xFF, 0xD8, 0xFF]) || d.starts_with(b"BM") || d.starts_with(b"qoif") || d.starts_with(b"P6") || d.starts_with(b"P5")
}

pub fn decode(d: &[u8]) -> Result<Image, String> {
    if d.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(d)
    } else if d.starts_with(&[0xFF, 0xD8, 0xFF]) {
        jpeg(d)
    } else if d.starts_with(b"BM") {
        bmp(d)
    } else if d.starts_with(b"qoif") {
        qoi(d)
    } else if d.starts_with(b"P6") || d.starts_with(b"P5") {
        ppm(d)
    } else {
        let t = crate::fs::magic::identify(d);
        Err(alloc::format!("No decoder installed for {} yet", t.name))
    }
}

fn check_size(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 || w as u64 * h as u64 > MAX_PIXELS {
        return Err("image dimensions out of range".into());
    }
    Ok(())
}

fn argb(r: u8, g: u8, b: u8, a: u8) -> u32 {
    (a as u32) << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32
}

// ------------------------------------------------------------------- PNG

fn png(d: &[u8]) -> Result<Image, String> {
    let mut p = 8;
    let (mut w, mut h, mut depth, mut ctype, mut interlace) = (0u32, 0u32, 0u8, 0u8, 0u8);
    let mut idat = Vec::new();
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    while p + 8 <= d.len() {
        let len = be32(d, p) as usize;
        let kind = &d[p + 4..p + 8];
        let body = d.get(p + 8..p + 8 + len).ok_or("truncated PNG")?;
        match kind {
            b"IHDR" => {
                w = be32(body, 0);
                h = be32(body, 4);
                depth = body[8];
                ctype = body[9];
                interlace = body[12];
            }
            b"PLTE" => palette = body.chunks(3).map(|c| [c[0], c[1], c[2]]).collect(),
            b"tRNS" => trns = body.to_vec(),
            b"IDAT" => idat.extend_from_slice(body),
            b"IEND" => break,
            _ => {}
        }
        p += 12 + len;
    }
    check_size(w, h)?;
    if interlace != 0 {
        return Err("interlaced PNG not supported yet".into());
    }
    let channels = match ctype {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return Err("bad PNG color type".into()),
    };
    let bpp_bits = channels * depth as usize;
    let stride = (w as usize * bpp_bits).div_ceil(8);
    let bpp = bpp_bits.div_ceil(8).max(1);
    let raw = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&idat, (stride + 1) * h as usize + 16)
        .map_err(|_| String::from("PNG data is corrupt"))?;
    if raw.len() < (stride + 1) * h as usize {
        return Err("PNG data too short".into());
    }
    let mut cur = vec![0u8; stride];
    let mut prev = vec![0u8; stride];
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        let line = &raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        let filter = line[0];
        cur.copy_from_slice(&line[1..]);
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
            let b = prev[i] as i32;
            let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
            let add = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                4 => {
                    let pp = a + b - c;
                    let (pa, pb, pc) = ((pp - a).abs(), (pp - b).abs(), (pp - c).abs());
                    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
                }
                _ => return Err("bad PNG filter".into()),
            };
            cur[i] = cur[i].wrapping_add(add as u8);
        }
        let sample = |i: usize| -> u8 {
            // i-th sample in the row, scaled to 8 bits
            match depth {
                16 => cur[i * 2],
                8 => cur[i],
                _ => {
                    let bit = i * depth as usize;
                    let v = (cur[bit / 8] >> (8 - depth as usize - bit % 8)) & ((1 << depth) - 1);
                    if ctype == 3 { v } else { (v as u32 * 255 / ((1u32 << depth) - 1)) as u8 }
                }
            }
        };
        for x in 0..w as usize {
            let c = match ctype {
                0 => {
                    let g = sample(x);
                    argb(g, g, g, 255)
                }
                2 => argb(sample(x * 3), sample(x * 3 + 1), sample(x * 3 + 2), 255),
                3 => {
                    let idx = sample(x) as usize;
                    let [r, g, b] = palette.get(idx).copied().unwrap_or([0, 0, 0]);
                    argb(r, g, b, trns.get(idx).copied().unwrap_or(255))
                }
                4 => {
                    let g = sample(x * 2);
                    argb(g, g, g, sample(x * 2 + 1))
                }
                _ => argb(sample(x * 4), sample(x * 4 + 1), sample(x * 4 + 2), sample(x * 4 + 3)),
            };
            px.push(c);
        }
        core::mem::swap(&mut cur, &mut prev);
    }
    Ok(Image { w, h, px })
}

/// Encode RGBA pixels as PNG (filter 0, deflate level 6).
pub fn encode_png(img: &Image) -> Vec<u8> {
    let mut raw = Vec::with_capacity((img.w * img.h * 4 + img.h) as usize);
    for y in 0..img.h {
        raw.push(0);
        for x in 0..img.w {
            let p = img.px[(y * img.w + x) as usize];
            raw.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]);
        }
    }
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], body: &[u8]| {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let mut c = kind.to_vec();
        c.extend_from_slice(body);
        out.extend_from_slice(&c);
        out.extend_from_slice(&crc32(&c).to_be_bytes());
    };
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&img.w.to_be_bytes());
    ihdr.extend_from_slice(&img.h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    out
}

// ------------------------------------------------------------------- BMP

fn jpeg(d: &[u8]) -> Result<Image, String> {
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB).set_max_width(12_000).set_max_height(12_000);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(d, opts);
    dec.decode_headers().map_err(|e| alloc::format!("JPEG: {e:?}"))?;
    let info = dec.info().ok_or("JPEG: missing header")?;
    let (w, h) = (info.width as u32, info.height as u32);
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err("image is too large".into());
    }
    let rgb = dec.decode().map_err(|e| alloc::format!("JPEG: {e:?}"))?;
    if rgb.len() < (w * h * 3) as usize {
        return Err("JPEG: truncated".into());
    }
    let px = rgb.chunks_exact(3).take((w * h) as usize).map(|c| 0xFF00_0000 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect();
    Ok(Image { w, h, px })
}

fn bmp(d: &[u8]) -> Result<Image, String> {
    let off = le32(d, 10) as usize;
    let w = le32(d, 18) as i32;
    let hraw = le32(d, 22) as i32;
    let bits = le16(d, 28);
    let comp = le32(d, 30);
    if comp != 0 && comp != 3 {
        return Err("compressed BMP not supported yet".into());
    }
    let (h, top_down) = if hraw < 0 { (-hraw, true) } else { (hraw, false) };
    check_size(w as u32, h as u32)?;
    let stride = ((w as usize * bits as usize + 31) / 32) * 4;
    let hdr = le32(d, 14) as usize;
    let mut px = vec![0u32; (w * h) as usize];
    for y in 0..h as usize {
        let row = off + y * stride;
        let dy = if top_down { y } else { h as usize - 1 - y };
        for x in 0..w as usize {
            let c = match bits {
                24 => {
                    let p = row + x * 3;
                    argb(*d.get(p + 2).ok_or("truncated BMP")?, d[p + 1], d[p], 255)
                }
                32 => {
                    let p = row + x * 4;
                    argb(*d.get(p + 2).ok_or("truncated BMP")?, d[p + 1], d[p], 255)
                }
                8 => {
                    let idx = *d.get(row + x).ok_or("truncated BMP")? as usize;
                    let pal = 14 + hdr + idx * 4;
                    argb(d.get(pal + 2).copied().unwrap_or(0), d.get(pal + 1).copied().unwrap_or(0), d.get(pal).copied().unwrap_or(0), 255)
                }
                _ => return Err(alloc::format!("{bits}-bit BMP not supported yet")),
            };
            px[dy * w as usize + x] = c;
        }
    }
    Ok(Image { w: w as u32, h: h as u32, px })
}

// ------------------------------------------------------------------- QOI

fn qoi(d: &[u8]) -> Result<Image, String> {
    let (w, h) = (be32(d, 4), be32(d, 8));
    check_size(w, h)?;
    let n = (w * h) as usize;
    let mut px = Vec::with_capacity(n);
    let mut idx = [[0u8; 4]; 64];
    let mut c = [0u8, 0, 0, 255];
    let mut p = 14;
    while px.len() < n {
        let b = *d.get(p).ok_or("truncated QOI")?;
        p += 1;
        let mut run = 1;
        match b {
            0xFE => {
                c[0] = d[p];
                c[1] = d[p + 1];
                c[2] = d[p + 2];
                p += 3;
            }
            0xFF => {
                c.copy_from_slice(&d[p..p + 4]);
                p += 4;
            }
            _ => match b >> 6 {
                0 => c = idx[b as usize],
                1 => {
                    c[0] = c[0].wrapping_add(((b >> 4) & 3).wrapping_sub(2));
                    c[1] = c[1].wrapping_add(((b >> 2) & 3).wrapping_sub(2));
                    c[2] = c[2].wrapping_add((b & 3).wrapping_sub(2));
                }
                2 => {
                    let b2 = d[p];
                    p += 1;
                    let dg = (b & 0x3F).wrapping_sub(32);
                    c[0] = c[0].wrapping_add(dg.wrapping_sub(8).wrapping_add(b2 >> 4));
                    c[1] = c[1].wrapping_add(dg);
                    c[2] = c[2].wrapping_add(dg.wrapping_sub(8).wrapping_add(b2 & 0x0F));
                }
                _ => run = (b & 0x3F) as usize + 1,
            },
        }
        let h = (c[0] as usize * 3 + c[1] as usize * 5 + c[2] as usize * 7 + c[3] as usize * 11) % 64;
        idx[h] = c;
        for _ in 0..run.min(n - px.len()) {
            px.push(argb(c[0], c[1], c[2], c[3]));
        }
    }
    Ok(Image { w, h, px })
}

// ------------------------------------------------------------------- PPM / PGM

fn ppm(d: &[u8]) -> Result<Image, String> {
    let mut fields = Vec::new();
    let mut p = 2;
    while fields.len() < 3 {
        while p < d.len() && d[p].is_ascii_whitespace() {
            p += 1;
        }
        if d.get(p) == Some(&b'#') {
            while p < d.len() && d[p] != b'\n' {
                p += 1;
            }
            continue;
        }
        let s = p;
        while p < d.len() && d[p].is_ascii_digit() {
            p += 1;
        }
        let v: u32 = core::str::from_utf8(&d[s..p]).ok().and_then(|x| x.parse().ok()).ok_or("bad PPM header")?;
        fields.push(v);
    }
    p += 1;
    let (w, h, max) = (fields[0], fields[1], fields[2].max(1));
    check_size(w, h)?;
    let gray = d[1] == b'5';
    let mut px = Vec::with_capacity((w * h) as usize);
    for i in 0..(w * h) as usize {
        let s = |k: usize| -> u8 { (d.get(k).copied().unwrap_or(0) as u32 * 255 / max) as u8 };
        px.push(if gray {
            let g = s(p + i);
            argb(g, g, g, 255)
        } else {
            argb(s(p + i * 3), s(p + i * 3 + 1), s(p + i * 3 + 2), 255)
        });
    }
    Ok(Image { w, h, px })
}

/// Resample into a w x h buffer of 0x00RRGGBB, either covering (crop) or fitting (letterbox).
pub fn scale(img: &Image, w: i32, h: i32, cover: bool, bg: u32) -> Vec<u32> {
    let sx = w as f32 / img.w as f32;
    let sy = h as f32 / img.h as f32;
    let s = if cover { sx.max(sy) } else { sx.min(sy) };
    let (dw, dh) = (img.w as f32 * s, img.h as f32 * s);
    let (ox, oy) = ((w as f32 - dw) / 2.0, (h as f32 - dh) / 2.0);
    let mut out = vec![bg; (w * h) as usize];
    for y in 0..h {
        let fy = (y as f32 - oy) / s;
        if fy < 0.0 || fy >= img.h as f32 {
            continue;
        }
        let row = fy as u32 * img.w;
        for x in 0..w {
            let fx = (x as f32 - ox) / s;
            if fx < 0.0 || fx >= img.w as f32 {
                continue;
            }
            let p = img.px[(row + fx as u32) as usize];
            let a = p >> 24;
            out[(y * w + x) as usize] = crate::gfx::blend(bg, p & 0xFF_FFFF, a);
        }
    }
    out
}
