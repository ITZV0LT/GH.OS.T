//! CSS: stylesheet parsing, selector matching, the cascade and computed values for the subset
//! of properties the layout engine understands.

use super::html::{Dom, NodeId};
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// ---------------------------------------------------------------- selectors

#[derive(Clone, Debug, Default)]
struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<(String, Option<String>)>,
    /// Contains a pseudo-class we never match (:hover, :focus, ...).
    never: bool,
    /// :root (the html element).
    root: bool,
    /// Position among the element's siblings, as (a, b) of a·n+b, counted from the start / end.
    nth: Option<(i32, i32)>,
    nth_last: Option<(i32, i32)>,
    /// :not(...): none of these may match. :is(...) / :where(...): one of each list must.
    nots: Vec<Compound>,
    anys: Vec<Vec<Compound>>,
}

/// "odd", "even", "3", "2n+1", "-n+3" as (a, b).
fn parse_nth(s: &str) -> Option<(i32, i32)> {
    let s: String = s.to_ascii_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
    match s.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    match s.split_once('n') {
        Some((a, b)) => Some((
            match a {
                "" | "+" => 1,
                "-" => -1,
                a => a.parse().ok()?,
            },
            if b.is_empty() { 0 } else { b.trim_start_matches('+').parse().ok()? },
        )),
        None => Some((0, s.parse().ok()?)),
    }
}

fn nth_matches((a, b): (i32, i32), pos: i32) -> bool {
    if a == 0 { pos == b } else { (pos - b) % a == 0 && (pos - b) / a >= 0 }
}

#[derive(Clone, Debug)]
struct Selector {
    /// Rightmost first: (compound, combinator to the next one leftwards: ' ' or '>' or '+'/'~').
    parts: Vec<(Compound, char)>,
    spec: u32,
}

#[derive(Clone, Debug)]
pub struct Rule {
    selectors: Vec<Selector>,
    decls: Vec<(String, String, bool)>,
    order: u32,
}

#[derive(Default)]
pub struct Sheet {
    pub rules: Vec<Rule>,
}

fn parse_compound(s: &str) -> Option<Compound> {
    let mut c = Compound::default();
    let b = s.as_bytes();
    let mut i = 0;
    let ident = |i: &mut usize| -> String {
        let st = *i;
        while *i < b.len() && (b[*i].is_ascii_alphanumeric() || b[*i] == b'-' || b[*i] == b'_' || b[*i] >= 0x80 || b[*i] == b'\\') {
            *i += 1;
        }
        s[st..*i].to_string()
    };
    while i < b.len() {
        match b[i] {
            b'*' => i += 1,
            b'#' => {
                i += 1;
                c.id = Some(ident(&mut i));
            }
            b'.' => {
                i += 1;
                c.classes.push(ident(&mut i));
            }
            b'[' => {
                let e = s[i..].find(']')? + i;
                let inner = &s[i + 1..e];
                let (k, v) = match inner.split_once('=') {
                    Some((k, v)) => (k.trim_end_matches(['~', '|', '^', '$', '*']).trim().to_ascii_lowercase(), Some(v.trim().trim_matches(['"', '\'']).to_string())),
                    None => (inner.trim().to_ascii_lowercase(), None),
                };
                c.attrs.push((k, v));
                i = e + 1;
            }
            b':' => {
                i += 1;
                if b.get(i) == Some(&b':') {
                    return None; // pseudo-elements: not rendered
                }
                let name = ident(&mut i).to_ascii_lowercase();
                if b.get(i) == Some(&b'(') {
                    // (up to the matching bracket)
                    let (mut e, mut depth) = (i, 0);
                    while e < b.len() {
                        match b[e] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            _ => {}
                        }
                        e += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    let inner = s[i + 1..e].trim_end_matches(')').trim();
                    i = e;
                    let simple = !inner.contains([' ', '>', '+', '~', '(']);
                    let list = || inner.split(',').filter_map(|p| parse_compound(p.trim())).collect::<Vec<_>>();
                    match name.as_str() {
                        "not" if simple => c.nots.extend(list()),
                        "is" | "where" if simple => c.anys.push(list()),
                        "not" => {}
                        "nth-child" => match parse_nth(inner) {
                            Some(n) => c.nth = Some(n),
                            None => c.never = true,
                        },
                        "nth-last-child" => match parse_nth(inner) {
                            Some(n) => c.nth_last = Some(n),
                            None => c.never = true,
                        },
                        _ => c.never = true,
                    }
                    continue;
                }
                match name.as_str() {
                    "link" | "any-link" | "enabled" | "defined" => {}
                    "root" => c.root = true,
                    "first-child" => c.nth = Some((0, 1)),
                    "last-child" => c.nth_last = Some((0, 1)),
                    "only-child" => (c.nth, c.nth_last) = (Some((0, 1)), Some((0, 1))),
                    _ => c.never = true,
                }
            }
            _ => {
                let t = ident(&mut i);
                if t.is_empty() {
                    return None;
                }
                c.tag = Some(t.to_ascii_lowercase());
            }
        }
    }
    Some(c)
}

fn parse_selector(s: &str) -> Option<Selector> {
    // tokenize into compounds and combinators
    let mut parts: Vec<(Compound, char)> = Vec::new();
    let mut cur = String::new();
    let mut comb = ' ';
    let mut depth = 0;
    let mut pending_comb: Option<char> = None;
    let push = |cur: &mut String, comb: char, parts: &mut Vec<(Compound, char)>| -> Option<()> {
        if !cur.trim().is_empty() {
            parts.push((parse_compound(cur.trim())?, comb));
        }
        cur.clear();
        Some(())
    };
    for ch in s.chars() {
        match ch {
            '(' | '[' => {
                depth += 1;
                cur.push(ch);
            }
            ')' | ']' => {
                depth -= 1;
                cur.push(ch);
            }
            ' ' | '>' | '+' | '~' if depth == 0 => {
                if !cur.trim().is_empty() {
                    push(&mut cur, comb, &mut parts)?;
                    comb = ' ';
                    pending_comb = Some(' ');
                }
                if ch != ' ' {
                    pending_comb = Some(ch);
                }
                if let Some(pc) = pending_comb {
                    comb = pc;
                }
            }
            _ => cur.push(ch),
        }
    }
    push(&mut cur, comb, &mut parts)?;
    if parts.is_empty() {
        return None;
    }
    // store rightmost first; each entry's combinator links it to the entry on its left
    let n = parts.len();
    let mut out = Vec::with_capacity(n);
    for k in (0..n).rev() {
        let link = if k + 1 < n { parts[k + 1].1 } else { ' ' };
        let _ = link;
        out.push((parts[k].0.clone(), if k > 0 { parts[k].1 } else { ' ' }));
    }
    let mut spec = 0;
    for (c, _) in &out {
        spec += c.id.is_some() as u32 * 10000 + (c.classes.len() + c.attrs.len()) as u32 * 100 + c.tag.is_some() as u32;
    }
    Some(Selector { parts: out, spec })
}

fn matches_compound(dom: &Dom, n: NodeId, c: &Compound) -> bool {
    if c.never || !dom.is_element(n) {
        return false;
    }
    if let Some(t) = &c.tag {
        if dom.tag(n) != t {
            return false;
        }
    }
    if let Some(id) = &c.id {
        if dom.attr(n, "id") != Some(id.as_str()) {
            return false;
        }
    }
    if !c.classes.is_empty() {
        let cls = dom.attr(n, "class").unwrap_or("");
        if !c.classes.iter().all(|k| cls.split_ascii_whitespace().any(|x| x == k)) {
            return false;
        }
    }
    for (k, v) in &c.attrs {
        match (dom.attr(n, k), v) {
            (None, _) => return false,
            (Some(a), Some(v)) if a != v => return false,
            _ => {}
        }
    }
    if c.root && dom.tag(n) != "html" {
        return false;
    }
    if c.nth.is_some() || c.nth_last.is_some() {
        let Some(p) = dom.nodes[n].parent else { return false };
        let kids = &dom.nodes[p].children;
        let at = kids.partition_point(|&x| x < n);
        let count = |k: &[NodeId]| k.iter().filter(|&&x| dom.is_element(x)).count() as i32 + 1;
        if c.nth.is_some_and(|f| !nth_matches(f, count(&kids[..at]))) || c.nth_last.is_some_and(|f| !nth_matches(f, count(&kids[(at + 1).min(kids.len())..]))) {
            return false;
        }
    }
    !c.nots.iter().any(|x| matches_compound(dom, n, x)) && c.anys.iter().all(|l| l.iter().any(|x| matches_compound(dom, n, x)))
}

fn matches(dom: &Dom, n: NodeId, sel: &Selector) -> bool {
    fn rec(dom: &Dom, n: NodeId, parts: &[(Compound, char)]) -> bool {
        let (c, comb) = &parts[0];
        if !matches_compound(dom, n, c) {
            return false;
        }
        if parts.len() == 1 {
            return true;
        }
        match comb {
            '>' => dom.nodes[n].parent.is_some_and(|p| rec(dom, p, &parts[1..])),
            '+' | '~' => {
                let Some(p) = dom.nodes[n].parent else { return false };
                // (nodes are numbered in document order, so earlier siblings have lower ids)
                let kids = &dom.nodes[p].children;
                let mut before = kids[..kids.partition_point(|&x| x < n)].iter().rev().copied().filter(|&x| dom.is_element(x));
                if *comb == '+' { before.next().is_some_and(|s| rec(dom, s, &parts[1..])) } else { before.any(|s| rec(dom, s, &parts[1..])) }
            }
            _ => {
                let mut p = dom.nodes[n].parent;
                while let Some(x) = p {
                    if rec(dom, x, &parts[1..]) {
                        return true;
                    }
                    p = dom.nodes[x].parent;
                }
                false
            }
        }
    }
    rec(dom, n, &sel.parts)
}

// ---------------------------------------------------------------- parsing sheets

fn strip_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("/*") {
        out.push_str(&rest[..i]);
        rest = match rest[i + 2..].find("*/") {
            Some(e) => &rest[i + 2 + e + 2..],
            None => "",
        };
    }
    out.push_str(rest);
    out
}

pub fn parse_decls(s: &str) -> Vec<(String, String, bool)> {
    let mut v = Vec::new();
    for d in s.split(';') {
        if let Some((k, val)) = d.split_once(':') {
            // (values are matched without regard to case; none of the ones we use have any)
            let k = k.trim().to_ascii_lowercase();
            let mut val = val.trim().to_ascii_lowercase();
            let important = val.ends_with("!important");
            if important {
                val.truncate(val.len() - 10);
                val = val.trim().to_string();
            }
            if !k.is_empty() && !val.is_empty() {
                v.push((k, val, important));
            }
        }
    }
    v
}

/// Does a media query apply on a screen `width` pixels wide?
fn media_applies(q: &str, width: i32) -> bool {
    let q = q.to_ascii_lowercase();
    if q.contains("print") && !q.contains("screen") {
        return false;
    }
    if q.contains("prefers-color-scheme: dark") || q.contains("prefers-color-scheme:dark") {
        return false;
    }
    let px = |key: &str| -> Option<i32> {
        let i = q.find(key)? + key.len();
        let rest = q[i..].trim_start_matches([':', ' ']);
        let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let v = num.split('.').next()?.parse::<i32>().ok()?;
        Some(if rest[num.len()..].starts_with("em") { v * 16 } else { v })
    };
    if let Some(m) = px("max-width") {
        if width > m {
            return false;
        }
    }
    if let Some(m) = px("min-width") {
        if width < m {
            return false;
        }
    }
    true
}

impl Sheet {
    pub fn parse(src: &str, viewport_w: i32, order_base: u32) -> Sheet {
        let mut sheet = Sheet::default();
        let src = strip_comments(src);
        sheet.parse_block(&src, viewport_w, order_base);
        sheet
    }

    fn parse_block(&mut self, src: &str, vw: i32, order_base: u32) {
        let b = src.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let Some(open) = src[i..].find(['{', ';']).map(|k| k + i) else { break };
            let prelude = src[i..open].trim();
            if b[open] == b';' {
                i = open + 1; // @import / @charset
                continue;
            }
            // find the matching close brace
            let mut depth = 0;
            let mut j = open;
            while j < b.len() {
                match b[j] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            let body = &src[open + 1..j.min(b.len())];
            i = j + 1;
            if let Some(at) = prelude.strip_prefix('@') {
                let lower = at.to_ascii_lowercase();
                if lower.starts_with("media") {
                    if media_applies(&lower[5..], vw) {
                        self.parse_block(body, vw, order_base);
                    }
                } else if lower.starts_with("supports") || lower.starts_with("layer") || lower.starts_with("container") {
                    self.parse_block(body, vw, order_base);
                }
                continue;
            }
            let selectors: Vec<Selector> = prelude.split(',').filter_map(|s| parse_selector(s.trim())).collect();
            if selectors.is_empty() {
                continue;
            }
            let decls = parse_decls(body);
            if self.rules.len() % 64 == 0 {
                crate::task::maybe_yield();
            }
            let order = order_base + self.rules.len() as u32;
            self.rules.push(Rule { selectors, decls, order });
        }
    }
}

// ---------------------------------------------------------------- values

pub fn parse_color(v: &str) -> Option<Option<u32>> {
    let v = v.trim().to_ascii_lowercase();
    if v == "transparent" || v == "none" {
        return Some(None);
    }
    if let Some(h) = v.strip_prefix('#') {
        let d = |s: &str| u32::from_str_radix(s, 16).ok();
        return match h.len() {
            3 | 4 => {
                let c: Vec<u32> = h.chars().take(3).filter_map(|c| c.to_digit(16)).map(|x| x * 17).collect();
                if c.len() == 3 { Some(Some((c[0] << 16) | (c[1] << 8) | c[2])) } else { None }
            }
            6 | 8 => d(&h[..6]).map(Some),
            _ => None,
        };
    }
    if v.starts_with("rgb") || v.starts_with("hsl") {
        let inner = v.split_once('(')?.1.trim_end_matches(')');
        let nums: Vec<f32> = inner.split([',', ' ', '/']).filter(|s| !s.is_empty()).filter_map(|s| {
            let s = s.trim();
            if let Some(p) = s.strip_suffix('%') { p.parse::<f32>().ok().map(|x| if v.starts_with("hsl") { x / 100.0 } else { x * 2.55 }) } else { s.trim_end_matches("deg").parse::<f32>().ok() }
        }).collect();
        if nums.len() < 3 {
            return None;
        }
        if nums.len() >= 4 && nums[3] < 0.1 {
            return Some(None);
        }
        let (r, g, b) = if v.starts_with("hsl") { hsl(nums[0], nums[1], nums[2]) } else { (nums[0], nums[1], nums[2]) };
        let c = |x: f32| (x.clamp(0.0, 255.0) as u32) & 0xFF;
        return Some(Some((c(r) << 16) | (c(g) << 8) | c(b)));
    }
    let named = match v.as_str() {
        "black" => 0x000000,
        "white" => 0xFFFFFF,
        "red" => 0xFF0000,
        "green" => 0x008000,
        "lime" => 0x00FF00,
        "blue" => 0x0000FF,
        "navy" => 0x000080,
        "yellow" => 0xFFFF00,
        "orange" => 0xFFA500,
        "purple" => 0x800080,
        "gray" | "grey" => 0x808080,
        "silver" => 0xC0C0C0,
        "maroon" => 0x800000,
        "olive" => 0x808000,
        "teal" => 0x008080,
        "aqua" | "cyan" => 0x00FFFF,
        "fuchsia" | "magenta" => 0xFF00FF,
        "darkgray" | "darkgrey" => 0xA9A9A9,
        "lightgray" | "lightgrey" => 0xD3D3D3,
        "dimgray" | "dimgrey" => 0x696969,
        "whitesmoke" => 0xF5F5F5,
        "gainsboro" => 0xDCDCDC,
        "darkblue" => 0x00008B,
        "darkred" => 0x8B0000,
        "darkgreen" => 0x006400,
        "steelblue" => 0x4682B4,
        "royalblue" => 0x4169E1,
        "dodgerblue" => 0x1E90FF,
        "skyblue" => 0x87CEEB,
        "lightblue" => 0xADD8E6,
        "pink" => 0xFFC0CB,
        "brown" => 0xA52A2A,
        "gold" => 0xFFD700,
        "beige" => 0xF5F5DC,
        "ivory" => 0xFFFFF0,
        "linen" => 0xFAF0E6,
        "aliceblue" => 0xF0F8FF,
        "ghostwhite" => 0xF8F8FF,
        "slategray" | "slategrey" => 0x708090,
        "crimson" => 0xDC143C,
        "tomato" => 0xFF6347,
        "coral" => 0xFF7F50,
        "indigo" => 0x4B0082,
        "violet" => 0xEE82EE,
        "tan" => 0xD2B48C,
        "khaki" => 0xF0E68C,
        "currentcolor" => return None,
        _ => return None,
    };
    Some(Some(named))
}

fn hsl(h: f32, s: f32, l: f32) -> (f32, f32, f32) {
    let h = ((h % 360.0) + 360.0) % 360.0 / 360.0;
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f32| {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        let v = if t < 1.0 / 6.0 { p + (q - p) * 6.0 * t } else if t < 0.5 { q } else if t < 2.0 / 3.0 { p + (q - p) * (2.0 / 3.0 - t) * 6.0 } else { p };
        v * 255.0
    };
    (f(h + 1.0 / 3.0), f(h), f(h - 1.0 / 3.0))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Len {
    Px(i32),
    Percent(i32),
    Auto,
}

/// Parse a length. `em` is relative to `font`; `vw`/`vh` to the viewport.
pub fn parse_len(v: &str, font: i32, vw: i32) -> Option<Len> {
    let v = v.trim().to_ascii_lowercase();
    if v == "auto" {
        return Some(Len::Auto);
    }
    if v == "0" {
        return Some(Len::Px(0));
    }
    if v.starts_with("calc(") || v.starts_with("var(") || v.starts_with("min(") || v.starts_with("max(") || v.starts_with("clamp(") {
        // take the first plain length inside as an approximation
        let inner = v.split_once('(')?.1;
        return inner.split([',', ' ', '(', ')']).find_map(|t| parse_len(t, font, vw).filter(|l| *l != Len::Auto));
    }
    let num_end = v.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+')).unwrap_or(v.len());
    let num: f32 = v[..num_end].parse().ok()?;
    let unit = &v[num_end..];
    Some(match unit {
        "px" | "" => Len::Px(num as i32),
        "em" => Len::Px((num * font as f32) as i32),
        "rem" => Len::Px((num * 16.0) as i32),
        "%" => Len::Percent(num as i32),
        "pt" => Len::Px((num * 4.0 / 3.0) as i32),
        "vw" => Len::Px((num * vw as f32 / 100.0) as i32),
        "vh" => Len::Px((num * 8.0) as i32),
        "ch" | "ex" => Len::Px((num * font as f32 / 2.0) as i32),
        _ => return None,
    })
}

// ---------------------------------------------------------------- computed style

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    InlineBlock,
    ListItem,
    None,
    Table,
    TableRow,
    TableCell,
    Flex,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug)]
pub struct Style {
    pub display: Display,
    pub color: u32,
    pub background: Option<u32>,
    pub font_size: i32,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub underline: bool,
    pub strike: bool,
    pub align: Align,
    pub margin: [Len; 4],
    pub padding: [i32; 4],
    pub border: [i32; 4],
    pub border_color: u32,
    pub radius: i32,
    pub width: Len,
    pub max_width: Option<i32>,
    pub height: Len,
    pub pre: bool,
    pub nowrap: bool,
    pub list: u8, // 0 none, 1 disc, 2 decimal, 3 circle, 4 square
    pub hidden: bool,
    pub line_height: i32,
    pub flex_row: bool,
    pub uppercase: bool,
    /// position: absolute / fixed (taken out of the normal flow).
    pub out_of_flow: bool,
    /// Hidden by a visual trick (opacity 0, off-screen, clipped to 1px, text-indent -9999px).
    pub tricked: bool,
    pub overflow_hidden: bool,
}

impl Style {
    pub fn root() -> Style {
        Style {
            display: Display::Block,
            color: 0x1A1A1A,
            background: None,
            font_size: 16,
            bold: false,
            italic: false,
            mono: false,
            underline: false,
            strike: false,
            align: Align::Left,
            margin: [Len::Px(0); 4],
            padding: [0; 4],
            border: [0; 4],
            border_color: 0x000000,
            radius: 0,
            width: Len::Auto,
            max_width: None,
            height: Len::Auto,
            pre: false,
            nowrap: false,
            list: 0,
            hidden: false,
            line_height: 0,
            flex_row: false,
            uppercase: false,
            out_of_flow: false,
            tricked: false,
            overflow_hidden: false,
        }
    }

    /// Inherited properties for a child; box properties reset.
    pub fn inherit(&self) -> Style {
        Style {
            display: Display::Inline,
            background: None,
            margin: [Len::Px(0); 4],
            padding: [0; 4],
            border: [0; 4],
            radius: 0,
            width: Len::Auto,
            max_width: None,
            height: Len::Auto,
            flex_row: false,
            out_of_flow: false,
            tricked: false,
            overflow_hidden: false,
            ..self.clone()
        }
    }
}

/// The user-agent stylesheet: what elements look like without author CSS.
pub const UA: &str = "
html,body,div,section,article,main,header,footer,nav,aside,address,figure,figcaption,form,fieldset,details,summary,dialog,center,hgroup,menu{display:block}
head,script,style,title,meta,link,noscript,template,iframe,svg,canvas,video,audio,object,embed,map,area,datalist,source,track,base,param,picture source{display:none}
body{margin:8px}
p,dl,blockquote,figure{display:block;margin:1em 0}
blockquote{margin:1em 40px}
h1{display:block;font-size:2em;font-weight:bold;margin:0.67em 0}
h2{display:block;font-size:1.5em;font-weight:bold;margin:0.83em 0}
h3{display:block;font-size:1.17em;font-weight:bold;margin:1em 0}
h4{display:block;font-weight:bold;margin:1.33em 0}
h5,h6{display:block;font-size:0.83em;font-weight:bold;margin:1.67em 0}
ul,ol{display:block;margin:1em 0;padding-left:40px}
ul{list-style-type:disc}
ol{list-style-type:decimal}
ul ul{list-style-type:circle;margin:0}
li{display:list-item}
dd{display:block;margin-left:40px}
dt{display:block;font-weight:bold}
pre{display:block;font-family:monospace;white-space:pre;margin:1em 0}
code,kbd,samp,tt{font-family:monospace}
b,strong,th{font-weight:bold}
i,em,cite,var,dfn{font-style:italic}
u,ins{text-decoration:underline}
s,strike,del{text-decoration:line-through}
small{font-size:0.83em}
big{font-size:1.17em}
sub,sup{font-size:0.83em}
a{color:#0b57d0;text-decoration:underline}
hr{display:block;border-top:1px solid #c8c8c8;margin:0.5em 0}
table{display:table;text-align:left}
tr{display:table-row}
td,th{display:table-cell;padding:2px 4px}
caption{display:block;text-align:center}
img{display:inline-block}
input,button,select,textarea{display:inline-block}
option,optgroup,datalist{display:none}
center{text-align:center}
mark{background-color:#ffff00}
";

/// Rules by what their rightmost part asks for, so an element only looks at the few that could
/// match it instead of all of them.
struct Index<'a> {
    flat: Vec<(&'a Selector, &'a Rule)>,
    ids: BTreeMap<&'a str, Vec<u32>>,
    classes: BTreeMap<&'a str, Vec<u32>>,
    tags: BTreeMap<&'a str, Vec<u32>>,
    any: Vec<u32>,
}

impl<'a> Index<'a> {
    fn new(sheets: &'a [Sheet]) -> Index<'a> {
        let mut x = Index { flat: Vec::new(), ids: BTreeMap::new(), classes: BTreeMap::new(), tags: BTreeMap::new(), any: Vec::new() };
        for r in sheets.iter().flat_map(|s| &s.rules) {
            for sel in &r.selectors {
                if sel.parts.iter().any(|p| p.0.never) {
                    continue;
                }
                let k = x.flat.len() as u32;
                x.flat.push((sel, r));
                let right = &sel.parts[0].0;
                let list = if let Some(id) = &right.id {
                    x.ids.entry(id).or_default()
                } else if let Some(c) = right.classes.first() {
                    x.classes.entry(c).or_default()
                } else if let Some(t) = &right.tag {
                    x.tags.entry(t).or_default()
                } else {
                    &mut x.any
                };
                list.push(k);
            }
        }
        x
    }
}

/// Custom properties (--name) set for the whole page: on :root, html or body. (Ones set further
/// down count too, unless the page sets the same name at the top.)
fn variables<'a>(dom: &Dom, sheets: &'a [Sheet]) -> BTreeMap<&'a str, &'a str> {
    let top = [dom.find("html"), dom.find("body")];
    let mut vars: BTreeMap<&str, (bool, u32, &str)> = BTreeMap::new();
    for r in sheets.iter().flat_map(|s| &s.rules) {
        if !r.decls.iter().any(|d| d.0.starts_with("--")) {
            continue;
        }
        let spec = r.selectors.iter().filter(|s| top.iter().flatten().any(|&n| matches(dom, n, s))).map(|s| s.spec).max();
        for (k, v, _) in r.decls.iter().filter(|d| d.0.starts_with("--")) {
            let new = (spec.is_some(), spec.unwrap_or(0), v.as_str());
            match vars.get_mut(k.as_str()) {
                Some(old) if spec.is_some() && (new.0, new.1) >= (old.0, old.1) => *old = new,
                Some(_) => {}
                None => {
                    vars.insert(k, new);
                }
            }
        }
    }
    vars.into_iter().map(|(k, v)| (k, v.2)).collect()
}

/// `v` with every var(--name, fallback) replaced; None if one has no value.
fn with_variables(v: &str, vars: &BTreeMap<&str, &str>, depth: u32) -> Option<String> {
    let Some(at) = v.find("var(") else { return Some(v.into()) };
    if depth > 12 || v.len() > 4096 {
        return None;
    }
    let mut open = 0;
    let end = v[at..].char_indices().find_map(|(i, c)| {
        open += (c == '(') as i32 - (c == ')') as i32;
        (c == ')' && open == 0).then_some(at + i)
    })?;
    let (name, fallback) = match v[at + 4..end].split_once(',') {
        Some((n, f)) => (n.trim(), Some(f.trim())),
        None => (v[at + 4..end].trim(), None),
    };
    let value = vars.get(name).copied().filter(|x| !x.is_empty()).or(fallback)?;
    with_variables(&alloc::format!("{}{}{}", &v[..at], value, &v[end + 1..]), vars, depth + 1)
}

/// Computed styles for every node.
pub fn compute(dom: &Dom, sheets: &[Sheet], vw: i32) -> Vec<Style> {
    let mut styles: Vec<Style> = Vec::with_capacity(dom.nodes.len());
    let index = Index::new(sheets);
    let vars = variables(dom, sheets);
    for n in 0..dom.nodes.len() {
        if n % 64 == 0 {
            crate::task::maybe_yield();
        }
        let parent_style = dom.nodes[n].parent.map(|p| styles[p].clone()).unwrap_or_else(Style::root);
        let mut st = parent_style.inherit();
        if !dom.is_element(n) {
            styles.push(st);
            continue;
        }
        let tag = dom.tag(n);
        let id = dom.attr(n, "id");
        let cls = dom.attr(n, "class").unwrap_or("");
        let mut matched: Vec<(u32, u32, bool, &Vec<(String, String, bool)>)> = Vec::new();
        let by_id = id.and_then(|i| index.ids.get(i));
        let by_class = cls.split_ascii_whitespace().filter_map(|c| index.classes.get(c));
        let by_tag = index.tags.get(tag);
        for &k in by_id.into_iter().chain(by_class).chain(by_tag).chain([&index.any]).flatten() {
            let (sel, rule) = index.flat[k as usize];
            if matches(dom, n, sel) {
                matched.push((sel.spec, rule.order, false, &rule.decls));
            }
        }
        matched.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let inline = dom.attr(n, "style").map(parse_decls).unwrap_or_default();
        let apply = |st: &mut Style, k: &str, v: &str| {
            if k.starts_with("--") {
            } else if v.contains("var(") {
                if let Some(v) = with_variables(v, &vars, 0) {
                    apply(st, &parent_style, k, v.trim(), vw);
                }
            } else {
                apply(st, &parent_style, k, v, vw);
            }
        };
        // presentational attributes
        apply_attrs(dom, n, &mut st, vw);
        for (_, _, _, decls) in &matched {
            for (k, v, imp) in decls.iter() {
                if !imp {
                    apply(&mut st, k, v);
                }
            }
        }
        for (k, v, imp) in &inline {
            if !imp {
                apply(&mut st, k, v);
            }
        }
        for (_, _, _, decls) in &matched {
            for (k, v, imp) in decls.iter() {
                if *imp {
                    apply(&mut st, k, v);
                }
            }
        }
        if st.out_of_flow && (st.hidden || matches!(st.width, Len::Px(0..=1)) || matches!(st.height, Len::Px(0..=1))) {
            st.tricked = true;
        }
        if st.overflow_hidden && matches!(st.height, Len::Px(0..=1)) {
            st.tricked = true;
        }
        if st.tricked {
            st.display = Display::None;
        }
        if dom.attr(n, "hidden").is_some() || dom.attr(n, "aria-hidden") == Some("true") && matches!(tag, "svg" | "span" | "div") && dom.text(n).trim().is_empty() {
            st.display = Display::None;
        }
        styles.push(st);
    }
    styles
}

fn apply_attrs(dom: &Dom, n: NodeId, st: &mut Style, vw: i32) {
    if let Some(c) = dom.attr(n, "bgcolor").and_then(parse_color) {
        st.background = c;
    }
    if dom.tag(n) == "font" {
        if let Some(Some(c)) = dom.attr(n, "color").and_then(parse_color) {
            st.color = c;
        }
    }
    if let Some(a) = dom.attr(n, "align") {
        st.align = match a.to_ascii_lowercase().as_str() {
            "center" | "middle" => Align::Center,
            "right" => Align::Right,
            _ => st.align,
        };
    }
    if let Some(w) = dom.attr(n, "width").and_then(|w| parse_len(w, st.font_size, vw)) {
        st.width = w;
    }
    if let Some(h) = dom.attr(n, "height").and_then(|w| parse_len(w, st.font_size, vw)) {
        st.height = h;
    }
}

fn four(v: &str, font: i32, vw: i32) -> Option<[Len; 4]> {
    let p: Vec<Len> = v.split_ascii_whitespace().filter_map(|x| parse_len(x, font, vw)).collect();
    Some(match p.len() {
        1 => [p[0]; 4],
        2 => [p[0], p[1], p[0], p[1]],
        3 => [p[0], p[1], p[2], p[1]],
        4 => [p[0], p[1], p[2], p[3]],
        _ => return None,
    })
}

fn px(l: Len) -> i32 {
    match l {
        Len::Px(v) => v.max(0),
        _ => 0,
    }
}

fn apply(st: &mut Style, parent: &Style, k: &str, v: &str, vw: i32) {
    let lv = v;
    if lv == "inherit" {
        return;
    }
    let f = st.font_size;
    match k {
        "display" => {
            st.display = match lv {
                "none" => Display::None,
                "block" | "flow-root" | "grid" | "inline-grid" => Display::Block,
                "inline" | "contents" => Display::Inline,
                "inline-block" | "inline-flex" | "inline-table" => Display::InlineBlock,
                "list-item" => Display::ListItem,
                "table" => Display::Table,
                "table-row" => Display::TableRow,
                "table-cell" => Display::TableCell,
                "flex" => Display::Flex,
                "table-row-group" | "table-header-group" | "table-footer-group" => Display::Block,
                _ => st.display,
            }
        }
        "visibility" => st.hidden = lv == "hidden" || lv == "collapse",
        "color" => {
            if let Some(Some(c)) = parse_color(lv) {
                st.color = c;
            }
        }
        "background-color" => {
            if let Some(c) = parse_color(lv) {
                st.background = c;
            }
        }
        "background" => {
            for part in lv.split_ascii_whitespace() {
                if let Some(c) = parse_color(part) {
                    st.background = c;
                }
            }
            if lv.starts_with("none") || lv.starts_with("transparent") {
                st.background = None;
            }
        }
        "font-size" => {
            st.font_size = match lv {
                "xx-small" => 9,
                "x-small" => 10,
                "small" => 13,
                "medium" => 16,
                "large" => 18,
                "x-large" => 24,
                "xx-large" => 32,
                "smaller" => parent.font_size * 5 / 6,
                "larger" => parent.font_size * 6 / 5,
                _ => match parse_len(lv, parent.font_size, vw) {
                    Some(Len::Px(p)) => p,
                    Some(Len::Percent(p)) => parent.font_size * p / 100,
                    _ => st.font_size,
                },
            }
            .clamp(6, 96)
        }
        "font-weight" => st.bold = matches!(lv, "bold" | "bolder" | "600" | "700" | "800" | "900") || lv.parse::<i32>().is_ok_and(|w| w >= 600),
        "font-style" => st.italic = lv != "normal",
        "font-family" => st.mono = lv.contains("mono") || lv.contains("courier") || lv.contains("consolas"),
        "font" => {
            for part in lv.split_ascii_whitespace() {
                if part == "bold" {
                    st.bold = true;
                }
                if let Some(Len::Px(p)) = parse_len(part.split('/').next().unwrap_or(""), parent.font_size, vw) {
                    if p > 4 {
                        st.font_size = p.clamp(6, 96);
                    }
                }
            }
            st.mono = lv.contains("monospace");
        }
        "text-decoration" | "text-decoration-line" => {
            st.underline = lv.contains("underline");
            st.strike = lv.contains("line-through");
        }
        "text-align" => {
            st.align = match lv {
                "center" => Align::Center,
                "right" | "end" => Align::Right,
                _ => Align::Left,
            }
        }
        "text-transform" => st.uppercase = lv == "uppercase",
        "white-space" => {
            st.pre = lv.starts_with("pre");
            st.nowrap = lv == "nowrap";
        }
        "list-style-type" | "list-style" => {
            st.list = if lv.contains("none") {
                0
            } else if lv.contains("decimal") || lv.contains("roman") || lv.contains("alpha") || lv.contains("latin") {
                2
            } else if lv.contains("circle") {
                3
            } else if lv.contains("square") {
                4
            } else if lv.contains("disc") {
                1
            } else {
                st.list
            }
        }
        "margin" => {
            if let Some(m) = four(lv, f, vw) {
                st.margin = m;
            }
        }
        "margin-top" | "margin-right" | "margin-bottom" | "margin-left" => {
            if let Some(l) = parse_len(lv, f, vw) {
                st.margin[side(k)] = l;
                if matches!(l, Len::Px(p) if p <= -900) {
                    st.tricked = true; // pushed off-screen
                }
            }
        }
        "padding" => {
            if let Some(m) = four(lv, f, vw) {
                st.padding = m.map(px);
            }
        }
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" => {
            if let Some(l) = parse_len(lv, f, vw) {
                st.padding[side(k)] = px(l);
            }
        }
        "border" | "border-top" | "border-right" | "border-bottom" | "border-left" => {
            let mut w = None;
            for part in lv.split_ascii_whitespace() {
                if let Some(Some(c)) = parse_color(part) {
                    st.border_color = c;
                } else if part == "transparent" {
                    w = Some(0);
                    break;
                } else if let Some(Len::Px(p)) = parse_len(part, f, vw) {
                    w = Some(p.clamp(0, 20));
                } else if part == "none" || part == "hidden" {
                    w = Some(0);
                } else if part == "thin" {
                    w = Some(1);
                } else if matches!(part, "solid" | "dashed" | "dotted" | "double" | "groove" | "ridge" | "inset" | "outset") && w.is_none() {
                    w = Some(1);
                }
            }
            if let Some(w) = w {
                if k == "border" {
                    st.border = [w; 4];
                } else {
                    st.border[side(k)] = w;
                }
            }
        }
        "border-width" => {
            if let Some(m) = four(lv, f, vw) {
                st.border = m.map(|l| px(l).min(20));
            }
        }
        "border-color" => {
            match parse_color(lv.split_ascii_whitespace().next().unwrap_or("")) {
                Some(Some(c)) => st.border_color = c,
                Some(None) => st.border = [0; 4],
                None => {}
            }
        }
        "border-radius" => {
            if let Some(Len::Px(p)) = parse_len(lv.split_ascii_whitespace().next().unwrap_or(""), f, vw) {
                st.radius = p.clamp(0, 40);
            }
        }
        "width" => {
            if let Some(l) = parse_len(lv, f, vw) {
                st.width = l;
            }
        }
        "max-width" => {
            st.max_width = match parse_len(lv, f, vw) {
                Some(Len::Px(p)) => Some(p),
                Some(Len::Percent(p)) if p < 100 => Some(vw * p / 100),
                _ => None,
            }
        }
        "height" => {
            if let Some(l) = parse_len(lv, f, vw) {
                st.height = l;
            }
        }
        "line-height" => {
            st.line_height = match parse_len(lv, f, vw) {
                Some(Len::Px(p)) if lv.ends_with("px") || lv.ends_with("em") => p,
                _ => lv.parse::<f32>().map(|x| (x * f as f32) as i32).unwrap_or(0),
            }
        }
        "flex-direction" => st.flex_row = !lv.starts_with("column"),
        "position" => st.out_of_flow = lv == "absolute" || lv == "fixed",
        "opacity" => {
            if lv.parse::<f32>().is_ok_and(|o| o < 0.05) {
                st.tricked = true;
            }
        }
        "left" | "top" | "right" | "text-indent" if lv.starts_with('-') => {
            if let Some(Len::Px(p)) = parse_len(lv, f, vw) {
                if p <= -900 {
                    st.tricked = true;
                }
            }
        }
        "clip" | "clip-path" => {
            if lv.starts_with("rect(0") || lv.starts_with("rect(1px") || lv.starts_with("inset(50%") || lv.starts_with("inset(100%") {
                st.tricked = true;
            }
        }
        "overflow" | "overflow-y" | "overflow-x" => st.overflow_hidden = lv == "hidden" || lv == "clip",
        _ => {}
    }
    if k == "display" && st.display == Display::Flex {
        st.flex_row = true;
    }
}

fn side(k: &str) -> usize {
    if k.ends_with("top") {
        0
    } else if k.ends_with("right") {
        1
    } else if k.ends_with("bottom") {
        2
    } else {
        3
    }
}
