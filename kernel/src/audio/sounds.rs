//! GH.OS.T's system sounds, synthesized the first time they're needed (no sound files).
//! Soft bell-like tones: a few sine partials with a quick attack and an exponential decay.

use super::{Clip, RATE};
use alloc::sync::Arc;
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sys {
    Startup,
    Notify,
    Error,
    PlugIn,
    PlugOut,
    /// The little tick when the volume changes.
    Volume,
}

const ALL: usize = 6;
static CACHE: spin::Mutex<[Option<Clip>; ALL]> = spin::Mutex::new([None, None, None, None, None, None]);

/// (start seconds, frequency Hz, length seconds, loudness 0..1)
type Note = (f32, f32, f32, f32);

fn render(notes: &[Note], total: f32) -> Clip {
    let n = (total * RATE as f32) as usize;
    let mut buf = alloc::vec![0f32; n];
    for &(start, freq, len, amp) in notes {
        let s0 = (start * RATE as f32) as usize;
        let count = ((len * RATE as f32) as usize).min(n.saturating_sub(s0));
        let w = 2.0 * core::f32::consts::PI * freq / RATE as f32;
        for k in 0..count {
            let t = k as f32 / RATE as f32;
            let attack = (t / 0.006).min(1.0);
            let env = attack * libm::expf(-t * 5.5 / len);
            let ph = w * k as f32;
            // a bell: the fundamental plus softer overtones
            let v = libm::sinf(ph) + 0.35 * libm::sinf(2.0 * ph) * libm::expf(-t * 9.0) + 0.12 * libm::sinf(3.01 * ph) * libm::expf(-t * 14.0);
            buf[s0 + k] += v * env * amp;
        }
    }
    let mut out = Vec::with_capacity(n * 2);
    for v in buf {
        let s = (v * 9000.0).clamp(-32000.0, 32000.0) as i16;
        out.push(s);
        out.push(s);
    }
    Arc::new(out)
}

fn make(s: Sys) -> Clip {
    // notes from the A minor pentatonic around A5, so every sound fits with the others
    match s {
        Sys::Startup => render(&[(0.0, 523.25, 0.9, 0.55), (0.12, 659.25, 0.9, 0.5), (0.24, 783.99, 1.0, 0.5), (0.36, 1046.5, 1.2, 0.45)], 1.6),
        Sys::Notify => render(&[(0.0, 880.0, 0.35, 0.55), (0.09, 1318.5, 0.45, 0.5)], 0.6),
        Sys::Error => render(&[(0.0, 330.0, 0.3, 0.7), (0.13, 261.63, 0.4, 0.7)], 0.6),
        Sys::PlugIn => render(&[(0.0, 659.25, 0.18, 0.5), (0.08, 987.77, 0.25, 0.5)], 0.35),
        Sys::PlugOut => render(&[(0.0, 987.77, 0.18, 0.5), (0.08, 659.25, 0.25, 0.5)], 0.35),
        Sys::Volume => render(&[(0.0, 1046.5, 0.12, 0.45)], 0.15),
    }
}

pub fn clip(s: Sys) -> Clip {
    let i = s as usize;
    if let Some(c) = &CACHE.lock()[i] {
        return c.clone();
    }
    let c = make(s);
    CACHE.lock()[i] = Some(c.clone());
    c
}

/// Play a system sound if system sounds (and this one) are switched on.
pub fn play(s: Sys) {
    if super::device().is_none() || !crate::settings::on("sound_system") {
        return;
    }
    let key = match s {
        Sys::Startup => "sound_startup",
        Sys::Notify | Sys::Error => "sound_notify",
        Sys::PlugIn | Sys::PlugOut => "sound_devices",
        Sys::Volume => "sound_volume_tick",
    };
    if crate::settings::on(key) {
        super::play(&clip(s));
    }
}
