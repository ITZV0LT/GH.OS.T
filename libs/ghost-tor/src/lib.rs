//! ghost-tor: a compact Tor client core for GH.OS.T (no_std + alloc).
//!
//! It fetches and verifies the directory consensus (signed by a majority of the built-in
//! directory authorities), keeps persistent entry guards, builds 3-hop circuits with the ntor
//! handshake (checking the entry relay's Ed25519 identity), and carries TCP streams through them.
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
use circuit::{Chan, Circuit, HopTarget};
use dir::{AUTHORITIES, AuthCert, Consensus, Microdesc, Relay};

pub use circuit::HopTarget as Hop;

/// A TLS connection to a relay (any certificate accepted; Tor authenticates the relay itself).
pub trait Link {
    /// Send, or queue what the network can't take right now (never waits).
    fn send(&mut self, data: &[u8]) -> Result<(), String>;
    /// Read some bytes; `Some(0)` = closed, `None` = nothing has arrived (only if not `wait`).
    fn recv(&mut self, buf: &mut [u8], wait: bool) -> Result<Option<usize>, String>;
    /// Bytes queued by [`Link::send`] that haven't left yet.
    fn backlog(&self) -> usize {
        0
    }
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

/// Entry relays kept, in order of preference (the next is used when one doesn't answer).
const GUARDS: usize = 3;
/// Middle and exit relays kept ready: circuits are picked from these, so building one needs no
/// directory request (which would also tell an authority the path). At most 92 descriptors fit
/// in one request.
const POOL: usize = 44;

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

/// Up to `n` different relays, drawn by bandwidth.
fn draw<'a>(net: &mut dyn Net, cands: &[&'a Relay], n: usize, mut ok: impl FnMut(&Relay, &[&Relay]) -> bool) -> Vec<&'a Relay> {
    let mut out: Vec<&Relay> = Vec::new();
    for _ in 0..n * 4 {
        if out.len() >= n {
            break;
        }
        let Some(r) = weighted(net, cands) else { break };
        if !out.iter().any(|x| x.rsa_id == r.rsa_id) && ok(r, &out) {
            out.push(r);
        }
    }
    out
}

struct Known {
    relay: Relay,
    md: Microdesc,
}

impl Known {
    fn hop(&self) -> HopTarget {
        HopTarget { rsa_id: self.relay.rsa_id, ed_id: self.md.ed_id, ntor_key: self.md.ntor_key, ip: self.relay.ip, port: self.relay.or_port }
    }
}

/// The verified view of the Tor network, with the relays this client picked to use.
pub struct Directory {
    consensus: Consensus,
    guards: Vec<Known>,
    middles: Vec<Known>,
    exits: Vec<Known>,
}

/// A path for a new circuit.
pub struct Path {
    pub hops: [HopTarget; 3],
    pub names: [String; 3],
    /// Ports the exit allows (of the common ones and the one asked for).
    pub ports: Vec<u16>,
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

fn usable(r: &Relay) -> bool {
    use dir::*;
    r.flags & (F_RUNNING | F_VALID | F_FAST) == (F_RUNNING | F_VALID | F_FAST) && r.or_port != 0
}

/// Get a fresh, verified consensus (the saved one if it still is).
fn consensus(net: &mut dyn Net) -> Result<Consensus, String> {
    let now = net.now();
    // authority certificates (cached; they last months)
    let mut certs: Vec<AuthCert> = net.load("tor-certs").map(|d| dir::parse_certs(&String::from_utf8_lossy(&d), now)).unwrap_or_default();
    let order = authorities(net);
    if certs.len() < dir::MIN_SIGNATURES {
        for &a in &order {
            let (name, _, ip, port) = AUTHORITIES[a];
            net.log(&alloc::format!("tor: fetching authority certificates from {name}"));
            if let Ok(body) = net.http_get(ip, port, "/tor/keys/all") {
                let got = dir::parse_certs(&String::from_utf8_lossy(&body), now);
                if got.len() >= dir::MIN_SIGNATURES {
                    net.save("tor-certs", &body);
                    certs = got;
                    break;
                }
            }
        }
    }
    if certs.len() < dir::MIN_SIGNATURES {
        return Err("couldn't get the Tor directory authorities' certificates".into());
    }
    if let Some(d) = net.load("tor-consensus") {
        if let Ok(c) = Consensus::parse_and_verify(&String::from_utf8_lossy(&d), &certs, now) {
            if now == 0 || now < c.fresh_until + 3 * 3600 {
                net.log(&alloc::format!("tor: using cached consensus ({} relays)", c.relays.len()));
                return Ok(c);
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
        match Consensus::parse_and_verify(&String::from_utf8_lossy(&text), &certs, now) {
            Ok(c) => {
                net.log(&alloc::format!("tor: consensus verified ({} authority signatures, {} relays)", c.signatures, c.relays.len()));
                net.save("tor-consensus", &text);
                return Ok(c);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Fetch relays' microdescriptors. Only ones whose digest the signed consensus lists are
/// accepted (the raw text comes back too, for the cache).
fn microdescs(net: &mut dyn Net, relays: &[&Relay]) -> (Vec<Microdesc>, Vec<u8>) {
    let path = alloc::format!("/tor/micro/d/{}", relays.iter().map(|r| util::b64_nopad(&r.md_digest)).collect::<Vec<_>>().join("-"));
    for a in authorities(net).into_iter().take(5) {
        let (_, _, ip, port) = AUTHORITIES[a];
        if let Ok(body) = net.http_get(ip, port, &path) {
            let mut ok = dir::parse_microdescs(&String::from_utf8_lossy(&body));
            ok.retain(|m| relays.iter().any(|r| r.md_digest == m.digest));
            if ok.len() * 2 >= relays.len() {
                return (ok, body);
            }
        }
    }
    (Vec::new(), Vec::new())
}

fn known(relays: &[&Relay], mds: &[Microdesc]) -> Vec<Known> {
    relays.iter().filter_map(|r| mds.iter().find(|m| m.digest == r.md_digest).map(|m| Known { relay: (*r).clone(), md: m.clone() })).collect()
}

impl Directory {
    /// Load or download everything needed to build circuits.
    pub fn load(net: &mut dyn Net) -> Result<Directory, String> {
        use dir::*;
        let consensus = consensus(net)?;
        let all: Vec<&Relay> = consensus.relays.iter().filter(|r| usable(r)).collect();
        // entry relays stay the same across restarts
        let can_guard: Vec<&Relay> = all.iter().copied().filter(|r| r.flags & (F_GUARD | F_STABLE | F_V2DIR) == (F_GUARD | F_STABLE | F_V2DIR)).collect();
        let saved = net.load("tor-guard").unwrap_or_default();
        let mut guards: Vec<&Relay> = saved.chunks_exact(20).filter_map(|id| all.iter().copied().find(|r| r.rsa_id == id && r.flags & F_GUARD != 0)).take(GUARDS).collect();
        if guards.len() < GUARDS {
            let more = draw(net, &can_guard, GUARDS - guards.len(), |r, got| !got.iter().chain(&guards).any(|g| same_family(g, r)));
            guards.extend(more);
            let ids: Vec<u8> = guards.iter().flat_map(|g| g.rsa_id).collect();
            net.save("tor-guard", &ids);
        }
        if guards.is_empty() {
            return Err("no guard relays available".into());
        }
        let off = |r: &&&Relay| r.flags & F_BADEXIT == 0 && !guards.iter().any(|g| same_family(g, r));
        let can_exit: Vec<&Relay> = all.iter().filter(off).copied().filter(|r| r.flags & F_EXIT != 0 && r.flags & F_MIDDLEONLY == 0).collect();
        let can_middle: Vec<&Relay> = all.iter().filter(off).copied().collect();
        // the relays used last time, if enough of them are still listed with the same keys
        if let Some(text) = net.load("tor-relays") {
            let mds = parse_microdescs(&String::from_utf8_lossy(&text));
            let g = known(&guards, &mds);
            let mut k = known(&can_middle, &mds);
            let exits: Vec<Known> = known(&can_exit, &mds).into_iter().filter(|e| e.md.allows_port(443) && e.md.allows_port(80)).collect();
            k.retain(|m| !exits.iter().any(|e| e.relay.rsa_id == m.relay.rsa_id));
            if g.len() == guards.len() && exits.len() >= POOL / 2 && k.len() >= POOL / 2 {
                return Ok(Directory { guards: g, middles: k, exits, consensus });
            }
        }
        let exits = draw(net, &can_exit, POOL, |_, _| true);
        let middles = draw(net, &can_middle, POOL, |r, _| !exits.iter().any(|e| e.rsa_id == r.rsa_id));
        let want: Vec<&Relay> = guards.iter().chain(&exits).chain(&middles).copied().collect();
        net.log(&alloc::format!("tor: fetching descriptors for {} relays", want.len()));
        let (mds, text) = microdescs(net, &want);
        let d = Directory {
            guards: known(&guards, &mds),
            middles: known(&middles, &mds),
            exits: known(&exits, &mds).into_iter().filter(|e| e.md.allows_port(443) && e.md.allows_port(80)).collect(),
            consensus,
        };
        if d.guards.is_empty() || d.exits.is_empty() || d.middles.is_empty() {
            return Err("couldn't get the relays' descriptors".into());
        }
        net.save("tor-relays", &text);
        Ok(d)
    }

    pub fn relay_count(&self) -> usize {
        self.consensus.relays.len()
    }

    /// Time for a new one ([`Directory::load`])?
    pub fn stale(&self, now: u64) -> bool {
        now != 0 && now >= self.consensus.fresh_until + 3 * 3600
    }

    pub fn guard_count(&self) -> usize {
        self.guards.len()
    }

    /// Pick a path whose exit allows `port`, entering through guard number `guard`.
    pub fn path(&self, net: &mut dyn Net, port: u16, guard: usize) -> Result<Path, String> {
        use dir::*;
        let g = &self.guards[guard % self.guards.len()];
        let mut b = [0u8; 8];
        net.random(&mut b);
        let (r1, r2) = (u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize, u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as usize);
        let extra;
        let fits: Vec<&Known> = self.exits.iter().filter(|e| e.md.allows_port(port)).collect();
        let exit = if !fits.is_empty() {
            fits[r1 % fits.len()]
        } else {
            // an unusual port: ask about more exit relays
            let can: Vec<&Relay> = self.consensus.relays.iter().filter(|r| usable(r) && r.flags & F_EXIT != 0 && r.flags & (F_BADEXIT | F_MIDDLEONLY) == 0 && !same_family(r, &g.relay)).collect();
            let some = draw(net, &can, POOL, |_, _| true);
            let (mds, _) = microdescs(net, &some);
            extra = known(&some, &mds).into_iter().find(|e| e.md.allows_port(port)).ok_or("no exit relay allows this port right now")?;
            &extra
        };
        let mids: Vec<&Known> = self.middles.iter().filter(|m| !same_family(&m.relay, &exit.relay) && !same_family(&m.relay, &g.relay)).collect();
        if mids.is_empty() {
            return Err("no middle relays".into());
        }
        let middle = mids[r2 % mids.len()];
        let mut ports: Vec<u16> = [80u16, 443].iter().copied().filter(|&p| exit.md.allows_port(p)).collect();
        if !ports.contains(&port) {
            ports.push(port);
        }
        Ok(Path { hops: [g.hop(), middle.hop(), exit.hop()], names: [g.relay.nick.clone(), middle.relay.nick.clone(), exit.relay.nick.clone()], ports })
    }
}

/// Circuits kept at once (unused ones go first when another is needed).
const MAX_CIRCUITS: usize = 24;
/// New streams use a circuit for at most this long after its first (Tor's MaxCircuitDirtiness).
const DIRTY_SECS: u64 = 600;

/// One circuit and what it's for.
struct Circ {
    id: u16,
    chan: u16,
    /// Whose streams it carries; None: built ahead, not used yet.
    token: Option<String>,
    circ: Circuit,
    /// When it was launched, and first used.
    born: u64,
    since: u64,
    ports: Vec<u16>,
    exit: String,
}

struct Link1 {
    id: u16,
    /// When something last arrived over it.
    heard: u64,
    /// The entry relay's identity.
    guard: [u8; 20],
    chan: Chan,
}

/// The state of the best circuit for a token and port.
pub enum Have {
    Nothing,
    Building,
    Ready(u16),
}

/// All links, circuits and streams. Nothing here waits: call [`Client::poll`] while waiting for
/// something, and look again.
#[derive(Default)]
pub struct Client {
    links: Vec<Link1>,
    circs: Vec<Circ>,
    next_id: u16,
}

/// A stream handle: the circuit's id and the stream's id on it.
fn handle(circ: u16, stream: u16) -> u32 {
    (circ as u32) << 16 | stream as u32
}

impl Client {
    pub fn new() -> Client {
        Client::default()
    }

    fn new_id(&mut self) -> u16 {
        loop {
            self.next_id = self.next_id.wrapping_add(1).max(1);
            if !self.circs.iter().any(|c| c.id == self.next_id) && !self.links.iter().any(|l| l.id == self.next_id) {
                return self.next_id;
            }
        }
    }

    /// Whether a working link to this entry relay is up.
    pub fn linked(&self, guard: &HopTarget) -> bool {
        self.links.iter().any(|l| l.guard == guard.rsa_id && l.chan.dead.is_none())
    }

    /// Take over a link opened (and authenticated) with [`Chan::open`].
    pub fn add_link(&mut self, guard: &HopTarget, chan: Chan, now: u64) {
        let id = self.new_id();
        self.links.push(Link1 { id, heard: now, guard: guard.rsa_id, chan });
    }

    /// Seconds since anything arrived over the link that circuit `circ` uses.
    pub fn quiet_secs(&self, circ: u16, now: u64) -> u64 {
        let link = self.circs.iter().find(|c| c.id == circ).and_then(|c| self.links.iter().find(|l| l.id == c.chan));
        link.map_or(0, |l| now.saturating_sub(l.heard))
    }

    /// Handle everything that has arrived (at time `now`). True if something did.
    pub fn poll(&mut self, now: u64) -> bool {
        let mut any = false;
        for l in self.links.iter_mut() {
            // (bounded, so one busy download can't hold up everything else)
            for _ in 0..256 {
                let Some((cid, cmd, p)) = l.chan.poll() else { break };
                any = true;
                l.heard = now;
                if let Some(c) = self.circs.iter_mut().find(|c| c.chan == l.id && c.circ.id == cid) {
                    c.circ.on_cell(&mut l.chan, cmd, p);
                }
            }
            l.chan.flush();
            if let Some(why) = &l.chan.dead {
                for c in self.circs.iter_mut().filter(|c| c.chan == l.id && c.circ.dead.is_none()) {
                    c.circ.dead = Some(why.clone());
                }
            }
        }
        any
    }

    /// Forget links and circuits that are finished with.
    pub fn tidy(&mut self, now: u64) {
        for i in 0..self.circs.len() {
            let c = &self.circs[i];
            let worn = c.token.is_some() && now > 0 && now > c.since + DIRTY_SECS || c.token.is_none() && now > 0 && now > c.born + 6 * DIRTY_SECS;
            if c.circ.dead.is_none() && c.circ.streams.is_empty() && (worn || c.token.as_deref() == Some(RETIRED)) {
                self.kill(i, "no longer needed");
            }
        }
        self.circs.retain(|c| c.circ.dead.is_none() || !c.circ.streams.is_empty());
        let circs = &self.circs;
        self.links.retain(|l| l.chan.dead.is_none() || circs.iter().any(|c| c.chan == l.id));
    }

    fn kill(&mut self, i: usize, why: &str) {
        let c = &mut self.circs[i];
        if let Some(l) = self.links.iter_mut().find(|l| l.id == c.chan) {
            c.circ.kill(&mut l.chan, why.into());
        }
        c.circ.dead.get_or_insert_with(|| why.into());
    }

    /// Start building a circuit along `path` for `token` (None: ahead of need). The link to its
    /// entry relay must be up.
    pub fn launch(&mut self, path: Path, token: Option<&str>, now: u64, rand: &mut dyn FnMut(&mut [u8])) -> Result<u16, String> {
        if self.circs.len() >= MAX_CIRCUITS {
            // make room: the oldest one without open streams goes
            if let Some(i) = (0..self.circs.len()).filter(|&i| self.circs[i].circ.streams.is_empty()).min_by_key(|&i| self.circs[i].since.max(self.circs[i].born)) {
                self.kill(i, "too many circuits");
                self.circs.remove(i);
            }
        }
        let id = self.new_id();
        let l = self.links.iter_mut().find(|l| l.guard == path.hops[0].rsa_id && l.chan.dead.is_none()).ok_or("not connected to the entry relay")?;
        let circ = Circuit::launch(&mut l.chan, &path.hops, rand);
        let [_, _, exit] = path.names;
        self.circs.push(Circ { id, chan: l.id, token: token.map(Into::into), circ, born: now, since: now, ports: path.ports, exit });
        Ok(id)
    }

    /// What there is for `token` and `port`. A circuit built ahead is taken into use for it.
    pub fn have(&mut self, now: u64, port: u16, token: &str) -> Have {
        let fits = |c: &Circ| c.circ.dead.is_none() && c.ports.contains(&port);
        let mine = |c: &Circ| c.token.as_deref() == Some(token) && !(now > 0 && now > c.since + DIRTY_SECS);
        if let Some(c) = self.circs.iter().find(|c| fits(c) && mine(c) && c.circ.ready()) {
            return Have::Ready(c.id);
        }
        // (the one built ahead that is furthest along)
        if !self.circs.iter().any(|c| fits(c) && mine(c)) {
            let spare = self.circs.iter_mut().filter(|c| fits(c) && c.token.is_none()).max_by_key(|c| c.circ.ready());
            let Some(c) = spare else { return Have::Nothing };
            c.token = Some(token.into());
            c.since = now;
            if c.circ.ready() {
                return Have::Ready(c.id);
            }
        }
        Have::Building
    }

    /// Circuits built or being built ahead of need.
    pub fn spares(&self) -> usize {
        self.circs.iter().filter(|c| c.token.is_none() && c.circ.dead.is_none()).count()
    }

    /// Circuits still being built that were launched before `t` have taken too long.
    pub fn give_up_before(&mut self, t: u64) {
        for i in 0..self.circs.len() {
            let c = &self.circs[i];
            if c.circ.dead.is_none() && !c.circ.ready() && c.born < t {
                self.kill(i, "building the circuit took too long");
            }
        }
    }

    /// Why a circuit died (None: it's fine).
    pub fn failure(&self, circ: u16) -> Option<String> {
        match self.circs.iter().find(|c| c.id == circ) {
            Some(c) => c.circ.dead.clone(),
            None => Some("the circuit is gone".into()),
        }
    }

    /// The name of the exit relay `token`'s streams go through.
    pub fn exit_name(&self, token: &str) -> Option<&str> {
        self.circs.iter().rev().find(|c| c.token.as_deref() == Some(token)).map(|c| c.exit.as_str())
    }

    fn at(&mut self, circ: u16) -> Result<(&mut Circ, &mut Chan), String> {
        let c = self.circs.iter_mut().find(|c| c.id == circ).ok_or("the Tor circuit is gone")?;
        let l = self.links.iter_mut().find(|l| l.id == c.chan).ok_or("the Tor link is gone")?;
        Ok((c, &mut l.chan))
    }

    /// Open a stream to host:port on circuit `circ`. Data can be written at once.
    pub fn begin(&mut self, circ: u16, host: &str, port: u16) -> Result<u32, String> {
        let (c, ch) = self.at(circ)?;
        let sid = c.circ.begin(ch, host, port);
        Ok(handle(circ, sid))
    }

    /// Has the other end of the stream answered (or the stream failed)?
    pub fn answered(&mut self, stream: u32) -> bool {
        match self.circs.iter().find(|c| c.id == (stream >> 16) as u16) {
            Some(c) => c.circ.dead.is_some() || c.circ.streams.get(&(stream as u16)).is_none_or(|s| s.connected || s.ended.is_some()),
            None => true,
        }
    }

    /// Whether the stream can still be used in both directions, with nothing left unread.
    pub fn alive(&self, stream: u32) -> bool {
        self.circs.iter().find(|c| c.id == (stream >> 16) as u16).is_some_and(|c| c.circ.dead.is_none() && c.circ.streams.get(&(stream as u16)).is_some_and(|s| s.idle()))
    }

    /// Send what fits; returns how many bytes were taken (0: poll and try again).
    pub fn write(&mut self, stream: u32, data: &[u8]) -> Result<usize, String> {
        let (c, ch) = self.at((stream >> 16) as u16)?;
        if let Some(why) = &c.circ.dead {
            return Err(why.clone());
        }
        c.circ.write(ch, stream as u16, data)
    }

    /// Data that arrived for the stream: None = nothing yet, 0 = it ended.
    pub fn read(&mut self, stream: u32, buf: &mut [u8]) -> Result<Option<usize>, String> {
        let (c, ch) = self.at((stream >> 16) as u16)?;
        match c.circ.read(ch, stream as u16, buf)? {
            None if c.circ.dead.is_some() => Err(c.circ.dead.clone().unwrap_or_default()),
            r => Ok(r),
        }
    }

    pub fn close(&mut self, stream: u32) {
        if let Ok((c, ch)) = self.at((stream >> 16) as u16) {
            c.circ.close(ch, stream as u16);
        }
    }

    /// The circuit behind a stream doesn't answer any more: drop it with its link, so the next
    /// attempt starts from a new connection.
    pub fn drop_link(&mut self, stream: u32, now: u64) {
        if let Ok((_, ch)) = self.at((stream >> 16) as u16) {
            ch.dead.get_or_insert_with(|| "the entry relay stopped answering".into());
            self.poll(now);
        }
    }

    /// New streams for `token` get a fresh circuit (another exit relay); open streams keep
    /// theirs until they close.
    pub fn new_circuit(&mut self, token: &str) {
        self.retire(|t| t == token);
    }

    /// The same for every token `gone` picks.
    pub fn retire(&mut self, gone: impl Fn(&str) -> bool) {
        for c in self.circs.iter_mut().filter(|c| c.token.as_deref().is_some_and(&gone)) {
            c.token = Some(RETIRED.into());
        }
    }

    /// Forget every circuit, used or not (new identity). Open streams end.
    pub fn new_identity(&mut self) {
        for i in 0..self.circs.len() {
            self.kill(i, "you asked for a new identity");
        }
        self.circs.clear();
    }
}

/// The token of circuits that take no new streams.
const RETIRED: &str = "(retired)";
