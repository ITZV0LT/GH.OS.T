//! GIF (87a and 89a): LZW decoding, global and local palettes, transparency, interlacing, and
//! animation (frame delays, disposal methods, loop count), composited into full frames.
//! Written from the GIF89a specification.

use super::image::{Anim, Image};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// All frames together may hold at most this many pixels (memory); later frames are dropped.
const MAX_TOTAL_PIXELS: u64 = 24_000_000;

pub fn detect(d: &[u8]) -> bool {
    d.starts_with(b"GIF87a") || d.starts_with(b"GIF89a")
}

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, String> {
        let v = *self.d.get(self.p).ok_or("GIF: truncated")?;
        self.p += 1;
        Ok(v)
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(self.u8()? as u16 | (self.u8()? as u16) << 8)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self.d.get(self.p..self.p + n).ok_or("GIF: truncated")?;
        self.p += n;
        Ok(s)
    }
    /// Concatenated data sub-blocks (each led by its length, ended by a zero length).
    fn sub_blocks(&mut self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        loop {
            let n = self.u8()? as usize;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(self.bytes(n)?);
        }
    }
    fn skip_sub_blocks(&mut self) -> Result<(), String> {
        loop {
            let n = self.u8()? as usize;
            if n == 0 {
                return Ok(());
            }
            self.bytes(n)?;
        }
    }
}

fn palette(r: &mut Reader, bits: u8) -> Result<Vec<u32>, String> {
    let n = 2usize << bits;
    let raw = r.bytes(n * 3)?;
    Ok(raw.chunks_exact(3).map(|c| 0xFF00_0000 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect())
}

/// Variable-width LZW as GIF uses it (LSB-first codes, clear and end codes).
fn lzw(data: &[u8], min_size: u8, out_len: usize) -> Result<Vec<u8>, String> {
    if !(1..=11).contains(&min_size) {
        return Err("GIF: bad LZW code size".into());
    }
    let clear = 1u16 << min_size;
    let end = clear + 1;
    let mut prefix = vec![0u16; 4096];
    let mut suffix = vec![0u8; 4096];
    let mut first = vec![0u8; 4096];
    for i in 0..clear {
        suffix[i as usize] = i as u8;
        first[i as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(out_len);
    let mut stack: Vec<u8> = Vec::with_capacity(4096);
    let mut width = min_size as u32 + 1;
    let mut next = end + 1;
    let mut prev: Option<u16> = None;
    let (mut acc, mut nbits, mut pos) = (0u32, 0u32, 0usize);
    loop {
        while nbits < width {
            let Some(&b) = data.get(pos) else { return Ok(out) };
            acc |= (b as u32) << nbits;
            nbits += 8;
            pos += 1;
        }
        let code = (acc & ((1 << width) - 1)) as u16;
        acc >>= width;
        nbits -= width;
        if code == clear {
            width = min_size as u32 + 1;
            next = end + 1;
            prev = None;
            continue;
        }
        if code == end {
            return Ok(out);
        }
        let Some(p) = prev else {
            if code >= clear {
                return Err("GIF: corrupt image data".into());
            }
            out.push(code as u8);
            prev = Some(code);
            continue;
        };
        // the string for `code` (or, for the code being defined, prev + first of prev)
        let (mut c, extra) = if code < next {
            (code, None)
        } else if code == next {
            (p, Some(first[p as usize]))
        } else {
            return Err("GIF: corrupt image data".into());
        };
        stack.clear();
        if let Some(e) = extra {
            stack.push(e);
        }
        while c >= clear {
            stack.push(suffix[c as usize]);
            c = prefix[c as usize];
        }
        stack.push(c as u8);
        let head = c as u8;
        out.extend(stack.iter().rev());
        if next < 4096 {
            prefix[next as usize] = p;
            suffix[next as usize] = head;
            first[next as usize] = first[p as usize];
            next += 1;
            if next == 1 << width && width < 12 {
                width += 1;
            }
        }
        prev = Some(code);
        if out.len() >= out_len {
            return Ok(out);
        }
    }
}

/// Every frame, composited onto the logical screen.
pub fn decode_anim(d: &[u8]) -> Result<Anim, String> {
    if !detect(d) {
        return Err("not a GIF".into());
    }
    let mut r = Reader { d, p: 6 };
    let (w, h) = (r.u16()? as u32, r.u16()? as u32);
    if w == 0 || h == 0 || w as u64 * h as u64 > 40_000_000 {
        return Err("GIF: image dimensions out of range".into());
    }
    let flags = r.u8()?;
    let _bg = r.u8()?;
    let _aspect = r.u8()?;
    let global = if flags & 0x80 != 0 { Some(palette(&mut r, flags & 7)?) } else { None };
    let n = (w * h) as usize;
    let mut canvas = vec![0u32; n];
    let mut frames: Vec<(Vec<u32>, u32)> = Vec::new();
    let mut loops = 1u32;
    // graphic control for the next image: (disposal, transparent index, delay ms)
    let mut gce: (u8, Option<u8>, u32) = (0, None, 100);
    let mut total: u64 = 0;
    loop {
        let Ok(b) = r.u8() else { break };
        match b {
            0x21 => {
                let label = r.u8()?;
                match label {
                    0xF9 => {
                        let block = r.sub_blocks()?;
                        if block.len() >= 4 {
                            let disposal = (block[0] >> 2) & 7;
                            let transparent = (block[0] & 1 != 0).then_some(block[3]);
                            let cs = u16::from_le_bytes([block[1], block[2]]) as u32;
                            // browsers play 0 and 1 hundredths as 100 ms
                            let delay = if cs <= 1 { 100 } else { cs * 10 };
                            gce = (disposal, transparent, delay);
                        }
                    }
                    0xFF => {
                        let block = r.sub_blocks()?;
                        if block.len() >= 14 && (&block[..11] == b"NETSCAPE2.0" || &block[..11] == b"ANIMEXTS1.0") && block[11] == 1 {
                            loops = u16::from_le_bytes([block[12], block[13]]) as u32; // 0 = forever
                        }
                    }
                    _ => r.skip_sub_blocks()?,
                }
            }
            0x2C => {
                let (fx, fy, fw, fh) = (r.u16()? as u32, r.u16()? as u32, r.u16()? as u32, r.u16()? as u32);
                let f = r.u8()?;
                let local = if f & 0x80 != 0 { Some(palette(&mut r, f & 7)?) } else { None };
                let interlaced = f & 0x40 != 0;
                let min = r.u8()?;
                let data = r.sub_blocks()?;
                let pal = local.as_ref().or(global.as_ref()).ok_or("GIF: no color table")?;
                let px = lzw(&data, min, (fw * fh) as usize)?;
                let saved = if gce.0 == 3 { Some(canvas.clone()) } else { None };
                // row order for interlaced images: every 8th from 0, every 8th from 4, every
                // 4th from 2, every 2nd from 1
                let rows: Vec<u32> = if interlaced {
                    let mut v = Vec::with_capacity(fh as usize);
                    for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
                        v.extend((start..fh).step_by(step));
                    }
                    v
                } else {
                    (0..fh).collect()
                };
                for (i, &row) in rows.iter().enumerate() {
                    let y = fy + row;
                    if y >= h {
                        continue;
                    }
                    for col in 0..fw {
                        let x = fx + col;
                        if x >= w {
                            continue;
                        }
                        let Some(&ci) = px.get(i * fw as usize + col as usize) else { continue };
                        if Some(ci) == gce.1 {
                            continue;
                        }
                        if let Some(&c) = pal.get(ci as usize) {
                            canvas[(y * w + x) as usize] = c;
                        }
                    }
                }
                total += n as u64;
                if total <= MAX_TOTAL_PIXELS || frames.is_empty() {
                    frames.push((canvas.clone(), gce.2));
                }
                match gce.0 {
                    // restore to background (transparent) inside the frame
                    2 => {
                        for y in fy..(fy + fh).min(h) {
                            for x in fx..(fx + fw).min(w) {
                                canvas[(y * w + x) as usize] = 0;
                            }
                        }
                    }
                    3 => {
                        if let Some(s) = saved {
                            canvas = s;
                        }
                    }
                    _ => {}
                }
                gce = (0, None, 100);
            }
            0x3B => break,
            _ => break, // garbage after the last frame: keep what was decoded
        }
    }
    if frames.is_empty() {
        return Err("GIF: no image".into());
    }
    Ok(Anim { w, h, frames, loops })
}

pub fn decode(d: &[u8]) -> Result<Image, String> {
    let a = decode_anim(d)?;
    let (px, _) = a.frames.into_iter().next().unwrap();
    Ok(Image { w: a.w, h: a.h, px })
}
