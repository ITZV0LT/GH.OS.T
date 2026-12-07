//! fontgen: pre-renders GH.OS.T's UI fonts into a compact bitmap file the kernel embeds.
//!
//!   fontgen <fonts dir> <output .bin>
//!
//! The kernel has no hardware floating point (UEFI target), so TrueType outlines are
//! rasterized here on the host with fontdue; the kernel only blits the resulting glyphs.
//!
//! File format (little endian):
//!   "GHFN" u16 faces
//!   per face: u16 size, u16 baseline (px from text top), u16 line_h, u16 glyphs, u32 kern pairs
//!             glyphs: u32 char, u16 advance (1/64 px), i16 xmin, i16 ymin, u16 w, u16 h, u32 offset
//!             kerns:  u32 left char, u32 right char, i16 adjust (1/64 px)
//!   u32 bitmap bytes, bitmap (8-bit coverage)

use fontdue::{Font, FontSettings};
use std::io::Write;

/// (file, pixel size, characters (None = the full UI set)) in the order of the kernel's
/// `Style` enum.
const FACES: &[(&str, f32, Option<&str>)] = &[
    ("Inter-Regular.ttf", 15.0, None),       // Body
    ("Inter-SemiBold.ttf", 15.0, None),      // Bold
    ("Inter-SemiBold.ttf", 20.0, None),      // Title
    ("Inter-Regular.ttf", 24.0, None),       // Big
    ("Inter-SemiBold.ttf", 32.0, None),      // Huge
    ("JetBrainsMono-Regular.ttf", 15.0, None), // Mono
    ("Inter-Regular.ttf", 13.0, None),       // Small
    ("Inter-Medium.ttf", 15.0, None),        // Medium
    ("Inter-SemiBold.ttf", 150.0, Some("GHOST. ")), // Display (wallpaper title)
];

fn charset() -> Vec<char> {
    let mut v: Vec<char> = (0x20u32..=0x7E).chain(0xA0..=0xFF).filter_map(char::from_u32).collect();
    v.extend("…•›‹—–←↑→↓✓€™−≈≤≥°".chars());
    v
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = a.get(1).expect("usage: fontgen <fonts dir> <out.bin>");
    let out = a.get(2).expect("usage: fontgen <fonts dir> <out.bin>");
    let mut file = Vec::new();
    file.extend_from_slice(b"GHFN");
    file.extend_from_slice(&(FACES.len() as u16).to_le_bytes());
    let mut bitmap: Vec<u8> = Vec::new();
    let chars = charset();
    let mut total = 0;
    for (name, px, only) in FACES {
        let chars: Vec<char> = match only {
            Some(s) => s.chars().collect(),
            None => chars.clone(),
        };
        let data = std::fs::read(format!("{dir}/{name}")).unwrap_or_else(|e| panic!("{name}: {e}"));
        let font = Font::from_bytes(data, FontSettings { scale: *px, ..FontSettings::default() }).unwrap();
        // Vertical placement: center the capital height inside the nominal line box.
        let cap = font.metrics('H', *px).height as f32;
        let baseline = ((px + cap) / 2.0).round() as u16;
        let line_h = font.horizontal_line_metrics(*px).map(|m| m.new_line_size.ceil() as u16).unwrap_or(*px as u16 + 4);
        let present: Vec<char> = chars.iter().copied().filter(|&c| c == ' ' || font.lookup_glyph_index(c) != 0).collect();
        let mut kerns = Vec::new();
        for &l in present.iter().filter(|c| c.is_ascii_graphic()) {
            for &r in present.iter().filter(|c| c.is_ascii_graphic()) {
                if let Some(k) = font.horizontal_kern(l, r, *px) {
                    let k64 = (k * 64.0).round() as i16;
                    if k64 != 0 {
                        kerns.push((l, r, k64));
                    }
                }
            }
        }
        file.extend_from_slice(&(*px as u16).to_le_bytes());
        file.extend_from_slice(&baseline.to_le_bytes());
        file.extend_from_slice(&line_h.to_le_bytes());
        file.extend_from_slice(&(present.len() as u16).to_le_bytes());
        file.extend_from_slice(&(kerns.len() as u32).to_le_bytes());
        for &c in &present {
            let (m, bmp) = font.rasterize(c, *px);
            let off = bitmap.len() as u32;
            // Slight gamma lift so thin strokes stay crisp on dark backgrounds.
            bitmap.extend(bmp.iter().map(|&v| ((v as f32 / 255.0).powf(0.8) * 255.0).round() as u8));
            file.extend_from_slice(&(c as u32).to_le_bytes());
            file.extend_from_slice(&((m.advance_width * 64.0).round() as u16).to_le_bytes());
            file.extend_from_slice(&(m.xmin as i16).to_le_bytes());
            file.extend_from_slice(&(m.ymin as i16).to_le_bytes());
            file.extend_from_slice(&(m.width as u16).to_le_bytes());
            file.extend_from_slice(&(m.height as u16).to_le_bytes());
            file.extend_from_slice(&off.to_le_bytes());
        }
        for (l, r, k) in &kerns {
            file.extend_from_slice(&(*l as u32).to_le_bytes());
            file.extend_from_slice(&(*r as u32).to_le_bytes());
            file.extend_from_slice(&k.to_le_bytes());
        }
        total += present.len();
        println!("{name} {px}px: {} glyphs, {} kerning pairs, baseline {baseline}, line {line_h}", present.len(), kerns.len());
    }
    file.extend_from_slice(&(bitmap.len() as u32).to_le_bytes());
    file.extend_from_slice(&bitmap);
    std::fs::File::create(out).unwrap().write_all(&file).unwrap();
    println!("wrote {out}: {total} glyphs, {} KiB", file.len() / 1024);
}
