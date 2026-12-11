//! LVM2: Linux's logical volumes, read and written through. A physical volume (PV) has a label
//! ("LABELONE", in one of its first four sectors) pointing at text metadata that describes its
//! volume group: each logical volume (LV) is a list of segments mapping its extents onto the
//! PVs'. Linear (single-stripe) segments on this one PV are what GH.OS.T maps, which covers the
//! usual layouts (Ubuntu's encrypted installs: an LV for / and one for swap). LVs on several
//! PVs, RAID, thin and cache volumes are listed but not opened.

use super::fat::ByteIo;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

fn le32(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
}
fn le64(d: &[u8], o: usize) -> u64 {
    le32(d, o) as u64 | (le32(d, o + 4) as u64) << 32
}

/// A value in LVM's text metadata.
#[derive(Clone, Debug)]
enum Val {
    Str(String),
    Num(i64),
    List(Vec<Val>),
    Sect(Vec<(String, Val)>),
}

impl Val {
    fn get(&self, k: &str) -> Option<&Val> {
        match self {
            Val::Sect(v) => v.iter().find(|(n, _)| n == k).map(|(_, x)| x),
            _ => None,
        }
    }
    fn num(&self, k: &str) -> Option<u64> {
        match self.get(k)? {
            Val::Num(n) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }
    fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Val::Str(s) => Some(s),
            _ => None,
        }
    }
    fn sections(&self) -> Vec<(&str, &Val)> {
        match self {
            Val::Sect(v) => v.iter().filter(|(_, x)| matches!(x, Val::Sect(_))).map(|(n, x)| (n.as_str(), x)).collect(),
            _ => Vec::new(),
        }
    }
}

/// Parse "name = value" and "name { ... }" items until `}` or the end.
fn items(s: &[u8], p: &mut usize, depth: u32) -> Result<Vec<(String, Val)>, String> {
    let bad = || String::from("damaged LVM metadata");
    if depth > 16 {
        return Err(bad());
    }
    let mut out = Vec::new();
    loop {
        skip(s, p);
        match s.get(*p) {
            None => return Ok(out),
            Some(b'}') => {
                *p += 1;
                return Ok(out);
            }
            _ => {}
        }
        let start = *p;
        while *p < s.len() && (s[*p].is_ascii_alphanumeric() || matches!(s[*p], b'_' | b'.' | b'-' | b'+')) {
            *p += 1;
        }
        if *p == start {
            return Err(bad());
        }
        let name = String::from_utf8_lossy(&s[start..*p]).into_owned();
        skip(s, p);
        match s.get(*p) {
            Some(b'{') => {
                *p += 1;
                out.push((name, Val::Sect(items(s, p, depth + 1)?)));
            }
            Some(b'=') => {
                *p += 1;
                out.push((name, value(s, p)?));
            }
            _ => return Err(bad()),
        }
    }
}

fn skip(s: &[u8], p: &mut usize) {
    loop {
        while *p < s.len() && s[*p].is_ascii_whitespace() {
            *p += 1;
        }
        if s.get(*p) == Some(&b'#') {
            while *p < s.len() && s[*p] != b'\n' {
                *p += 1;
            }
            continue;
        }
        break;
    }
}

fn value(s: &[u8], p: &mut usize) -> Result<Val, String> {
    let bad = || String::from("damaged LVM metadata");
    skip(s, p);
    match s.get(*p).copied().ok_or_else(bad)? {
        b'"' => {
            *p += 1;
            let mut out = Vec::new();
            while let Some(&c) = s.get(*p) {
                *p += 1;
                match c {
                    b'"' => return Ok(Val::Str(String::from_utf8_lossy(&out).into_owned())),
                    b'\\' => {
                        if let Some(&e) = s.get(*p) {
                            out.push(e);
                            *p += 1;
                        }
                    }
                    c => out.push(c),
                }
            }
            Err(bad())
        }
        b'[' => {
            *p += 1;
            let mut v = Vec::new();
            loop {
                skip(s, p);
                match s.get(*p) {
                    Some(b']') => {
                        *p += 1;
                        return Ok(Val::List(v));
                    }
                    Some(b',') => *p += 1,
                    Some(_) => v.push(value(s, p)?),
                    None => return Err(bad()),
                }
            }
        }
        _ => {
            let start = *p;
            while *p < s.len() && (s[*p].is_ascii_digit() || s[*p] == b'-') {
                *p += 1;
            }
            let t = core::str::from_utf8(&s[start..*p]).map_err(|_| bad())?;
            Ok(Val::Num(t.parse().map_err(|_| bad())?))
        }
    }
}

/// A logical volume: its name and where its bytes are on this PV.
#[derive(Clone, Debug)]
pub struct Lv {
    pub name: String,
    pub size: u64,
    /// (start in the LV, length, offset on the PV)
    segs: Vec<(u64, u64, u64)>,
    /// Why it can't be opened (None: it can).
    pub refusal: Option<String>,
}

/// A volume group, as one of its PVs describes it.
#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    pub lvs: Vec<Lv>,
}

/// Is this an LVM physical volume? Its group and logical volumes (or why they can't be read).
pub fn probe<D: ByteIo>(dev: &mut D) -> Option<Result<Group, String>> {
    let mut head = vec![0u8; 2048];
    dev.read_at(0, &mut head).ok()?;
    let at = (0..4).find(|&s| &head[s * 512..s * 512 + 8] == b"LABELONE" && &head[s * 512 + 24..s * 512 + 32] == b"LVM2 001")?;
    Some(read_group(dev, &head, at))
}

fn read_group<D: ByteIo>(dev: &mut D, head: &[u8], at: usize) -> Result<Group, String> {
    let bad = || String::from("damaged LVM label");
    let ph = at * 512 + le32(head, at * 512 + 20) as usize;
    if ph + 40 > head.len() {
        return Err(bad());
    }
    let uuid: String = String::from_utf8_lossy(&head[ph..ph + 32]).into_owned();
    // data areas, then metadata areas: (offset, size) pairs, each list ending with zeros
    let mut p = ph + 40;
    while p + 16 <= head.len() && le64(head, p) != 0 {
        p += 16;
    }
    p += 16;
    let mut mdas = Vec::new();
    while p + 16 <= head.len() && le64(head, p) != 0 {
        mdas.push((le64(head, p), le64(head, p + 8)));
        p += 16;
    }
    let (mda, mda_size) = *mdas.first().ok_or("This LVM volume keeps no metadata of its own.")?;
    let mut mh = vec![0u8; 512];
    dev.read_at(mda, &mut mh)?;
    if &mh[4..20] != b" LVM2 x[5A%r0N*>" {
        return Err("damaged LVM metadata area".into());
    }
    let (off, len) = (le64(&mh, 40), le64(&mh, 48));
    if off == 0 || len == 0 || len > 16 << 20 || off >= mda_size {
        return Err("This LVM volume has no metadata yet.".into());
    }
    // the metadata may wrap around the end of the area
    let mut text = vec![0u8; len as usize];
    let first = len.min(mda_size - off);
    dev.read_at(mda + off, &mut text[..first as usize])?;
    if first < len {
        dev.read_at(mda + 512, &mut text[first as usize..])?;
    }
    let n = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    let mut q = 0;
    let top = Val::Sect(items(&text[..n], &mut q, 0)?);
    let (vg_name, vg) = top.sections().into_iter().find(|(_, v)| v.get("physical_volumes").is_some()).ok_or("damaged LVM metadata (no volume group)")?;
    let ext = vg.num("extent_size").ok_or_else(bad)? * 512;
    let pvs = vg.get("physical_volumes").ok_or_else(bad)?;
    let flat = |s: &str| s.chars().filter(|c| *c != '-').collect::<String>();
    let (me, pv) = pvs.sections().into_iter().find(|(_, v)| v.str("id").map(flat) == Some(uuid.clone())).ok_or("damaged LVM metadata (this volume isn't in its group)")?;
    let pe_start = pv.num("pe_start").ok_or_else(bad)? * 512;
    let mut lvs = Vec::new();
    if let Some(l) = vg.get("logical_volumes") {
        for (name, lv) in l.sections() {
            let visible = match lv.get("status") {
                Some(Val::List(v)) => v.iter().any(|x| matches!(x, Val::Str(s) if s == "VISIBLE")),
                _ => false,
            };
            if !visible {
                continue;
            }
            let mut segs = Vec::new();
            let mut refusal = None;
            for (_, seg) in lv.sections() {
                let (start, count) = (seg.num("start_extent").unwrap_or(0), seg.num("extent_count").unwrap_or(0));
                let ty = seg.str("type").unwrap_or("");
                let stripes = match seg.get("stripes") {
                    Some(Val::List(v)) => v.clone(),
                    _ => Vec::new(),
                };
                match (ty, seg.num("stripe_count"), stripes.as_slice()) {
                    ("striped", Some(1), [Val::Str(pvn), Val::Num(pe)]) if pvn == me && *pe >= 0 => segs.push((start * ext, count * ext, pe_start + *pe as u64 * ext)),
                    ("striped", Some(1), _) => refusal = Some(String::from("This logical volume spreads over several disks; GH.OS.T opens those on one.")),
                    (t, _, _) => refusal = Some(format!("This is a {t} logical volume, which GH.OS.T doesn't open yet.")),
                }
            }
            segs.sort();
            let size = segs.iter().map(|s| s.0 + s.1).max().unwrap_or(0);
            // a hole would be a segment we couldn't map
            if refusal.is_none() && segs.windows(2).any(|w| w[0].0 + w[0].1 != w[1].0) {
                refusal = Some("This logical volume has parts GH.OS.T can't map.".into());
            }
            lvs.push(Lv { name: name.into(), size, segs, refusal });
        }
    }
    Ok(Group { name: vg_name.into(), lvs })
}

/// A logical volume, read and written through its physical volume.
pub struct LvIo<D: ByteIo> {
    dev: D,
    lv: Lv,
}

impl<D: ByteIo> LvIo<D> {
    pub fn new(dev: D, lv: &Lv) -> Result<Self, String> {
        if let Some(r) = &lv.refusal {
            return Err(r.clone());
        }
        Ok(LvIo { dev, lv: lv.clone() })
    }

    fn each(&mut self, off: u64, len: usize, mut f: impl FnMut(&mut D, u64, usize, usize) -> Result<(), String>) -> Result<(), String> {
        if off + len as u64 > self.lv.size {
            return Err("past the end of the logical volume".into());
        }
        let mut done = 0usize;
        while done < len {
            let at = off + done as u64;
            let &(s, l, pv) = self.lv.segs.iter().find(|(s, l, _)| at >= *s && at < s + l).ok_or("unmapped part of the logical volume")?;
            let n = ((s + l - at) as usize).min(len - done);
            f(&mut self.dev, pv + (at - s), done, n)?;
            done += n;
        }
        Ok(())
    }
}

impl<D: ByteIo> ByteIo for LvIo<D> {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let len = buf.len();
        self.each(off, len, |d, at, from, n| d.read_at(at, &mut buf[from..from + n]))
    }
    fn write_at(&mut self, off: u64, data: &[u8]) -> Result<(), String> {
        self.each(off, data.len(), |d, at, from, n| d.write_at(at, &data[from..from + n]))
    }
    fn size(&self) -> u64 {
        self.lv.size
    }
    fn flush(&mut self) -> Result<(), String> {
        self.dev.flush()
    }
}
