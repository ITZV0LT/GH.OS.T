//! Tor link protocol (v4/v5), 3-hop circuits with layered relay crypto, and their streams.
//! Nothing here waits except [`Chan::open`]: cells are handled as they arrive, so any number of
//! circuits and streams share one connection to the entry relay.

use crate::Link;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use ctr::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, Mac};
use sha1::Sha1;
use sha2::{Digest, Sha256};

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;

pub const CELL_LEN: usize = 514;
pub const PAYLOAD: usize = 509;
pub const RELAY_DATA_MAX: usize = 498;

// cell commands
const RELAY: u8 = 3;
const DESTROY: u8 = 4;
const NETINFO: u8 = 8;
const RELAY_EARLY: u8 = 9;
const CREATE2: u8 = 10;
const CREATED2: u8 = 11;
const VERSIONS: u8 = 7;
const CERTS: u8 = 129;

// relay commands
const R_BEGIN: u8 = 1;
const R_DATA: u8 = 2;
const R_END: u8 = 3;
const R_CONNECTED: u8 = 4;
const R_SENDME: u8 = 5;
const R_TRUNCATED: u8 = 9;
const R_EXTEND2: u8 = 14;
const R_EXTENDED2: u8 = 15;

/// Everything about a relay needed to extend a circuit to it.
#[derive(Clone)]
pub struct HopTarget {
    pub rsa_id: [u8; 20],
    pub ed_id: Option<[u8; 32]>,
    pub ntor_key: [u8; 32],
    pub ip: [u8; 4],
    pub port: u16,
}

struct Hop {
    kf: Aes128Ctr,
    kb: Aes128Ctr,
    df: Sha1,
    db: Sha1,
}

fn hmac256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).unwrap();
    m.update(msg);
    m.finalize().into_bytes().into()
}

const PROTOID: &[u8] = b"ntor-curve25519-sha256-1";

/// Client side of the ntor handshake.
struct Ntor {
    x: x25519_dalek::StaticSecret,
    big_x: [u8; 32],
    id: [u8; 20],
    b: [u8; 32],
}

impl Ntor {
    fn new(seed: [u8; 32], target: &HopTarget) -> Ntor {
        let x = x25519_dalek::StaticSecret::from(seed);
        let big_x = x25519_dalek::PublicKey::from(&x).to_bytes();
        Ntor { x, big_x, id: target.rsa_id, b: target.ntor_key }
    }
    fn onionskin(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(84);
        v.extend_from_slice(&self.id);
        v.extend_from_slice(&self.b);
        v.extend_from_slice(&self.big_x);
        v
    }
    /// Finish with the relay's reply (Y || AUTH); returns the hop's keys.
    fn finish(&self, reply: &[u8]) -> Result<Hop, String> {
        if reply.len() < 64 {
            return Err("short ntor reply".into());
        }
        let y: [u8; 32] = reply[..32].try_into().unwrap();
        let auth = &reply[32..64];
        let exp_yx = self.x.diffie_hellman(&x25519_dalek::PublicKey::from(y)).to_bytes();
        let exp_bx = self.x.diffie_hellman(&x25519_dalek::PublicKey::from(self.b)).to_bytes();
        if exp_yx == [0; 32] || exp_bx == [0; 32] {
            return Err("bad ntor key".into());
        }
        let mut secret = Vec::with_capacity(204);
        secret.extend_from_slice(&exp_yx);
        secret.extend_from_slice(&exp_bx);
        secret.extend_from_slice(&self.id);
        secret.extend_from_slice(&self.b);
        secret.extend_from_slice(&self.big_x);
        secret.extend_from_slice(&y);
        secret.extend_from_slice(PROTOID);
        let t = |s: &[u8]| -> Vec<u8> {
            let mut v = PROTOID.to_vec();
            v.extend_from_slice(s);
            v
        };
        let verify = hmac256(&t(b":verify"), &secret);
        let mut auth_input = Vec::with_capacity(200);
        auth_input.extend_from_slice(&verify);
        auth_input.extend_from_slice(&self.id);
        auth_input.extend_from_slice(&self.b);
        auth_input.extend_from_slice(&y);
        auth_input.extend_from_slice(&self.big_x);
        auth_input.extend_from_slice(PROTOID);
        auth_input.extend_from_slice(b"Server");
        let expect = hmac256(&t(b":mac"), &auth_input);
        if expect.iter().zip(auth).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
            return Err("the relay failed the ntor authentication".into());
        }
        let hk = hkdf::Hkdf::<Sha256>::new(Some(&t(b":key_extract")), &secret);
        let mut k = [0u8; 72];
        hk.expand(&t(b":key_expand"), &mut k).map_err(|_| "hkdf")?;
        let mut df = Sha1::new();
        df.update(&k[0..20]);
        let mut db = Sha1::new();
        db.update(&k[20..40]);
        let iv = [0u8; 16];
        Ok(Hop { df, db, kf: Aes128Ctr::new((&k[40..56]).into(), (&iv).into()), kb: Aes128Ctr::new((&k[56..72]).into(), (&iv).into()) })
    }
}

/// Data cells one circuit may have on the way before the other side must acknowledge some
/// (and how many each acknowledgement covers); the same for one stream.
const CIRC_WINDOW: i32 = 1000;
const CIRC_STEP: i32 = 100;
const STREAM_WINDOW: i32 = 500;
const STREAM_STEP: i32 = 50;
/// A stream whose reader is this far behind gets no more acknowledgements until it catches up.
const READER_BEHIND: usize = 512 * 1024;
/// Bytes that may wait in the link before streams stop writing.
const LINK_BACKLOG: usize = 32 * 1024;

pub struct StreamState {
    buf: VecDeque<u8>,
    pub connected: bool,
    pub ended: Option<u8>,
    unacked: i32,
    window: i32,
}

impl StreamState {
    /// Connected, open, and everything that arrived was read.
    pub fn idle(&self) -> bool {
        self.connected && self.ended.is_none() && self.buf.is_empty()
    }
}

/// The connection to the entry relay. Every circuit runs over it, so only the first page
/// pays for its handshakes.
pub struct Chan {
    link: Box<dyn Link>,
    /// Bytes received that don't make a whole cell yet.
    inbuf: Vec<u8>,
    pos: usize,
    out: Vec<u8>,
    pub dead: Option<String>,
}

type Cell = (u32, u8, Vec<u8>);

impl Chan {
    /// The link handshake on a fresh TLS connection to `first` (waits for the relay).
    pub fn open(link: Box<dyn Link>, first: &HopTarget, now: u64) -> Result<Chan, String> {
        let mut ch = Chan { link, inbuf: Vec::new(), pos: 0, out: Vec::new(), dead: None };
        // VERSIONS uses 2-byte circuit IDs
        ch.link.send(&[0, 0, VERSIONS, 0, 4, 0, 4, 0, 5])?;
        while ch.inbuf.len() < 5 || ch.inbuf.len() < 5 + u16::from_be_bytes([ch.inbuf[3], ch.inbuf[4]]) as usize {
            ch.fill(true)?;
        }
        if ch.inbuf[2] != VERSIONS {
            return Err("the relay didn't answer VERSIONS".into());
        }
        let len = 5 + u16::from_be_bytes([ch.inbuf[3], ch.inbuf[4]]) as usize;
        if !ch.inbuf[5..len].chunks(2).any(|v| v == [0, 4] || v == [0, 5]) {
            return Err("the relay doesn't speak link protocol 4 or 5".into());
        }
        ch.pos = len;
        let tls_hash = ch.link.peer_cert_sha256().ok_or("no TLS certificate from the relay")?;
        // CERTS, AUTH_CHALLENGE, NETINFO
        let mut got_certs = false;
        loop {
            let Some((_, cmd, p)) = ch.next(true)? else { continue };
            match cmd {
                CERTS => {
                    check_certs(&p, &tls_hash, first.ed_id.as_ref(), (now / 3600) as u32)?;
                    got_certs = true;
                }
                NETINFO => break,
                _ => {}
            }
        }
        if !got_certs {
            return Err("the relay didn't authenticate".into());
        }
        let mut ni = Vec::new();
        ni.extend_from_slice(&(now as u32).to_be_bytes());
        ni.extend_from_slice(&[4, 4]);
        ni.extend_from_slice(&first.ip);
        ni.push(0);
        ch.link.send(&fixed_cell(0, NETINFO, &ni))?;
        Ok(ch)
    }

    /// Take in what has arrived (`wait`: until something has). False: nothing yet.
    fn fill(&mut self, wait: bool) -> Result<bool, String> {
        if self.pos > 0 {
            self.inbuf.drain(..self.pos);
            self.pos = 0;
        }
        let old = self.inbuf.len();
        self.inbuf.resize(old + 16 * 1024, 0);
        let r = self.link.recv(&mut self.inbuf[old..], wait);
        self.inbuf.truncate(old + r.as_ref().ok().copied().flatten().unwrap_or(0));
        match r? {
            Some(0) => Err("the relay closed the connection".into()),
            Some(_) => Ok(true),
            None => Ok(false),
        }
    }

    /// A whole cell from the buffer (link protocol 4+: 4-byte circuit IDs).
    fn buffered(&mut self) -> Option<Cell> {
        let b = &self.inbuf[self.pos..];
        if b.len() < 5 {
            return None;
        }
        let circ = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let cmd = b[4];
        let (at, len) = if cmd == VERSIONS || cmd >= 128 {
            if b.len() < 7 {
                return None;
            }
            (7, u16::from_be_bytes([b[5], b[6]]) as usize)
        } else {
            (5, PAYLOAD)
        };
        let p = b.get(at..at + len)?.to_vec();
        self.pos += at + len;
        Some((circ, cmd, p))
    }

    fn next(&mut self, wait: bool) -> Result<Option<Cell>, String> {
        loop {
            if let Some(c) = self.buffered() {
                return Ok(Some(c));
            }
            if !self.fill(wait)? {
                return Ok(None);
            }
        }
    }

    /// The next cell that has arrived, if any.
    pub fn poll(&mut self) -> Option<Cell> {
        if self.dead.is_some() {
            return None;
        }
        match self.next(false) {
            Ok(c) => c,
            Err(e) => {
                self.dead = Some(e);
                None
            }
        }
    }

    /// Send the cells queued since the last flush, together.
    pub fn flush(&mut self) {
        if !self.out.is_empty() && self.dead.is_none() {
            if let Err(e) = self.link.send(&self.out) {
                self.dead = Some(e);
            }
        }
        self.out.clear();
    }

    fn full(&self) -> bool {
        self.out.len() + self.link.backlog() >= LINK_BACKLOG
    }
}

/// One path through the network, over a [`Chan`]. It's built step by step as answers arrive
/// ([`Circuit::on_cell`]).
pub struct Circuit {
    pub id: u32,
    hops: Vec<Hop>,
    /// The key exchange under way with the next hop.
    hs: Option<Ntor>,
    /// Hops still to add, with the random seed for each one's key exchange.
    path: VecDeque<(HopTarget, [u8; 32])>,
    pub streams: BTreeMap<u16, StreamState>,
    next_stream: u16,
    received: u32,
    window: i32,
    pub dead: Option<String>,
}

fn fixed_cell(circ: u32, cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut c = vec![0u8; CELL_LEN];
    c[..4].copy_from_slice(&circ.to_be_bytes());
    c[4] = cmd;
    c[5..5 + payload.len().min(PAYLOAD)].copy_from_slice(&payload[..payload.len().min(PAYLOAD)]);
    c
}

/// Check a CERTS cell: the relay's Ed25519 identity must certify a signing key, which must
/// certify the TLS certificate this connection actually uses.
fn check_certs(payload: &[u8], tls_cert_sha256: &[u8; 32], expect_ed: Option<&[u8; 32]>, now_hours: u32) -> Result<(), String> {
    let n = *payload.first().ok_or("empty CERTS")? as usize;
    let mut i = 1;
    let mut certs: BTreeMap<u8, &[u8]> = BTreeMap::new();
    for _ in 0..n {
        if i + 3 > payload.len() {
            break;
        }
        let t = payload[i];
        let len = u16::from_be_bytes([payload[i + 1], payload[i + 2]]) as usize;
        let body = payload.get(i + 3..i + 3 + len).ok_or("truncated CERTS")?;
        certs.insert(t, body);
        i += 3 + len;
    }
    struct EdCert<'a> {
        cert_type: u8,
        expires_hours: u32,
        key: [u8; 32],
        signer: Option<[u8; 32]>,
        signed: &'a [u8],
        sig: [u8; 64],
    }
    fn parse<'a>(b: &'a [u8]) -> Option<EdCert<'a>> {
        if b.len() < 39 + 64 || b[0] != 1 {
            return None;
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&b[7..39]);
        let next = b[39] as usize;
        let mut p = 40;
        let mut signer = None;
        for _ in 0..next {
            let len = u16::from_be_bytes([*b.get(p)?, *b.get(p + 1)?]) as usize;
            let ty = *b.get(p + 2)?;
            let data = b.get(p + 4..p + 4 + len)?;
            if ty == 4 && len == 32 {
                let mut s = [0u8; 32];
                s.copy_from_slice(data);
                signer = Some(s);
            }
            p += 4 + len;
        }
        let sig: [u8; 64] = b.get(p..p + 64)?.try_into().ok()?;
        Some(EdCert { cert_type: b[1], expires_hours: u32::from_be_bytes([b[2], b[3], b[4], b[5]]), key, signer, signed: &b[..p], sig })
    }
    let verify = |c: &EdCert, key: &[u8; 32]| -> bool {
        let Ok(pk) = ed25519_compact::PublicKey::from_slice(key) else { return false };
        let Ok(sig) = ed25519_compact::Signature::from_slice(&c.sig) else { return false };
        pk.verify(c.signed, &sig).is_ok()
    };
    let c4 = certs.get(&4).and_then(|b| parse(b)).ok_or("the relay sent no identity certificate")?;
    let c5 = certs.get(&5).and_then(|b| parse(b)).ok_or("the relay sent no link certificate")?;
    let identity = c4.signer.ok_or("identity certificate without its key")?;
    if c4.cert_type != 4 || c5.cert_type != 5 || !verify(&c4, &identity) || !verify(&c5, &c4.key) {
        return Err("the relay's certificates don't verify".into());
    }
    if now_hours > 0 && (c4.expires_hours < now_hours || c5.expires_hours < now_hours) {
        return Err("the relay's certificates have expired".into());
    }
    if &c5.key != tls_cert_sha256 {
        return Err("the relay's link certificate doesn't match the connection".into());
    }
    if let Some(e) = expect_ed {
        if &identity != e {
            return Err("the relay isn't the one in the directory (identity mismatch)".into());
        }
    }
    Ok(())
}

impl Circuit {
    /// Start building a circuit through `path` (entry relay first) over `ch`.
    pub fn launch(ch: &mut Chan, path: &[HopTarget], rand: &mut dyn FnMut(&mut [u8])) -> Circuit {
        let mut hops: VecDeque<(HopTarget, [u8; 32])> = path
            .iter()
            .map(|t| {
                let mut seed = [0u8; 32];
                rand(&mut seed);
                (t.clone(), seed)
            })
            .collect();
        let (first, seed) = hops.pop_front().expect("a path has relays");
        // circuit IDs we pick have the high bit set
        let mut cid = [0u8; 4];
        rand(&mut cid);
        let id = u32::from_be_bytes(cid) | 0x8000_0000;
        let nt = Ntor::new(seed, &first);
        let mut c2 = vec![0, 2, 0, 84];
        c2.extend_from_slice(&nt.onionskin());
        ch.out.extend_from_slice(&fixed_cell(id, CREATE2, &c2));
        ch.flush();
        Circuit { id, hops: Vec::new(), hs: Some(nt), path: hops, streams: BTreeMap::new(), next_stream: 1, received: 0, window: CIRC_WINDOW, dead: None }
    }

    /// Every hop is in place.
    pub fn ready(&self) -> bool {
        self.dead.is_none() && self.hs.is_none() && self.path.is_empty()
    }

    fn hop_done(&mut self, ch: &mut Chan, reply: &[u8]) -> Result<(), String> {
        let nt = self.hs.take().ok_or("unexpected handshake reply")?;
        let len = u16::from_be_bytes([reply[0], reply[1]]) as usize;
        let hop = nt.finish(reply.get(2..2 + len).ok_or("short handshake reply")?)?;
        self.hops.push(hop);
        if let Some((to, seed)) = self.path.pop_front() {
            self.extend(ch, &to, seed);
        }
        Ok(())
    }

    /// Ask the last hop to extend the circuit to `to`.
    fn extend(&mut self, ch: &mut Chan, to: &HopTarget, seed: [u8; 32]) {
        let nt = Ntor::new(seed, to);
        let mut body = Vec::new();
        body.push(if to.ed_id.is_some() { 3 } else { 2 });
        body.extend_from_slice(&[0, 6]);
        body.extend_from_slice(&to.ip);
        body.extend_from_slice(&to.port.to_be_bytes());
        body.extend_from_slice(&[2, 20]);
        body.extend_from_slice(&to.rsa_id);
        if let Some(e) = to.ed_id {
            body.extend_from_slice(&[3, 32]);
            body.extend_from_slice(&e);
        }
        body.extend_from_slice(&[0, 2, 0, 84]);
        body.extend_from_slice(&nt.onionskin());
        self.hs = Some(nt);
        self.send_relay(ch, R_EXTEND2, 0, &body, true);
    }

    fn send_relay(&mut self, ch: &mut Chan, cmd: u8, stream: u16, data: &[u8], early: bool) {
        let mut p = vec![0u8; PAYLOAD];
        p[0] = cmd;
        p[3..5].copy_from_slice(&stream.to_be_bytes());
        p[9..11].copy_from_slice(&(data.len() as u16).to_be_bytes());
        p[11..11 + data.len()].copy_from_slice(data);
        // padding: random bytes after a 4-byte zero gap (per spec), zeros are acceptable too
        let last = self.hops.len() - 1;
        self.hops[last].df.update(&p);
        let d = self.hops[last].df.clone().finalize();
        p[5..9].copy_from_slice(&d[..4]);
        for h in self.hops.iter_mut().rev() {
            h.kf.apply_keystream(&mut p);
        }
        ch.out.extend_from_slice(&fixed_cell(self.id, if early { RELAY_EARLY } else { RELAY }, &p));
    }

    /// Handle one cell that arrived for this circuit. What it needs to answer is queued on `ch`.
    pub fn on_cell(&mut self, ch: &mut Chan, cmd: u8, p: Vec<u8>) {
        if self.dead.is_some() {
            return;
        }
        if let Err(e) = self.handle(ch, cmd, p) {
            self.kill(ch, e);
        }
    }

    fn handle(&mut self, ch: &mut Chan, cell: u8, mut p: Vec<u8>) -> Result<(), String> {
        match cell {
            CREATED2 if self.hops.is_empty() => return self.hop_done(ch, &p),
            RELAY | RELAY_EARLY if !self.hops.is_empty() => {}
            DESTROY => return Err(alloc::format!("the circuit was closed by the network (reason {})", p[0])),
            _ => return Ok(()),
        }
        let mut found = None;
        for h in self.hops.iter_mut() {
            h.kb.apply_keystream(&mut p);
            if p[1] == 0 && p[2] == 0 {
                let sent: [u8; 4] = [p[5], p[6], p[7], p[8]];
                p[5..9].fill(0);
                let mut db = h.db.clone();
                db.update(&p);
                let full = db.clone().finalize();
                if full[..4] == sent {
                    h.db = db;
                    found = Some(full);
                    break;
                }
                p[5..9].copy_from_slice(&sent);
            }
        }
        let digest = found.ok_or("a relay cell failed to decrypt")?;
        let (cmd, stream) = (p[0], u16::from_be_bytes([p[3], p[4]]));
        let len = (u16::from_be_bytes([p[9], p[10]]) as usize).min(RELAY_DATA_MAX);
        let data = &p[11..11 + len];
        match cmd {
            R_EXTENDED2 => return self.hop_done(ch, data),
            R_TRUNCATED => return Err("the relay couldn't extend the circuit".into()),
            R_SENDME if stream == 0 => self.window += CIRC_STEP,
            R_DATA => {
                // authenticated circuit acknowledgement every 100 data cells
                self.received += 1;
                if self.received % CIRC_STEP as u32 == 0 {
                    let mut body = vec![1u8, 0, 20];
                    body.extend_from_slice(&digest[..20]);
                    self.send_relay(ch, R_SENDME, 0, &body, false);
                }
                if let Some(s) = self.streams.get_mut(&stream) {
                    s.connected = true;
                    s.buf.extend(data.iter());
                    s.unacked += 1;
                }
                self.acknowledge(ch, stream);
            }
            _ => {
                let Some(s) = self.streams.get_mut(&stream) else { return Ok(()) };
                match cmd {
                    R_CONNECTED => s.connected = true,
                    R_END => s.ended = Some(*data.first().unwrap_or(&6)),
                    R_SENDME => s.window += STREAM_STEP,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Stream acknowledgement: every 50 data cells, unless its reader is far behind.
    fn acknowledge(&mut self, ch: &mut Chan, stream: u16) {
        while let Some(s) = self.streams.get_mut(&stream) {
            if s.unacked < STREAM_STEP || s.buf.len() > READER_BEHIND || s.ended.is_some() {
                break;
            }
            s.unacked -= STREAM_STEP;
            self.send_relay(ch, R_SENDME, stream, &[], false);
        }
    }

    /// Ask the exit to connect to host:port (it resolves the name). Data may be written right
    /// away: it travels behind the request, saving a round trip through the circuit.
    pub fn begin(&mut self, ch: &mut Chan, host: &str, port: u16) -> u16 {
        while self.streams.contains_key(&self.next_stream) || self.next_stream == 0 {
            self.next_stream = self.next_stream.wrapping_add(1);
        }
        let id = self.next_stream;
        self.next_stream = self.next_stream.wrapping_add(1);
        self.streams.insert(id, StreamState { buf: VecDeque::new(), connected: false, ended: None, unacked: 0, window: STREAM_WINDOW });
        let mut body = alloc::format!("{host}:{port}").into_bytes();
        body.push(0);
        body.extend_from_slice(&[0; 4]);
        self.send_relay(ch, R_BEGIN, id, &body, false);
        ch.flush();
        id
    }

    /// Send as much of `data` as the windows allow; returns how much was taken (0: try later).
    pub fn write(&mut self, ch: &mut Chan, stream: u16, data: &[u8]) -> Result<usize, String> {
        let mut sent = 0;
        for chunk in data.chunks(RELAY_DATA_MAX) {
            let s = self.streams.get_mut(&stream).ok_or("unknown stream")?;
            if let Some(r) = s.ended {
                return Err(end_reason(r));
            }
            if s.window <= 0 || self.window <= 0 || ch.full() {
                break;
            }
            s.window -= 1;
            self.window -= 1;
            // the network acknowledges with the digest of every 100th cell; we trust the
            // circuit's own integrity check here instead of comparing them
            self.send_relay(ch, R_DATA, stream, chunk, false);
            sent += chunk.len();
        }
        ch.flush();
        Ok(sent)
    }

    /// Data that has arrived for a stream: None = nothing yet, 0 = the stream ended.
    pub fn read(&mut self, ch: &mut Chan, stream: u16, buf: &mut [u8]) -> Result<Option<usize>, String> {
        let s = self.streams.get_mut(&stream).ok_or("unknown stream")?;
        if s.buf.is_empty() {
            return match s.ended {
                // 6 = finished normally
                Some(r) if !s.connected && r != 6 => Err(end_reason(r)),
                Some(_) => Ok(Some(0)),
                None => Ok(None),
            };
        }
        let n = buf.len().min(s.buf.len());
        let (a, b) = s.buf.as_slices();
        let k = n.min(a.len());
        buf[..k].copy_from_slice(&a[..k]);
        buf[k..n].copy_from_slice(&b[..n - k]);
        s.buf.drain(..n);
        self.acknowledge(ch, stream);
        ch.flush();
        Ok(Some(n))
    }

    pub fn close(&mut self, ch: &mut Chan, stream: u16) {
        if let Some(s) = self.streams.remove(&stream) {
            if s.ended.is_none() && self.dead.is_none() {
                self.send_relay(ch, R_END, stream, &[6], false);
                ch.flush();
            }
        }
    }

    /// Tear the circuit down.
    pub fn kill(&mut self, ch: &mut Chan, why: String) {
        if self.dead.is_none() {
            self.dead = Some(why);
            ch.out.extend_from_slice(&fixed_cell(self.id, DESTROY, &[9]));
            ch.flush();
        }
    }
}

pub fn end_reason(r: u8) -> String {
    match r {
        1 => "the exit couldn't connect (misc)".into(),
        2 => "the site's name couldn't be resolved".into(),
        3 => "the site refused the connection".into(),
        4 => "the exit's policy doesn't allow this port".into(),
        5 => "the exit couldn't reach the site".into(),
        7 => "the connection timed out at the exit".into(),
        12 => "the exit is hibernating".into(),
        _ => alloc::format!("the stream was closed (reason {r})"),
    }
}

