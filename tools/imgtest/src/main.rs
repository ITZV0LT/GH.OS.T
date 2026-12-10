//! imgtest decode <file> <out.raw>      write "w h frames\n" + RGBA frames (first frame for stills)
//! imgtest jpeg <in.raw> <quality> <out.jpg>   encode raw RGBA ("w h\n" header) as JPEG
extern crate alloc;

#[path = "../../../kernel/src/formats/image.rs"]
mod image;
#[path = "../../../kernel/src/formats/gif.rs"]
mod gif;
#[path = "../../../kernel/src/formats/tiff.rs"]
mod tiff;
#[path = "../../../kernel/src/formats/jpegenc.rs"]
mod jpegenc;

pub(crate) fn le16(d: &[u8], o: usize) -> u16 {
    d.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]])).unwrap_or(0)
}
pub(crate) fn le32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}
pub(crate) fn be32(d: &[u8], o: usize) -> u32 {
    d.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
}
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

mod fs {
    pub mod magic {
        pub struct T {
            pub name: &'static str,
        }
        pub fn identify(_: &[u8]) -> T {
            T { name: "this file" }
        }
    }
}

mod gfx {
    pub fn blend(dst: u32, src: u32, a: u32) -> u32 {
        let ch = |sh: u32| (((src >> sh) & 0xFF) * a + ((dst >> sh) & 0xFF) * (255 - a)) / 255;
        ch(16) << 16 | ch(8) << 8 | ch(0)
    }
}

fn rgba(px: &[u32]) -> Vec<u8> {
    px.iter().flat_map(|&p| [(p >> 16) as u8, (p >> 8) as u8, p as u8, (p >> 24) as u8]).collect()
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(|s| s.as_str()) {
        Some("decode") => {
            let d = std::fs::read(&a[2]).unwrap();
            let t = std::time::Instant::now();
            match image::decode_anim(&d) {
                Ok(an) => {
                    let mut out = format!("{} {} {}\n", an.w, an.h, an.frames.len()).into_bytes();
                    for (f, _) in &an.frames {
                        out.extend(rgba(f));
                    }
                    std::fs::write(&a[3], out).unwrap();
                    let delays: Vec<u32> = an.frames.iter().map(|f| f.1).collect();
                    println!("ok {}x{} frames={} loops={} delays={:?} {:?}", an.w, an.h, an.frames.len(), an.loops, &delays[..delays.len().min(6)], t.elapsed());
                }
                Err(e) => println!("ERR {e}"),
            }
        }
        Some("jpeg") => {
            let d = std::fs::read(&a[2]).unwrap();
            let nl = d.iter().position(|&b| b == b'\n').unwrap();
            let hdr = String::from_utf8_lossy(&d[..nl]).to_string();
            let mut it = hdr.split(' ').map(|v| v.parse::<u32>().unwrap());
            let (w, h) = (it.next().unwrap(), it.next().unwrap());
            let px: Vec<u32> = d[nl + 1..].chunks_exact(4).map(|c| (c[3] as u32) << 24 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect();
            let q: u32 = a[3].parse().unwrap();
            let out = jpegenc::encode(&image::Image { w, h, px }, q);
            std::fs::write(&a[4], &out).unwrap();
            println!("ok {} bytes", out.len());
        }
        Some("resize") => {
            let d = std::fs::read(&a[2]).unwrap();
            let (w, h): (u32, u32) = (a[3].parse().unwrap(), a[4].parse().unwrap());
            match image::decode(&d) {
                Ok(img) => {
                    let t = std::time::Instant::now();
                    let r = image::resize(&img, w, h);
                    let mut out = format!("{} {} 1\n", r.w, r.h).into_bytes();
                    out.extend(rgba(&r.px));
                    std::fs::write(&a[5], out).unwrap();
                    println!("ok {}x{} -> {}x{} {:?}", img.w, img.h, r.w, r.h, t.elapsed());
                }
                Err(e) => println!("ERR {e}"),
            }
        }
        _ => println!("usage: imgtest decode <file> <out.raw> | jpeg <in.raw> <q> <out.jpg> | resize <file> <w> <h> <out.raw>"),
    }
}
