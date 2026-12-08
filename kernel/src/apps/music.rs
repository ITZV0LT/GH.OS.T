//! Music: plays MP3, FLAC and WAV files with a playlist. Audio files opened from Files land here
//! (added to the playlist and played). Decoding happens a little at a time in `tick`, keeping
//! about a second of sound queued in the mixer, so the desktop stays responsive.

use super::{App, AppId, Mouse, Sys};
use crate::audio;
use crate::fs;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use nanoaudio_core::codec::{Decoder, Seek};

const T_PLAY: u32 = 1;
const T_PREV: u32 = 2;
const T_NEXT: u32 = 3;
const T_SEEK: u32 = 4;
const T_FOLDER: u32 = 5;
const T_ROW: u32 = 100;

/// Keep this much audio (interleaved samples at 48 kHz) queued in the mixer.
const AHEAD: usize = audio::RATE as usize * 2;
const LOW: usize = audio::RATE as usize;

pub fn is_audio(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.ends_with(".mp3") || p.ends_with(".flac") || p.ends_with(".wav")
}

enum Dec {
    /// The reader borrows the file data, which lives (unmoved, on the heap) right after it.
    Mp3 { r: nanomp3::SliceReader<'static, i16>, _data: Box<[u8]> },
    Flac { d: Box<nanoaudio_flac::FlacDecoder<i16>>, data: Box<[u8]>, base: usize, off: usize },
    Wav { data: Box<[u8]>, pos: usize, end: usize, bits: u16, float: bool },
}

struct Track {
    dec: Dec,
    rate: u32,
    channels: usize,
    total: Option<u64>,
    /// Frames (at the file's rate) handed to the mixer so far.
    decoded: u64,
    resampler: audio::Resampler,
    finished: bool,
    kind: &'static str,
    /// Converted audio waiting to be queued (decoded while reading the header).
    pending: Option<Vec<i16>>,
}

/// The file name part of a path.
fn base(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

/// Parse a WAV header: (data start, data end, rate, channels, bits, float).
fn wav_header(d: &[u8]) -> Result<(usize, usize, u32, usize, u16, bool), String> {
    if d.len() < 12 || &d[0..4] != b"RIFF" || &d[8..12] != b"WAVE" {
        return Err("not a WAV file".into());
    }
    let (mut fmt, mut i) = (None, 12);
    while i + 8 <= d.len() {
        let id = &d[i..i + 4];
        let len = u32::from_le_bytes([d[i + 4], d[i + 5], d[i + 6], d[i + 7]]) as usize;
        let body = i + 8;
        if id == b"fmt " && body + 16 <= d.len() {
            let tag = u16::from_le_bytes([d[body], d[body + 1]]);
            let ch = u16::from_le_bytes([d[body + 2], d[body + 3]]) as usize;
            let rate = u32::from_le_bytes([d[body + 4], d[body + 5], d[body + 6], d[body + 7]]);
            let bits = u16::from_le_bytes([d[body + 14], d[body + 15]]);
            // 0xFFFE: extensible; the real format is in the sub-format GUID's first two bytes
            let tag = if tag == 0xFFFE && body + 26 <= d.len() { u16::from_le_bytes([d[body + 24], d[body + 25]]) } else { tag };
            fmt = Some((tag, ch, rate, bits));
        }
        if id == b"data" {
            let (tag, ch, rate, bits) = fmt.ok_or("WAV data before its format")?;
            if !(tag == 1 && matches!(bits, 8 | 16 | 24 | 32) || tag == 3 && bits == 32) || ch == 0 || rate == 0 {
                return Err(format!("unsupported WAV encoding (format {tag}, {bits} bits)"));
            }
            return Ok((body, (body + len).min(d.len()), rate, ch, bits, tag == 3));
        }
        i = body + len + (len & 1);
    }
    Err("WAV file has no audio data".into())
}

impl Track {
    fn open(data: Vec<u8>, path: &str) -> Result<Track, String> {
        let lower = path.to_ascii_lowercase();
        let data = data.into_boxed_slice();
        if lower.ends_with(".wav") || data.starts_with(b"RIFF") {
            let (start, end, rate, ch, bits, float) = wav_header(&data)?;
            let frame = ch * bits as usize / 8;
            return Ok(Track {
                total: Some(((end - start) / frame) as u64),
                dec: Dec::Wav { data, pos: start, end, bits, float },
                rate,
                channels: ch,
                decoded: 0,
                resampler: audio::Resampler::new(rate, ch),
                finished: false,
                kind: "WAV",
                pending: None,
            });
        }
        if let Some(base) = data.windows(4).take(1 << 20).position(|w| w == b"fLaC") {
            let mut d = Box::new(nanoaudio_flac::FlacDecoder::<i16>::new());
            let mut tmp = vec![0i16; 16384];
            // read the stream information
            let p = d.decode(&data[base..], &mut tmp).map_err(|e| format!("FLAC: {e:?}"))?;
            let info = d.stream_information().ok_or("FLAC: no stream information")?;
            let (rate, ch) = (info.sample_rate, info.channels as usize);
            let mut t = Track {
                total: (info.total_samples > 0).then_some(info.total_samples),
                dec: Dec::Flac { d, data, base, off: base + p.consumed },
                rate,
                channels: ch,
                decoded: 0,
                resampler: audio::Resampler::new(rate, ch),
                finished: false,
                kind: "FLAC",
                pending: None,
            };
            if p.produced > 0 {
                // samples decoded while reading the header: keep them
                t.decoded = (p.produced / ch) as u64;
                let mut out = Vec::new();
                t.resampler.push(&tmp[..p.produced], &mut out);
                t.pending = Some(out);
            }
            return Ok(t);
        }
        // MP3 (the reader skips ID3 tags itself)
        let bytes: &'static [u8] = unsafe { core::slice::from_raw_parts(data.as_ptr(), data.len()) };
        let r = nanomp3::SliceReader::<i16>::new(bytes);
        let rate = r.sample_rate();
        let ch = r.channels().map(|c| c as usize).unwrap_or(0);
        if rate == 0 || ch == 0 {
            return Err("not an audio file GH.OS.T can play".into());
        }
        Ok(Track {
            total: r.total_samples(),
            dec: Dec::Mp3 { r, _data: data },
            rate,
            channels: ch,
            decoded: 0,
            resampler: audio::Resampler::new(rate, ch),
            finished: false,
            kind: "MP3",
            pending: None,
        })
    }

    /// Decode some audio into `out` (48 kHz stereo). Returns false at the end.
    fn decode(&mut self, out: &mut Vec<i16>) -> bool {
        let mut pcm = vec![0i16; 16384];
        let n = match &mut self.dec {
            Dec::Mp3 { r, .. } => r.read(&mut pcm).unwrap_or(0),
            Dec::Wav { data, pos, end, bits, float } => {
                let bps = *bits as usize / 8;
                let mut n = 0;
                while n < pcm.len() && *pos + bps <= *end {
                    let b = &data[*pos..*pos + bps];
                    pcm[n] = match (bps, *float) {
                        (1, _) => ((b[0] as i16) - 128) << 8,
                        (2, _) => i16::from_le_bytes([b[0], b[1]]),
                        (3, _) => i16::from_le_bytes([b[1], b[2]]),
                        (_, false) => i16::from_le_bytes([b[2], b[3]]),
                        (_, true) => (f32::from_le_bytes([b[0], b[1], b[2], b[3]]).clamp(-1.0, 1.0) * 32767.0) as i16,
                    };
                    *pos += bps;
                    n += 1;
                }
                n
            }
            Dec::Flac { d, data, base, off } => {
                let mut produced = 0;
                for _ in 0..8 {
                    if *off >= data.len() {
                        d.finish();
                    }
                    match d.decode(&data[(*off).min(data.len())..], &mut pcm) {
                        Ok(p) => {
                            *off += p.consumed;
                            produced = p.produced;
                            if produced > 0 || (p.consumed == 0 && *off >= data.len()) {
                                break;
                            }
                        }
                        Err(nanoaudio_core::Error::SeekTo(next)) => *off = *base + next as usize,
                        Err(_) => break,
                    }
                }
                produced
            }
        };
        if n == 0 {
            return false;
        }
        let frames = n / self.channels;
        self.decoded += frames as u64;
        self.resampler.push(&pcm[..frames * self.channels], out);
        true
    }

    /// Jump to `frame` (at the file's rate).
    fn seek(&mut self, frame: u64) {
        match &mut self.dec {
            Dec::Mp3 { r, .. } => {
                let _ = r.seek(frame);
            }
            Dec::Wav { data, pos, end, bits, .. } => {
                let frame_bytes = self.channels * *bits as usize / 8;
                let (start, _, _, _, _, _) = wav_header(data).unwrap_or((0, 0, 0, 0, 0, false));
                *pos = (start + frame as usize * frame_bytes).min(*end);
            }
            Dec::Flac { d, data, base, off } => {
                d.set_stream_length((data.len() - *base) as u64);
                match d.seek(frame) {
                    Ok(t) => *off = *base + t.byte_offset as usize,
                    Err(_) => return,
                }
            }
        }
        self.decoded = frame;
        self.finished = false;
        self.resampler = audio::Resampler::new(self.rate, self.channels);
        self.pending = None;
    }
}

pub struct Music {
    list: Vec<String>,
    current: Option<usize>,
    track: Option<Track>,
    stream: u32,
    paused: bool,
    error: Option<String>,
    hits: Hits,
    hover: Option<u32>,
    scroll: i32,
    /// decode speed check: (wall ms spent decoding, audio ms produced)
    cost: (u64, u64),
}

impl Music {
    pub fn new(arg: Option<String>, sys: &mut Sys) -> Self {
        let mut m = Music { list: Vec::new(), current: None, track: None, stream: 0, paused: false, error: None, hits: Hits::default(), hover: None, scroll: 0, cost: (0, 0) };
        if let Some(p) = arg {
            m.enqueue(&p, sys);
        }
        m
    }

    /// Add a file (or every audio file in a folder) and play the first one added.
    pub fn enqueue(&mut self, path: &str, sys: &mut Sys) {
        let first = self.list.len();
        if sys.vfs.list(path).is_ok() {
            let mut names: Vec<String> = sys.vfs.list(path).unwrap_or_default().into_iter().filter(|e| !e.is_dir && is_audio(&e.name)).map(|e| fs::join(path, &e.name)).collect();
            names.sort();
            self.list.extend(names);
        } else {
            self.list.push(path.to_string());
        }
        if self.list.len() > first {
            self.play_index(first, sys);
        }
    }

    fn play_index(&mut self, i: usize, sys: &mut Sys) {
        self.stop_audio();
        self.current = Some(i);
        self.paused = false;
        self.error = None;
        let Some(path) = self.list.get(i).cloned() else { return };
        let data = match sys.vfs.read(&path) {
            Ok(d) => d,
            Err(e) => {
                self.error = Some(e.msg());
                return;
            }
        };
        match Track::open(data, &path) {
            Ok(t) => {
                if audio::device().is_none() {
                    self.error = Some("No sound card is running, so nothing can be heard (Settings > Sound).".into());
                }
                self.track = Some(t);
                self.stream = audio::stream_open();
                self.cost = (0, 0);
                self.fill();
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn stop_audio(&mut self) {
        if self.stream != 0 {
            audio::stop(self.stream);
            self.stream = 0;
        }
        self.track = None;
    }

    /// Keep the mixer's queue topped up.
    fn fill(&mut self) {
        let Some(t) = self.track.as_mut() else { return };
        if self.stream == 0 || self.paused {
            return;
        }
        let queued = audio::stream_queued(self.stream).unwrap_or(0);
        if queued >= LOW && !t.finished {
            return;
        }
        let start = crate::time::uptime_ms();
        let mut out = t.pending.take().unwrap_or_default();
        let mut have = queued + out.len();
        while have < AHEAD && !t.finished {
            let before = out.len();
            if !t.decode(&mut out) {
                t.finished = true;
                audio::stream_close(self.stream);
            }
            have += out.len() - before;
        }
        let made_ms = (out.len() / 2) as u64 * 1000 / audio::RATE as u64;
        self.cost.0 += crate::time::uptime_ms() - start;
        self.cost.1 += made_ms;
        if self.cost.1 >= 10_000 && self.cost.1 - made_ms < 10_000 {
            crate::klog!("music: {} decoding costs {} ms per second of audio", t.kind, self.cost.0 * 1000 / self.cost.1.max(1));
        }
        audio::stream_write(self.stream, &out);
    }

    /// Seconds played (what's been heard, not what's been decoded).
    fn elapsed(&self) -> u64 {
        let Some(t) = &self.track else { return 0 };
        let queued = audio::stream_queued(self.stream).unwrap_or(0) as u64 / 2;
        let decoded_s = t.decoded * 1000 / t.rate.max(1) as u64;
        decoded_s.saturating_sub(queued * 1000 / audio::RATE as u64) / 1000
    }

    fn toggle(&mut self, sys: &mut Sys) {
        if self.track.is_none() {
            if let Some(i) = self.current.or(if self.list.is_empty() { None } else { Some(0) }) {
                self.play_index(i, sys);
            }
            return;
        }
        self.paused = !self.paused;
        audio::stream_pause(self.stream, self.paused);
    }

    fn step(&mut self, d: i32, sys: &mut Sys) {
        if self.list.is_empty() {
            return;
        }
        let n = self.list.len() as i32;
        let i = (self.current.map(|c| c as i32).unwrap_or(0) + d).rem_euclid(n) as usize;
        self.play_index(i, sys);
    }

    fn seek_to(&mut self, secs: u64) {
        let Some(t) = self.track.as_mut() else { return };
        let frame = secs * t.rate as u64;
        if t.total.is_some_and(|total| frame >= total) {
            return;
        }
        audio::stop(self.stream);
        t.seek(frame);
        self.stream = audio::stream_open();
        if self.paused {
            audio::stream_pause(self.stream, true);
        }
        self.fill();
    }
}

impl Drop for Music {
    fn drop(&mut self) {
        self.stop_audio();
    }
}

fn mmss(s: u64) -> String {
    format!("{}:{:02}", s / 60, s % 60)
}

impl App for Music {
    fn id(&self) -> AppId {
        AppId::Music
    }
    fn title(&self) -> String {
        match self.current.and_then(|i| self.list.get(i)) {
            Some(p) => format!("{} - Music", base(p)),
            None => "Music".into(),
        }
    }
    fn default_size(&self) -> (i32, i32) {
        (760, 540)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        self.fill();
        // the track ended: go on with the next one
        if let Some(t) = &self.track {
            if t.finished && !audio::playing(self.stream) {
                let next = self.current.map(|c| c + 1).unwrap_or(0);
                if next < self.list.len() {
                    self.play_index(next, sys);
                } else {
                    self.stop_audio();
                }
            }
        }
        self.track.is_some()
    }

    fn command(&mut self, c: super::AppCmd, sys: &mut Sys) {
        if let super::AppCmd::Enqueue(p) = c {
            self.enqueue(&p, sys);
        }
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        let _ = sys;
        self.hits.clear();
        cv.fill(r, th.surface);
        let pad = 24;
        // ---- now playing
        let art = Rect::new(r.x + pad, r.y + pad, 120, 120);
        cv.round_rect(art, 12, th.accent_soft(), 255);
        icons::draw(cv, Icon::Music, art.inset(32), th.accent);
        let tx = art.right() + 20;
        let tw = r.right() - pad - tx;
        let name = self.current.and_then(|i| self.list.get(i)).map(|p| base(p).to_string()).unwrap_or_else(|| "Nothing playing".into());
        let title = name.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or(name);
        font::draw_fit(cv, tx, art.y + 8, &title, th.text, Style::Title, tw);
        let info = match &self.track {
            Some(t) => format!("{}  ·  {:.1} kHz  ·  {}", t.kind, t.rate as f32 / 1000.0, if t.channels == 1 { "mono" } else { "stereo" }),
            None if self.list.is_empty() => "Open MP3, FLAC or WAV files from Files, or play your Music folder.".into(),
            None => "Stopped".into(),
        };
        font::draw_fit(cv, tx, art.y + 44, &info, th.dim, Style::Body, tw);
        if let Some(e) = &self.error {
            font::draw_fit(cv, tx, art.y + 68, e, th.warn, Style::Body, tw);
        }
        // ---- progress
        let el = self.elapsed();
        let total = self.track.as_ref().and_then(|t| t.total.map(|f| f / t.rate.max(1) as u64));
        let bar = Rect::new(tx, art.y + 96, tw, 6);
        self.hits.add(bar.inset(-8), T_SEEK);
        cv.round_rect(bar, 3, th.hover, 255);
        if let Some(tot) = total.filter(|&t| t > 0) {
            let fill = (bar.w as u64 * el.min(tot) / tot) as i32;
            cv.round_rect(Rect::new(bar.x, bar.y, fill.max(6), bar.h), 3, th.accent, 255);
        }
        let times = format!("{} / {}", mmss(el), total.map(mmss).unwrap_or_else(|| "-:--".into()));
        font::draw(cv, tx, bar.y + 14, &times, th.faint, Style::Small);
        // ---- controls
        let cy = art.bottom() + 24;
        let cx = r.x + r.w / 2;
        let b_prev = Rect::new(cx - 110, cy, 56, 44);
        let b_play = Rect::new(cx - 30, cy - 4, 60, 52);
        let b_next = Rect::new(cx + 54, cy, 56, 44);
        for (b, tag) in [(b_prev, T_PREV), (b_play, T_PLAY), (b_next, T_NEXT)] {
            self.hits.add(b, tag);
            let bg = if tag == T_PLAY { th.accent } else if self.hover == Some(tag) { th.hover } else { th.surface2 };
            cv.round_rect(b, b.h / 2, bg, 255);
        }
        let fg = th.on_accent;
        let (px, py) = ((b_play.x + b_play.w / 2) as f32, (b_play.y + b_play.h / 2) as f32);
        if self.track.is_some() && !self.paused {
            cv.fill(Rect::new(px as i32 - 9, py as i32 - 10, 6, 20), fg);
            cv.fill(Rect::new(px as i32 + 3, py as i32 - 10, 6, 20), fg);
        } else {
            for k in 0..14 {
                let x = px - 6.0 + k as f32;
                let h = 11.0 * (1.0 - k as f32 / 14.0);
                cv.line(x, py - h, x, py + h, 1.2, fg);
            }
        }
        icons::draw(cv, Icon::Back, b_prev.inset(12), th.text);
        icons::draw(cv, Icon::Forward, b_next.inset(12), th.text);
        let bf = Rect::new(r.right() - pad - 190, cy + 4, 190, 36);
        self.hits.add(bf, T_FOLDER);
        widgets::button(cv, th, bf, "Play Music folder", false, self.hover == Some(T_FOLDER));
        // ---- playlist
        let ly = cy + 70;
        font::draw(cv, r.x + pad, ly, "Playlist", th.accent, Style::Bold);
        let lr = Rect::new(r.x + pad, ly + 26, r.w - 2 * pad, r.bottom() - ly - 26 - pad);
        cv.round_rect(lr, 8, th.bg, 255);
        let old = cv.set_clip(lr.intersect(&cv.clip()));
        let row_h = 34;
        let max_scroll = (self.list.len() as i32 * row_h - lr.h).max(0);
        self.scroll = self.scroll.clamp(0, max_scroll);
        if self.list.is_empty() {
            font::draw(cv, lr.x + 16, lr.y + 14, "The playlist is empty.", th.faint, Style::Body);
        }
        for (i, p) in self.list.iter().enumerate() {
            let row = Rect::new(lr.x + 4, lr.y + 4 + i as i32 * row_h - self.scroll, lr.w - 8, row_h - 2);
            if row.bottom() < lr.y || row.y > lr.bottom() {
                continue;
            }
            self.hits.add(row.intersect(&lr), T_ROW + i as u32);
            let cur = self.current == Some(i);
            if cur {
                cv.round_rect(row, 6, th.accent_soft(), 255);
            } else if self.hover == Some(T_ROW + i as u32) {
                cv.round_rect(row, 6, th.hover, 255);
            }
            font::draw(cv, row.x + 12, row.y + 8, &format!("{}", i + 1), th.faint, Style::Body);
            font::draw_fit(cv, row.x + 48, row.y + 8, base(p), if cur { th.text } else { th.dim }, if cur { Style::Bold } else { Style::Body }, row.w - 60);
        }
        cv.set_clip(old);
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Wheel { lines, .. } => {
                self.scroll -= lines * 34;
                true
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y) {
                    Some((T_PLAY, _)) => self.toggle(sys),
                    Some((T_PREV, _)) => {
                        if self.elapsed() > 3 {
                            self.seek_to(0);
                        } else {
                            self.step(-1, sys);
                        }
                    }
                    Some((T_NEXT, _)) => self.step(1, sys),
                    Some((T_FOLDER, _)) => {
                        self.list.clear();
                        self.enqueue("/home/ghost/Music", sys);
                        if self.list.is_empty() {
                            self.error = Some("There are no MP3, FLAC or WAV files in your Music folder yet.".into());
                        }
                    }
                    Some((T_SEEK, b)) => {
                        let total = self.track.as_ref().and_then(|t| t.total.map(|f| f / t.rate.max(1) as u64)).unwrap_or(0);
                        let frac = ((x - b.x - 8).max(0) as u64 * 1000) / (b.w - 16).max(1) as u64;
                        self.seek_to(total * frac.min(1000) / 1000);
                    }
                    Some((t, _)) if t >= T_ROW => self.play_index((t - T_ROW) as usize, sys),
                    _ => return false,
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        match k.key {
            Key::Char(' ') => self.toggle(sys),
            Key::Right => self.seek_to(self.elapsed() + 10),
            Key::Left => self.seek_to(self.elapsed().saturating_sub(10)),
            Key::Char('n') | Key::PageDown => self.step(1, sys),
            Key::Char('p') | Key::PageUp => self.step(-1, sys),
            _ => return false,
        }
        true
    }
}
