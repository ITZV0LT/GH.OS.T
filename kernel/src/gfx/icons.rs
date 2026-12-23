//! Procedural vector-style icons, drawn at any size with the canvas primitives.

use super::{Canvas, Color, Rect};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)]
pub enum Icon {
    Ghost,
    Folder,
    File,
    Gear,
    Chart,
    Shield,
    Terminal,
    Disk,
    Archive,
    Text,
    Image,
    Network,
    Wifi,
    Power,
    Restart,
    Search,
    Chip,
    Info,
    Usb,
    Back,
    Up,
    Home,
    Bell,
    Monitor,
    Mouse,
    Clock,
    Lock,
    Palette,
    Code,
    Accessibility,
    Taskbar,
    Battery,
    Globe,
    Onion,
    Forward,
    Cut,
    Copy,
    Paste,
    Rename,
    Trash,
    Sort,
    Grid,
    Plus,
    Panes,
    Speaker,
    Mute,
    Music,
    Mic,
    More,
    Warning,
    /// A bookmark, and a place for one.
    Star,
    StarEmpty,
    /// Download; and an arrow or two.
    Down,
    Lower,
    Close,
    Pause,
    Pin,
}

/// Cached alpha masks: (icon, size) -> size*size coverage.
static CACHE: spin::Mutex<alloc::collections::BTreeMap<(u32, i32), alloc::vec::Vec<u8>>> = spin::Mutex::new(alloc::collections::BTreeMap::new());

/// Draw `icon` centered in `r`. Each icon is rendered once per size into an alpha mask and
/// then just blended, so icons cost almost nothing per frame.
pub fn draw(cv: &mut Canvas, icon: Icon, r: Rect, c: Color) {
    let s = r.w.min(r.h);
    if s <= 0 || r.intersect(&cv.clip()).is_empty() {
        return;
    }
    let key = (icon as u32, s);
    let mut cache = CACHE.lock();
    if !cache.contains_key(&key) {
        let mut m = Canvas::new(s, s);
        render(&mut m, icon, Rect::new(0, 0, s, s), 0xFFFFFF);
        cache.insert(key, m.buf.iter().map(|p| ((p >> 8) & 0xFF) as u8).collect());
    }
    let mask = &cache[&key];
    let (ox, oy) = (r.x + (r.w - s) / 2, r.y + (r.h - s) / 2);
    for y in 0..s {
        for x in 0..s {
            let a = mask[(y * s + x) as usize];
            if a > 0 {
                cv.put_a(ox + x, oy + y, c, a as u32);
            }
        }
    }
}

fn render(cv: &mut Canvas, icon: Icon, r: Rect, c: Color) {
    let s = r.w.min(r.h) as f32;
    let x = r.x as f32 + (r.w as f32 - s) / 2.0;
    let y = r.y as f32 + (r.h as f32 - s) / 2.0;
    // Coordinates below are in a 0..1 unit square.
    let p = |u: f32, v: f32| (x + u * s, y + v * s);
    let lw = (s / 14.0).max(1.4);
    let ln = |cv: &mut Canvas, a: (f32, f32), b: (f32, f32)| cv.line(a.0, a.1, b.0, b.1, lw, c);
    let rect = |u: f32, v: f32, w: f32, h: f32| {
        Rect::new((x + u * s) as i32, (y + v * s) as i32, (w * s) as i32, (h * s) as i32)
    };
    match icon {
        Icon::Ghost => {
            let (cx, cy) = p(0.5, 0.42);
            let rr = s * 0.30;
            cv.circle(cx, cy, rr, c, 255);
            cv.fill(rect(0.2, 0.42, 0.6, 0.36), c);
            for i in 0..3 {
                let (bx, by) = p(0.3 + i as f32 * 0.2, 0.78);
                cv.circle(bx, by, s * 0.1, c, 255);
            }
            let (ex1, ey) = p(0.4, 0.42);
            let (ex2, _) = p(0.6, 0.42);
            cv.circle(ex1, ey, s * 0.055, 0x07090D, 255);
            cv.circle(ex2, ey, s * 0.055, 0x07090D, 255);
        }
        Icon::Folder => {
            cv.round_rect(rect(0.1, 0.22, 0.36, 0.16), (s * 0.04) as i32, c, 200);
            cv.round_rect(rect(0.1, 0.3, 0.8, 0.5), (s * 0.06) as i32, c, 255);
        }
        Icon::File | Icon::Text => {
            ln(cv, p(0.22, 0.1), p(0.58, 0.1));
            ln(cv, p(0.58, 0.1), p(0.78, 0.3));
            ln(cv, p(0.78, 0.3), p(0.78, 0.9));
            ln(cv, p(0.78, 0.9), p(0.22, 0.9));
            ln(cv, p(0.22, 0.9), p(0.22, 0.1));
            ln(cv, p(0.58, 0.1), p(0.58, 0.3));
            ln(cv, p(0.58, 0.3), p(0.78, 0.3));
            if icon == Icon::Text {
                for i in 0..4 {
                    let yy = 0.3 + i as f32 * 0.13;
                    ln(cv, p(0.33, yy), p(if i == 3 { 0.55 } else { 0.67 }, yy));
                }
            }
        }
        Icon::Gear => {
            let (cx, cy) = p(0.5, 0.5);
            for i in 0..8 {
                let a = i as f32 * core::f32::consts::PI / 4.0;
                let (sa, ca) = (libm::sinf(a), libm::cosf(a));
                cv.line(cx + ca * s * 0.22, cy + sa * s * 0.22, cx + ca * s * 0.4, cy + sa * s * 0.4, s * 0.13, c);
            }
            cv.circle(cx, cy, s * 0.28, c, 255);
            cv.circle(cx, cy, s * 0.11, 0x07090D, 255);
        }
        Icon::Chart => {
            cv.round_stroke(rect(0.1, 0.12, 0.8, 0.76), (s * 0.08) as i32, c, 255);
            let pts = [(0.18, 0.62), (0.34, 0.62), (0.44, 0.32), (0.56, 0.74), (0.66, 0.48), (0.82, 0.48)];
            for w in pts.windows(2) {
                ln(cv, p(w[0].0, w[0].1), p(w[1].0, w[1].1));
            }
        }
        Icon::Shield => {
            let top = p(0.5, 0.08);
            let l = p(0.16, 0.22);
            let r2 = p(0.84, 0.22);
            let bot = p(0.5, 0.92);
            ln(cv, top, l);
            ln(cv, top, r2);
            ln(cv, l, p(0.2, 0.55));
            ln(cv, r2, p(0.8, 0.55));
            ln(cv, p(0.2, 0.55), bot);
            ln(cv, p(0.8, 0.55), bot);
            ln(cv, p(0.34, 0.5), p(0.46, 0.62));
            ln(cv, p(0.46, 0.62), p(0.68, 0.38));
        }
        Icon::Terminal | Icon::Code => {
            cv.round_stroke(rect(0.08, 0.14, 0.84, 0.72), (s * 0.08) as i32, c, 255);
            ln(cv, p(0.24, 0.38), p(0.38, 0.5));
            ln(cv, p(0.38, 0.5), p(0.24, 0.62));
            ln(cv, p(0.46, 0.64), p(0.7, 0.64));
        }
        Icon::Disk => {
            cv.round_stroke(rect(0.1, 0.25, 0.8, 0.5), (s * 0.1) as i32, c, 255);
            cv.round_stroke(rect(0.11, 0.26, 0.78, 0.48), (s * 0.1) as i32, c, 140);
            let (lx, ly) = p(0.72, 0.5);
            cv.circle(lx, ly, s * 0.05, c, 255);
            ln(cv, p(0.22, 0.5), p(0.5, 0.5));
        }
        Icon::Archive => {
            cv.round_rect(rect(0.1, 0.16, 0.8, 0.2), (s * 0.04) as i32, c, 255);
            ln(cv, p(0.18, 0.36), p(0.18, 0.84));
            ln(cv, p(0.82, 0.36), p(0.82, 0.84));
            ln(cv, p(0.18, 0.84), p(0.82, 0.84));
            cv.round_rect(rect(0.38, 0.46, 0.24, 0.12), 2, c, 255);
        }
        Icon::Image => {
            cv.round_stroke(rect(0.1, 0.16, 0.8, 0.68), (s * 0.08) as i32, c, 255);
            let (sx, sy) = p(0.36, 0.36);
            cv.circle(sx, sy, s * 0.07, c, 255);
            ln(cv, p(0.16, 0.76), p(0.42, 0.5));
            ln(cv, p(0.42, 0.5), p(0.58, 0.64));
            ln(cv, p(0.58, 0.64), p(0.68, 0.54));
            ln(cv, p(0.68, 0.54), p(0.84, 0.72));
        }
        Icon::Network => {
            cv.round_stroke(rect(0.36, 0.08, 0.28, 0.22), 2, c, 255);
            cv.round_stroke(rect(0.08, 0.7, 0.28, 0.22), 2, c, 255);
            cv.round_stroke(rect(0.64, 0.7, 0.28, 0.22), 2, c, 255);
            ln(cv, p(0.5, 0.3), p(0.5, 0.5));
            ln(cv, p(0.22, 0.5), p(0.78, 0.5));
            ln(cv, p(0.22, 0.5), p(0.22, 0.7));
            ln(cv, p(0.78, 0.5), p(0.78, 0.7));
        }
        Icon::Wifi => {
            let (cx, cy) = p(0.5, 0.8);
            for (i, rad) in [0.18f32, 0.38, 0.58].iter().enumerate() {
                arc(cv, cx, cy, s * rad, -2.3, -0.84, lw, c);
                let _ = i;
            }
            cv.circle(cx, cy, s * 0.07, c, 255);
        }
        Icon::Globe => {
            let (cx, cy) = p(0.5, 0.5);
            cv.ring(cx, cy, s * 0.4, lw, c);
            // meridian (an ellipse made of two arcs) and latitude lines
            arc(cv, cx + s * 0.28, cy, s * 0.42, 2.4, 3.88, lw, c);
            arc(cv, cx - s * 0.28, cy, s * 0.42, -0.74, 0.74, lw, c);
            ln(cv, p(0.5, 0.1), p(0.5, 0.9));
            ln(cv, p(0.1, 0.5), p(0.9, 0.5));
            ln(cv, p(0.2, 0.3), p(0.8, 0.3));
            ln(cv, p(0.2, 0.7), p(0.8, 0.7));
        }
        Icon::Onion => {
            let (cx, cy) = p(0.5, 0.58);
            cv.ring(cx, cy, s * 0.34, lw, c);
            cv.ring(cx, cy, s * 0.22, lw, c);
            cv.ring(cx, cy, s * 0.1, lw, c);
            ln(cv, p(0.5, 0.24), p(0.5, 0.1));
            ln(cv, p(0.5, 0.18), p(0.62, 0.08));
        }
        Icon::Power => {
            let (cx, cy) = p(0.5, 0.54);
            arc(cv, cx, cy, s * 0.32, -1.05, 4.19, lw, c);
            ln(cv, p(0.5, 0.1), p(0.5, 0.48));
        }
        Icon::Restart => {
            // clockwise, with a gap at the top right and the arrow at its end
            let (cx, cy) = p(0.5, 0.52);
            let (r, end) = (s * 0.33, 5.2);
            arc(cv, cx, cy, r, 0.1, end, lw, c);
            let (ax, ay) = (cx + libm::cosf(end) * r, cy + libm::sinf(end) * r);
            let way = end + core::f32::consts::FRAC_PI_2;
            for side in [-0.75, 0.75] {
                let a = way + core::f32::consts::PI + side;
                cv.line(ax, ay, ax + libm::cosf(a) * s * 0.26, ay + libm::sinf(a) * s * 0.26, lw, c);
            }
        }
        Icon::Search => {
            let (cx, cy) = p(0.42, 0.42);
            cv.ring(cx, cy, s * 0.24, lw, c);
            ln(cv, p(0.6, 0.6), p(0.86, 0.86));
        }
        Icon::Chip => {
            cv.round_stroke(rect(0.24, 0.24, 0.52, 0.52), 3, c, 255);
            cv.fill(rect(0.4, 0.4, 0.2, 0.2), c);
            for i in 0..3 {
                let o = 0.34 + i as f32 * 0.16;
                ln(cv, p(o, 0.08), p(o, 0.24));
                ln(cv, p(o, 0.76), p(o, 0.92));
                ln(cv, p(0.08, o), p(0.24, o));
                ln(cv, p(0.76, o), p(0.92, o));
            }
        }
        Icon::Warning => {
            ln(cv, p(0.5, 0.12), p(0.92, 0.86));
            ln(cv, p(0.92, 0.86), p(0.08, 0.86));
            ln(cv, p(0.08, 0.86), p(0.5, 0.12));
            ln(cv, p(0.5, 0.38), p(0.5, 0.6));
            let (dx, dy) = p(0.5, 0.72);
            cv.circle(dx, dy, s * 0.05, c, 255);
        }
        Icon::Star | Icon::StarEmpty => {
            // the points of a star, outer and inner in turn
            let pts: [(f32, f32); 10] = core::array::from_fn(|i| {
                let a = (i as f32 * 36.0 - 90.0) * core::f32::consts::PI / 180.0;
                let r = if i % 2 == 0 { 0.46 } else { 0.2 };
                p(0.5 + libm::cosf(a) * r, 0.53 + libm::sinf(a) * r)
            });
            if icon == Icon::StarEmpty {
                for i in 0..10 {
                    ln(cv, pts[i], pts[(i + 1) % 10]);
                }
            } else {
                fill_shape(cv, r, &pts, c);
            }
        }
        Icon::Down => {
            ln(cv, p(0.5, 0.1), p(0.5, 0.64));
            ln(cv, p(0.5, 0.64), p(0.28, 0.42));
            ln(cv, p(0.5, 0.64), p(0.72, 0.42));
            ln(cv, p(0.14, 0.62), p(0.14, 0.86));
            ln(cv, p(0.14, 0.86), p(0.86, 0.86));
            ln(cv, p(0.86, 0.86), p(0.86, 0.62));
        }
        Icon::Lower => {
            ln(cv, p(0.5, 0.2), p(0.5, 0.8));
            ln(cv, p(0.5, 0.8), p(0.25, 0.55));
            ln(cv, p(0.5, 0.8), p(0.75, 0.55));
        }
        Icon::Close => {
            ln(cv, p(0.2, 0.2), p(0.8, 0.8));
            ln(cv, p(0.8, 0.2), p(0.2, 0.8));
        }
        Icon::Pause => {
            cv.round_rect(rect(0.24, 0.18, 0.18, 0.64), (s * 0.05) as i32, c, 255);
            cv.round_rect(rect(0.58, 0.18, 0.18, 0.64), (s * 0.05) as i32, c, 255);
        }
        Icon::Pin => {
            cv.round_rect(rect(0.34, 0.1, 0.32, 0.4), (s * 0.06) as i32, c, 255);
            ln(cv, p(0.2, 0.56), p(0.8, 0.56));
            ln(cv, p(0.5, 0.56), p(0.5, 0.92));
        }
        Icon::Info => {
            let (cx, cy) = p(0.5, 0.5);
            cv.ring(cx, cy, s * 0.4, lw, c);
            let (dx, dy) = p(0.5, 0.3);
            cv.circle(dx, dy, s * 0.05, c, 255);
            ln(cv, p(0.5, 0.44), p(0.5, 0.72));
        }
        Icon::Usb => {
            ln(cv, p(0.5, 0.1), p(0.5, 0.86));
            let (bx, by) = p(0.5, 0.84);
            cv.circle(bx, by, s * 0.08, c, 255);
            ln(cv, p(0.5, 0.6), p(0.28, 0.44));
            ln(cv, p(0.28, 0.44), p(0.28, 0.3));
            ln(cv, p(0.5, 0.52), p(0.72, 0.36));
            ln(cv, p(0.72, 0.36), p(0.72, 0.24));
            ln(cv, p(0.4, 0.2), p(0.5, 0.08));
            ln(cv, p(0.6, 0.2), p(0.5, 0.08));
        }
        Icon::Back => {
            ln(cv, p(0.2, 0.5), p(0.8, 0.5));
            ln(cv, p(0.2, 0.5), p(0.45, 0.25));
            ln(cv, p(0.2, 0.5), p(0.45, 0.75));
        }
        Icon::Up => {
            ln(cv, p(0.5, 0.2), p(0.5, 0.8));
            ln(cv, p(0.5, 0.2), p(0.25, 0.45));
            ln(cv, p(0.5, 0.2), p(0.75, 0.45));
        }
        Icon::Home => {
            ln(cv, p(0.12, 0.48), p(0.5, 0.14));
            ln(cv, p(0.88, 0.48), p(0.5, 0.14));
            ln(cv, p(0.22, 0.4), p(0.22, 0.86));
            ln(cv, p(0.78, 0.4), p(0.78, 0.86));
            ln(cv, p(0.22, 0.86), p(0.78, 0.86));
            cv.round_stroke(rect(0.42, 0.6, 0.16, 0.26), 2, c, 255);
        }
        Icon::Bell => {
            let (cx, cy) = p(0.5, 0.42);
            arc(cv, cx, cy, s * 0.24, 3.14, 6.28, lw, c);
            ln(cv, p(0.26, 0.42), p(0.24, 0.7));
            ln(cv, p(0.74, 0.42), p(0.76, 0.7));
            ln(cv, p(0.14, 0.72), p(0.86, 0.72));
            let (bx, by) = p(0.5, 0.82);
            cv.circle(bx, by, s * 0.07, c, 255);
        }
        Icon::Monitor => {
            cv.round_stroke(rect(0.08, 0.14, 0.84, 0.56), (s * 0.06) as i32, c, 255);
            ln(cv, p(0.5, 0.7), p(0.5, 0.84));
            ln(cv, p(0.3, 0.86), p(0.7, 0.86));
        }
        Icon::Mouse => {
            cv.round_stroke(rect(0.28, 0.1, 0.44, 0.8), (s * 0.22) as i32, c, 255);
            ln(cv, p(0.5, 0.2), p(0.5, 0.38));
        }
        Icon::Clock => {
            let (cx, cy) = p(0.5, 0.5);
            cv.ring(cx, cy, s * 0.38, lw, c);
            ln(cv, p(0.5, 0.5), p(0.5, 0.26));
            ln(cv, p(0.5, 0.5), p(0.68, 0.6));
        }
        Icon::Lock => {
            cv.round_rect(rect(0.2, 0.44, 0.6, 0.46), (s * 0.08) as i32, c, 255);
            let (cx, cy) = p(0.5, 0.44);
            arc(cv, cx, cy, s * 0.2, 3.14, 6.28, lw, c);
            ln(cv, p(0.3, 0.44), p(0.3, 0.46));
            ln(cv, p(0.7, 0.44), p(0.7, 0.46));
        }
        Icon::Palette => {
            let (cx, cy) = p(0.5, 0.5);
            cv.ring(cx, cy, s * 0.38, lw, c);
            for (u, v) in [(0.36, 0.34), (0.56, 0.28), (0.7, 0.46), (0.34, 0.56)] {
                let (dx, dy) = p(u, v);
                cv.circle(dx, dy, s * 0.06, c, 255);
            }
        }
        Icon::Accessibility => {
            let (hx, hy) = p(0.5, 0.18);
            cv.circle(hx, hy, s * 0.08, c, 255);
            ln(cv, p(0.18, 0.36), p(0.82, 0.36));
            ln(cv, p(0.5, 0.36), p(0.5, 0.6));
            ln(cv, p(0.5, 0.6), p(0.32, 0.88));
            ln(cv, p(0.5, 0.6), p(0.68, 0.88));
        }
        Icon::Taskbar => {
            cv.round_stroke(rect(0.08, 0.14, 0.84, 0.72), (s * 0.06) as i32, c, 255);
            cv.fill(rect(0.08, 0.7, 0.84, 0.16), c);
        }
        Icon::Battery => {
            cv.round_stroke(rect(0.08, 0.3, 0.76, 0.4), 3, c, 255);
            cv.fill(rect(0.84, 0.42, 0.08, 0.16), c);
            cv.fill(rect(0.14, 0.36, 0.5, 0.28), c);
        }
        Icon::Forward => {
            ln(cv, p(0.2, 0.5), p(0.8, 0.5));
            ln(cv, p(0.8, 0.5), p(0.55, 0.25));
            ln(cv, p(0.8, 0.5), p(0.55, 0.75));
        }
        Icon::Cut => {
            let (ax, ay) = p(0.3, 0.74);
            let (bx, by) = p(0.7, 0.74);
            cv.ring(ax, ay, s * 0.13, lw, c);
            cv.ring(bx, by, s * 0.13, lw, c);
            ln(cv, p(0.38, 0.64), p(0.7, 0.1));
            ln(cv, p(0.62, 0.64), p(0.3, 0.1));
        }
        Icon::Copy => {
            cv.round_stroke(rect(0.32, 0.1, 0.52, 0.62), (s * 0.06) as i32, c, 255);
            ln(cv, p(0.18, 0.28), p(0.18, 0.9));
            ln(cv, p(0.18, 0.9), p(0.66, 0.9));
        }
        Icon::Paste => {
            cv.round_stroke(rect(0.18, 0.16, 0.64, 0.76), (s * 0.06) as i32, c, 255);
            cv.round_rect(rect(0.34, 0.08, 0.32, 0.16), (s * 0.04) as i32, c, 255);
            ln(cv, p(0.32, 0.46), p(0.68, 0.46));
            ln(cv, p(0.32, 0.64), p(0.58, 0.64));
        }
        Icon::Rename => {
            cv.round_stroke(rect(0.06, 0.3, 0.66, 0.4), (s * 0.06) as i32, c, 255);
            ln(cv, p(0.18, 0.5), p(0.44, 0.5));
            ln(cv, p(0.84, 0.16), p(0.84, 0.84));
            ln(cv, p(0.76, 0.16), p(0.92, 0.16));
            ln(cv, p(0.76, 0.84), p(0.92, 0.84));
        }
        Icon::Trash => {
            ln(cv, p(0.14, 0.24), p(0.86, 0.24));
            ln(cv, p(0.38, 0.24), p(0.42, 0.12));
            ln(cv, p(0.42, 0.12), p(0.58, 0.12));
            ln(cv, p(0.58, 0.12), p(0.62, 0.24));
            ln(cv, p(0.22, 0.24), p(0.28, 0.9));
            ln(cv, p(0.28, 0.9), p(0.72, 0.9));
            ln(cv, p(0.72, 0.9), p(0.78, 0.24));
            ln(cv, p(0.42, 0.4), p(0.43, 0.76));
            ln(cv, p(0.58, 0.4), p(0.57, 0.76));
        }
        Icon::Sort => {
            ln(cv, p(0.32, 0.14), p(0.32, 0.86));
            ln(cv, p(0.32, 0.86), p(0.16, 0.68));
            ln(cv, p(0.32, 0.86), p(0.48, 0.68));
            ln(cv, p(0.68, 0.86), p(0.68, 0.14));
            ln(cv, p(0.68, 0.14), p(0.52, 0.32));
            ln(cv, p(0.68, 0.14), p(0.84, 0.32));
        }
        Icon::Grid => {
            for (u, v) in [(0.12, 0.12), (0.54, 0.12), (0.12, 0.54), (0.54, 0.54)] {
                cv.round_stroke(rect(u, v, 0.34, 0.34), (s * 0.05) as i32, c, 255);
            }
        }
        Icon::Plus => {
            ln(cv, p(0.5, 0.16), p(0.5, 0.84));
            ln(cv, p(0.16, 0.5), p(0.84, 0.5));
        }
        Icon::Panes => {
            cv.round_stroke(rect(0.08, 0.14, 0.84, 0.72), (s * 0.06) as i32, c, 255);
            ln(cv, p(0.62, 0.14), p(0.62, 0.86));
        }
        Icon::Speaker | Icon::Mute => {
            // body: a box and a cone
            let pts = [p(0.1, 0.38), p(0.28, 0.38), p(0.5, 0.18), p(0.5, 0.82), p(0.28, 0.62), p(0.1, 0.62)];
            for i in 0..pts.len() {
                ln(cv, pts[i], pts[(i + 1) % pts.len()]);
            }
            if icon == Icon::Speaker {
                let (cx, cy) = p(0.5, 0.5);
                arc(cv, cx, cy, s * 0.17, -0.75, 0.75, lw, c);
                arc(cv, cx, cy, s * 0.32, -0.85, 0.85, lw, c);
            } else {
                ln(cv, p(0.64, 0.36), p(0.9, 0.64));
                ln(cv, p(0.9, 0.36), p(0.64, 0.64));
            }
        }
        Icon::Music => {
            let (h1x, h1y) = p(0.3, 0.76);
            let (h2x, h2y) = p(0.74, 0.68);
            cv.circle(h1x, h1y, s * 0.11, c, 255);
            cv.circle(h2x, h2y, s * 0.11, c, 255);
            ln(cv, p(0.39, 0.76), p(0.39, 0.2));
            ln(cv, p(0.83, 0.68), p(0.83, 0.12));
            ln(cv, p(0.39, 0.2), p(0.83, 0.12));
            ln(cv, p(0.39, 0.3), p(0.83, 0.22));
        }
        Icon::Mic => {
            cv.round_stroke(rect(0.36, 0.1, 0.28, 0.46), (s * 0.14) as i32, c, 255);
            let (cx, cy) = p(0.5, 0.42);
            arc(cv, cx, cy, s * 0.24, 0.0, 3.14, lw, c);
            ln(cv, p(0.5, 0.66), p(0.5, 0.86));
            ln(cv, p(0.34, 0.88), p(0.66, 0.88));
        }
        Icon::More => {
            for u in [0.22, 0.5, 0.78] {
                let (dx, dy) = p(u, 0.5);
                cv.circle(dx, dy, s * 0.07, c, 255);
            }
        }
    }
}

/// Anti-aliased arc from angle a0 to a1 (radians, clockwise in screen space).
pub fn arc(cv: &mut Canvas, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, w: f32, c: Color) {
    let steps = ((a1 - a0).abs() * r / 3.0).max(6.0) as i32;
    let mut px = cx + libm::cosf(a0) * r;
    let mut py = cy + libm::sinf(a0) * r;
    for i in 1..=steps {
        let a = a0 + (a1 - a0) * i as f32 / steps as f32;
        let nx = cx + libm::cosf(a) * r;
        let ny = cy + libm::sinf(a) * r;
        cv.line(px, py, nx, ny, w, c);
        px = nx;
        py = ny;
    }
}

/// Fill a closed shape (smooth edges: each pixel is tested in 16 places).
fn fill_shape(cv: &mut Canvas, r: Rect, pts: &[(f32, f32)], c: Color) {
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            let mut n = 0;
            for k in 0..16 {
                let (px, py) = (x as f32 + (k % 4) as f32 * 0.25 + 0.125, y as f32 + (k / 4) as f32 * 0.25 + 0.125);
                let mut inside = false;
                for i in 0..pts.len() {
                    let (a, b) = (pts[i], pts[(i + 1) % pts.len()]);
                    if (a.1 > py) != (b.1 > py) && px < (b.0 - a.0) * (py - a.1) / (b.1 - a.1) + a.0 {
                        inside = !inside;
                    }
                }
                n += inside as u32;
            }
            if n > 0 {
                cv.put_a(x, y, c, (n * 16).min(255));
            }
        }
    }
}
