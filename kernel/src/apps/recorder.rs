//! Sound Recorder: records the microphone to WAV files in Music/Recordings and plays them back
//! in Music.

use super::{Action, App, AppId, Mouse, Sys};
use crate::audio;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::{Key, KeyEvent};
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_REC: u32 = 1;
const T_ROW: u32 = 100;
const DIR: &str = "/home/ghost/Music/Recordings";

/// A 48 kHz, 16-bit stereo WAV file.
pub fn wav(samples: &[i16]) -> Vec<u8> {
    let data = samples.len() as u32 * 2;
    let mut v = Vec::with_capacity(44 + data as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&audio::RATE.to_le_bytes());
    v.extend_from_slice(&(audio::RATE * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data.to_le_bytes());
    for s in samples {
        v.extend_from_slice(&s.to_le_bytes());
    }
    v
}

pub struct Recorder {
    recording: bool,
    started: u64,
    files: Vec<String>,
    message: Option<String>,
    hits: Hits,
    hover: Option<u32>,
}

impl Recorder {
    pub fn new(sys: &mut Sys) -> Self {
        let mut r = Recorder { recording: false, started: 0, files: Vec::new(), message: None, hits: Hits::default(), hover: None };
        r.refresh(sys);
        r
    }

    fn refresh(&mut self, sys: &mut Sys) {
        let mut f: Vec<String> = sys.vfs.list(DIR).unwrap_or_default().into_iter().filter(|e| !e.is_dir && e.name.to_ascii_lowercase().ends_with(".wav")).map(|e| e.name).collect();
        f.sort();
        f.reverse();
        self.files = f;
    }

    fn toggle(&mut self, sys: &mut Sys) {
        if !self.recording {
            match audio::device() {
                Some(d) if d.has_input => {
                    audio::capture_start();
                    self.recording = true;
                    self.started = crate::time::uptime_ms();
                    self.message = None;
                }
                Some(_) => self.message = Some("This sound card has no microphone input.".into()),
                None => self.message = Some("No sound card is running (Settings > Sound).".into()),
            }
            return;
        }
        self.recording = false;
        let samples = audio::capture_stop();
        sys.vfs.mkdir_all(DIR);
        let t = crate::ui::local_time();
        let name = format!("Recording {}-{:02}-{:02} {:02}.{:02}.{:02}.wav", t.year, t.month, t.day, t.hour, t.minute, t.second);
        let path = format!("{DIR}/{name}");
        match sys.vfs.write(&path, &wav(&samples)) {
            Ok(()) => self.message = Some(format!("Saved {name} ({} s)", samples.len() / 2 / audio::RATE as usize)),
            Err(e) => self.message = Some(format!("Couldn't save the recording: {}", e.msg())),
        }
        self.refresh(sys);
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.recording {
            audio::capture_stop();
        }
    }
}

impl App for Recorder {
    fn id(&self) -> AppId {
        AppId::Recorder
    }
    fn default_size(&self) -> (i32, i32) {
        (560, 460)
    }
    fn tick(&mut self, _sys: &mut Sys) -> bool {
        true
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, _sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let cx = r.x + r.w / 2;
        // big record button
        let b = Rect::new(cx - 44, r.y + 30, 88, 88);
        self.hits.add(b, T_REC);
        cv.circle((b.x + 44) as f32, (b.y + 44) as f32, 44.0, if self.recording { th.bad } else { th.accent }, 255);
        if self.recording {
            cv.round_rect(Rect::new(cx - 14, b.y + 30, 28, 28), 4, th.on_accent, 255);
        } else {
            icons::draw(cv, Icon::Mic, b.inset(24), th.on_accent);
        }
        let status = if self.recording {
            let s = (crate::time::uptime_ms() - self.started) / 1000;
            format!("Recording  {}:{:02}", s / 60, s % 60)
        } else {
            String::from("Press to record (or Space)")
        };
        font::draw_center(cv, r.x, r.w, b.bottom() + 16, &status, if self.recording { th.bad } else { th.dim }, Style::Body);
        // input level
        let meter = Rect::new(r.x + 60, b.bottom() + 46, r.w - 120, 8);
        cv.round_rect(meter, 4, th.hover, 255);
        let lvl = audio::mic_level().clamp(0, 100);
        cv.round_rect(Rect::new(meter.x, meter.y, (meter.w * lvl / 100).max(8), meter.h), 4, if lvl > 90 { th.warn } else { th.ok }, 255);
        if let Some(m) = &self.message {
            font::draw_center(cv, r.x, r.w, meter.bottom() + 12, m, th.faint, Style::Small);
        }
        // recordings
        let ly = meter.bottom() + 40;
        font::draw(cv, r.x + 24, ly, "Recordings", th.accent, Style::Bold);
        let mut y = ly + 28;
        if self.files.is_empty() {
            font::draw(cv, r.x + 24, y, "Nothing recorded yet.", th.faint, Style::Body);
        }
        for (i, f) in self.files.iter().enumerate().take(8) {
            let row = Rect::new(r.x + 20, y, r.w - 40, 30);
            self.hits.add(row, T_ROW + i as u32);
            if self.hover == Some(T_ROW + i as u32) {
                cv.round_rect(row, 6, th.hover, 255);
            }
            icons::draw(cv, Icon::Music, Rect::new(row.x + 8, row.y + 6, 18, 18), th.accent);
            font::draw_fit(cv, row.x + 36, row.y + 7, f, th.text, Style::Body, row.w - 48);
            y += 32;
        }
        let _ = widgets::text_y;
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => match self.hits.at(x, y) {
                Some((T_REC, _)) => {
                    self.toggle(sys);
                    true
                }
                Some((t, _)) if t >= T_ROW => {
                    if let Some(f) = self.files.get((t - T_ROW) as usize) {
                        sys.actions.push(Action::Open(AppId::Music, Some(format!("{DIR}/{f}"))));
                    }
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        if k.key == Key::Char(' ') || k.key == Key::Enter {
            self.toggle(sys);
            return true;
        }
        false
    }
}
