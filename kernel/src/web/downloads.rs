//! Downloads: a background task per file reads from the network; the desktop's tick writes what
//! has arrived to the place the user picked (so they go on when the browser window closes).

use super::{Ask, Opened};
use crate::fs::Vfs;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

#[derive(Clone, PartialEq)]
pub enum State {
    /// Waiting to be told where to save it (it's already coming in).
    Asking,
    Running,
    Paused,
    Done,
    Failed(String),
}

/// Shared with the task reading the file.
#[derive(Default)]
struct Pipe {
    /// Arrived, not written yet.
    data: Vec<u8>,
    ended: Option<Result<(), String>>,
}

pub struct Download {
    pub id: u32,
    pub url: String,
    pub name: String,
    /// Where it goes (once known).
    pub path: String,
    pub state: State,
    pub total: Option<u64>,
    /// Bytes received, and written.
    pub got: u64,
    written: u64,
    /// Bytes a second, lately.
    pub rate: u64,
    rate_at: (u64, u64),
    pub private: bool,
    ask: Ask,
    /// How the server names this version of the file (to go on where it stopped).
    tag: Option<String>,
    writer: Option<u64>,
    /// Kept until the end when the size isn't known (or it arrives compressed).
    held: Vec<u8>,
    encoding: Option<String>,
    pipe: Arc<Mutex<Pipe>>,
    task: Option<crate::task::Handle>,
}

static LIST: Mutex<Vec<Download>> = Mutex::new(Vec::new());
static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
/// Received but not yet written: the task waits when there's this much.
const AHEAD: usize = 4 << 20;
/// Held in memory at most, for files of unknown size.
const HELD_MAX: usize = 128 << 20;

/// A file name for what a server sent.
fn name_for(url: &str, disposition: Option<&str>) -> String {
    let said = disposition.and_then(|d| {
        let lower = d.to_ascii_lowercase();
        if let Some(i) = lower.find("filename*=") {
            let v = d[i + 10..].split(';').next().unwrap_or("").trim().trim_matches('"');
            let v = v.rsplit("''").next().unwrap_or(v);
            return Some(String::from_utf8_lossy(&super::percent_decode(v)).into_owned());
        }
        let i = lower.find("filename=")?;
        let v = d[i + 9..].trim_start();
        Some(if let Some(q) = v.strip_prefix('"') { q.split('"').next().unwrap_or("").into() } else { v.split(';').next().unwrap_or("").trim().into() })
    });
    let from_url = || String::from_utf8_lossy(&super::percent_decode(url.split(['?', '#']).next().unwrap_or("").trim_end_matches('/').rsplit('/').next().unwrap_or(""))).into_owned();
    // only the last part of a path, without characters file systems refuse
    let n = said.filter(|s: &String| !s.is_empty()).unwrap_or_else(from_url);
    let n: String = n.rsplit(['/', '\\']).next().unwrap_or("").chars().filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c)).take(120).collect();
    let n = n.trim().trim_start_matches('.').trim_end_matches('.');
    if n.is_empty() { "download".into() } else { n.into() }
}

fn read(mut o: Opened, pipe: Arc<Mutex<Pipe>>) {
    loop {
        // don't run ahead of the drive (or of the question where to save it)
        while pipe.lock().data.len() >= AHEAD {
            if crate::task::cancelled() {
                return;
            }
            crate::task::yield_now();
        }
        let mut piece = Vec::new();
        let end = match o.r.read(&mut piece) {
            Ok(true) => None,
            Ok(false) => Some(Ok(())),
            Err(e) => Some(Err(e)),
        };
        if crate::task::cancelled() {
            return;
        }
        {
            let mut p = pipe.lock();
            p.data.extend_from_slice(&piece);
            if end.is_some() {
                p.ended = end;
                return;
            }
        }
        crate::task::maybe_yield();
    }
}

/// Take over a response that turned out to be a file. Returns the download's number.
pub fn start(ask: Ask, o: Opened, private: bool) -> u32 {
    let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let encoding = o.r.header("content-encoding").filter(|e| *e != "identity").map(Into::into);
    let pipe = Arc::new(Mutex::new(Pipe::default()));
    let mut d = Download {
        id,
        url: o.url.clone(),
        name: name_for(&o.url, o.r.header("content-disposition")),
        path: String::new(),
        state: State::Asking,
        total: o.r.total.map(|n| n as u64),
        got: 0,
        written: 0,
        rate: 0,
        rate_at: (crate::time::uptime_ms(), 0),
        private,
        ask: Ask { url: o.url.clone(), post: None, ..ask },
        tag: o.r.header("etag").or(o.r.header("last-modified")).map(Into::into),
        writer: None,
        held: Vec::new(),
        encoding,
        pipe: pipe.clone(),
        task: None,
    };
    d.task = Some(crate::task::spawn("download", move || read(o, pipe)));
    LIST.lock().push(d);
    id
}

/// Look at every download, newest last.
pub fn with<T>(f: impl FnOnce(&mut Vec<Download>) -> T) -> T {
    f(&mut LIST.lock())
}

fn on(id: u32, f: impl FnOnce(&mut Download)) {
    if let Some(d) = LIST.lock().iter_mut().find(|d| d.id == id) {
        f(d);
    }
}

/// Save it at `path`.
pub fn save_at(id: u32, path: String) {
    on(id, |d| {
        d.path = path;
        d.state = State::Running;
    });
}

pub fn pause(id: u32) {
    on(id, |d| {
        if d.state == State::Running {
            d.stop();
            d.state = State::Paused;
        }
    });
}

/// Stop it and throw away what there is.
pub fn cancel(id: u32, vfs: &mut Vfs) {
    let mut l = LIST.lock();
    if let Some(i) = l.iter().position(|d| d.id == id) {
        let mut d = l.remove(i);
        d.stop();
        if let Some(w) = d.writer.take() {
            vfs.abort(w);
        }
    }
}

/// Drop finished and failed ones from the list.
pub fn clear_finished(vfs: &mut Vfs) {
    LIST.lock().retain_mut(|d| {
        let gone = matches!(d.state, State::Done | State::Failed(_));
        if let Some(w) = d.writer.take_if(|_| gone) {
            vfs.abort(w);
        }
        !gone
    });
}

/// Go on where it stopped, or start again if the server can't do that.
pub fn resume(id: u32) {
    on(id, |d| {
        let from = d.got;
        let pipe = Arc::new(Mutex::new(Pipe::default()));
        d.pipe = pipe.clone();
        d.state = State::Running;
        let mut ask = d.ask.clone();
        if from > 0 && d.encoding.is_none() {
            ask.extra = alloc::vec![("Range".into(), alloc::format!("bytes={from}-")), d.tag.clone().map(|t| ("If-Range".into(), t)).unwrap_or_default()];
        }
        d.task = Some(crate::task::spawn("download", move || {
            let end = match super::open(&ask) {
                Ok(o) if o.r.status == 206 => return read(o, pipe),
                Ok(o) if o.r.status == 200 => {
                    // from the beginning: skip what's already there
                    let mut o = o;
                    let mut skip = from as usize;
                    while skip > 0 {
                        let mut piece = Vec::new();
                        match o.r.read(&mut piece) {
                            Ok(true) => {
                                if piece.len() > skip {
                                    pipe.lock().data.extend_from_slice(&piece[skip..]);
                                }
                                skip = skip.saturating_sub(piece.len());
                            }
                            _ => {
                                pipe.lock().ended = Some(Err("the connection broke".into()));
                                return;
                            }
                        }
                        if crate::task::cancelled() {
                            return;
                        }
                    }
                    return read(o, pipe);
                }
                Ok(o) => Err(alloc::format!("the server answered {}", o.r.status)),
                Err(e) => Err(e),
            };
            pipe.lock().ended = Some(end);
        }));
    });
}

impl Download {
    fn stop(&mut self) {
        if let Some(t) = self.task.take() {
            t.cancel();
        }
    }

    /// 0..=1000, if the size is known.
    pub fn permille(&self) -> Option<u32> {
        self.total.filter(|&t| t > 0).map(|t| (self.got.min(t) * 1000 / t) as u32)
    }

    fn step(&mut self, vfs: &mut Vfs) -> Result<bool, String> {
        let (data, ended) = {
            let mut p = self.pipe.lock();
            if self.state == State::Asking {
                // (counted, but it waits in the pipe)
                self.got = p.data.len() as u64;
                return Ok(false);
            }
            (core::mem::take(&mut p.data), p.ended.take())
        };
        let msg = |e: crate::fs::FsError| e.msg();
        let hold = self.total.is_none() || self.encoding.is_some();
        if self.writer.is_none() && !hold {
            self.writer = Some(vfs.create(&self.path, self.total.unwrap_or(0)).map_err(msg)?);
        }
        if hold {
            self.held.extend_from_slice(&data);
            if self.held.len() > HELD_MAX {
                return Err("the file is too large to hold in memory, and the server didn't say its size".into());
            }
        } else if let Some(w) = self.writer {
            for piece in data.chunks(1 << 20) {
                vfs.write_at(w, self.written, piece).map_err(msg)?;
                self.written += piece.len() as u64;
            }
        }
        self.got = if hold { self.held.len() as u64 } else { self.written };
        let now = crate::time::uptime_ms();
        if now >= self.rate_at.0 + 1000 {
            let r = self.got.saturating_sub(self.rate_at.1) * 1000 / (now - self.rate_at.0);
            self.rate = if self.rate == 0 { r } else { (self.rate * 2 + r) / 3 };
            self.rate_at = (now, self.got);
        }
        match ended {
            None => Ok(false),
            Some(Err(e)) => Err(e),
            Some(Ok(())) => {
                if hold {
                    let body = super::decode_body(self.encoding.as_deref(), core::mem::take(&mut self.held));
                    self.got = body.len() as u64;
                    vfs.write(&self.path, &body).map_err(msg)?;
                } else if self.total.is_some_and(|t| t != self.written) {
                    return Err("the connection broke before the end".into());
                } else if let Some(w) = self.writer.take() {
                    vfs.close(w).map_err(msg)?;
                }
                self.total = Some(self.got);
                Ok(true)
            }
        }
    }
}

/// Write what has arrived; what finished or failed is told to `tell` (title, text, good news?).
/// True if any download is active.
pub fn step(vfs: &mut Vfs, tell: &mut dyn FnMut(&str, &str, bool)) -> bool {
    let mut l = LIST.lock();
    let mut active = false;
    for d in l.iter_mut().filter(|d| matches!(d.state, State::Asking | State::Running)) {
        active = true;
        match d.step(vfs) {
            Ok(false) => {}
            Ok(true) => {
                d.state = State::Done;
                d.task = None;
                if !d.private {
                    super::store::STORE.lock().add_done(&d.url, &d.path, d.got);
                }
                tell("Download complete", &alloc::format!("{} ({})", d.path, crate::fs::human_size(d.got)), true);
            }
            Err(e) => {
                d.stop();
                tell("Download stopped", &alloc::format!("{}: {e}", d.name), false);
                d.state = State::Failed(e);
            }
        }
    }
    active
}
