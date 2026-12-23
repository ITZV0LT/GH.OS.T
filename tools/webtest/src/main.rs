//! Runs GH.OS.T's web engine on the PC: parse, style, lay out and paint a saved page, with the
//! time each step takes. get.py saves a page with its style sheets.
//!   webtest <dir> <out.ppm> [width] [height] [scroll]
#![allow(dead_code)]
extern crate alloc;

#[path = "../../../kernel/src/gfx/mod.rs"]
mod gfx;

mod web {
    #[path = "../../../../kernel/src/web/css.rs"]
    pub mod css;
    #[path = "../../../../kernel/src/web/html.rs"]
    pub mod html;
    #[path = "../../../../kernel/src/web/layout.rs"]
    pub mod layout;
    #[path = "../../../../kernel/src/web/paint.rs"]
    pub mod paint;
}

/// Stand-ins for what the engine uses of the rest of the kernel.
mod task {
    pub fn maybe_yield() {}
}
mod formats {
    pub mod image {
        pub fn resize_px(src: &[u32], iw: usize, ih: usize, w: u32, h: u32) -> Vec<u32> {
            (0..h as usize).flat_map(|y| (0..w as usize).map(move |x| (x, y))).map(|(x, y)| src[y * ih / (h as usize).max(1) * iw + x * iw / (w as usize).max(1)]).collect()
        }
    }
}

use std::collections::BTreeMap;
use std::time::Instant;
use web::{css, html, layout, paint};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = &a[1];
    let n = |i: usize, d: i32| a.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
    let (w, h, scroll) = (n(3, 1220), n(4, 720), n(5, 0));
    let read = |f: &str| String::from_utf8_lossy(&std::fs::read(format!("{dir}/{f}")).unwrap_or_default()).into_owned();
    let src = read("page.html");
    let t = Instant::now();
    let dom = html::parse(&src);
    println!("parse   {:>8.1} ms  {} nodes, {} KB", t.elapsed().as_secs_f64() * 1e3, dom.nodes.len(), src.len() / 1024);
    // style sheets in document order: <link> number k is k.css
    let t = Instant::now();
    let mut sheets = vec![css::Sheet::parse(css::UA, w, 0)];
    let (mut order, mut k, mut bytes) = (100_000, 0, 0);
    for i in 0..dom.nodes.len() {
        let src = match dom.tag(i) {
            "style" => dom.text(i),
            "link" if dom.attr(i, "rel").is_some_and(|r| r.to_ascii_lowercase().split_whitespace().any(|x| x == "stylesheet")) => {
                k += 1;
                read(&format!("{}.css", k - 1))
            }
            _ => continue,
        };
        bytes += src.len();
        sheets.push(css::Sheet::parse(&src, w, order));
        order += 100_000;
    }
    println!("sheets  {:>8.1} ms  {} sheets, {} rules, {} KB", t.elapsed().as_secs_f64() * 1e3, sheets.len(), sheets.iter().map(|s| s.rules.len()).sum::<usize>(), bytes / 1024);
    let t = Instant::now();
    let styles = css::compute(&dom, &sheets, w);
    println!("style   {:>8.1} ms", t.elapsed().as_secs_f64() * 1e3);
    let t = Instant::now();
    let mut images = Vec::new();
    let page = layout::layout(&dom, &styles, &mut images, w);
    println!("layout  {:>8.1} ms  {} items, {} links, {} fields, {} images, {} px tall", t.elapsed().as_secs_f64() * 1e3, page.items.len(), page.links.len(), page.fields.len(), images.len(), page.height);
    let t = Instant::now();
    let mut cv = gfx::Canvas::new(w, h);
    let mut scaled = BTreeMap::new();
    let mut look = paint::Look { scroll, focus: None, caret: 0, sel: (0, 0), values: &BTreeMap::new(), checks: &BTreeMap::new(), scaled: &mut scaled };
    paint::page(&mut cv, gfx::Rect::new(0, 0, w, h), &page, &images, layout::page_background(&dom, &styles).unwrap_or(0xFFFFFF), &mut look);
    println!("paint   {:>8.1} ms", t.elapsed().as_secs_f64() * 1e3);
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.extend(cv.buf.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
    std::fs::write(&a[2], out).unwrap();
}
