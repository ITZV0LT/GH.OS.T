//! Sound: the mixer between apps and the sound card.
//!
//! Everything plays at 48 kHz, 16-bit stereo. Finished sounds (system sounds, short clips) are
//! shared `Clip`s; music and other long audio goes through streams that the app keeps topped up.
//! The card driver pulls mixed audio with [`mix`] (master volume and mute applied there) and
//! hands recorded audio to [`push_capture`]. Without a sound card every call is a cheap no-op.

pub mod sounds;

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

pub const RATE: u32 = 48_000;

/// A finished sound: interleaved stereo samples at 48 kHz.
pub type Clip = Arc<Vec<i16>>;

enum Data {
    Clip(Clip),
    Stream(VecDeque<i16>),
}

struct Source {
    id: u32,
    data: Data,
    pos: usize,
    /// 0..=256
    gain: i32,
    /// A stream whose writer has finished: drop it once drained.
    closed: bool,
}

/// What the sound card driver reports about itself.
#[derive(Clone)]
pub struct Device {
    pub name: String,
    /// "Speakers", "Headphones", "Line out"...
    pub output: &'static str,
    pub has_input: bool,
}

struct Mixer {
    sources: Vec<Source>,
    next_id: u32,
    device: Option<Device>,
    capture: Option<VecDeque<i16>>,
    /// Recent output level (0..=32767), for meters.
    level: i32,
    mic_level: i32,
}

static MIXER: Mutex<Mixer> = Mutex::new(Mixer { sources: Vec::new(), next_id: 1, device: None, capture: None, level: 0, mic_level: 0 });

/// Called by the sound card driver when it starts (Some) or stops (None).
pub fn set_device(d: Option<Device>) {
    let mut m = MIXER.lock();
    if d.is_none() {
        m.sources.clear();
    }
    m.device = d;
}

pub fn device() -> Option<Device> {
    MIXER.lock().device.clone()
}

/// The driver noticed headphones being plugged in or out.
pub fn set_output(name: &'static str) {
    if let Some(d) = MIXER.lock().device.as_mut() {
        d.output = name;
    }
}

/// Play a clip once. Returns an id for [`stop`] / [`playing`] (0 when there's no sound card).
pub fn play(clip: &Clip) -> u32 {
    play_gain(clip, 256)
}

pub fn play_gain(clip: &Clip, gain: i32) -> u32 {
    let mut m = MIXER.lock();
    if m.device.is_none() {
        return 0;
    }
    let id = m.next_id;
    m.next_id += 1;
    m.sources.push(Source { id, data: Data::Clip(clip.clone()), pos: 0, gain, closed: true });
    id
}

pub fn stop(id: u32) {
    MIXER.lock().sources.retain(|s| s.id != id);
}

pub fn playing(id: u32) -> bool {
    MIXER.lock().sources.iter().any(|s| s.id == id)
}

/// Open a stream (music, video sound). Write interleaved 48 kHz stereo with [`stream_write`].
pub fn stream_open() -> u32 {
    let mut m = MIXER.lock();
    if m.device.is_none() {
        return 0;
    }
    let id = m.next_id;
    m.next_id += 1;
    m.sources.push(Source { id, data: Data::Stream(VecDeque::new()), pos: 0, gain: 256, closed: false });
    id
}

/// Samples (not frames) queued and not yet played; `None` if the stream is gone.
pub fn stream_queued(id: u32) -> Option<usize> {
    MIXER.lock().sources.iter().find(|s| s.id == id).map(|s| match &s.data {
        Data::Stream(q) => q.len(),
        Data::Clip(c) => c.len() - s.pos,
    })
}

pub fn stream_write(id: u32, samples: &[i16]) {
    let mut m = MIXER.lock();
    if let Some(Source { data: Data::Stream(q), .. }) = m.sources.iter_mut().find(|s| s.id == id) {
        q.extend(samples.iter().copied());
    }
}

/// No more data is coming: the stream ends once what's queued has played.
pub fn stream_close(id: u32) {
    if let Some(s) = MIXER.lock().sources.iter_mut().find(|s| s.id == id) {
        s.closed = true;
    }
}

/// Per-source volume, 0..=256.
pub fn set_gain(id: u32, gain: i32) {
    if let Some(s) = MIXER.lock().sources.iter_mut().find(|s| s.id == id) {
        s.gain = gain.clamp(0, 256);
    }
}

/// Master volume as a 0..=256 factor (a squared curve, so the slider feels even).
fn master() -> i32 {
    if crate::settings::on("sound_mute") {
        return 0;
    }
    let v = crate::settings::get("sound_volume").clamp(0, 100);
    v * v * 256 / 10_000
}

/// Fill `out` (interleaved stereo) with everything that's playing. Called by the card driver.
pub fn mix(out: &mut [i16]) {
    let vol = master();
    let mut m = MIXER.lock();
    let mut acc: Vec<i32> = alloc::vec![0; out.len()];
    for s in m.sources.iter_mut() {
        let g = s.gain;
        match &mut s.data {
            Data::Clip(c) => {
                let n = (c.len() - s.pos).min(acc.len());
                for (a, &v) in acc[..n].iter_mut().zip(&c[s.pos..s.pos + n]) {
                    *a += v as i32 * g >> 8;
                }
                s.pos += n;
            }
            Data::Stream(q) => {
                let n = q.len().min(acc.len());
                for (a, v) in acc[..n].iter_mut().zip(q.drain(..n)) {
                    *a += v as i32 * g >> 8;
                }
            }
        }
    }
    m.sources.retain(|s| match &s.data {
        Data::Clip(c) => s.pos < c.len(),
        Data::Stream(q) => !(s.closed && q.is_empty()),
    });
    let mut peak = 0;
    for (o, a) in out.iter_mut().zip(acc) {
        let v = (a * vol >> 8).clamp(-32768, 32767);
        peak = peak.max(v.abs());
        *o = v as i16;
    }
    m.level = (m.level * 7 + peak) / 8;
}

/// Output level 0..=100 (for meters).
pub fn level() -> i32 {
    MIXER.lock().level * 100 / 32767
}

// ---------------------------------------------------------------- recording

/// Start keeping microphone input (interleaved stereo, 48 kHz).
pub fn capture_start() {
    MIXER.lock().capture = Some(VecDeque::new());
}

/// Stop recording and take everything recorded.
pub fn capture_stop() -> Vec<i16> {
    MIXER.lock().capture.take().map(|q| q.into_iter().collect()).unwrap_or_default()
}

/// Take what was recorded so far, keep recording.
pub fn capture_take() -> Vec<i16> {
    MIXER.lock().capture.as_mut().map(|q| q.drain(..).collect()).unwrap_or_default()
}

pub fn capturing() -> bool {
    MIXER.lock().capture.is_some()
}

/// Microphone level 0..=100 (for the meter in Settings and the recorder).
pub fn mic_level() -> i32 {
    MIXER.lock().mic_level * 100 / 32767
}

/// Called by the card driver with recorded samples.
pub fn push_capture(samples: &[i16]) {
    let gain = crate::settings::get("sound_mic_level").clamp(0, 200);
    let mut m = MIXER.lock();
    let mut peak = 0;
    let scaled: Vec<i16> = samples
        .iter()
        .map(|&v| {
            let s = (v as i32 * gain / 100).clamp(-32768, 32767);
            peak = peak.max(s.abs());
            s as i16
        })
        .collect();
    m.mic_level = (m.mic_level * 3 + peak) / 4;
    if let Some(q) = m.capture.as_mut() {
        // at most 10 minutes
        if q.len() < RATE as usize * 2 * 600 {
            q.extend(scaled);
        }
    }
}

// ---------------------------------------------------------------- conversion

/// Convert interleaved PCM at any rate / channel count to 48 kHz stereo (linear interpolation,
/// 16.16 fixed point).
pub fn to_output(input: &[i16], rate: u32, channels: usize) -> Vec<i16> {
    let ch = channels.max(1);
    let frames = input.len() / ch;
    if frames == 0 || rate == 0 {
        return Vec::new();
    }
    let frame = |i: usize| -> (i32, i32) {
        let i = i.min(frames - 1) * ch;
        let l = input[i] as i32;
        let r = if ch >= 2 { input[i + 1] as i32 } else { l };
        (l, r)
    };
    if rate == RATE {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let (l, r) = frame(i);
            out.push(l as i16);
            out.push(r as i16);
        }
        return out;
    }
    let step = ((rate as u64) << 16) / RATE as u64;
    let n = (frames as u64 * RATE as u64 / rate as u64) as usize;
    let mut out = Vec::with_capacity(n * 2);
    let mut pos: u64 = 0;
    for _ in 0..n {
        let i = (pos >> 16) as usize;
        let f = (pos & 0xFFFF) as i32;
        let (l0, r0) = frame(i);
        let (l1, r1) = frame(i + 1);
        out.push((l0 + ((l1 - l0) * f >> 16)) as i16);
        out.push((r0 + ((r1 - r0) * f >> 16)) as i16);
        pos += step;
    }
    out
}

/// A streaming resampler for decoders that produce audio in pieces.
pub struct Resampler {
    rate: u32,
    channels: usize,
    pos: u64,
    last: (i32, i32),
    primed: bool,
}

impl Resampler {
    pub fn new(rate: u32, channels: usize) -> Resampler {
        Resampler { rate, channels: channels.max(1), pos: 0, last: (0, 0), primed: false }
    }

    /// Convert one piece; keeps the fractional position between calls.
    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        let ch = self.channels;
        let frames = input.len() / ch;
        let get = |i: usize| -> (i32, i32) {
            let i = i * ch;
            let l = input[i] as i32;
            (l, if ch >= 2 { input[i + 1] as i32 } else { l })
        };
        if self.rate == RATE {
            for i in 0..frames {
                let (l, r) = get(i);
                out.push(l as i16);
                out.push(r as i16);
            }
            return;
        }
        if frames == 0 {
            return;
        }
        if !self.primed {
            self.last = get(0);
            self.primed = true;
        }
        let step = ((self.rate as u64) << 16) / RATE as u64;
        // virtual frame -1 is `last` (the previous piece's final frame)
        loop {
            let i = (self.pos >> 16) as i64 - 1;
            if i + 1 >= frames as i64 {
                break;
            }
            let f = (self.pos & 0xFFFF) as i32;
            let (l0, r0) = if i < 0 { self.last } else { get(i as usize) };
            let (l1, r1) = get((i + 1) as usize);
            out.push((l0 + ((l1 - l0) * f >> 16)) as i16);
            out.push((r0 + ((r1 - r0) * f >> 16)) as i16);
            self.pos += step;
        }
        self.pos -= (frames as u64) << 16;
        self.last = get(frames - 1);
    }
}
