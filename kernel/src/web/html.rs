//! Forgiving HTML parser: tokenizer + a simplified tree builder that copes with the usual
//! real-world sloppiness (unclosed <p>/<li>/<td>, stray end tags, void elements, raw-text
//! <script>/<style>, character references).

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

pub type NodeId = usize;

#[derive(Clone, Debug)]
pub enum Kind {
    Document,
    Element { tag: String, attrs: Vec<(String, String)> },
    Text(String),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: Kind,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
}

pub struct Dom {
    pub nodes: Vec<Node>,
}

impl Dom {
    pub fn tag(&self, n: NodeId) -> &str {
        match &self.nodes[n].kind {
            Kind::Element { tag, .. } => tag,
            _ => "",
        }
    }
    pub fn attr(&self, n: NodeId, name: &str) -> Option<&str> {
        match &self.nodes[n].kind {
            Kind::Element { attrs, .. } => attrs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }
    pub fn is_element(&self, n: NodeId) -> bool {
        matches!(self.nodes[n].kind, Kind::Element { .. })
    }
    /// First element with this tag (depth-first).
    pub fn find(&self, tag: &str) -> Option<NodeId> {
        (0..self.nodes.len()).find(|&i| self.tag(i) == tag)
    }
    pub fn find_all(&self, tag: &str) -> Vec<NodeId> {
        (0..self.nodes.len()).filter(|&i| self.tag(i) == tag).collect()
    }
    /// All text inside a node, concatenated.
    pub fn text(&self, n: NodeId) -> String {
        let mut s = String::new();
        self.collect_text(n, &mut s);
        s
    }
    fn collect_text(&self, n: NodeId, out: &mut String) {
        match &self.nodes[n].kind {
            Kind::Text(t) => out.push_str(t),
            _ => {
                for &c in &self.nodes[n].children {
                    self.collect_text(c, out);
                }
            }
        }
    }
}

pub const VOID: &[&str] = &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];
const RAW: &[&str] = &["script", "style", "textarea", "title", "noscript"];

/// Elements that close an open <p>.
const CLOSES_P: &[&str] = &[
    "address", "article", "aside", "blockquote", "div", "dl", "fieldset", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "main", "nav", "ol", "p", "pre", "section", "table", "ul", "figure", "details",
];

/// Decode character references (&amp; &#39; &#x27; and the common named ones).
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'&' {
            let rest = &s[i + 1..];
            let end = rest.find(|c: char| c == ';' || c.is_whitespace() || c == '&' || c == '<').unwrap_or(rest.len()).min(32);
            let name = &rest[..end];
            let semi = rest.as_bytes().get(end) == Some(&b';');
            let ch = if let Some(num) = name.strip_prefix('#') {
                let v = if let Some(h) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) { u32::from_str_radix(h, 16).ok() } else { num.parse().ok() };
                v.and_then(char::from_u32).map(|c| if c == '\0' { '\u{FFFD}' } else { c })
            } else {
                named_entity(name)
            };
            if let Some(c) = ch {
                out.push(c);
                i += 1 + end + semi as usize;
                continue;
            }
        }
        let c = s[i..].chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn named_entity(n: &str) -> Option<char> {
    Some(match n {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{A0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        "bull" => '•',
        "middot" => '·',
        "raquo" => '»',
        "laquo" => '«',
        "rarr" => '→',
        "larr" => '←',
        "uarr" => '↑',
        "darr" => '↓',
        "times" => '×',
        "divide" => '÷',
        "deg" => '°',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "sect" => '§',
        "para" => '¶',
        "plusmn" => '±',
        "frac12" => '½',
        "frac14" => '¼',
        "frac34" => '¾',
        "eacute" => 'é',
        "egrave" => 'è',
        "aacute" => 'á',
        "agrave" => 'à',
        "uuml" => 'ü',
        "ouml" => 'ö',
        "auml" => 'ä',
        "szlig" => 'ß',
        "ntilde" => 'ñ',
        "ccedil" => 'ç',
        "check" => '✓',
        "zwj" | "zwnj" | "shy" => '\u{200B}',
        _ => return None,
    })
}

struct Builder {
    dom: Dom,
    stack: Vec<NodeId>,
}

impl Builder {
    fn cur(&self) -> NodeId {
        *self.stack.last().unwrap()
    }
    fn open_tags(&self) -> impl Iterator<Item = &str> {
        self.stack.iter().rev().map(|&n| self.dom.tag(n))
    }
    fn has_open(&self, tag: &str) -> bool {
        self.open_tags().any(|t| t == tag)
    }
    fn add(&mut self, kind: Kind) -> NodeId {
        let parent = self.cur();
        let id = self.dom.nodes.len();
        self.dom.nodes.push(Node { kind, parent: Some(parent), children: Vec::new() });
        self.dom.nodes[parent].children.push(id);
        id
    }
    fn text(&mut self, t: &str) {
        if t.is_empty() {
            return;
        }
        let p = self.cur();
        if let Some(&last) = self.dom.nodes[p].children.last() {
            if let Kind::Text(s) = &mut self.dom.nodes[last].kind {
                s.push_str(t);
                return;
            }
        }
        self.add(Kind::Text(t.to_string()));
    }
    fn close(&mut self, tag: &str) {
        if let Some(pos) = self.stack.iter().rposition(|&n| self.dom.tag(n) == tag) {
            if pos > 0 {
                self.stack.truncate(pos);
            }
        }
    }
    fn close_until_any(&mut self, tags: &[&str], stop: &[&str]) {
        let mut found = None;
        for (k, t) in self.open_tags().enumerate() {
            if stop.contains(&t) {
                return;
            }
            if tags.contains(&t) {
                found = Some(self.stack.len() - 1 - k);
                break;
            }
        }
        if let Some(pos) = found {
            if pos > 0 {
                self.stack.truncate(pos);
            }
        }
    }
    fn start(&mut self, tag: String, attrs: Vec<(String, String)>, self_closing: bool) {
        let tag_copy = tag.clone();
        let t = tag_copy.as_str();
        // implied end tags
        if CLOSES_P.contains(&t) && self.has_open("p") {
            self.close_until_any(&["p"], &["div", "td", "th", "li", "body", "table", "blockquote", "section", "article"]);
        }
        match t {
            "li" => self.close_until_any(&["li"], &["ul", "ol", "menu"]),
            "dt" | "dd" => self.close_until_any(&["dt", "dd"], &["dl"]),
            "tr" => self.close_until_any(&["tr"], &["table", "tbody", "thead", "tfoot"]),
            "td" | "th" => self.close_until_any(&["td", "th"], &["tr", "table"]),
            "option" => self.close_until_any(&["option"], &["select"]),
            "thead" | "tbody" | "tfoot" => self.close_until_any(&["thead", "tbody", "tfoot"], &["table"]),
            "html" | "head" | "body" => {
                // merge attributes into the existing element instead of nesting a second one
                if let Some(n) = self.dom.find(t) {
                    if let Kind::Element { attrs: a, .. } = &mut self.dom.nodes[n].kind {
                        for kv in attrs {
                            if !a.iter().any(|(k, _)| *k == kv.0) {
                                a.push(kv);
                            }
                        }
                    }
                    return;
                }
            }
            _ => {}
        }
        let id = self.add(Kind::Element { tag, attrs });
        if !self_closing && !VOID.contains(&t) {
            self.stack.push(id);
        }
    }
}

/// Parse a whole document.
pub fn parse(src: &str) -> Dom {
    let mut b = Builder { dom: Dom { nodes: vec![Node { kind: Kind::Document, parent: None, children: Vec::new() }] }, stack: vec![0] };
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut text_start = 0;
    while i < n {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        // flush text before the tag
        if text_start < i {
            let t = decode_entities(&src[text_start..i]);
            b.text(&t);
        }
        if src[i..].starts_with("<!--") {
            i = src[i + 4..].find("-->").map(|e| i + 4 + e + 3).unwrap_or(n);
            text_start = i;
            continue;
        }
        if src[i..].starts_with("<!") || src[i..].starts_with("<?") {
            i = src[i..].find('>').map(|e| i + e + 1).unwrap_or(n);
            text_start = i;
            continue;
        }
        let closing = bytes.get(i + 1) == Some(&b'/');
        let name_start = i + 1 + closing as usize;
        let mut j = name_start;
        while j < n && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b':') {
            j += 1;
        }
        if j == name_start {
            // "<" that isn't a tag
            i += 1;
            continue;
        }
        let tag = src[name_start..j].to_ascii_lowercase();
        // attributes
        let mut attrs = Vec::new();
        let mut self_closing = false;
        loop {
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= n {
                break;
            }
            if bytes[j] == b'>' {
                j += 1;
                break;
            }
            if bytes[j] == b'/' {
                self_closing = true;
                j += 1;
                continue;
            }
            let ks = j;
            while j < n && !bytes[j].is_ascii_whitespace() && bytes[j] != b'=' && bytes[j] != b'>' && !(bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'>')) {
                j += 1;
            }
            let key = src[ks..j].to_ascii_lowercase();
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut val = String::new();
            if j < n && bytes[j] == b'=' {
                j += 1;
                while j < n && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < n && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let q = bytes[j];
                    let vs = j + 1;
                    let ve = src[vs..].find(q as char).map(|e| vs + e).unwrap_or(n);
                    val = decode_entities(&src[vs..ve]);
                    j = (ve + 1).min(n);
                } else {
                    let vs = j;
                    while j < n && !bytes[j].is_ascii_whitespace() && bytes[j] != b'>' {
                        j += 1;
                    }
                    val = decode_entities(&src[vs..j]);
                }
            }
            if !key.is_empty() && !attrs.iter().any(|(k, _): &(String, String)| *k == key) {
                attrs.push((key, val));
            }
        }
        i = j;
        if closing {
            match tag.as_str() {
                "p" if !b.has_open("p") => b.start("p".into(), Vec::new(), true), // </p> without <p> = empty paragraph
                "br" => b.start("br".into(), Vec::new(), true),
                _ => b.close(&tag),
            }
            text_start = i;
            continue;
        }
        let raw = RAW.contains(&tag.as_str()) && !self_closing;
        b.start(tag.clone(), attrs, self_closing);
        if raw {
            // raw text up to the matching end tag
            let lower_end = alloc::format!("</{tag}");
            let rest = &src[i..];
            let end = find_ci(rest, &lower_end).unwrap_or(rest.len());
            let content = &rest[..end];
            let content = if tag == "textarea" || tag == "title" { decode_entities(content) } else { content.to_string() };
            b.text(&content);
            b.close(&tag);
            i += end;
            i = src[i..].find('>').map(|e| i + e + 1).unwrap_or(n);
        }
        text_start = i;
    }
    if text_start < n {
        let t = decode_entities(&src[text_start..]);
        b.text(&t);
    }
    b.dom
}

fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let h = hay.as_bytes();
    let nd = needle.as_bytes();
    if nd.len() > h.len() {
        return None;
    }
    (0..=h.len() - nd.len()).find(|&i| h[i..i + nd.len()].eq_ignore_ascii_case(nd))
}
