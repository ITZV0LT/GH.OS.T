//! LZFSE and LZVN decompression: Apple's compressors, used for files macOS compresses
//! (decmpfs) and for .dmg images. Written after Apple's open-source reference decoder.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

fn bad() -> String {
    "damaged LZFSE data".into()
}

fn le16(d: &[u8], o: usize) -> Result<usize, String> {
    Ok(u16::from_le_bytes(d.get(o..o + 2).ok_or_else(bad)?.try_into().unwrap()) as usize)
}
fn le32(d: &[u8], o: usize) -> Result<usize, String> {
    Ok(u32::from_le_bytes(d.get(o..o + 4).ok_or_else(bad)?.try_into().unwrap()) as usize)
}
fn le64(d: &[u8], o: usize) -> Result<u64, String> {
    Ok(u64::from_le_bytes(d.get(o..o + 8).ok_or_else(bad)?.try_into().unwrap()))
}

/// Copy a match: `len` bytes from `dist` back (which may overlap what it writes).
fn copy_match(out: &mut Vec<u8>, base: usize, dist: usize, len: usize, limit: usize) -> Result<(), String> {
    if dist == 0 || dist > out.len() - base || out.len() + len > limit {
        return Err(bad());
    }
    for _ in 0..len {
        let b = out[out.len() - dist];
        out.push(b);
    }
    Ok(())
}

/// An LZVN stream, appended to `out` (at most `limit` bytes in all). Matches reach back to
/// `base`.
pub fn lzvn(src: &[u8], out: &mut Vec<u8>, base: usize, limit: usize) -> Result<(), String> {
    let mut p = 0;
    let mut d_prev = 0;
    while p < src.len() {
        let op = src[p] as usize;
        let byte = |i: usize| src.get(p + i).map(|&b| b as usize).ok_or_else(bad);
        // literal count, match length, match distance, opcode length
        let (l, m, d, n) = match op {
            0x06 => return Ok(()),
            0x0E | 0x16 => (0, 0, d_prev, 1),
            0x70..=0x7F | 0xD0..=0xDF => return Err(bad()),
            0xE0 => (16 + byte(1)?, 0, d_prev, 2),
            0xE1..=0xEF => (op & 15, 0, d_prev, 1),
            0xF0 => (0, 16 + byte(1)?, d_prev, 2),
            0xF1..=0xFF => (0, op & 15, d_prev, 1),
            0xA0..=0xBF => {
                let v = byte(1)? | byte(2)? << 8;
                ((op >> 3) & 3, ((op & 7) << 2 | (v & 3)) + 3, v >> 2, 3)
            }
            _ if op & 7 == 6 => {
                if op < 0x40 {
                    return Err(bad());
                }
                (op >> 6, ((op >> 3) & 7) + 3, d_prev, 1)
            }
            _ if op & 7 == 7 => (op >> 6, ((op >> 3) & 7) + 3, byte(1)? | byte(2)? << 8, 3),
            _ => (op >> 6, ((op >> 3) & 7) + 3, (op & 7) << 8 | byte(1)?, 2),
        };
        p += n;
        if l > 0 {
            let s = src.get(p..p + l).ok_or_else(bad)?;
            if out.len() + l > limit {
                return Err(bad());
            }
            out.extend_from_slice(s);
            p += l;
        }
        if m > 0 {
            copy_match(out, base, d, m, limit)?;
            d_prev = d;
        }
    }
    Ok(())
}

/// An LZFSE stream (its blocks up to the end marker), appended to `out` (at most `limit` bytes
/// in all). Matches reach back to where the stream's output began.
pub fn lzfse(src: &[u8], out: &mut Vec<u8>, limit: usize) -> Result<(), String> {
    let base = out.len();
    let mut p = 0;
    loop {
        let start = out.len();
        match src.get(p..p + 4).ok_or_else(bad)? {
            b"bvx$" => return Ok(()),
            b"bvx-" => {
                let n = le32(src, p + 4)?;
                let d = src.get(p + 8..p + 8 + n).ok_or_else(bad)?;
                if out.len() + n > limit {
                    return Err(bad());
                }
                out.extend_from_slice(d);
                p += 8 + n;
            }
            b"bvxn" => {
                let (raw, n) = (le32(src, p + 4)?, le32(src, p + 8)?);
                let d = src.get(p + 12..p + 12 + n).ok_or_else(bad)?;
                lzvn(d, out, base, limit.min(start + raw))?;
                if out.len() != start + raw {
                    return Err(bad());
                }
                p += 12 + n;
            }
            b"bvx1" | b"bvx2" => p += block(&src[p..], out, base, limit)?,
            _ => return Err(bad()),
        }
    }
}

const L_SYMBOLS: usize = 20;
const M_SYMBOLS: usize = 20;
const D_SYMBOLS: usize = 64;
const LITERAL_SYMBOLS: usize = 256;
const L_STATES: usize = 64;
const M_STATES: usize = 64;
const D_STATES: usize = 256;
const LITERAL_STATES: usize = 1024;
const MATCHES_PER_BLOCK: usize = 10000;
const LITERALS_PER_BLOCK: usize = 4 * MATCHES_PER_BLOCK;

const L_EXTRA: [u8; L_SYMBOLS] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 5, 8];
const L_BASE: [i32; L_SYMBOLS] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20, 28, 60];
const M_EXTRA: [u8; M_SYMBOLS] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5, 8, 11];
const M_BASE: [i32; M_SYMBOLS] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 24, 56, 312];

/// Distances: four symbols per number of extra bits (0, then 1 to 15).
fn d_tables() -> ([u8; D_SYMBOLS], [i32; D_SYMBOLS]) {
    let mut extra = [0u8; D_SYMBOLS];
    let mut base = [0i32; D_SYMBOLS];
    for i in 0..D_SYMBOLS {
        extra[i] = (i / 4) as u8;
        if i > 0 {
            base[i] = base[i - 1] + (1 << extra[i - 1]);
        }
    }
    (extra, base)
}

/// Bits read backwards from the end of a payload. Near its start a refill may take in bytes
/// before it (as the reference decoder does): they land in bits that are never used.
struct BitIn<'a> {
    buf: &'a [u8],
    /// Bytes below this are unread.
    pos: usize,
    accum: u64,
    nbits: u32,
}

impl<'a> BitIn<'a> {
    /// `end` is where the payload ends, and its first load mustn't go below `lo`; `bits`
    /// (-7..=0) says how many bits of its last byte are unused.
    fn new(buf: &'a [u8], lo: usize, end: usize, bits: i32) -> Result<Self, String> {
        let take = if bits != 0 { 8 } else { 7 };
        if end < lo + take || end > buf.len() || !(-7..=0).contains(&bits) {
            return Err(bad());
        }
        let pos = end - take;
        let mut accum = 0u64;
        for i in 0..take {
            accum |= (buf[pos + i] as u64) << (8 * i);
        }
        let nbits = (bits + 8 * take as i32) as u32;
        if !(56..64).contains(&nbits) || accum >> nbits != 0 {
            return Err(bad());
        }
        Ok(BitIn { buf, pos, accum, nbits })
    }

    /// Top the accumulator up to 56..63 bits.
    fn refill(&mut self) -> Result<(), String> {
        let add = (63 - self.nbits) & !7;
        let n = (add / 8) as usize;
        if self.pos < n {
            return Err(bad());
        }
        self.pos -= n;
        let mut incoming = 0u64;
        for i in 0..n {
            incoming |= (self.buf[self.pos + i] as u64) << (8 * i);
        }
        if add > 0 {
            self.accum = self.accum << add | incoming;
        }
        self.nbits += add;
        Ok(())
    }

    fn pull(&mut self, n: u32) -> Result<u64, String> {
        if n > self.nbits {
            return Err(bad());
        }
        self.nbits -= n;
        let v = self.accum >> self.nbits;
        self.accum &= (1u64 << self.nbits) - 1;
        Ok(v)
    }
}

/// A literal decoder state: (bits to read, symbol, next state base).
#[derive(Clone, Copy, Default)]
struct LitEntry {
    k: u8,
    symbol: u8,
    delta: i32,
}

/// An L/M/D decoder state: bits to read (state bits then value bits), value bits, next state
/// base, value base.
#[derive(Clone, Copy, Default)]
struct ValEntry {
    total: u8,
    vbits: u8,
    delta: i32,
    vbase: i32,
}

/// For each symbol with frequency `f`, its `f` states: (bits, delta) as in Apple's tables.
fn spread(nstates: usize, freq: &[u16], mut each: impl FnMut(usize, u8, i32)) -> Result<(), String> {
    let n_clz = (nstates as u32).leading_zeros();
    let mut sum = 0;
    for (sym, &f) in freq.iter().enumerate() {
        let f = f as usize;
        if f == 0 {
            continue;
        }
        sum += f;
        if sum > nstates {
            return Err(bad());
        }
        let k = (f as u32).leading_zeros() - n_clz;
        let j0 = ((2 * nstates) >> k) - f;
        for j in 0..f {
            if j < j0 {
                each(sym, k as u8, (((f + j) << k) as i32) - nstates as i32);
            } else {
                each(sym, (k - 1) as u8, ((j - j0) << (k - 1)) as i32);
            }
        }
    }
    Ok(())
}

fn literal_table(freq: &[u16]) -> Result<Vec<LitEntry>, String> {
    let mut t = Vec::with_capacity(LITERAL_STATES);
    spread(LITERAL_STATES, freq, |sym, k, delta| t.push(LitEntry { k, symbol: sym as u8, delta }))?;
    t.resize(LITERAL_STATES, LitEntry::default());
    Ok(t)
}

fn value_table(nstates: usize, freq: &[u16], extra: &[u8], base: &[i32]) -> Result<Vec<ValEntry>, String> {
    let mut t = Vec::with_capacity(nstates);
    spread(nstates, freq, |sym, k, delta| t.push(ValEntry { total: k + extra[sym], vbits: extra[sym], delta, vbase: base[sym] }))?;
    t.resize(nstates, ValEntry::default());
    Ok(t)
}

fn value(state: &mut usize, t: &[ValEntry], inp: &mut BitIn) -> Result<i64, String> {
    let e = *t.get(*state).ok_or_else(bad)?;
    let v = inp.pull(e.total as u32)?;
    let next = e.delta as i64 + (v >> e.vbits) as i64;
    if next < 0 {
        return Err(bad());
    }
    *state = next as usize;
    Ok(e.vbase as i64 + (v & ((1u64 << e.vbits) - 1)) as i64)
}

/// A v2 header's frequencies: each in 2 to 14 bits, lowest bits first.
fn v2_freqs(src: &[u8], freq: &mut [u16]) -> Result<(), String> {
    const NBITS: [u8; 32] = [2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3, 2, 14, 2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3, 2, 14];
    const VALUE: [i8; 32] = [0, 2, 1, 4, 0, 3, 1, -1, 0, 2, 1, 5, 0, 3, 1, -1, 0, 2, 1, 6, 0, 3, 1, -1, 0, 2, 1, 7, 0, 3, 1, -1];
    if src.is_empty() {
        return Ok(());
    }
    let (mut accum, mut nbits, mut p) = (0u32, 0u32, 0usize);
    for f in freq.iter_mut() {
        while p < src.len() && nbits + 8 <= 32 {
            accum |= (src[p] as u32) << nbits;
            nbits += 8;
            p += 1;
        }
        let b = (accum & 31) as usize;
        let n = NBITS[b] as u32;
        *f = match n {
            8 => 8 + ((accum >> 4) & 0xF) as u16,
            14 => 24 + ((accum >> 4) & 0x3FF) as u16,
            _ => VALUE[b] as u16,
        };
        if n > nbits {
            return Err(bad());
        }
        accum >>= n;
        nbits -= n;
    }
    if nbits >= 8 || p != src.len() {
        return Err(bad());
    }
    Ok(())
}

/// One LZFSE-compressed block (v1 or v2 header). Returns its size in `src`.
fn block(src: &[u8], out: &mut Vec<u8>, base: usize, limit: usize) -> Result<usize, String> {
    let field = |v: u64, off: u32, n: u32| ((v >> off) & ((1u64 << n) - 1)) as usize;
    let raw = le32(src, 4)?;
    let mut freq = vec![0u16; L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS];
    let (header, n_lits, n_matches, lit_bytes, lmd_bytes, lit_bits, lit_state, lmd_bits, lmd_state);
    if &src[0..4] == b"bvx1" {
        header = 772;
        n_lits = le32(src, 12)?;
        n_matches = le32(src, 16)?;
        lit_bytes = le32(src, 20)?;
        lmd_bytes = le32(src, 24)?;
        lit_bits = le32(src, 28)? as i32;
        lit_state = [le16(src, 32)?, le16(src, 34)?, le16(src, 36)?, le16(src, 38)?];
        lmd_bits = le32(src, 40)? as i32;
        lmd_state = [le16(src, 44)?, le16(src, 46)?, le16(src, 48)?];
        for (i, f) in freq.iter_mut().enumerate() {
            *f = le16(src, 50 + i * 2)? as u16;
        }
    } else {
        let (v0, v1, v2) = (le64(src, 8)?, le64(src, 16)?, le64(src, 24)?);
        header = field(v2, 0, 32);
        n_lits = field(v0, 0, 20);
        lit_bytes = field(v0, 20, 20);
        n_matches = field(v0, 40, 20);
        lit_bits = field(v0, 60, 3) as i32 - 7;
        lit_state = [field(v1, 0, 10), field(v1, 10, 10), field(v1, 20, 10), field(v1, 30, 10)];
        lmd_bytes = field(v1, 40, 20);
        lmd_bits = field(v1, 60, 3) as i32 - 7;
        lmd_state = [field(v2, 32, 10), field(v2, 42, 10), field(v2, 52, 10)];
        if header < 32 {
            return Err(bad());
        }
        v2_freqs(src.get(32..header).ok_or_else(bad)?, &mut freq)?;
    }
    let lit_end = header + lit_bytes;
    let end = lit_end + lmd_bytes;
    if end > src.len() || n_lits > LITERALS_PER_BLOCK || n_matches > MATCHES_PER_BLOCK || lit_state.iter().any(|&s| s >= LITERAL_STATES) {
        return Err(bad());
    }
    if lmd_state[0] >= L_STATES || lmd_state[1] >= M_STATES || lmd_state[2] >= D_STATES {
        return Err(bad());
    }
    let (lf, rest) = freq.split_at(L_SYMBOLS);
    let (mf, rest) = rest.split_at(M_SYMBOLS);
    let (df, litf) = rest.split_at(D_SYMBOLS);
    let (d_extra, d_base) = d_tables();
    let lt = literal_table(litf)?;
    let l_t = value_table(L_STATES, lf, &L_EXTRA, &L_BASE)?;
    let m_t = value_table(M_STATES, mf, &M_EXTRA, &M_BASE)?;
    let d_t = value_table(D_STATES, df, &d_extra, &d_base)?;

    // the literals: four interleaved streams
    let mut lits = vec![0u8; n_lits.div_ceil(4) * 4];
    let mut inp = BitIn::new(src, 0, lit_end, lit_bits)?;
    let mut st = lit_state;
    for i in (0..n_lits).step_by(4) {
        inp.refill()?;
        for (j, s) in st.iter_mut().enumerate() {
            let e = lt[*s];
            lits[i + j] = e.symbol;
            let next = e.delta as i64 + inp.pull(e.k as u32)? as i64;
            if !(0..LITERAL_STATES as i64).contains(&next) {
                return Err(bad());
            }
            *s = next as usize;
        }
    }

    // then (literal count, match length, distance) triples
    let start = out.len();
    let limit = limit.min(start + raw);
    let mut inp = BitIn::new(src, lit_end, end, lmd_bits)?;
    let (mut ls, mut ms, mut ds) = (lmd_state[0], lmd_state[1], lmd_state[2]);
    let mut lit = 0;
    let mut d = -1i64;
    for _ in 0..n_matches {
        inp.refill()?;
        let l = value(&mut ls, &l_t, &mut inp)? as usize;
        let m = value(&mut ms, &m_t, &mut inp)? as usize;
        let nd = value(&mut ds, &d_t, &mut inp)?;
        if nd != 0 {
            d = nd;
        }
        let s = lits.get(lit..lit + l).ok_or_else(bad)?;
        if lit + l > n_lits || out.len() + l > limit {
            return Err(bad());
        }
        out.extend_from_slice(s);
        lit += l;
        if m > 0 {
            if d <= 0 {
                return Err(bad());
            }
            copy_match(out, base, d as usize, m, limit)?;
        }
    }
    if out.len() != start + raw {
        return Err(bad());
    }
    Ok(end)
}
