//! Tor link protocol (v4/v5) and a single 3-hop circuit with layered relay crypto and streams.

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
const PADDING: u8 = 0;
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
    fn new(rand: &mut dyn FnMut(&mut [u8]), target: &HopTarget) -> Ntor {
        let mut seed = [0u8; 32];
        rand(&mut seed);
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

#[derive(Default)]
pub struct StreamState {
    pub buf: VecDeque<u8>,
    pub connected: bool,
    pub ended: Option<u8>,
    recv_since_sendme: u32,
}

pub struct Circuit {
    link: Box<dyn Link>,
    circ_id: u32,
    hops: Vec<Hop>,
    pub streams: BTreeMap<u16, StreamState>,
    next_stream: u16,
    circ_recv: u32,
    pub dead: Option<String>,
}

fn read_exact(link: &mut dyn Link, buf: &mut [u8]) -> Result<(), String> {
    let mut got = 0;
    while got < buf.len() {
        let n = link.recv(&mut buf[got..])?;
        if n == 0 {
            return Err("the relay closed the connection".into());
        }
        got += n;
    }
    Ok(())
}

/// Read one cell (link protocol v4+: 4-byte circuit IDs). Returns (circ id, command, payload).
fn read_cell(link: &mut dyn Link) -> Result<(u32, u8, Vec<u8>), String> {
    let mut h = [0u8; 5];
    read_exact(link, &mut h)?;
    let circ = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
    let cmd = h[4];
    if cmd == VERSIONS || cmd >= 128 {
        let mut l = [0u8; 2];
        read_exact(link, &mut l)?;
        let mut p = vec![0u8; u16::from_be_bytes(l) as usize];
        read_exact(link, &mut p)?;
        Ok((circ, cmd, p))
    } else {
        let mut p = vec![0u8; PAYLOAD];
        read_exact(link, &mut p)?;
        Ok((circ, cmd, p))
    }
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
    /// Do the link handshake on a fresh TLS connection to `first` and create the circuit's
    /// first hop.
    pub fn create(mut link: Box<dyn Link>, first: &HopTarget, now: u64, rand: &mut dyn FnMut(&mut [u8])) -> Result<Circuit, String> {
        // VERSIONS uses 2-byte circuit IDs
        link.send(&[0, 0, VERSIONS, 0, 4, 0, 4, 0, 5])?;
        let mut h = [0u8; 5];
        read_exact(link.as_mut(), &mut h)?;
        if h[2] != VERSIONS {
            return Err("the relay didn't answer VERSIONS".into());
        }
        let mut vers = vec![0u8; u16::from_be_bytes([h[3], h[4]]) as usize];
        read_exact(link.as_mut(), &mut vers)?;
        if !vers.chunks(2).any(|v| v == [0, 4] || v == [0, 5]) {
            return Err("the relay doesn't speak link protocol 4 or 5".into());
        }
        let tls_hash = link.peer_cert_sha256().ok_or("no TLS certificate from the relay")?;
        // CERTS, AUTH_CHALLENGE, NETINFO
        let mut got_certs = false;
        loop {
            let (_, cmd, p) = read_cell(link.as_mut())?;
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
        link.send(&fixed_cell(0, NETINFO, &ni))?;
        // CREATE2 (circuit IDs we pick have the high bit set)
        let mut cid = [0u8; 4];
        rand(&mut cid);
        let circ_id = u32::from_be_bytes(cid) | 0x8000_0000;
        let nt = Ntor::new(rand, first);
        let mut c2 = vec![0, 2, 0, 84];
        c2.extend_from_slice(&nt.onionskin());
        link.send(&fixed_cell(circ_id, CREATE2, &c2))?;
        let hop = loop {
            let (c, cmd, p) = read_cell(link.as_mut())?;
            if c != circ_id {
                continue;
            }
            match cmd {
                CREATED2 => {
                    let len = u16::from_be_bytes([p[0], p[1]]) as usize;
                    break nt.finish(&p[2..2 + len.min(p.len() - 2)])?;
                }
                DESTROY => return Err(alloc::format!("the guard refused the circuit (reason {})", p[0])),
                _ => {}
            }
        };
        Ok(Circuit { link, circ_id, hops: vec![hop], streams: BTreeMap::new(), next_stream: 1, circ_recv: 0, dead: None })
    }

    /// Extend the circuit by one hop.
    pub fn extend(&mut self, to: &HopTarget, rand: &mut dyn FnMut(&mut [u8])) -> Result<(), String> {
        let nt = Ntor::new(rand, to);
        let mut body = Vec::new();
        let n_spec = if to.ed_id.is_some() { 3 } else { 2 };
        body.push(n_spec);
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
        self.send_relay(R_EXTEND2, 0, &body, true)?;
        loop {
            let (cmd, _, data) = self.recv_relay()?;
            match cmd {
                R_EXTENDED2 => {
                    let len = u16::from_be_bytes([data[0], data[1]]) as usize;
                    let hop = nt.finish(&data[2..2 + len.min(data.len() - 2)])?;
                    self.hops.push(hop);
                    return Ok(());
                }
                R_END | 0xFF => return Err("the relay couldn't extend the circuit".into()),
                _ => {}
            }
        }
    }

    pub fn hops(&self) -> usize {
        self.hops.len()
    }

    fn send_relay(&mut self, cmd: u8, stream: u16, data: &[u8], early: bool) -> Result<(), String> {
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
        let cell = fixed_cell(self.circ_id, if early { RELAY_EARLY } else { RELAY }, &p);
        self.link.send(&cell)
    }

    /// Receive the next relay cell for this circuit: (relay command, stream id, data).
    fn recv_relay(&mut self) -> Result<(u8, u16, Vec<u8>), String> {
        loop {
            let (c, cmd, mut p) = read_cell(self.link.as_mut())?;
            if c != self.circ_id {
                continue;
            }
            match cmd {
                RELAY | RELAY_EARLY => {}
                DESTROY => {
                    let why = alloc::format!("the circuit was closed by the network (reason {})", p[0]);
                    self.dead = Some(why.clone());
                    return Err(why);
                }
                PADDING => continue,
                _ => continue,
            }
            for i in 0..self.hops.len() {
                self.hops[i].kb.apply_keystream(&mut p);
                if p[1] == 0 && p[2] == 0 {
                    let mut check = p.clone();
                    check[5..9].fill(0);
                    let mut db = self.hops[i].db.clone();
                    db.update(&check);
                    let full = db.clone().finalize();
                    if full[..4] == p[5..9] {
                        self.hops[i].db = db;
                        let stream = u16::from_be_bytes([p[3], p[4]]);
                        let len = (u16::from_be_bytes([p[9], p[10]]) as usize).min(RELAY_DATA_MAX);
                        let data = p[11..11 + len].to_vec();
                        if p[0] == R_DATA {
                            self.count_data(stream, &full)?;
                        }
                        return Ok((p[0], stream, data));
                    }
                }
            }
            return Err("a relay cell failed to decrypt".into());
        }
    }

    /// Flow control: authenticated circuit SENDMEs every 100 data cells, stream SENDMEs every 50.
    fn count_data(&mut self, stream: u16, digest: &[u8]) -> Result<(), String> {
        self.circ_recv += 1;
        if self.circ_recv % 100 == 0 {
            let mut body = vec![1u8, 0, 20];
            body.extend_from_slice(&digest[..20]);
            self.send_relay(R_SENDME, 0, &body, false)?;
        }
        let send_stream = match self.streams.get_mut(&stream) {
            Some(s) => {
                s.recv_since_sendme += 1;
                if s.recv_since_sendme >= 50 {
                    s.recv_since_sendme = 0;
                    true
                } else {
                    false
                }
            }
            None => false,
        };
        if send_stream {
            self.send_relay(R_SENDME, stream, &[], false)?;
        }
        Ok(())
    }

    /// Handle one incoming relay cell (dispatch to streams).
    pub fn pump(&mut self) -> Result<(), String> {
        let (cmd, stream, data) = self.recv_relay()?;
        let Some(s) = self.streams.get_mut(&stream) else { return Ok(()) };
        match cmd {
            R_CONNECTED => s.connected = true,
            R_DATA => s.buf.extend(data.iter()),
            R_END => s.ended = Some(*data.first().unwrap_or(&6)),
            _ => {}
        }
        Ok(())
    }

    /// Open a stream to host:port (the exit resolves the name). Returns the stream id.
    pub fn begin(&mut self, host: &str, port: u16) -> Result<u16, String> {
        let id = self.next_stream;
        self.next_stream = self.next_stream.wrapping_add(1).max(1);
        self.streams.insert(id, StreamState::default());
        let mut body = alloc::format!("{host}:{port}").into_bytes();
        body.push(0);
        self.send_relay(R_BEGIN, id, &body, false)?;
        loop {
            self.pump()?;
            let s = &self.streams[&id];
            if s.connected {
                return Ok(id);
            }
            if let Some(reason) = s.ended {
                self.streams.remove(&id);
                return Err(end_reason(reason));
            }
        }
    }

    pub fn write(&mut self, stream: u16, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(RELAY_DATA_MAX) {
            self.send_relay(R_DATA, stream, chunk, false)?;
        }
        Ok(())
    }

    /// Read stream data; 0 = the stream ended.
    pub fn read(&mut self, stream: u16, buf: &mut [u8]) -> Result<usize, String> {
        loop {
            let s = self.streams.get_mut(&stream).ok_or("unknown stream")?;
            if !s.buf.is_empty() {
                let n = buf.len().min(s.buf.len());
                for b in buf.iter_mut().take(n) {
                    *b = s.buf.pop_front().unwrap();
                }
                return Ok(n);
            }
            if s.ended.is_some() {
                return Ok(0);
            }
            self.pump()?;
        }
    }

    pub fn close(&mut self, stream: u16) {
        if self.streams.remove(&stream).is_some() && self.dead.is_none() {
            let _ = self.send_relay(R_END, stream, &[6], false);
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

