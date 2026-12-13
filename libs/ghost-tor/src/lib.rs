//! ghost-tor: a compact Tor client core for GH.OS.T (no_std + alloc).
//!
//! It fetches and verifies the directory consensus (signed by a majority of the built-in
//! directory authorities), keeps a persistent entry guard, builds 3-hop circuits with the ntor
//! handshake (checking each relay's Ed25519 identity), and carries TCP streams through them.
//! The embedder supplies networking, time, randomness and storage through [`Net`].
//!
//! Streams are isolated by a token the embedder chooses (the browser uses the site the user is
//! visiting): each token gets circuits of its own, so different sites never share an exit
//! relay and can't link one visitor's activity across them, like Tor Browser's first-party
//! isolation.

#![no_std]
extern crate alloc;

pub mod circuit;
pub mod dir;
mod util;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use circuit::{Circuit, HopTarget};
use dir::{AUTHORITIES, AuthCert, Consensus, Microdesc, Relay};

/// A TLS connection to a relay (any certificate accepted; Tor authenticates the relay itself).
pub trait Link {
    fn send(&mut self, data: &[u8]) -> Result<(), String>;
    /// Read some bytes; 0 = closed.
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, String>;
    /// SHA-256 of the relay's TLS certificate (DER).
    fn peer_cert_sha256(&self) -> Option<[u8; 32]>;
}

/// What the embedding system provides.
pub trait Net {
    /// Plain HTTP GET to a directory authority; returns the body.
    fn http_get(&mut self, ip: [u8; 4], port: u16, path: &str) -> Result<Vec<u8>, String>;
    fn connect(&mut self, ip: [u8; 4], port: u16) -> Result<Box<dyn Link>, String>;
    /// Unix time in seconds (0 if unknown).
    fn now(&self) -> u64;
    fn random(&mut self, buf: &mut [u8]);
    fn log(&mut self, msg: &str);
    fn load(&mut self, name: &str) -> Option<Vec<u8>>;
    fn save(&mut self, name: &str, data: &[u8]);
}

/// Circuits kept at once (the least recently used one goes when another is needed).
const MAX_CIRCUITS: usize = 8;
/// New streams use a circuit for at most this long (Tor's MaxCircuitDirtiness).
const DIRTY_SECS: u64 = 600;

/// One built circuit and what it's for.
struct Circ {
    id: u16,
    token: String,
    circ: Circuit,
    born: u64,
    used: u64,
    exit_ports: Vec<u16>,
    exit_name: String,
}

pub struct Client {
    consensus: Option<Consensus>,
    certs: Vec<AuthCert>,
    guard: Option<[u8; 20]>,
    circuits: Vec<Circ>,
    next_id: u16,
    /// Exit relay of the circuit used most recently (for status lines).
    pub exit_name: String,
}

/// A stream handle: the circuit's id and the stream's id on it.
fn handle(circ: u16, stream: u16) -> u32 {
    (circ as u32) << 16 | stream as u32
}

fn weighted<'a>(net: &mut dyn Net, cands: &[&'a Relay]) -> Option<&'a Relay> {
    let total: u64 = cands.iter().map(|r| r.bandwidth.max(1) as u64).sum();
    if total == 0 {
        return None;
    }
    let mut b = [0u8; 8];
    net.random(&mut b);
    let mut pick = u64::from_le_bytes(b) % total;
    for r in cands {
        let w = r.bandwidth.max(1) as u64;
        if pick < w {
            return Some(r);
        }
        pick -= w;
    }
    cands.last().copied()
}

fn same_family(a: &Relay, b: &Relay) -> bool {
    a.rsa_id == b.rsa_id || a.ip[0] == b.ip[0] && a.ip[1] == b.ip[1]
}

impl Default for Client {
    fn default() -> Self {
        Client::new()
    }
}

impl Client {
    pub fn new() -> Client {
        Client { consensus: None, certs: Vec::new(), guard: None, circuits: Vec::new(), next_id: 1, exit_name: String::new() }
    }

    pub fn relay_count(&self) -> usize {
        self.consensus.as_ref().map(|c| c.relays.len()).unwrap_or(0)
    }

    fn authorities(net: &mut dyn Net) -> Vec<usize> {
        let mut order: Vec<usize> = (0..AUTHORITIES.len()).collect();
        let mut r = [0u8; 16];
        net.random(&mut r);
        for i in (1..order.len()).rev() {
            order.swap(i, r[i] as usize % (i + 1));
        }
        order
    }

    /// Make sure we have a fresh, verified consensus.
    pub fn bootstrap(&mut self, net: &mut dyn Net) -> Result<(), String> {
        let now = net.now();
        if let Some(c) = &self.consensus {
            if now == 0 || now < c.fresh_until + 3 * 3600 {
                return Ok(());
            }
        }
        // authority certificates (cached; they last months)
        if self.certs.is_empty() {
            if let Some(d) = net.load("tor-certs") {
                self.certs = dir::parse_certs(&String::from_utf8_lossy(&d), now);
            }
        }
        let order = Self::authorities(net);
        if self.certs.len() < dir::MIN_SIGNATURES {
            for &a in &order {
                let (name, _, ip, port) = AUTHORITIES[a];
                net.log(&alloc::format!("tor: fetching authority certificates from {name}"));
                if let Ok(body) = net.http_get(ip, port, "/tor/keys/all") {
                    let text = String::from_utf8_lossy(&body);
                    let certs = dir::parse_certs(&text, now);
                    if certs.len() >= dir::MIN_SIGNATURES {
                        net.save("tor-certs", &body);
                        self.certs = certs;
                        break;
                    }
                }
            }
        }
        if self.certs.len() < dir::MIN_SIGNATURES {
            return Err("couldn't get the Tor directory authorities' certificates".into());
        }
        // cached consensus?
        if let Some(d) = net.load("tor-consensus") {
            if let Ok(c) = Consensus::parse_and_verify(&String::from_utf8_lossy(&d), &self.certs, now) {
                if now == 0 || now < c.fresh_until + 3 * 3600 {
                    net.log(&alloc::format!("tor: using cached consensus ({} relays)", c.relays.len()));
                    self.consensus = Some(c);
                    return Ok(());
                }
            }
        }
        let mut last = String::from("no directory authority answered");
        for &a in &order {
            let (name, _, ip, port) = AUTHORITIES[a];
            net.log(&alloc::format!("tor: downloading the consensus from {name}"));
            let body = match net.http_get(ip, port, "/tor/status-vote/current/consensus-microdesc.z") {
                Ok(b) => b,
                Err(e) => {
                    last = e;
                    continue;
                }
            };
            let text = miniz_oxide::inflate::decompress_to_vec_zlib(&body).unwrap_or(body);
            match Consensus::parse_and_verify(&String::from_utf8_lossy(&text), &self.certs, now) {
                Ok(c) => {
                    net.log(&alloc::format!("tor: consensus verified ({} authority signatures, {} relays)", c.signatures, c.relays.len()));
                    net.save("tor-consensus", &text);
                    self.consensus = Some(c);
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn microdescs(&self, net: &mut dyn Net, relays: &[&Relay]) -> Vec<Microdesc> {
        let path = alloc::format!("/tor/micro/d/{}", relays.iter().map(|r| util::b64_nopad(&r.md_digest)).collect::<Vec<_>>().join("-"));
        for &a in Self::authorities(net).iter().take(4) {
            let (_, _, ip, port) = AUTHORITIES[a];
            if let Ok(body) = net.http_get(ip, port, &path) {
                let mds = dir::parse_microdescs(&String::from_utf8_lossy(&body));
                // only accept descriptors whose digest the signed consensus lists
                let ok: Vec<Microdesc> = mds.into_iter().filter(|m| relays.iter().any(|r| r.md_digest == m.digest)).collect();
                if !ok.is_empty() {
                    return ok;
                }
            }
        }
        Vec::new()
    }

    fn target(r: &Relay, md: &Microdesc) -> HopTarget {
        HopTarget { rsa_id: r.rsa_id, ed_id: md.ed_id, ntor_key: md.ntor_key, ip: r.ip, port: r.or_port }
    }

    /// Build a fresh 3-hop circuit whose exit allows `port`, for streams isolated by `token`.
    pub fn build_circuit(&mut self, net: &mut dyn Net, port: u16, token: &str) -> Result<(), String> {
        self.bootstrap(net)?;
        let cons = self.consensus.as_ref().unwrap();
        use dir::*;
        let usable = |r: &&Relay| r.flags & (F_RUNNING | F_VALID | F_FAST) == (F_RUNNING | F_VALID | F_FAST) && r.or_port != 0;
        // guard: persistent across restarts
        if self.guard.is_none() {
            if let Some(g) = net.load("tor-guard").filter(|g| g.len() == 20) {
                let mut id = [0u8; 20];
                id.copy_from_slice(&g);
                self.guard = Some(id);
            }
        }
        let guard = match self.guard.and_then(|id| cons.relays.iter().find(|r| r.rsa_id == id && r.flags & F_GUARD != 0 && usable(r))) {
            Some(g) => g.clone(),
            None => {
                let cands: Vec<&Relay> = cons.relays.iter().filter(usable).filter(|r| r.flags & (F_GUARD | F_STABLE | F_V2DIR) == (F_GUARD | F_STABLE | F_V2DIR)).collect();
                let g = weighted(net, &cands).ok_or("no guard relays available")?.clone();
                net.save("tor-guard", &g.rsa_id);
                g
            }
        };
        self.guard = Some(guard.rsa_id);
        // exit: needs an exit policy that allows the port (from its microdescriptor)
        let exits: Vec<&Relay> = cons.relays.iter().filter(usable).filter(|r| r.flags & F_EXIT != 0 && r.flags & (F_BADEXIT | F_MIDDLEONLY) == 0 && !same_family(r, &guard)).collect();
        let mut exit_cands = Vec::new();
        for _ in 0..12 {
            if let Some(e) = weighted(net, &exits) {
                if !exit_cands.iter().any(|x: &&Relay| x.rsa_id == e.rsa_id) {
                    exit_cands.push(e);
                }
            }
        }
        let middles: Vec<&Relay> = cons.relays.iter().filter(usable).filter(|r| !same_family(r, &guard) && r.flags & F_BADEXIT == 0).collect();
        let middle = loop {
            let m = weighted(net, &middles).ok_or("no middle relays")?;
            if !exit_cands.iter().any(|e| same_family(e, m)) || middles.len() < 10 {
                break m.clone();
            }
        };
        let mut want: Vec<&Relay> = alloc::vec![&guard, &middle];
        want.extend(exit_cands.iter().copied());
        net.log(&alloc::format!("tor: fetching descriptors for {} relays", want.len()));
        let mds = self.microdescs(net, &want);
        let md_of = |r: &Relay| mds.iter().find(|m| m.digest == r.md_digest).cloned();
        let gmd = md_of(&guard).ok_or("couldn't get the guard's descriptor")?;
        let mmd = md_of(&middle).ok_or("couldn't get the middle relay's descriptor")?;
        let (exit, emd) = exit_cands
            .iter()
            .filter(|e| !same_family(e, &middle))
            .find_map(|e| md_of(e).filter(|m| m.allows_port(port)).map(|m| ((*e).clone(), m)))
            .ok_or("no exit relay allows this port right now")?;
        net.log(&alloc::format!("tor: circuit {} -> {} -> {}", guard.nick, middle.nick, exit.nick));
        let link = net.connect(guard.ip, guard.or_port)?;
        let now = net.now();
        let mut rnd = |b: &mut [u8]| net.random(b);
        let mut circ = Circuit::create(link, &Self::target(&guard, &gmd), now, &mut rnd)?;
        circ.extend(&Self::target(&middle, &mmd), &mut rnd)?;
        circ.extend(&Self::target(&exit, &emd), &mut rnd)?;
        net.log("tor: circuit ready");
        let mut exit_ports: Vec<u16> = [80u16, 443].iter().copied().filter(|&p| emd.allows_port(p)).collect();
        if !exit_ports.contains(&port) {
            exit_ports.push(port);
        }
        if self.circuits.len() >= MAX_CIRCUITS {
            // make room: the circuit used longest ago goes
            if let Some(i) = (0..self.circuits.len()).min_by_key(|&i| self.circuits[i].used) {
                self.circuits.remove(i);
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.exit_name = exit.nick.clone();
        self.circuits.push(Circ { id, token: token.into(), circ, born: now, used: now, exit_ports, exit_name: exit.nick.clone() });
        Ok(())
    }

    fn circ_mut(&mut self, handle: u32) -> Option<&mut Circ> {
        let id = (handle >> 16) as u16;
        self.circuits.iter_mut().find(|c| c.id == id)
    }

    /// Open a stream to host:port on a circuit isolated by `token` (building one as needed).
    /// The returned handle names the circuit and the stream.
    pub fn open(&mut self, net: &mut dyn Net, host: &str, port: u16, token: &str) -> Result<u32, String> {
        let now = net.now();
        self.circuits.retain(|c| c.circ.dead.is_none());
        let fresh = |c: &Circ| c.token == token && c.exit_ports.contains(&port) && !(now > 0 && now > c.born + DIRTY_SECS);
        let i = match self.circuits.iter().position(fresh) {
            Some(i) => i,
            None => {
                let mut last = String::new();
                let mut built = false;
                for _ in 0..3 {
                    match self.build_circuit(net, port, token) {
                        Ok(()) => {
                            built = true;
                            break;
                        }
                        Err(e) => {
                            net.log(&alloc::format!("tor: circuit failed: {e}"));
                            last = e;
                        }
                    }
                }
                if !built {
                    return Err(alloc::format!("couldn't connect to the Tor network: {last}"));
                }
                self.circuits.len() - 1
            }
        };
        let c = &mut self.circuits[i];
        c.used = now;
        self.exit_name = c.exit_name.clone();
        match c.circ.begin(host, port) {
            Ok(sid) => Ok(handle(c.id, sid)),
            Err(e) => {
                if c.circ.dead.is_some() {
                    self.circuits.remove(i);
                }
                Err(e)
            }
        }
    }

    pub fn write(&mut self, stream: u32, data: &[u8]) -> Result<(), String> {
        self.circ_mut(stream).ok_or("Tor circuit closed")?.circ.write(stream as u16, data)
    }

    pub fn read(&mut self, stream: u32, buf: &mut [u8]) -> Result<usize, String> {
        let c = self.circ_mut(stream).ok_or("Tor circuit closed")?;
        let r = c.circ.read(stream as u16, buf);
        if r.is_err() && c.circ.dead.is_some() {
            let id = c.id;
            self.circuits.retain(|c| c.id != id);
        }
        r
    }

    pub fn close(&mut self, stream: u32) {
        if let Some(c) = self.circ_mut(stream) {
            c.circ.close(stream as u16);
        }
    }

    /// New streams for `token` get a fresh circuit (another exit relay); open streams keep
    /// theirs until they close.
    pub fn new_circuit(&mut self, token: &str) {
        for c in self.circuits.iter_mut().filter(|c| c.token == token) {
            c.born = 0;
            c.token = String::from("(retired)");
        }
    }

    /// Forget every circuit (new identity).
    pub fn new_identity(&mut self) {
        self.circuits.clear();
    }
}
