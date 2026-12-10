//! Image decoders: PNG, JPEG (with EXIF orientation), GIF (animated), WebP (animated), TIFF, ICO,
//! BMP, QOI, PPM/PGM. Plus PNG and JPEG encoders.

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

/// An animation: full frames (0xAARRGGBB) with how long each shows (ms); `loops` 0 = forever.
/// Still pictures decode to one frame.
pub struct Anim {
    pub w: u32,
    pub h: u32,
    pub frames: Vec<(Vec<u32>, u32)>,
    pub loops: u32,
}

pub const DECODERS: &[(&str, &str)] = &[
    ("png", "PNG (all color types, non-interlaced)"),
    ("jpg", "JPEG (baseline and progressive, phone photos turned upright)"),
    ("gif", "GIF (animated)"),
    ("webp", "WebP (lossy, lossless, alpha, animated)"),
    ("tif", "TIFF (LZW, Deflate, PackBits, JPEG; strips and tiles)"),
    ("ico", "ICO (Windows icons, PNG and bitmap entries)"),
    ("bmp", "BMP (8/24/32-bit)"),
    ("qoi", "QOI"),
    ("ppm", "PPM / PGM (binary)"),
];
pub const PLANNED_IMAGES: &[&str] = &["HEIC", "AVIF", "SVG"];

const MAX_PIXELS: u64 = 40_000_000;

fn is_webp(d: &[u8]) -> bool {
    d.len() >= 12 && &d[0..4] == b"RIFF" && &d[8..12] == b"WEBP"
}

fn is_ico(d: &[u8]) -> bool {
    d.len() >= 6 && d[0] == 0 && d[1] == 0 && (d[2] == 1 || d[2] == 2) && d[3] == 0 && le16(d, 4) > 0
}

pub fn can_decode(d: &[u8]) -> bool {
    d.starts_with(b"\x89PNG")
        || d.starts_with(&[0xFF, 0xD8, 0xFF])
        || d.starts_with(b"BM")
        || d.starts_with(b"qoif")
        || d.starts_with(b"P6")
        || d.starts_with(b"P5")
        || super::gif::detect(d)
        || is_webp(d)
        || super::tiff::detect(d)
        || is_ico(d)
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
    } else if super::gif::detect(d) {
        super::gif::decode(d)
    } else if is_webp(d) {
        webp(d)
    } else if super::tiff::detect(d) {
        super::tiff::decode(d)
    } else if is_ico(d) {
        ico(d)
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
    let n = (w * h) as usize;
    // grayscale pictures come out with one channel even when RGB is asked for
    let px: Vec<u32> = match rgb.len().checked_div(n).unwrap_or(0) {
        1 => rgb.iter().take(n).map(|&g| 0xFF00_0000 | (g as u32) << 16 | (g as u32) << 8 | g as u32).collect(),
        c if c >= 3 => rgb.chunks_exact(c).take(n).map(|p| 0xFF00_0000 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32).collect(),
        _ => return Err("JPEG: truncated".into()),
    };
    Ok(orient(Image { w, h, px }, exif_orientation(d)))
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
/// Fixed point (16.16): this runs per pixel on a kernel without hardware floats.
pub fn scale(img: &Image, w: i32, h: i32, cover: bool, bg: u32) -> Vec<u32> {
    let mut out = vec![bg; (w.max(0) * h.max(0)) as usize];
    if w <= 0 || h <= 0 || img.w == 0 || img.h == 0 {
        return out;
    }
    let (mut iw, mut ih) = (img.w as i64, img.h as i64);
    // the factor in 16.16: the smaller (fit) or larger (cover) of w/iw and h/ih
    let sx = ((w as i64) << 16) / iw;
    let sy = ((h as i64) << 16) / ih;
    let mut s = if cover { sx.max(sy) } else { sx.min(sy) }.max(1);
    let (mut dw, mut dh) = ((iw * s) >> 16, (ih * s) >> 16);
    // shrinking: average into the final size first, then place it 1:1
    let small;
    let img = if s < 1 << 16 && dw > 0 && dh > 0 {
        small = resize(img, dw as u32, dh as u32);
        (iw, ih, s) = (dw, dh, 1 << 16);
        (dw, dh) = (iw, ih);
        &small
    } else {
        img
    };
    let (ox, oy) = ((w as i64 - dw) / 2, (h as i64 - dh) / 2);
    // source step per destination pixel, 16.16
    let step = (1i64 << 32) / s;
    for y in 0..h as i64 {
        let fy = ((y - oy) * step) >> 16;
        if fy < 0 || fy >= ih {
            continue;
        }
        let row = (fy * iw) as usize;
        let mut fx = (-ox) * step;
        let line = (y * w as i64) as usize;
        for x in 0..w as usize {
            let sxp = fx >> 16;
            fx += step;
            if sxp < 0 || sxp >= iw {
                continue;
            }
            let p = img.px[row + sxp as usize];
            let a = p >> 24;
            out[line + x] = if a == 255 { p & 0xFF_FFFF } else { crate::gfx::blend(bg, p & 0xFF_FFFF, a) };
        }
    }
    out
}

/// Resize to exactly w x h, keeping alpha. Shrinking averages every source pixel that falls in
/// a target pixel (a box filter, so photos don't shimmer); enlarging repeats pixels.
pub fn resize(img: &Image, w: u32, h: u32) -> Image {
    let (w, h) = (w.max(1), h.max(1));
    Image { w, h, px: resize_px(&img.px, img.w as usize, img.h as usize, w, h) }
}

/// `resize` for bare pixels (iw x ih, 0xAARRGGBB).
pub fn resize_px(src: &[u32], iw: usize, ih: usize, w: u32, h: u32) -> Vec<u32> {
    let mut px = vec![0u32; (w * h) as usize];
    if iw == 0 || ih == 0 || src.len() < iw * ih {
        return px;
    }
    let (wu, hu) = (w as usize, h as usize);
    // the source pixels [lo, hi) that land in each target pixel: at least one
    let span = |n: usize, out: usize| -> Vec<(usize, usize)> {
        (0..out)
            .map(|i| {
                let lo = i * n / out;
                (lo, ((i + 1) * n / out).max(lo + 1).min(n))
            })
            .collect()
    };
    let (xs, ys) = (span(iw, wu), span(ih, hu));
    // premultiplied sums per target column: r·a, g·a, b·a, a, count
    let mut acc = vec![[0u64; 5]; wu];
    for y in 0..hu {
        for a in acc.iter_mut() {
            *a = [0; 5];
        }
        for sy in ys[y].0..ys[y].1 {
            let row = &src[sy * iw..sy * iw + iw];
            for x in 0..wu {
                let a = &mut acc[x];
                for &p in &row[xs[x].0..xs[x].1] {
                    let al = (p >> 24) as u64;
                    a[0] += ((p >> 16) & 0xFF) as u64 * al;
                    a[1] += ((p >> 8) & 0xFF) as u64 * al;
                    a[2] += (p & 0xFF) as u64 * al;
                    a[3] += al;
                    a[4] += 1;
                }
            }
        }
        for x in 0..wu {
            let [r, g, b, al, n] = acc[x];
            px[y * wu + x] = if al == 0 {
                0
            } else {
                let alpha = (al + n / 2) / n.max(1);
                ((alpha as u32) << 24) | (((r + al / 2) / al) as u32) << 16 | (((g + al / 2) / al) as u32) << 8 | ((b + al / 2) / al) as u32
            };
        }
    }
    px
}

/// All frames of an animated GIF or WebP; other pictures as one frame.
pub fn decode_anim(d: &[u8]) -> Result<Anim, String> {
    if super::gif::detect(d) {
        return super::gif::decode_anim(d);
    }
    if is_webp(d) {
        return webp_anim(d);
    }
    let img = decode(d)?;
    Ok(Anim { w: img.w, h: img.h, frames: alloc::vec![(img.px, 0)], loops: 1 })
}

/// Turn a picture as EXIF / TIFF orientation 1..8 says (2 mirror, 3 rotate 180, 4 flip,
/// 5 transpose, 6 rotate 90 clockwise, 7 transverse, 8 rotate 90 counter-clockwise).
pub fn orient(img: Image, o: u8) -> Image {
    if !(2..=8).contains(&o) {
        return img;
    }
    let (w, h) = (img.w as usize, img.h as usize);
    let swap = o >= 5;
    let (nw, nh) = if swap { (h, w) } else { (w, h) };
    let mut px = vec![0u32; w * h];
    for y in 0..h {
        for x in 0..w {
            let (dx, dy) = match o {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                _ => (y, w - 1 - x),
            };
            px[dy * nw + dx] = img.px[y * w + x];
        }
    }
    Image { w: nw as u32, h: nh as u32, px }
}

/// The orientation a phone wrote in a JPEG's EXIF block (1 = upright).
fn exif_orientation(d: &[u8]) -> u8 {
    let mut p = 2;
    while p + 4 <= d.len() && d[p] == 0xFF {
        let marker = d[p + 1];
        let len = (d[p + 2] as usize) << 8 | d[p + 3] as usize;
        if marker == 0xDA || len < 2 {
            break; // image data starts
        }
        let seg = d.get(p + 4..p + 2 + len).unwrap_or(&[]);
        if marker == 0xE1 && seg.starts_with(b"Exif\0\0") {
            let t = &seg[6..];
            if t.len() < 8 {
                return 1;
            }
            let le = &t[0..2] == b"II";
            let r16 = |o: usize| t.get(o..o + 2).map(|b| if le { u16::from_le_bytes([b[0], b[1]]) } else { u16::from_be_bytes([b[0], b[1]]) }).unwrap_or(0);
            let r32 = |o: usize| t.get(o..o + 4).map(|b| if le { u32::from_le_bytes([b[0], b[1], b[2], b[3]]) } else { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }).unwrap_or(0);
            let ifd = r32(4) as usize;
            let n = r16(ifd) as usize;
            for i in 0..n.min(64) {
                let e = ifd + 2 + i * 12;
                if r16(e) == 0x0112 {
                    return r16(e + 8).clamp(1, 8) as u8;
                }
            }
            return 1;
        }
        p += 2 + len;
    }
    1
}

fn webp_decoder(d: &[u8]) -> Result<image_webp::WebPDecoder<image_webp::io::Cursor<&[u8]>>, String> {
    let dec = image_webp::WebPDecoder::new(image_webp::io::Cursor::new(d)).map_err(|e| alloc::format!("WebP: {e}"))?;
    let (w, h) = dec.dimensions();
    check_size(w, h)?;
    Ok(dec)
}

fn rgba_px(buf: &[u8], n: usize) -> Vec<u32> {
    let bpp = if n > 0 { buf.len() / n } else { 3 };
    buf.chunks_exact(bpp.max(3))
        .take(n)
        .map(|c| {
            let a = if c.len() >= 4 { c[3] } else { 255 };
            argb(c[0], c[1], c[2], a)
        })
        .collect()
}

fn webp(d: &[u8]) -> Result<Image, String> {
    let mut dec = webp_decoder(d)?;
    let (w, h) = dec.dimensions();
    let size = dec.output_buffer_size().ok_or("WebP: image too large")?;
    let mut buf = vec![0u8; size];
    dec.read_image(&mut buf).map_err(|e| alloc::format!("WebP: {e}"))?;
    Ok(Image { w, h, px: rgba_px(&buf, (w * h) as usize) })
}

fn webp_anim(d: &[u8]) -> Result<Anim, String> {
    let mut dec = webp_decoder(d)?;
    if !dec.is_animated() {
        let img = webp(d)?;
        return Ok(Anim { w: img.w, h: img.h, frames: alloc::vec![(img.px, 0)], loops: 1 });
    }
    let (w, h) = dec.dimensions();
    let n = (w * h) as usize;
    let size = dec.output_buffer_size().ok_or("WebP: image too large")?;
    let mut buf = vec![0u8; size];
    let mut frames = Vec::new();
    let mut total = 0u64;
    for _ in 0..dec.num_frames() {
        let ms = match dec.read_frame(&mut buf) {
            Ok(ms) => ms,
            Err(_) if !frames.is_empty() => break,
            Err(e) => return Err(alloc::format!("WebP: {e}")),
        };
        total += n as u64;
        if total > 24_000_000 && !frames.is_empty() {
            break; // memory: keep the frames so far
        }
        frames.push((rgba_px(&buf, n), if ms == 0 { 100 } else { ms }));
    }
    let loops = match dec.loop_count() {
        image_webp::LoopCount::Forever => 0,
        image_webp::LoopCount::Times(t) => t.get() as u32,
    };
    Ok(Anim { w, h, frames, loops })
}

/// Windows icons: the largest entry (PNG, or a bitmap with its transparency mask).
fn ico(d: &[u8]) -> Result<Image, String> {
    let n = le16(d, 4) as usize;
    let mut best: Option<(u32, u16, usize, usize)> = None; // (area, bpp, offset, size)
    for i in 0..n.min(256) {
        let e = 6 + i * 16;
        if e + 16 > d.len() {
            break;
        }
        let w = if d[e] == 0 { 256 } else { d[e] as u32 };
        let h = if d[e + 1] == 0 { 256 } else { d[e + 1] as u32 };
        let bpp = le16(d, e + 6);
        let (size, off) = (le32(d, e + 8) as usize, le32(d, e + 12) as usize);
        let key = (w * h, bpp);
        if best.is_none_or(|b| key > (b.0, b.1)) {
            best = Some((w * h, bpp, off, size));
        }
    }
    let (_, _, off, size) = best.ok_or("ICO: no images")?;
    let img = d.get(off..(off + size).min(d.len())).ok_or("ICO: truncated")?;
    if img.starts_with(b"\x89PNG") {
        return png(img);
    }
    // BITMAPINFOHEADER; the height counts the color rows and the 1-bit AND mask
    if img.len() < 40 {
        return Err("ICO: bad bitmap".into());
    }
    let hdr = le32(img, 0) as usize;
    let w = le32(img, 4) as u32;
    let h = (le32(img, 8) as i32).unsigned_abs() / 2;
    let bits = le16(img, 14) as u32;
    check_size(w, h)?;
    let colors = match le32(img, 32) {
        0 if bits <= 8 => 1usize << bits,
        c => c as usize,
    };
    let pal_off = hdr;
    let data = pal_off + if bits <= 8 { colors * 4 } else { 0 };
    let stride = (w * bits).div_ceil(32) as usize * 4;
    let mask_off = data + stride * h as usize;
    let mask_stride = w.div_ceil(32) as usize * 4;
    let byte = |o: usize| img.get(o).copied().unwrap_or(0);
    let mut px = vec![0u32; (w * h) as usize];
    let mut any_alpha = false;
    for y in 0..h as usize {
        let row = data + (h as usize - 1 - y) * stride;
        for x in 0..w as usize {
            let c = match bits {
                32 => {
                    let p = row + x * 4;
                    if byte(p + 3) != 0 {
                        any_alpha = true;
                    }
                    argb(byte(p + 2), byte(p + 1), byte(p), byte(p + 3))
                }
                24 => {
                    let p = row + x * 3;
                    argb(byte(p + 2), byte(p + 1), byte(p), 255)
                }
                1 | 4 | 8 => {
                    let bit = x * bits as usize;
                    let v = (byte(row + bit / 8) >> (8 - bits as usize - bit % 8)) & ((1 << bits) - 1) as u8;
                    let q = pal_off + v as usize * 4;
                    argb(byte(q + 2), byte(q + 1), byte(q), 255)
                }
                _ => return Err(alloc::format!("ICO: {bits}-bit bitmaps aren't supported")),
            };
            px[y * w as usize + x] = c;
        }
    }
    // the AND mask: 1 = transparent (32-bit icons carry real alpha instead)
    if !(bits == 32 && any_alpha) {
        for y in 0..h as usize {
            let row = mask_off + (h as usize - 1 - y) * mask_stride;
            for x in 0..w as usize {
                if byte(row + x / 8) >> (7 - x % 8) & 1 == 1 {
                    px[y * w as usize + x] = 0;
                } else {
                    px[y * w as usize + x] |= 0xFF00_0000;
                }
            }
        }
    }
    Ok(Image { w, h, px })
}
