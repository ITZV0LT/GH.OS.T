//! Layout: turns the DOM + computed styles into a display list (positioned boxes, text runs,
//! images, form fields) for a given viewport width. Block flow, inline flow with word wrapping,
//! lists, simple tables, inline blocks, and flex rows approximated as wrapping inline blocks.

use super::css::{Align, Display, Len, Style};
use super::html::{Dom, Kind, NodeId};
use crate::gfx::Rect;
use crate::gfx::font::{self, Style as Font};
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Clone, Debug)]
pub enum Item {
    Fill { r: Rect, color: u32, radius: i32 },
    Border { r: Rect, w: [i32; 4], color: u32 },
    Text { x: i32, y: i32, text: String, color: u32, font: Font, underline: bool, strike: bool },
    Image { r: Rect, img: usize },
    Field { r: Rect, field: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Password,
    Submit,
    Button,
    /// Sent with its form, never shown.
    Hidden,
    Checkbox,
    Radio,
    Select,
    TextArea,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub node: NodeId,
    pub kind: FieldKind,
    pub name: String,
    pub value: String,
    /// What a button says.
    pub label: String,
    /// Has a place on the page (a hidden tick box may still have a label to click).
    pub shown: bool,
    pub checked: bool,
    pub options: Vec<(String, String)>,
    pub form: Option<NodeId>,
    pub placeholder: String,
}

/// An image the layout needs: its URL and, once loaded, its pixels.
pub struct ImageSlot {
    pub src: String,
    pub w: i32,
    pub h: i32,
    /// The frame on show.
    pub px: Option<Vec<u32>>,
    pub alt: String,
    /// Animated GIF / WebP: every frame and its time (ms); empty for still pictures.
    pub anim: Vec<(Vec<u32>, u32)>,
    pub frame: usize,
    pub next_at: u64,
    /// The content blocker refused it (drawn as nothing, not as a missing picture).
    pub blocked: bool,
}

/// Starts the "address" of a label.
pub const FOR: &str = "for:";

pub struct Page {
    pub items: Vec<Item>,
    pub height: i32,
    pub width: i32,
    /// (area, href) of every link run. Text and pictures in a label for a form control have
    /// [`FOR`] and the control's node here.
    pub links: Vec<(Rect, String)>,
    pub fields: Vec<Field>,
    /// Item index of each field, for redrawing focus.
    pub anchors: Vec<(String, i32)>,
}

pub fn font_for(st: &Style) -> Font {
    if st.mono {
        return Font::Mono;
    }
    match st.font_size {
        0..=13 => Font::Small,
        14..=17 => {
            if st.bold {
                Font::Bold
            } else {
                Font::Body
            }
        }
        18..=21 => Font::Title,
        22..=25 if !st.bold => Font::Big,
        22..=27 => Font::Title,
        _ => Font::Huge,
    }
}

struct Ctx<'a> {
    dom: &'a Dom,
    styles: &'a [Style],
    images: &'a mut Vec<ImageSlot>,
    page: Page,
    link: Option<String>,
    /// The width each element's content would like (see [`Ctx::natural`]); -1 = not known yet.
    natural: Vec<i32>,
}

/// Inline content waiting to be broken into lines.
enum Piece {
    Word { text: String, w: i32, st: Style, link: Option<String>, space_after: bool },
    Box { w: i32, h: i32, items: Vec<Item>, links: Vec<(Rect, String)>, below: i32 },
    Break,
}

fn len_px(l: Len, of: i32) -> Option<i32> {
    match l {
        Len::Px(p) => Some(p),
        Len::Percent(p) => Some(of * p / 100),
        Len::Auto => None,
    }
}

fn line_h(st: &Style) -> i32 {
    let f = font_for(st);
    if st.line_height > 0 { st.line_height.max(f.height()) } else { f.line_height().max(st.font_size * 5 / 4) }
}

fn shift(items: &mut [Item], dx: i32, dy: i32) {
    for it in items {
        match it {
            Item::Fill { r, .. } | Item::Border { r, .. } | Item::Image { r, .. } | Item::Field { r, .. } => {
                r.x += dx;
                r.y += dy;
            }
            Item::Text { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }
}

impl Ctx<'_> {
    fn st(&self, n: NodeId) -> &Style {
        &self.styles[n]
    }

    fn is_block(&self, n: NodeId) -> bool {
        // form controls are always laid out as controls, whatever their CSS display
        if matches!(self.dom.tag(n), "input" | "select" | "textarea" | "button" | "img") {
            return false;
        }
        self.dom.is_element(n) && matches!(self.st(n).display, Display::Block | Display::ListItem | Display::Table | Display::TableRow | Display::TableCell | Display::Flex)
    }

    /// Lay out the children of `n` as block content at (x, y) with width w. Returns the height.
    fn block_children(&mut self, n: NodeId, x: i32, y: i32, w: i32) -> i32 {
        let kids: Vec<NodeId> = self.dom.nodes[n].children.clone();
        let mut cy = y;
        let mut inline_run: Vec<NodeId> = Vec::new();
        let mut prev_margin = 0;
        let flush = |me: &mut Self, run: &mut Vec<NodeId>, cy: &mut i32, prev_margin: &mut i32| {
            if run.is_empty() {
                return;
            }
            let h = me.inline_flow(n, run, x, *cy, w);
            if h > 0 {
                *cy += h;
                *prev_margin = 0;
            }
            run.clear();
        };
        let mut li_index = 0;
        for c in kids {
            if self.dom.is_element(c) && self.st(c).display == Display::None {
                continue;
            }
            if self.is_block(c) {
                flush(self, &mut inline_run, &mut cy, &mut prev_margin);
                if self.st(c).display == Display::ListItem {
                    li_index += 1;
                }
                let st = self.st(c).clone();
                if st.out_of_flow {
                    // absolutely positioned: draw where it would start, take no space
                    if !st.hidden {
                        self.block(c, x, cy, w, 0);
                    }
                    continue;
                }
                let mt = len_px(st.margin[0], w).unwrap_or(0);
                let mb = len_px(st.margin[2], w).unwrap_or(0);
                // collapse vertical margins between siblings
                let gap = mt.max(prev_margin) - prev_margin;
                cy += gap;
                let h = self.block(c, x, cy, w, li_index);
                cy += h + mb;
                prev_margin = mb;
            } else {
                inline_run.push(c);
            }
        }
        flush(self, &mut inline_run, &mut cy, &mut prev_margin);
        cy - y
    }

    /// The width element `n` would take if there were no limit (nothing wraps). Worked out once
    /// per element, so nested tables and flex boxes don't get laid out over and over.
    fn natural(&mut self, n: NodeId) -> i32 {
        if self.natural[n] >= 0 {
            return self.natural[n];
        }
        let v = self.natural_new(n);
        self.natural[n] = v;
        v
    }

    fn natural_new(&mut self, n: NodeId) -> i32 {
        let dom = self.dom;
        let styles = self.styles;
        let st = &styles[n];
        match &dom.nodes[n].kind {
            Kind::Text(t) => {
                let f = font_for(st);
                if st.pre {
                    return t.split('\n').map(|l| font::width(l, f)).max().unwrap_or(0);
                }
                let up;
                let t = if st.uppercase {
                    up = t.to_uppercase();
                    &up
                } else {
                    t
                };
                let space = font::width(" ", f);
                let mut w = 0;
                for word in t.split_whitespace() {
                    w += font::width(word, f) + space;
                }
                return if t.ends_with(|c: char| c.is_whitespace()) || w == 0 { w } else { w - space };
            }
            Kind::Document => {}
            Kind::Element { .. } => {}
        }
        if st.display == Display::None || st.out_of_flow {
            return 0;
        }
        let edges = st.padding[1] + st.padding[3] + st.border[1] + st.border[3] + len_px(st.margin[1], 0).unwrap_or(0).max(0) + len_px(st.margin[3], 0).unwrap_or(0).max(0);
        let tag = dom.tag(n);
        if let Len::Px(w) = st.width {
            if w > 0 && !matches!(tag, "input" | "select" | "textarea" | "button") {
                return w + edges;
            }
        }
        let content = match tag {
            "img" => {
                let src = dom.attr(n, "src").or_else(|| dom.attr(n, "data-src")).unwrap_or("");
                match (self.images.iter().find(|s| s.src == src && s.w > 0), len_px(st.height, 0)) {
                    (Some(s), Some(h)) if h > 0 => s.w * h / s.h.max(1),
                    (Some(s), _) => s.w,
                    _ => dom.attr(n, "alt").filter(|a| !a.is_empty()).map_or(0, |a| font::width(a, font_for(st)) + 16),
                }
            }
            "input" | "select" | "textarea" | "button" => {
                let mut out = Vec::new();
                let fields = self.page.fields.len();
                self.field_piece(n, &mut out);
                self.page.fields.truncate(fields);
                out.iter().map(|p| if let Piece::Box { w, .. } = p { *w } else { 0 }).sum()
            }
            "tr" => dom.nodes[n].children.iter().filter(|&&c| matches!(dom.tag(c), "td" | "th")).map(|&c| self.natural(c) + 8).sum(),
            _ if st.display == Display::Flex && st.flex_row => dom.nodes[n].children.iter().map(|&c| self.natural(c)).sum(),
            _ => {
                // inline runs add up; blocks and line breaks start a new line
                let (mut most, mut run) = (0, 0);
                for &c in &dom.nodes[n].children {
                    let w = self.natural(c);
                    if dom.tag(c) == "br" || self.is_block(c) {
                        most = most.max(run).max(w);
                        run = 0;
                    } else {
                        run += w;
                    }
                }
                most.max(run)
            }
        };
        let w = content.max(0) + edges;
        st.max_width.map_or(w, |m| w.min(m + edges))
    }

    /// Lay out a block-level element (margins handled by the caller). Returns its border-box height.
    fn block(&mut self, n: NodeId, x: i32, y: i32, avail: i32, li_index: usize) -> i32 {
        crate::task::maybe_yield();
        let st = self.st(n).clone();
        let tag = self.dom.tag(n).to_string();
        let ml = len_px(st.margin[3], avail);
        let mr = len_px(st.margin[1], avail);
        let pad = st.padding;
        let bw = st.border;
        let mut w = avail - ml.unwrap_or(0) - mr.unwrap_or(0);
        if let Some(fixed) = len_px(st.width, avail) {
            w = (fixed + pad[1] + pad[3] + bw[1] + bw[3]).min(avail).max(0);
        }
        if let Some(mw) = st.max_width {
            w = w.min(mw + pad[1] + pad[3] + bw[1] + bw[3]);
        }
        // centering with auto margins
        let bx = match (st.margin[3], st.margin[1]) {
            (Len::Auto, Len::Auto) => x + (avail - w) / 2,
            (Len::Auto, _) => x + avail - w - mr.unwrap_or(0),
            _ => x + ml.unwrap_or(0),
        };
        let cx = bx + bw[3] + pad[3];
        let cw = (w - bw[1] - bw[3] - pad[1] - pad[3]).max(10);
        let cy = y + bw[0] + pad[0];
        let first_item = self.page.items.len();
        let saved_link = self.enter(n);
        if let Some(id) = self.dom.attr(n, "id").or_else(|| self.dom.attr(n, "name")) {
            self.page.anchors.push((id.to_string(), y));
        }
        let content_h = match st.display {
            Display::Table => self.table(n, cx, cy, cw),
            Display::Flex if st.flex_row => self.flex_row(n, cx, cy, cw),
            _ => {
                if tag == "hr" {
                    0
                } else {
                    self.block_children(n, cx, cy, cw)
                }
            }
        };
        self.link = saved_link;
        let mut h = content_h + pad[0] + pad[2] + bw[0] + bw[2];
        if let Some(fh) = len_px(st.height, 0) {
            if fh > 0 && fh < 4000 {
                h = h.max(fh + pad[0] + pad[2] + bw[0] + bw[2]);
            }
        }
        // list marker
        if st.display == Display::ListItem && st.list != 0 {
            let f = font_for(&st);
            let marker = match st.list {
                2 => alloc::format!("{li_index}."),
                3 => "◦".into(),
                4 => "▪".into(),
                _ => "•".into(),
            };
            let mw = font::width(&marker, f);
            self.page.items.push(Item::Text { x: cx - mw - 6, y: cy + (line_h(&st) - f.height()) / 2, text: marker, color: st.color, font: f, underline: false, strike: false });
        }
        // background + border go underneath the content
        let r = Rect::new(bx, y, w, h);
        let mut under = Vec::new();
        if let Some(bg) = st.background.filter(|_| !st.hidden) {
            if n != 0 && tag != "body" && tag != "html" {
                under.push(Item::Fill { r, color: bg, radius: st.radius });
            }
        }
        if bw.iter().any(|&b| b > 0) && !st.hidden {
            under.push(Item::Border { r, w: bw, color: st.border_color });
        }
        if !under.is_empty() {
            let tail = self.page.items.split_off(first_item);
            self.page.items.extend(under);
            self.page.items.extend(tail);
        }
        h
    }

    /// Flex rows: children side by side, sharing the width (wrapping if they don't fit).
    fn flex_row(&mut self, n: NodeId, x: i32, y: i32, w: i32) -> i32 {
        let kids: Vec<NodeId> = self.dom.nodes[n].children.iter().copied().filter(|&c| !(self.dom.is_element(c) && self.st(c).display == Display::None) && !(matches!(&self.dom.nodes[c].kind, Kind::Text(t) if t.trim().is_empty()))).collect();
        if kids.is_empty() {
            return 0;
        }
        // measure natural widths
        let mut natural = Vec::new();
        for &c in &kids {
            natural.push(self.natural(c).clamp(20, w.max(20)));
        }
        let total: i32 = natural.iter().sum();
        let (mut cx, mut cy, mut row_h) = (x, y, 0);
        for (k, &c) in kids.iter().enumerate() {
            let cw = if total <= w { natural[k] + (w - total) / kids.len() as i32 * (total < w * 2 / 3) as i32 } else { natural[k].min(w) };
            if cx > x && cx + cw > x + w {
                cx = x;
                cy += row_h;
                row_h = 0;
            }
            let h = if self.is_block(c) || self.dom.is_element(c) {
                self.block(c, cx, cy, cw, 0)
            } else {
                self.inline_flow(n, &[c], cx, cy, cw)
            };
            row_h = row_h.max(h);
            cx += cw;
        }
        cy + row_h - y
    }

    /// Lay out `n` away from the page, at (0, 0) and `w` wide: its height, items and links.
    fn apart(&mut self, n: NodeId, w: i32) -> (i32, Vec<Item>, Vec<(Rect, String)>) {
        let saved_items = core::mem::take(&mut self.page.items);
        let saved_links = core::mem::take(&mut self.page.links);
        let h = if self.dom.is_element(n) { self.block(n, 0, 0, w, 0) } else { self.inline_flow(n, &[n], 0, 0, w) };
        let items = core::mem::replace(&mut self.page.items, saved_items);
        let links = core::mem::replace(&mut self.page.links, saved_links);
        (h, items, links)
    }

    fn table(&mut self, n: NodeId, x: i32, y: i32, w: i32) -> i32 {
        // rows may sit directly in the table or inside thead/tbody/tfoot
        let mut rows = Vec::new();
        let mut caption = None;
        let mut stack: Vec<NodeId> = self.dom.nodes[n].children.clone();
        stack.reverse();
        while let Some(c) = stack.pop() {
            match self.dom.tag(c) {
                "tr" => rows.push(c),
                "thead" | "tbody" | "tfoot" => {
                    let mut k = self.dom.nodes[c].children.clone();
                    k.reverse();
                    stack.extend(k);
                }
                "caption" => caption = Some(c),
                _ => {}
            }
        }
        let mut cy = y;
        if let Some(c) = caption {
            cy += self.block(c, x, cy, w, 0);
        }
        let cells_of = |me: &Self, r: NodeId| -> Vec<NodeId> { me.dom.nodes[r].children.iter().copied().filter(|&c| matches!(me.dom.tag(c), "td" | "th")).collect() };
        let ncols = rows.iter().map(|&r| cells_of(self, r).iter().map(|&c| self.dom.attr(c, "colspan").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).clamp(1, 20)).sum::<usize>()).max().unwrap_or(0);
        if ncols == 0 {
            return cy - y;
        }
        // column widths: measured natural widths, scaled to fit
        let mut natural = alloc::vec![10i32; ncols];
        for &r in rows.iter().take(60) {
            let mut col = 0;
            for c in cells_of(self, r) {
                let span = self.dom.attr(c, "colspan").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).clamp(1, 20);
                if span == 1 && col < ncols {
                    natural[col] = natural[col].max(self.natural(c).min(w) + 8);
                }
                col += span;
            }
        }
        let total: i32 = natural.iter().sum();
        let widths: Vec<i32> = if total <= w { natural.iter().map(|&nw| nw + (w - total) * nw / total.max(1) * (total > w / 2) as i32).collect() } else { natural.iter().map(|&nw| (nw * w / total).max(16)).collect() };
        for &r in &rows {
            let mut cx = x;
            let mut col = 0;
            let mut row_h = 0;
            let start = self.page.items.len();
            let rst = self.st(r).clone();
            for c in cells_of(self, r) {
                let span = self.dom.attr(c, "colspan").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1).clamp(1, 20);
                let cw: i32 = widths[col.min(ncols - 1)..(col + span).min(ncols)].iter().sum();
                let h = self.block(c, cx, cy, cw.max(10), 0);
                row_h = row_h.max(h);
                cx += cw;
                col += span;
            }
            if let Some(bg) = rst.background {
                let tail = self.page.items.split_off(start);
                self.page.items.push(Item::Fill { r: Rect::new(x, cy, w, row_h), color: bg, radius: 0 });
                self.page.items.extend(tail);
            }
            cy += row_h;
        }
        cy - y
    }

    // ------------------------------------------------------------ inline content

    fn collect_inline(&mut self, n: NodeId, out: &mut Vec<Piece>, w: i32) {
        match &self.dom.nodes[n].kind {
            Kind::Text(t) => {
                let st = self.styles[n].clone();
                if st.display == Display::None || st.hidden {
                    return;
                }
                let t = if st.uppercase { t.to_uppercase() } else { t.clone() };
                let f = font_for(&st);
                if st.pre {
                    for (k, line) in t.split('\n').enumerate() {
                        if k > 0 {
                            out.push(Piece::Break);
                        }
                        if !line.is_empty() {
                            let line = line.replace('\t', "    ");
                            out.push(Piece::Word { w: font::width(&line, f), text: line, st: st.clone(), link: self.link.clone(), space_after: false });
                        }
                    }
                    return;
                }
                let starts_space = t.starts_with(|c: char| c.is_whitespace());
                if starts_space {
                    if let Some(Piece::Word { space_after, .. }) = out.last_mut() {
                        *space_after = true;
                    }
                }
                let words: Vec<&str> = t.split_whitespace().collect();
                let ends_space = t.ends_with(|c: char| c.is_whitespace());
                for (k, word) in words.iter().enumerate() {
                    let word = word.replace('\u{A0}', " ");
                    let space_after = k + 1 < words.len() || ends_space;
                    out.push(Piece::Word { w: font::width(&word, f), text: word, st: st.clone(), link: self.link.clone(), space_after });
                }
            }
            Kind::Element { .. } => {
                let st = self.st(n).clone();
                if st.display == Display::None {
                    return;
                }
                let tag = self.dom.tag(n).to_string();
                match tag.as_str() {
                    "br" => return out.push(Piece::Break),
                    "img" => return self.image_piece(n, out, w),
                    "input" | "button" | "select" | "textarea" => return self.field_piece(n, out),
                    _ => {}
                }
                if st.out_of_flow {
                    if !st.hidden {
                        let (_, items, links) = self.apart(n, w);
                        out.push(Piece::Box { w: 0, h: 0, items, links, below: 0 });
                    }
                    return;
                }
                if self.is_block(n) || st.display == Display::InlineBlock {
                    // a block inside inline content (or an inline-block): lay it out as a box
                    let bw = if st.display == Display::InlineBlock { self.natural(n).clamp(1, w.max(1)) } else { w };
                    let (h, items, links) = self.apart(n, bw);
                    if st.display != Display::InlineBlock {
                        out.push(Piece::Break);
                    }
                    out.push(Piece::Box { w: bw, h, items, links, below: 0 });
                    if st.display != Display::InlineBlock {
                        out.push(Piece::Break);
                    }
                    return;
                }
                let saved = self.enter(n);
                for c in self.dom.nodes[n].children.clone() {
                    self.collect_inline(c, out, w);
                }
                self.link = saved;
            }
            Kind::Document => {}
        }
    }

    /// Going into a link or a label: what's inside leads somewhere. Returns what to put back.
    fn enter(&mut self, n: NodeId) -> Option<String> {
        let saved = self.link.clone();
        match self.dom.tag(n) {
            "a" => {
                if let Some(h) = self.dom.attr(n, "href") {
                    self.link = Some(h.to_string());
                }
            }
            "label" => {
                let control = match self.dom.attr(n, "for") {
                    Some(id) => (0..self.dom.nodes.len()).find(|&k| self.dom.attr(k, "id") == Some(id)),
                    None => (n + 1..self.dom.nodes.len()).take_while(|&k| self.inside(k, n)).find(|&k| is_control(self.dom.tag(k))),
                };
                if let Some(c) = control {
                    self.link = Some(alloc::format!("{FOR}{c}"));
                }
            }
            _ => {}
        }
        saved
    }

    fn inside(&self, n: NodeId, outer: NodeId) -> bool {
        core::iter::successors(self.dom.nodes[n].parent, |&p| self.dom.nodes[p].parent).any(|p| p == outer)
    }

    fn image_piece(&mut self, n: NodeId, out: &mut Vec<Piece>, w: i32) {
        let src = self.dom.attr(n, "src").or_else(|| self.dom.attr(n, "data-src")).unwrap_or("").to_string();
        let alt = self.dom.attr(n, "alt").unwrap_or("").to_string();
        let st = self.st(n).clone();
        let idx = match self.images.iter().position(|s| s.src == src) {
            Some(i) => i,
            None => {
                self.images.push(ImageSlot { src: src.clone(), w: 0, h: 0, px: None, alt: alt.clone(), anim: Vec::new(), frame: 0, next_at: 0, blocked: false });
                self.images.len() - 1
            }
        };
        let slot = &self.images[idx];
        let (iw, ih) = (slot.w, slot.h);
        let aw = len_px(st.width, w).filter(|&v| v > 0);
        let ah = len_px(st.height, 0).filter(|&v| v > 0);
        let (mut dw, mut dh) = match (aw, ah) {
            (Some(a), Some(b)) => (a, b),
            (Some(a), None) if iw > 0 => (a, ih * a / iw),
            (None, Some(b)) if ih > 0 => (iw * b / ih, b),
            _ if iw > 0 => (iw, ih),
            (Some(a), None) => (a, a),
            _ => {
                if alt.is_empty() {
                    return;
                }
                let f = font_for(&st);
                let text = alloc::format!("[{alt}]");
                return out.push(Piece::Word { w: font::width(&text, f), text, st, link: self.link.clone(), space_after: true });
            }
        };
        if let Some(mw) = st.max_width.or(Some(w)) {
            if dw > mw && dw > 0 {
                dh = dh * mw / dw;
                dw = mw;
            }
        }
        let mut items = alloc::vec![Item::Image { r: Rect::new(0, 0, dw.max(1), dh.max(1)), img: idx }];
        let mut links = Vec::new();
        if let Some(l) = &self.link {
            links.push((Rect::new(0, 0, dw, dh), l.clone()));
            items.push(Item::Border { r: Rect::new(0, 0, dw, dh), w: [0; 4], color: 0 });
        }
        out.push(Piece::Box { w: dw, h: dh, items, links, below: 0 });
    }

    /// A form control as the page describes it.
    fn field(&self, n: NodeId) -> Field {
        let tag = self.dom.tag(n);
        let ty = self.dom.attr(n, "type").unwrap_or("").to_ascii_lowercase();
        let kind = match (tag, ty.as_str()) {
            ("input", "hidden") => FieldKind::Hidden,
            ("input", "password") => FieldKind::Password,
            ("input", "submit") | ("input", "image") => FieldKind::Submit,
            ("input", "button") | ("input", "reset") => FieldKind::Button,
            ("input", "checkbox") => FieldKind::Checkbox,
            ("input", "radio") => FieldKind::Radio,
            ("button", t) if t != "button" => FieldKind::Submit,
            ("button", _) => FieldKind::Button,
            ("select", _) => FieldKind::Select,
            ("textarea", _) => FieldKind::TextArea,
            _ => FieldKind::Text,
        };
        let mut value = self.dom.attr(n, "value").unwrap_or("").to_string();
        let mut label = value.clone();
        if tag == "textarea" {
            value = self.dom.text(n).trim().to_string();
        } else if tag == "button" {
            label = self.dom.text(n).split_whitespace().collect::<Vec<_>>().join(" ");
        }
        if label.is_empty() {
            label = self.dom.attr(n, "aria-label").or(self.dom.attr(n, "title")).or(self.dom.attr(n, "alt")).unwrap_or(if ty == "reset" { "Reset" } else { "Submit" }).to_string();
        }
        let mut options = Vec::new();
        if kind == FieldKind::Select {
            for o in self.dom.find_all("option") {
                let mut p = self.dom.nodes[o].parent;
                while let Some(x) = p {
                    if x == n {
                        break;
                    }
                    p = self.dom.nodes[x].parent;
                }
                if p == Some(n) {
                    let label = self.dom.text(o).trim().to_string();
                    let v = self.dom.attr(o, "value").map(|s| s.to_string()).unwrap_or_else(|| label.clone());
                    if self.dom.attr(o, "selected").is_some() || options.is_empty() {
                        value = v.clone();
                    }
                    options.push((v, label));
                }
            }
        }
        let form = match self.dom.attr(n, "form") {
            Some(id) => (0..self.dom.nodes.len()).find(|&k| self.dom.attr(k, "id") == Some(id)),
            None => core::iter::successors(self.dom.nodes[n].parent, |&p| self.dom.nodes[p].parent).find(|&p| self.dom.tag(p) == "form"),
        };
        Field {
            node: n,
            name: self.dom.attr(n, "name").unwrap_or("").to_string(),
            checked: self.dom.attr(n, "checked").is_some(),
            placeholder: self.dom.attr(n, "placeholder").unwrap_or("").to_string(),
            form,
            options,
            value,
            label,
            shown: kind != FieldKind::Hidden,
            kind,
        }
    }

    fn field_piece(&mut self, n: NodeId, out: &mut Vec<Piece>) {
        let field = self.field(n);
        let hidden = field.kind == FieldKind::Hidden;
        let idx = self.page.fields.len();
        let st = self.st(n).clone();
        let label_w = |s: &str| font::width(s, Font::Body) + 24;
        let (fw, fh) = match field.kind {
            FieldKind::Checkbox | FieldKind::Radio => (18, 18),
            FieldKind::Submit | FieldKind::Button => (label_w(&field.label), 30),
            FieldKind::TextArea => (320, 90),
            FieldKind::Select => (field.options.iter().map(|o| label_w(&o.1)).max().unwrap_or(80) + 20, 30),
            _ => (len_px(st.width, 600).filter(|&v| v > 20).unwrap_or(220), 30),
        };
        self.page.fields.push(field);
        if hidden {
            return;
        }
        out.push(Piece::Box { w: fw, h: fh, items: alloc::vec![Item::Field { r: Rect::new(0, 0, fw, fh), field: idx }], links: Vec::new(), below: (fh.min(30) - font_for(&st).height()) / 2 });
    }

    /// Break inline pieces into lines. Returns the height used.
    fn inline_flow(&mut self, parent: NodeId, nodes: &[NodeId], x: i32, y: i32, w: i32) -> i32 {
        let mut pieces = Vec::new();
        for &c in nodes {
            self.collect_inline(c, &mut pieces, w);
        }
        if pieces.iter().all(|p| matches!(p, Piece::Break)) {
            return 0;
        }
        let pst = self.st(parent).clone();
        let align = pst.align;
        let nowrap = pst.nowrap || pst.pre;
        let mut cy = y;
        let mut line: Vec<(i32, Piece)> = Vec::new(); // (x offset, piece)
        let mut lx = 0;
        let finish_line = |me: &mut Self, line: &mut Vec<(i32, Piece)>, lx: &mut i32, cy: &mut i32, force_h: bool| {
            if line.is_empty() {
                if force_h {
                    *cy += line_h(&pst);
                }
                *lx = 0;
                return;
            }
            // line height and baseline
            let (mut asc, mut desc) = (0, 0);
            for (_, p) in line.iter() {
                match p {
                    Piece::Word { st, .. } => {
                        let (lh, up) = (line_h(st), (line_h(st) + font_for(st).height()) / 2);
                        asc = asc.max(up);
                        desc = desc.max(lh - up);
                    }
                    Piece::Box { h: bh, below, .. } => {
                        asc = asc.max(*bh - *below);
                        desc = desc.max(*below);
                    }
                    Piece::Break => {}
                }
            }
            let h = asc + desc;
            let used = *lx;
            let off = match align {
                Align::Center => (w - used).max(0) / 2,
                Align::Right => (w - used).max(0),
                Align::Left => 0,
            };
            // underline the spaces between words of one link too: (end x, underline y, color, link)
            let mut prev_ul: Option<(i32, i32, u32, Option<String>)> = None;
            for (px, p) in line.drain(..) {
                match p {
                    Piece::Word { text, w: ww, st, link, .. } => {
                        let f = font_for(&st);
                        let tx = x + off + px;
                        let ty = *cy + asc - (line_h(&st) + f.height()) / 2 + (line_h(&st) - f.height()) / 2;
                        if let Some(bg) = st.background {
                            me.page.items.push(Item::Fill { r: Rect::new(tx, *cy, ww, h), color: bg, radius: 0 });
                        }
                        if let Some(l) = &link {
                            me.page.links.push((Rect::new(tx, *cy, ww + 4, h), l.clone()));
                        }
                        let uy = ty + f.height() + 1;
                        if st.underline {
                            if let Some((ex, py, pc, pl)) = &prev_ul {
                                if *py == uy && *pc == st.color && *pl == link && tx > *ex && tx - *ex < 40 {
                                    me.page.items.push(Item::Fill { r: Rect::new(*ex, uy, tx - *ex, 1), color: st.color, radius: 0 });
                                }
                            }
                            prev_ul = Some((tx + ww, uy, st.color, link.clone()));
                        } else {
                            prev_ul = None;
                        }
                        me.page.items.push(Item::Text { x: tx, y: ty, text, color: st.color, font: f, underline: st.underline, strike: st.strike });
                    }
                    Piece::Box { w: bw, h: bh, mut items, links, below } => {
                        let bx = x + off + px;
                        let by = *cy + asc - bh + below;
                        shift(&mut items, bx, by);
                        me.page.items.extend(items);
                        for (mut r, l) in links {
                            r.x += bx;
                            r.y += by;
                            me.page.links.push((r, l));
                        }
                        let _ = bw;
                    }
                    Piece::Break => {}
                }
            }
            *cy += h;
            *lx = 0;
        };
        let mut pending_space = 0;
        let mut last_was_break = false;
        for p in pieces {
            match p {
                Piece::Break => {
                    finish_line(self, &mut line, &mut lx, &mut cy, last_was_break);
                    pending_space = 0;
                    last_was_break = true;
                    continue;
                }
                Piece::Word { ref text, w: ww, ref st, space_after, .. } => {
                    let space = if space_after { font::width(" ", font_for(st)) } else { 0 };
                    if !nowrap && lx > 0 && lx + pending_space + ww > w {
                        finish_line(self, &mut line, &mut lx, &mut cy, false);
                        pending_space = 0;
                    }
                    let _ = text;
                    let at = lx + if lx > 0 { pending_space } else { 0 };
                    lx = at + ww;
                    pending_space = space;
                    line.push((at, p));
                }
                Piece::Box { w: bw, .. } => {
                    if !nowrap && lx > 0 && lx + pending_space + bw > w {
                        finish_line(self, &mut line, &mut lx, &mut cy, false);
                        pending_space = 0;
                    }
                    let at = lx + if lx > 0 { pending_space } else { 0 };
                    lx = at + bw;
                    pending_space = 4;
                    line.push((at, p));
                }
            }
            last_was_break = false;
        }
        finish_line(self, &mut line, &mut lx, &mut cy, false);
        cy - y
    }
}

fn is_control(tag: &str) -> bool {
    matches!(tag, "input" | "select" | "textarea" | "button")
}

/// Lay out a document for a viewport `width` pixels wide.
pub fn layout(dom: &Dom, styles: &[Style], images: &mut Vec<ImageSlot>, width: i32) -> Page {
    let mut cx = Ctx { dom, styles, images, page: Page { items: Vec::new(), height: 0, width, links: Vec::new(), fields: Vec::new(), anchors: Vec::new() }, link: None, natural: alloc::vec![-1; dom.nodes.len()] };
    let root = dom.find("body").or_else(|| dom.find("html")).unwrap_or(0);
    let st = styles[root].clone();
    let m = |i: usize| len_px(st.margin[i], width).unwrap_or(0);
    let h = if root == 0 { cx.block_children(0, 8, 8, width - 16) } else { m(0) + cx.block(root, m(3).max(0), m(0), width - m(1).max(0) - m(3).max(0), 0) + m(2) };
    cx.page.height = h + 16;
    // controls that don't show (their form still sends them)
    let mut there = alloc::vec![false; dom.nodes.len()];
    cx.page.fields.iter().for_each(|f| there[f.node] = true);
    for n in (0..dom.nodes.len()).filter(|&n| !there[n] && is_control(dom.tag(n))) {
        let f = cx.field(n);
        cx.page.fields.push(Field { shown: false, ..f });
    }
    cx.page
}

/// The page background color (body or html), if the page sets one.
pub fn page_background(dom: &Dom, styles: &[Style]) -> Option<u32> {
    dom.find("body").and_then(|b| styles[b].background).or_else(|| dom.find("html").and_then(|h| styles[h].background))
}
