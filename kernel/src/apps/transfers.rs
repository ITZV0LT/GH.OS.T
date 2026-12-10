//! Copying and moving in the background. Big files stream in chunks a little every frame, so
//! the desktop stays responsive; the Transfers window shows progress, speed, time left and
//! Cancel. Moves within one drive are renames and finish at once.

use super::{App, AppId, Level, Mouse, Sys};
use crate::fs;
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect};
use crate::input::KeyEvent;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

enum Op {
    Mkdir(String),
    File { src: String, dest: String, size: u64 },
    Rename { src: String, dest: String },
    /// A moved item's original, once everything in it is copied.
    RemoveTree(String),
}

struct Stream {
    src: String,
    h: u64,
    size: u64,
    off: u64,
}

pub struct Job {
    pub id: u32,
    pub moving: bool,
    pub items: usize,
    pub dest_dir: String,
    ops: VecDeque<Op>,
    pub total: u64,
    pub done: u64,
    pub current: String,
    stream: Option<Stream>,
    pub errors: Vec<String>,
    pub cancelled: bool,
    pub started: u64,
    pub finished_at: Option<u64>,
    /// Sources whose copy failed: they are not removed after a move.
    keep: Vec<String>,
}

impl Job {
    pub fn finished(&self) -> bool {
        self.finished_at.is_some()
    }
    /// Bytes per second so far.
    pub fn speed(&self) -> u64 {
        let ms = crate::time::uptime_ms().saturating_sub(self.started).max(1);
        self.done * 1000 / ms
    }
}

#[derive(Default)]
pub struct Transfers {
    pub jobs: Vec<Job>,
    next_id: u32,
    /// The window was asked for (once per batch: the window list only catches up next frame).
    window_asked: bool,
}

impl Transfers {
    pub fn busy(&self) -> bool {
        self.jobs.iter().any(|j| !j.finished())
    }
}

/// Queue copying (or moving) `paths` into `dir`. Returns how many items were queued.
pub fn enqueue(sys: &mut Sys, paths: &[String], dir: &str, copy: bool) -> usize {
    let dir = fs::normalize(dir);
    let mut ops = VecDeque::new();
    let mut total = 0u64;
    let mut items = 0;
    let dest_point = sys.vfs.fs_info(&dir).2;
    for src in paths {
        if !sys.vfs.exists(src) || (!copy && fs::parent(src) == dir) {
            continue;
        }
        let name = super::fileops::unique_name(sys, &dir, fs::file_name(src));
        let dest = fs::join(&dir, &name);
        if dest == *src || dest.starts_with(&format!("{src}/")) {
            sys.notify("Can't do that", "A folder can't be put inside itself.", Level::Warning);
            continue;
        }
        items += 1;
        if !copy && sys.vfs.fs_info(src).2 == dest_point {
            // same drive: a rename
            ops.push_back(Op::Rename { src: src.clone(), dest });
            continue;
        }
        plan(sys, src, &dest, &mut ops, &mut total);
        if !copy {
            ops.push_back(Op::RemoveTree(src.clone()));
        }
    }
    if items == 0 {
        return 0;
    }
    let id = sys.transfers.next_id;
    sys.transfers.next_id += 1;
    sys.transfers.jobs.push(Job {
        id,
        moving: !copy,
        items,
        dest_dir: dir,
        ops,
        total,
        done: 0,
        current: String::new(),
        stream: None,
        errors: Vec::new(),
        cancelled: false,
        started: crate::time::uptime_ms(),
        finished_at: None,
        keep: Vec::new(),
    });
    items
}

/// The steps for copying `src` to `dest` (folders first, then what's in them).
fn plan(sys: &Sys, src: &str, dest: &str, ops: &mut VecDeque<Op>, total: &mut u64) {
    match sys.vfs.stat(src) {
        Ok(e) if e.is_dir => {
            ops.push_back(Op::Mkdir(dest.to_string()));
            for c in sys.vfs.list(src).unwrap_or_default() {
                plan(sys, &fs::join(src, &c.name), &fs::join(dest, &c.name), ops, total);
            }
        }
        Ok(e) => {
            *total += e.size;
            ops.push_back(Op::File { src: src.to_string(), dest: dest.to_string(), size: e.size });
        }
        Err(_) => {}
    }
}

/// Work on the queue for about `budget_ms`. Called every frame.
pub fn step(sys: &mut Sys, budget_ms: u64) {
    let deadline = crate::time::uptime_ms() + budget_ms;
    let mut jobs = core::mem::take(&mut sys.transfers.jobs);
    for job in jobs.iter_mut().filter(|j| !j.finished()) {
        while crate::time::uptime_ms() < deadline && !job.finished() {
            work(sys, job);
        }
        if crate::time::uptime_ms() >= deadline {
            break;
        }
    }
    // finished jobs linger a moment in the window, then go
    let now = crate::time::uptime_ms();
    jobs.retain(|j| j.finished_at.is_none_or(|t| now - t < 2500));
    jobs.append(&mut sys.transfers.jobs);
    sys.transfers.jobs = jobs;
    // a job still going after a moment gets the Transfers window
    if !sys.transfers.busy() {
        sys.transfers.window_asked = false;
    } else if !sys.transfers.window_asked && sys.transfers.jobs.iter().any(|j| !j.finished() && now - j.started > 700) {
        sys.transfers.window_asked = true;
        if !sys.windows.iter().any(|w| w.2 == AppId::Transfers) {
            sys.actions.push(super::Action::Open(AppId::Transfers, None));
        }
    }
}

fn work(sys: &mut Sys, job: &mut Job) {
    if job.cancelled {
        if let Some(s) = job.stream.take() {
            sys.vfs.abort(s.h);
        }
        job.ops.clear();
        finish(sys, job);
        return;
    }
    if let Some(s) = job.stream.as_mut() {
        let mut buf = alloc::vec![0u8; fs::CHUNK];
        let r = sys.vfs.read_at(&s.src, s.off, &mut buf).and_then(|n| {
            if n == 0 {
                return Err(fs::FsError::Io("the file got shorter while copying".into()));
            }
            sys.vfs.write_at(s.h, s.off, &buf[..n]).map(|_| n)
        });
        match r {
            Ok(n) => {
                s.off += n as u64;
                job.done += n as u64;
                if s.off >= s.size {
                    let s = job.stream.take().unwrap();
                    if let Err(e) = sys.vfs.close(s.h) {
                        fail(job, &s.src, &e.msg());
                    }
                }
            }
            Err(e) => {
                let s = job.stream.take().unwrap();
                sys.vfs.abort(s.h);
                job.done += s.size - s.off;
                fail(job, &s.src, &e.msg());
            }
        }
        return;
    }
    let Some(op) = job.ops.pop_front() else {
        finish(sys, job);
        return;
    };
    match op {
        Op::Mkdir(d) => {
            job.current = fs::file_name(&d).to_string();
            if let Err(e) = sys.vfs.mkdir(&d) {
                if e != fs::FsError::Exists {
                    fail(job, &d, &e.msg());
                }
            }
        }
        Op::Rename { src, dest } => {
            job.current = fs::file_name(&src).to_string();
            if let Err(e) = sys.vfs.rename(&src, &dest) {
                fail(job, &src, &e.msg());
            }
        }
        Op::File { src, dest, size } => {
            job.current = fs::file_name(&src).to_string();
            if size <= fs::STREAM_ABOVE {
                let r = sys.vfs.read(&src).and_then(|d| sys.vfs.write(&dest, &d));
                job.done += size;
                if let Err(e) = r {
                    fail(job, &src, &e.msg());
                }
            } else {
                match sys.vfs.create(&dest, size) {
                    Ok(h) => job.stream = Some(Stream { src, h, size, off: 0 }),
                    Err(e) => {
                        job.done += size;
                        fail(job, &src, &e.msg());
                    }
                }
            }
        }
        Op::RemoveTree(src) => {
            if job.keep.iter().any(|k| *k == src || k.starts_with(&format!("{src}/"))) {
                return; // part of it couldn't be copied: the original stays
            }
            if let Err(e) = sys.vfs.remove_all(&src) {
                fail(job, &src, &e.msg());
            }
        }
    }
}

fn fail(job: &mut Job, path: &str, why: &str) {
    job.keep.push(path.to_string());
    job.errors.push(format!("{}: {why}", fs::file_name(path)));
}

fn finish(sys: &mut Sys, job: &mut Job) {
    job.finished_at = Some(crate::time::uptime_ms());
    sys.vfs.version += 1;
    let verb = if job.moving { "Moved" } else { "Copied" };
    let what = if job.items == 1 { "1 item".to_string() } else { format!("{} items", job.items) };
    if job.cancelled {
        sys.notify(if job.moving { "Move cancelled" } else { "Copy cancelled" }, &format!("{} of {} done", fs::human_size(job.done), fs::human_size(job.total)), Level::Info);
    } else if let Some(first) = job.errors.first() {
        let more = if job.errors.len() > 1 { format!(" (and {} more)", job.errors.len() - 1) } else { String::new() };
        sys.notify(if job.moving { "Some items weren't moved" } else { "Some items weren't copied" }, &format!("{first}{more}"), Level::Warning);
    } else if crate::settings::on("notif_files") {
        sys.notify(verb, &format!("{what} to {}", fs::file_name(&job.dest_dir)), Level::Success);
    }
}

fn duration(secs: u64) -> String {
    match secs {
        0..=4 => "a few seconds".into(),
        5..=59 => format!("{secs} seconds"),
        60..=119 => "about a minute".into(),
        120..=3599 => format!("about {} minutes", secs.div_ceil(60)),
        _ => format!("about {} hours", secs.div_ceil(3600)),
    }
}

/// The Transfers window.
pub struct TransfersApp {
    hits: Hits,
    hover: Option<u32>,
    had_jobs: bool,
    close: bool,
}

impl TransfersApp {
    pub fn new() -> Self {
        TransfersApp { hits: Hits::default(), hover: None, had_jobs: false, close: false }
    }
}

impl App for TransfersApp {
    fn id(&self) -> AppId {
        AppId::Transfers
    }
    fn title(&self) -> String {
        "Transfers".into()
    }
    fn default_size(&self) -> (i32, i32) {
        (520, 220)
    }
    /// Closes itself once everything it showed has finished.
    fn wants_close(&self) -> bool {
        self.close
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let mut y = r.y + 16;
        if sys.transfers.jobs.is_empty() {
            font::draw_center(cv, r.x, r.w, r.y + r.h / 2 - 8, "Nothing is being copied or moved.", th.dim, Style::Body);
            return;
        }
        for job in &sys.transfers.jobs {
            let x = r.x + 20;
            let w = r.w - 40;
            let verb = match (job.moving, job.finished(), job.cancelled) {
                (_, true, true) => "Cancelled",
                (true, true, _) => "Moved",
                (false, true, _) => "Copied",
                (true, false, _) => "Moving",
                (false, false, _) => "Copying",
            };
            let what = if job.items == 1 { "1 item".to_string() } else { format!("{} items", job.items) };
            let title = format!("{verb} {what} to {}", fs::file_name(&job.dest_dir).trim_start_matches('/'));
            font::draw_fit(cv, x, y, &title, th.text, Style::Bold, w - 100);
            if !job.finished() {
                let b = Rect::new(r.right() - 20 - 86, y - 6, 86, 30);
                self.hits.add(b, job.id);
                widgets::button(cv, th, b, "Cancel", false, self.hover == Some(job.id));
            }
            y += 30;
            let bar = Rect::new(x, y, w, 8);
            cv.round_rect(bar, 4, th.surface2, 255);
            let frac = if job.total == 0 { if job.finished() { 1000 } else { 0 } } else { (job.done.min(job.total) * 1000 / job.total) as i32 };
            if frac > 0 {
                let c = if job.errors.is_empty() { th.accent } else { th.warn };
                cv.round_rect(Rect::new(x, y, (w * frac / 1000).max(8), 8), 4, c, 255);
            }
            y += 18;
            let speed = job.speed();
            let left = if speed > 0 && !job.finished() { format!("  ·  {} left", duration((job.total - job.done.min(job.total)) / speed)) } else { String::new() };
            let line = if job.finished() {
                if job.errors.is_empty() { format!("{} done", fs::human_size(job.done)) } else { format!("{} problem(s): {}", job.errors.len(), job.errors[0]) }
            } else {
                format!("{} of {}  ·  {}/s{left}", fs::human_size(job.done), fs::human_size(job.total), fs::human_size(speed))
            };
            font::draw_fit(cv, x, y, &line, if job.errors.is_empty() { th.dim } else { th.warn }, Style::Body, w);
            y += 20;
            if !job.finished() && !job.current.is_empty() {
                font::draw_fit(cv, x, y, &format!("Name: {}", job.current), th.faint, Style::Small, w);
            }
            y += 30;
        }
    }

    fn mouse(&mut self, ev: Mouse, _r: Rect, sys: &mut Sys) -> bool {
        match ev {
            Mouse::Move { x, y, .. } => {
                let h = self.hits.at(x, y).map(|(t, _)| t);
                let c = h != self.hover;
                self.hover = h;
                c
            }
            Mouse::Down { x, y, .. } => {
                if let Some((id, _)) = self.hits.at(x, y) {
                    if let Some(j) = sys.transfers.jobs.iter_mut().find(|j| j.id == id) {
                        j.cancelled = true;
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn key(&mut self, _k: KeyEvent, _sys: &mut Sys) -> bool {
        false
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        if !sys.transfers.jobs.is_empty() {
            self.had_jobs = true;
        } else if self.had_jobs {
            self.close = true;
        }
        true // progress moves on its own
    }
}
