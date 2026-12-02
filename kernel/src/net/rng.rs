//! Random numbers for TCP sequence numbers, ports and TLS key exchange.
//!
//! Seeded from RDRAND/RDSEED when the CPU has them, mixed with TSC timing jitter, and stretched
//! with SHA-256 in counter mode.

use core::arch::asm;
use sha2::{Digest, Sha256};
use spin::Mutex;

struct State {
    key: [u8; 32],
    counter: u64,
    seeded: bool,
}

static STATE: Mutex<State> = Mutex::new(State { key: [0; 32], counter: 0, seeded: false });

fn has_rdrand() -> bool {
    core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0
}

fn rdrand() -> Option<u64> {
    for _ in 0..10 {
        let v: u64;
        let ok: u8;
        unsafe { asm!("rdrand {v}", "setc {ok}", v = out(reg) v, ok = out(reg_byte) ok, options(nomem, nostack)) };
        if ok != 0 {
            return Some(v);
        }
    }
    None
}

fn seed(s: &mut State) {
    let mut h = Sha256::new();
    if has_rdrand() {
        for _ in 0..8 {
            if let Some(v) = rdrand() {
                h.update(v.to_le_bytes());
            }
        }
    }
    // Timing jitter: the low bits of the TSC around memory accesses vary run to run.
    let mut x = 0u64;
    for i in 0..256u64 {
        let t0 = crate::arch::rdtsc();
        x = x.wrapping_mul(6364136223846793005).wrapping_add(i ^ t0);
        let t1 = crate::arch::rdtsc();
        h.update((t1.wrapping_sub(t0) ^ x).to_le_bytes());
    }
    h.update(crate::time::uptime_ms().to_le_bytes());
    s.key.copy_from_slice(&h.finalize());
    s.seeded = true;
}

pub fn fill(out: &mut [u8]) {
    let mut s = STATE.lock();
    if !s.seeded {
        seed(&mut s);
    }
    for chunk in out.chunks_mut(32) {
        let mut h = Sha256::new();
        h.update(s.key);
        h.update(s.counter.to_le_bytes());
        h.update(crate::arch::rdtsc().to_le_bytes());
        s.counter += 1;
        let block = h.finalize();
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
    // ratchet the key forward so earlier output can't be recomputed
    let mut h = Sha256::new();
    h.update(s.key);
    h.update(b"ratchet");
    s.key.copy_from_slice(&h.finalize());
}

pub fn u64() -> u64 {
    let mut b = [0u8; 8];
    fill(&mut b);
    u64::from_le_bytes(b)
}

/// A `rand_core` 0.6 RNG for embedded-tls.
pub struct Rng;

impl rand_core::RngCore for Rng {
    fn next_u32(&mut self) -> u32 {
        u64() as u32
    }
    fn next_u64(&mut self) -> u64 {
        u64()
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        fill(dest)
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        fill(dest);
        Ok(())
    }
}

impl rand_core::CryptoRng for Rng {}
