//! Tor directory: authority key certificates, the microdescriptor consensus (signature-checked
//! against the directory authorities built in here) and microdescriptors.

use crate::util::{b64, hex, parse_time, pem_after, unhex};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::{Pkcs1v15Sign, RsaPublicKey};
use sha1::Sha1;
use sha2::{Digest, Sha256};

/// The directory authorities (name, v3 identity fingerprint, IP, DirPort), from Tor's
/// src/app/config/auth_dirs.inc.
pub const AUTHORITIES: &[(&str, &str, [u8; 4], u16)] = &[
    ("moria1", "F533C81CEF0BC0267857C99B2F471ADF249FA232", [128, 31, 0, 39], 9231),
    ("tor26", "2F3DF9CA0E5D36F2685A2DA67184EB8DCB8CBA8C", [217, 196, 147, 77], 80),
    ("dizum", "E8A9C45EDE6D711294FADF8E7951F4DE6CA56B58", [45, 66, 35, 11], 80),
    ("gabelmoo", "ED03BB616EB2F60BEC80151114BB25CEF515B226", [131, 188, 40, 189], 80),
    ("dannenberg", "0232AF901C31A04EE9848595AF9BB7620D4C5B2E", [193, 23, 244, 244], 80),
    ("maatuska", "49015F787433103580E3B66A1707A00E60F2D15B", [91, 223, 231, 13], 443),
    ("longclaw", "23D15D965BC35114467363C165C4F724B64B4F66", [199, 58, 81, 140], 80),
    ("faravahar", "70849B868D606BAECFB6128C5E3D782029AA394F", [216, 218, 219, 41], 80),
    ("sekhmet", "E30CF7B3DFA63FBDC5FC9E46EC75C543AB6D7403", [204, 13, 164, 118], 80),
];

/// Signatures needed from distinct authorities (a majority of the 9).
pub const MIN_SIGNATURES: usize = 5;

pub struct AuthCert {
    pub identity: [u8; 20],
    pub signing_digest: [u8; 20],
    pub signing_key: RsaPublicKey,
    pub expires: u64,
}

fn sha1(d: &[u8]) -> [u8; 20] {
    Sha1::digest(d).into()
}

fn rsa_verify(key: &RsaPublicKey, digest: &[u8], sig: &[u8]) -> bool {
    key.verify(Pkcs1v15Sign::new_unprefixed(), digest, sig).is_ok()
}

/// Parse and verify authority key certificates (GET /tor/keys/all). Only certificates of the
/// built-in authorities, correctly signed by their identity key, are returned.
pub fn parse_certs(text: &str, now: u64) -> Vec<AuthCert> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("dir-key-certificate-version") {
        let doc = &rest[start..];
        let next = doc[10..].find("dir-key-certificate-version").map(|i| i + 10).unwrap_or(doc.len());
        let cert = &doc[..next];
        rest = &doc[next..];
        let field = |k: &str| cert.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_string()));
        let Some(fp) = field("fingerprint ").and_then(|f| unhex(&f)) else { continue };
        if !AUTHORITIES.iter().any(|a| unhex(a.1).as_deref() == Some(&fp[..])) {
            continue;
        }
        let expires = field("dir-key-expires ").and_then(|t| parse_time(&t)).unwrap_or(0);
        if now > 0 && expires < now {
            continue;
        }
        let key_der = |name: &str| -> Option<Vec<u8>> {
            let at = cert.find(name)?;
            pem_after(cert, at).map(|(b, _)| b64(b))
        };
        let (Some(id_der), Some(sk_der)) = (key_der("dir-identity-key"), key_der("dir-signing-key")) else { continue };
        if sha1(&id_der)[..] != fp[..] {
            continue;
        }
        let (Ok(id_key), Ok(signing_key)) = (RsaPublicKey::from_pkcs1_der(&id_der), RsaPublicKey::from_pkcs1_der(&sk_der)) else { continue };
        // the certificate is signed by the identity key over everything up to and including
        // "dir-key-certification\n"
        let Some(cpos) = cert.find("dir-key-certification\n") else { continue };
        let signed = &cert[..cpos + "dir-key-certification\n".len()];
        let Some((sig_b64, _)) = pem_after(cert, cpos) else { continue };
        if !rsa_verify(&id_key, &sha1(signed.as_bytes()), &b64(sig_b64)) {
            continue;
        }
        let mut identity = [0u8; 20];
        identity.copy_from_slice(&fp);
        out.push(AuthCert { identity, signing_digest: sha1(&sk_der), signing_key, expires });
    }
    out
}

pub const F_EXIT: u16 = 1;
pub const F_FAST: u16 = 2;
pub const F_GUARD: u16 = 4;
pub const F_RUNNING: u16 = 8;
pub const F_STABLE: u16 = 16;
pub const F_VALID: u16 = 32;
pub const F_BADEXIT: u16 = 64;
pub const F_V2DIR: u16 = 128;
pub const F_MIDDLEONLY: u16 = 256;

#[derive(Clone, Debug)]
pub struct Relay {
    pub nick: String,
    pub rsa_id: [u8; 20],
    pub ip: [u8; 4],
    pub or_port: u16,
    pub md_digest: [u8; 32],
    pub flags: u16,
    pub bandwidth: u32,
}

pub struct Consensus {
    pub valid_after: u64,
    pub fresh_until: u64,
    pub valid_until: u64,
    pub relays: Vec<Relay>,
    pub signatures: usize,
}

impl Consensus {
    /// Parse a microdescriptor consensus and check its signatures against `certs`.
    /// `now` = 0 skips the freshness check (unknown clock).
    pub fn parse_and_verify(text: &str, certs: &[AuthCert], now: u64) -> Result<Consensus, String> {
        if !text.starts_with("network-status-version 3 microdesc") {
            return Err("not a microdescriptor consensus".into());
        }
        let first_sig = text.find("\ndirectory-signature ").ok_or("the consensus has no signatures")? + 1;
        let signed = &text[..first_sig + "directory-signature ".len()];
        let digest: [u8; 32] = Sha256::digest(signed.as_bytes()).into();
        let mut good: Vec<[u8; 20]> = Vec::new();
        let mut pos = first_sig;
        while let Some(i) = text[pos..].find("directory-signature ") {
            let line_start = pos + i;
            let line_end = text[line_start..].find('\n').map(|e| line_start + e).unwrap_or(text.len());
            let parts: Vec<&str> = text[line_start..line_end].split_whitespace().collect();
            let (alg, id, skd) = match parts.len() {
                4 => (parts[1], parts[2], parts[3]),
                3 => ("sha1", parts[1], parts[2]),
                _ => ("", "", ""),
            };
            let Some((sig_b64, after)) = pem_after(text, line_end) else { break };
            pos = after;
            if alg != "sha256" {
                continue;
            }
            let (Some(id), Some(skd)) = (unhex(id), unhex(skd)) else { continue };
            if let Some(c) = certs.iter().find(|c| c.identity[..] == id[..] && c.signing_digest[..] == skd[..]) {
                if !good.contains(&c.identity) && rsa_verify(&c.signing_key, &digest, &b64(sig_b64)) {
                    good.push(c.identity);
                }
            }
        }
        if good.len() < MIN_SIGNATURES {
            return Err(alloc::format!("the consensus has only {} valid authority signatures (need {MIN_SIGNATURES})", good.len()));
        }
        let header = |k: &str| text.lines().find_map(|l| l.strip_prefix(k).and_then(|v| parse_time(v)));
        let valid_after = header("valid-after ").unwrap_or(0);
        let fresh_until = header("fresh-until ").unwrap_or(0);
        let valid_until = header("valid-until ").unwrap_or(0);
        if now > 0 && (now + 3600 < valid_after || now > valid_until + 3600 * 24) {
            return Err("the consensus is out of date (or the clock is wrong)".into());
        }
        // relays
        let mut relays = Vec::new();
        let mut cur: Option<Relay> = None;
        for line in text[..first_sig].lines() {
            let mut w = line.split_whitespace();
            match w.next() {
                Some("r") => {
                    if let Some(r) = cur.take() {
                        relays.push(r);
                    }
                    let f: Vec<&str> = w.collect();
                    if f.len() < 7 {
                        continue;
                    }
                    let id = b64(f[1]);
                    let ip: Vec<u8> = f[4].split('.').filter_map(|x| x.parse().ok()).collect();
                    if id.len() != 20 || ip.len() != 4 {
                        continue;
                    }
                    let mut rsa_id = [0; 20];
                    rsa_id.copy_from_slice(&id);
                    cur = Some(Relay { nick: f[0].into(), rsa_id, ip: [ip[0], ip[1], ip[2], ip[3]], or_port: f[5].parse().unwrap_or(0), md_digest: [0; 32], flags: 0, bandwidth: 0 });
                }
                Some("m") => {
                    if let (Some(r), Some(d)) = (cur.as_mut(), w.next()) {
                        let d = b64(d);
                        if d.len() == 32 {
                            r.md_digest.copy_from_slice(&d);
                        }
                    }
                }
                Some("s") => {
                    if let Some(r) = cur.as_mut() {
                        for f in w {
                            r.flags |= match f {
                                "Exit" => F_EXIT,
                                "Fast" => F_FAST,
                                "Guard" => F_GUARD,
                                "Running" => F_RUNNING,
                                "Stable" => F_STABLE,
                                "Valid" => F_VALID,
                                "BadExit" => F_BADEXIT,
                                "V2Dir" => F_V2DIR,
                                "MiddleOnly" => F_MIDDLEONLY,
                                _ => 0,
                            };
                        }
                    }
                }
                Some("w") => {
                    if let Some(r) = cur.as_mut() {
                        for kv in w {
                            if let Some(b) = kv.strip_prefix("Bandwidth=") {
                                r.bandwidth = b.parse().unwrap_or(0);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(r) = cur.take() {
            relays.push(r);
        }
        Ok(Consensus { valid_after, fresh_until, valid_until, relays, signatures: good.len() })
    }
}

/// A relay's microdescriptor: the keys needed to build circuits through it, and its exit policy.
#[derive(Clone, Debug)]
pub struct Microdesc {
    pub digest: [u8; 32],
    pub ntor_key: [u8; 32],
    pub ed_id: Option<[u8; 32]>,
    /// (accept?, port ranges)
    pub policy: Option<(bool, Vec<(u16, u16)>)>,
}

impl Microdesc {
    pub fn allows_port(&self, port: u16) -> bool {
        match &self.policy {
            None => false,
            Some((accept, ranges)) => {
                let hit = ranges.iter().any(|&(a, b)| port >= a && port <= b);
                hit == *accept
            }
        }
    }
}

/// Parse a batch of microdescriptors (each starts with "onion-key").
pub fn parse_microdescs(text: &str) -> Vec<Microdesc> {
    let mut out = Vec::new();
    let starts: Vec<usize> = text.match_indices("onion-key").filter(|(i, _)| *i == 0 || text.as_bytes()[i - 1] == b'\n').map(|(i, _)| i).collect();
    for (k, &s) in starts.iter().enumerate() {
        let e = starts.get(k + 1).copied().unwrap_or(text.len());
        let md = &text[s..e];
        let digest: [u8; 32] = Sha256::digest(md.as_bytes()).into();
        let mut m = Microdesc { digest, ntor_key: [0; 32], ed_id: None, policy: None };
        for line in md.lines() {
            if let Some(k) = line.strip_prefix("ntor-onion-key ") {
                let d = b64(k);
                if d.len() == 32 {
                    m.ntor_key.copy_from_slice(&d);
                }
            } else if let Some(id) = line.strip_prefix("id ed25519 ") {
                let d = b64(id);
                if d.len() == 32 {
                    let mut a = [0; 32];
                    a.copy_from_slice(&d);
                    m.ed_id = Some(a);
                }
            } else if let Some(p) = line.strip_prefix("p ") {
                let (kind, ports) = p.split_once(' ').unwrap_or((p, ""));
                let ranges = ports
                    .split(',')
                    .filter_map(|r| {
                        let (a, b) = r.split_once('-').unwrap_or((r, r));
                        Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
                    })
                    .collect();
                m.policy = Some((kind == "accept", ranges));
            }
        }
        if m.ntor_key != [0; 32] {
            out.push(m);
        }
    }
    out
}

/// Readable relay fingerprint.
pub fn fingerprint(r: &Relay) -> String {
    hex(&r.rsa_id)
}
