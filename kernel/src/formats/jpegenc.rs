//! Baseline JPEG encoder: YCbCr with 4:2:0 chroma subsampling (4:4:4 at quality 90 and up), the
//! standard quantization and Huffman tables of ITU-T T.81 Annex K scaled by quality, and the
//! integer ("islow") forward DCT, all in integer arithmetic. Transparent pixels go on white.

use super::image::Image;
use alloc::vec;
use alloc::vec::Vec;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43,
    36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_Q: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68,
    109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const CHROMA_Q: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7D];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08, 0x23,
    0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A,
    0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63, 0x64,
    0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92, 0x93, 0x94,
    0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2,
    0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8,
    0xE9, 0xEA, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xA1,
    0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0, 0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34, 0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x63,
    0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x92,
    0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9,
    0xBA, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7,
    0xE8, 0xE9, 0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA,
];

/// (code, length) for each symbol, built from a table's code-length counts (T.81 Annex C).
fn huff_codes(bits: &[u8; 16], vals: &[u8]) -> [(u16, u8); 256] {
    let mut out = [(0u16, 0u8); 256];
    let mut code = 0u16;
    let mut k = 0;
    for (len, &n) in bits.iter().enumerate() {
        for _ in 0..n {
            out[vals[k] as usize] = (code, len as u8 + 1);
            code += 1;
            k += 1;
        }
        code <<= 1;
    }
    out
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, code: u32, len: u8) {
        self.acc = self.acc << len | (code & ((1 << len) - 1));
        self.n += len as u32;
        while self.n >= 8 {
            let b = (self.acc >> (self.n - 8)) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0); // byte stuffing
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }
    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n as u8;
            self.put((1 << pad) - 1, pad);
        }
    }
}

/// libjpeg's jfdctint: the output is the DCT scaled up by 8.
fn fdct(d: &mut [i32; 64]) {
    const CB: i32 = 13;
    const P1: i32 = 2;
    let desc = |x: i32, n: i32| (x + (1 << (n - 1))) >> n;
    for pass in 0..2 {
        for i in 0..8 {
            let idx = |k: usize| if pass == 0 { i * 8 + k } else { k * 8 + i };
            let v = |k: usize| d[idx(k)];
            let (tmp0, tmp7) = (v(0) + v(7), v(0) - v(7));
            let (tmp1, tmp6) = (v(1) + v(6), v(1) - v(6));
            let (tmp2, tmp5) = (v(2) + v(5), v(2) - v(5));
            let (tmp3, tmp4) = (v(3) + v(4), v(3) - v(4));
            let (tmp10, tmp13) = (tmp0 + tmp3, tmp0 - tmp3);
            let (tmp11, tmp12) = (tmp1 + tmp2, tmp1 - tmp2);
            let (shift_even, shift_odd) = if pass == 0 { (CB - P1, CB - P1) } else { (CB + P1, CB + P1) };
            let (o0, o4) = if pass == 0 { ((tmp10 + tmp11) << P1, (tmp10 - tmp11) << P1) } else { (desc(tmp10 + tmp11, P1), desc(tmp10 - tmp11, P1)) };
            let z1 = (tmp12 + tmp13) * 4433;
            let o2 = desc(z1 + tmp13 * 6270, shift_even);
            let o6 = desc(z1 - tmp12 * 15137, shift_even);
            let (z1, z2, z3, z4) = (tmp4 + tmp7, tmp5 + tmp6, tmp4 + tmp6, tmp5 + tmp7);
            let z5 = (z3 + z4) * 9633;
            let (t4, t5, t6, t7) = (tmp4 * 2446, tmp5 * 16819, tmp6 * 25172, tmp7 * 12299);
            let (z1, z2) = (z1 * -7373, z2 * -20995);
            let (z3, z4) = (z3 * -16069 + z5, z4 * -3196 + z5);
            let o7 = desc(t4 + z1 + z3, shift_odd);
            let o5 = desc(t5 + z2 + z4, shift_odd);
            let o3 = desc(t6 + z2 + z3, shift_odd);
            let o1 = desc(t7 + z1 + z4, shift_odd);
            for (k, o) in [o0, o1, o2, o3, o4, o5, o6, o7].into_iter().enumerate() {
                d[idx(k)] = o;
            }
        }
    }
}

fn scaled(base: &[u16; 64], quality: u32) -> [u16; 64] {
    let q = quality.clamp(1, 100);
    let s = if q < 50 { 5000 / q } else { 200 - q * 2 };
    let mut t = [0u16; 64];
    for i in 0..64 {
        t[i] = ((base[i] as u32 * s + 50) / 100).clamp(1, 255) as u16;
    }
    t
}

struct Tables {
    q: [u16; 64],
    dc: [(u16, u8); 256],
    ac: [(u16, u8); 256],
}

fn encode_block(bits: &mut Bits, block: &mut [i32; 64], t: &Tables, prev_dc: &mut i32) {
    fdct(block);
    let mut z = [0i32; 64];
    for (k, &n) in ZIGZAG.iter().enumerate() {
        let div = t.q[n] as i32 * 8;
        let v = block[n];
        z[k] = if v >= 0 { (v + div / 2) / div } else { -((-v + div / 2) / div) };
    }
    let put_value = |bits: &mut Bits, v: i32| -> u8 {
        let size = if v == 0 { 0 } else { 32 - v.unsigned_abs().leading_zeros() } as u8;
        if size > 0 {
            let raw = if v < 0 { v - 1 } else { v };
            bits.put(raw as u32, size);
        }
        size
    };
    let diff = z[0] - *prev_dc;
    *prev_dc = z[0];
    let size = if diff == 0 { 0 } else { 32 - diff.unsigned_abs().leading_zeros() } as usize;
    let (c, l) = t.dc[size];
    bits.put(c as u32, l);
    put_value(bits, diff);
    let mut run = 0;
    for &v in &z[1..] {
        if v == 0 {
            run += 1;
            continue;
        }
        while run >= 16 {
            let (c, l) = t.ac[0xF0];
            bits.put(c as u32, l);
            run -= 16;
        }
        let size = 32 - v.unsigned_abs().leading_zeros();
        let (c, l) = t.ac[(run << 4 | size) as usize];
        bits.put(c as u32, l);
        put_value(bits, v);
        run = 0;
    }
    if run > 0 {
        let (c, l) = t.ac[0];
        bits.put(c as u32, l);
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// Encode as a baseline JPEG at `quality` (1..100; 85 is a good default).
pub fn encode(img: &Image, quality: u32) -> Vec<u8> {
    let (w, h) = (img.w.max(1) as usize, img.h.max(1) as usize);
    let sub = quality < 90; // 4:2:0
    // planes, pixels flattened onto white
    let mut yp = vec![0i32; w * h];
    let mut cb = vec![0i32; w * h];
    let mut cr = vec![0i32; w * h];
    for (i, &p) in img.px.iter().take(w * h).enumerate() {
        let a = p >> 24;
        let on_white = |c: u32| (c * a + 255 * (255 - a)) / 255;
        let (r, g, b) = (on_white((p >> 16) & 0xFF) as i32, on_white((p >> 8) & 0xFF) as i32, on_white(p & 0xFF) as i32);
        yp[i] = (19595 * r + 38470 * g + 7471 * b + 32768) >> 16;
        cb[i] = ((-11059 * r - 21709 * g + 32768 * b + 32768) >> 16) + 128;
        cr[i] = ((32768 * r - 27439 * g - 5329 * b + 32768) >> 16) + 128;
    }
    let luma = Tables { q: scaled(&LUMA_Q, quality), dc: huff_codes(&DC_LUMA_BITS, &DC_VALS), ac: huff_codes(&AC_LUMA_BITS, &AC_LUMA_VALS) };
    let chroma = Tables { q: scaled(&CHROMA_Q, quality), dc: huff_codes(&DC_CHROMA_BITS, &DC_VALS), ac: huff_codes(&AC_CHROMA_BITS, &AC_CHROMA_VALS) };

    let mut out = Vec::with_capacity(w * h / 2 + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]);
    segment(&mut out, 0xE0, b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00");
    for (id, t) in [(0u8, &luma.q), (1, &chroma.q)] {
        let mut b = vec![id];
        b.extend(ZIGZAG.iter().map(|&n| t[n] as u8));
        segment(&mut out, 0xDB, &b);
    }
    let samp = if sub { 0x22 } else { 0x11 };
    let mut sof = vec![8];
    sof.extend_from_slice(&(h as u16).to_be_bytes());
    sof.extend_from_slice(&(w as u16).to_be_bytes());
    sof.extend_from_slice(&[3, 1, samp, 0, 2, 0x11, 1, 3, 0x11, 1]);
    segment(&mut out, 0xC0, &sof);
    for (class_id, bits, vals) in [(0x00u8, &DC_LUMA_BITS, &DC_VALS[..]), (0x10, &AC_LUMA_BITS, &AC_LUMA_VALS[..]), (0x01, &DC_CHROMA_BITS, &DC_VALS[..]), (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS[..])] {
        let mut b = vec![class_id];
        b.extend_from_slice(bits);
        b.extend_from_slice(vals);
        segment(&mut out, 0xC4, &b);
    }
    segment(&mut out, 0xDA, &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let mut bits = Bits { out, acc: 0, n: 0 };
    let (mut dy, mut dcb, mut dcr) = (0i32, 0i32, 0i32);
    let at = |plane: &[i32], x: usize, y: usize| plane[y.min(h - 1) * w + x.min(w - 1)];
    let mcu = if sub { 16 } else { 8 };
    let mut block = [0i32; 64];
    for my in (0..h).step_by(mcu) {
        for mx in (0..w).step_by(mcu) {
            let luma_blocks: &[(usize, usize)] = if sub { &[(0, 0), (8, 0), (0, 8), (8, 8)] } else { &[(0, 0)] };
            for &(ox, oy) in luma_blocks {
                for y in 0..8 {
                    for x in 0..8 {
                        block[y * 8 + x] = at(&yp, mx + ox + x, my + oy + y) - 128;
                    }
                }
                encode_block(&mut bits, &mut block, &luma, &mut dy);
            }
            for (plane, prev) in [(&cb, &mut dcb), (&cr, &mut dcr)] {
                for y in 0..8 {
                    for x in 0..8 {
                        block[y * 8 + x] = if sub {
                            let (sx, sy) = (mx + x * 2, my + y * 2);
                            (at(plane, sx, sy) + at(plane, sx + 1, sy) + at(plane, sx, sy + 1) + at(plane, sx + 1, sy + 1) + 2) / 4 - 128
                        } else {
                            at(plane, mx + x, my + y) - 128
                        };
                    }
                }
                encode_block(&mut bits, &mut block, &chroma, prev);
            }
        }
    }
    bits.flush();
    let mut out = bits.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}
