//! WPA3-Personal: SAE (Simultaneous Authentication of Equals, "Dragonfly") over NIST P-256
//! (group 19), with the hunting-and-pecking password element (IEEE 802.11-2020 12.4).

use super::crypto::{hmac_sha256, kdf_sha256};
use super::ieee80211::Mac;
use alloc::vec::Vec;
use p256::elliptic_curve::ops::Reduce;
use p256::elliptic_curve::sec1::{EncodedPoint, FromEncodedPoint, ToEncodedPoint};
use p256::elliptic_curve::PrimeField;
use p256::{AffinePoint, FieldBytes, NistP256, ProjectivePoint, Scalar, U256};

pub const GROUP: u16 = 19;
/// P-256 field prime, big-endian.
const P: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

pub struct Sae {
    pwe: ProjectivePoint,
    rand: Scalar,
    pub scalar: Scalar,
    pub element: AffinePoint,
    peer_scalar: Option<Scalar>,
    peer_element: Option<AffinePoint>,
    kck: [u8; 32],
    pub pmk: [u8; 32],
    pub pmkid: [u8; 16],
    pub send_confirm: u16,
    pub token: Option<Vec<u8>>,
}

fn point_bytes(p: &AffinePoint) -> Vec<u8> {
    let e = p.to_encoded_point(false);
    let mut v = Vec::with_capacity(64);
    v.extend_from_slice(e.x().unwrap());
    v.extend_from_slice(e.y().unwrap());
    v
}

fn scalar_bytes(s: &Scalar) -> [u8; 32] {
    s.to_repr().into()
}

fn random_scalar() -> Scalar {
    loop {
        let mut b = [0u8; 32];
        crate::net::rng::fill(&mut b);
        let s = <Scalar as Reduce<U256>>::reduce_bytes(&FieldBytes::from(b));
        // must be in [2, r-1]
        if s != Scalar::ZERO && s != Scalar::ONE {
            return s;
        }
    }
}

/// Hunting and pecking: derive the password element from the password and both MAC addresses.
fn password_element(password: &[u8], a: &Mac, b: &Mac) -> Option<ProjectivePoint> {
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    let mut key = [0u8; 12];
    key[..6].copy_from_slice(hi);
    key[6..].copy_from_slice(lo);
    let mut found: Option<AffinePoint> = None;
    // Always run all 40 rounds so the time taken doesn't depend on the password.
    for counter in 1u8..=40 {
        let seed = hmac_sha256(&key, &[password, &[counter]]);
        let value = kdf_sha256(&seed, b"SAE Hunting and Pecking", &P, 256);
        if value.as_slice() >= &P[..] {
            continue;
        }
        let mut comp = [0u8; 33];
        comp[0] = 0x02 | (seed[31] & 1);
        comp[1..].copy_from_slice(&value);
        let pt = EncodedPoint::<NistP256>::from_bytes(comp).ok().and_then(|e| Option::<AffinePoint>::from(AffinePoint::from_encoded_point(&e)));
        if found.is_none() {
            found = pt;
        }
    }
    found.map(ProjectivePoint::from)
}

impl Sae {
    /// Build our commit (scalar + element).
    pub fn new(password: &str, own: &Mac, peer: &Mac) -> Option<Sae> {
        let pwe = password_element(password.as_bytes(), own, peer)?;
        loop {
            let rand = random_scalar();
            let mask = random_scalar();
            let scalar = rand + mask;
            if scalar == Scalar::ZERO || scalar == Scalar::ONE {
                continue;
            }
            let element = (-(pwe * mask)).to_affine();
            return Some(Sae { pwe, rand, scalar, element, peer_scalar: None, peer_element: None, kck: [0; 32], pmk: [0; 32], pmkid: [0; 16], send_confirm: 1, token: None });
        }
    }

    /// Body of the SAE commit authentication frame.
    pub fn commit_body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(100);
        b.extend_from_slice(&GROUP.to_le_bytes());
        if let Some(t) = &self.token {
            b.extend_from_slice(t);
        }
        b.extend_from_slice(&scalar_bytes(&self.scalar));
        b.extend_from_slice(&point_bytes(&self.element));
        b
    }

    /// Process the peer's commit; derives KCK and PMK.
    pub fn process_commit(&mut self, body: &[u8]) -> Result<(), &'static str> {
        if body.len() < 98 {
            return Err("short SAE commit");
        }
        if u16::from_le_bytes([body[0], body[1]]) != GROUP {
            return Err("unsupported SAE group");
        }
        let sb: [u8; 32] = body[2..34].try_into().unwrap();
        let ps = Option::<Scalar>::from(Scalar::from_repr(sb.into())).ok_or("bad peer scalar")?;
        if ps == Scalar::ZERO || ps == Scalar::ONE {
            return Err("bad peer scalar");
        }
        let mut unc = [0u8; 65];
        unc[0] = 4;
        unc[1..].copy_from_slice(&body[34..98]);
        let pe = EncodedPoint::<NistP256>::from_bytes(unc).ok().and_then(|e| Option::<AffinePoint>::from(AffinePoint::from_encoded_point(&e))).ok_or("bad peer element")?;
        if ps == self.scalar && point_bytes(&pe) == point_bytes(&self.element) {
            return Err("reflected SAE commit");
        }
        let k = ((self.pwe * ps + ProjectivePoint::from(pe)) * self.rand).to_affine();
        if bool::from(k.is_identity()) {
            return Err("SAE key is the identity");
        }
        let kx = k.to_encoded_point(false);
        let keyseed = hmac_sha256(&[0u8; 32], &[kx.x().unwrap()]);
        let sum = scalar_bytes(&(self.scalar + ps));
        let kp = kdf_sha256(&keyseed, b"SAE KCK and PMK", &sum, 512);
        self.kck.copy_from_slice(&kp[..32]);
        self.pmk.copy_from_slice(&kp[32..64]);
        self.pmkid.copy_from_slice(&sum[..16]);
        self.peer_scalar = Some(ps);
        self.peer_element = Some(pe);
        Ok(())
    }

    fn confirm_value(&self, send_confirm: u16, s1: &Scalar, e1: &AffinePoint, s2: &Scalar, e2: &AffinePoint) -> [u8; 32] {
        hmac_sha256(&self.kck, &[&send_confirm.to_le_bytes(), &scalar_bytes(s1), &point_bytes(e1), &scalar_bytes(s2), &point_bytes(e2)])
    }

    /// Body of our SAE confirm frame.
    pub fn confirm_body(&self) -> Vec<u8> {
        let (ps, pe) = (self.peer_scalar.unwrap(), self.peer_element.unwrap());
        let c = self.confirm_value(self.send_confirm, &self.scalar, &self.element, &ps, &pe);
        let mut b = self.send_confirm.to_le_bytes().to_vec();
        b.extend_from_slice(&c);
        b
    }

    /// Check the peer's confirm. On success `pmk` / `pmkid` are ready.
    pub fn verify_confirm(&self, body: &[u8]) -> bool {
        if body.len() < 34 {
            return false;
        }
        let (Some(ps), Some(pe)) = (self.peer_scalar, self.peer_element) else { return false };
        let sc = u16::from_le_bytes([body[0], body[1]]);
        let want = self.confirm_value(sc, &ps, &pe, &self.scalar, &self.element);
        super::crypto::ct_eq(&want, &body[2..34])
    }
}
