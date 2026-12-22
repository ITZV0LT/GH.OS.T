//! The installer's "Edit partitions" screen: each disk drawn as a bar, its partitions listed
//! below, and what can be done with the chosen one (make it smaller, delete it, make a new one
//! or put GH.OS.T in free space). It only edits a plan (crate::partplan); the installation
//! carries it out. Everything works with the keyboard: Tab, arrows, Space.

use crate::fs::human_size;
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect, blend};
use crate::input::Key;
use crate::partplan::{Kind, Layout, Seg};
use crate::storage::parted::FsKind;
use crate::ui::theme::Theme;
use crate::ui::widgets;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    Disk(usize),
    Seg(usize),
    /// The size bar (arrows change it).
    Size,
    Smaller,
    Bigger,
    Delete,
    Ghost,
    New(FsKind),
    Undo,
    Clear,
}

pub struct Editor {
    pub disks: Vec<Layout>,
    cur: usize,
    /// The chosen stretch of the current disk.
    sel: usize,
    acts: Vec<(Rect, Act)>,
    hover: Option<Act>,
    focus: usize,
    /// Dragging the size bar.
    drag: bool,
    /// The partition whose size is being changed (its changes are one undo step).
    sizing: Option<(usize, usize)>,
    pub error: Option<String>,
    /// "Clear this disk" was pressed once.
    sure: bool,
}

impl Editor {
    pub fn new(disks: Vec<Layout>) -> Editor {
        // start where there's something to do: the disk with the most free space
        let free = |l: &Layout| l.segs().iter().map(|s| if let Seg::Free(a, b) = s { (b - a) * l.ss } else { 0 }).max().unwrap_or(0);
        let cur = (0..disks.len()).max_by_key(|&i| free(&disks[i])).unwrap_or(0);
        let mut e = Editor { disks, cur, sel: 0, acts: Vec::new(), hover: None, focus: 0, drag: false, sizing: None, error: None, sure: false };
        e.pick_default();
        e
    }

    /// Choose the biggest free stretch, else the biggest partition.
    fn pick_default(&mut self) {
        let Some(l) = self.disks.get(self.cur) else { return };
        let segs = l.segs();
        let len = |s: &Seg| match s {
            Seg::Free(a, b) if (b - a) * l.ss >= 64 << 20 => (1, b - a),
            Seg::Free(a, b) => (0, b - a),
            Seg::Part(i) => (0, l.parts[*i].last - l.parts[*i].first),
        };
        self.sel = (0..segs.len()).max_by_key(|&i| len(&segs[i])).unwrap_or(0);
    }

    /// The disk GH.OS.T goes on, when it has a place.
    pub fn ghost_disk(&self) -> Option<&Layout> {
        self.disks.iter().find(|l| l.ghost().is_some())
    }

    /// The disks with something planned.
    pub fn changed(&self) -> Vec<Layout> {
        self.disks.iter().filter(|l| l.changed()).cloned().collect()
    }

    fn chosen(&self) -> Option<Seg> {
        self.disks.get(self.cur)?.segs().get(self.sel).copied()
    }

    /// Choose the stretch that starts at (or holds) block `at`.
    fn choose_at(&mut self, at: u64) {
        let Some(l) = self.disks.get(self.cur) else { return };
        let holds = |s: &Seg| {
            let (a, b) = match s {
                Seg::Free(a, b) => (*a, *b),
                Seg::Part(i) => (l.parts[*i].first, l.parts[*i].last),
            };
            at <= b && a <= at + (1 << 20) / l.ss
        };
        self.sel = l.segs().iter().position(holds).unwrap_or(0);
    }

    fn act(&mut self, a: Act, delta: i32) {
        self.error = None;
        if a != Act::Clear {
            self.sure = false;
        }
        if !matches!(a, Act::Size | Act::Smaller | Act::Bigger) {
            self.sizing = None;
        }
        let cur = self.cur;
        let seg = self.chosen();
        let r = match (a, seg) {
            (Act::Disk(i), _) => {
                self.cur = i;
                self.pick_default();
                Ok(())
            }
            (Act::Seg(i), _) => {
                self.sel = i;
                Ok(())
            }
            (Act::Size | Act::Smaller | Act::Bigger, Some(Seg::Part(i))) => {
                let up = match a {
                    Act::Smaller => false,
                    Act::Bigger => true,
                    _ => delta > 0,
                };
                let l = &self.disks[cur];
                let (step, now) = (l.step(i), l.size(&l.parts[i]));
                // land on whole steps
                self.set_size(i, if up { (now / step + 1) * step } else { now.saturating_sub(1) / step * step })
            }
            (Act::Delete, Some(Seg::Part(i))) => {
                let l = &mut self.disks[cur];
                let first = l.parts[i].first;
                let r = l.remove(i);
                self.choose_at(first);
                r
            }
            (Act::Ghost, Some(Seg::Free(from, to))) => {
                // GH.OS.T has one place, on one disk
                let need_other = self.disks.iter().position(|l| l.ghost().is_some()).filter(|&d| d != cur);
                let r = self.disks[cur].create(from, to, Kind::Ghost);
                if let (Ok(_), Some(d)) = (&r, need_other) {
                    if let Some(i) = self.disks[d].parts.iter().position(|p| p.kind == Kind::Ghost) {
                        let _ = self.disks[d].remove(i);
                    }
                }
                self.choose_at(from);
                r.map(|_| ())
            }
            (Act::New(k), Some(Seg::Free(from, to))) => {
                let r = self.disks[cur].create(from, to, Kind::New(k));
                self.choose_at(from);
                r.map(|_| ())
            }
            (Act::Undo, _) => {
                let l = &mut self.disks[cur];
                l.undo();
                self.sel = self.sel.min(l.segs().len().saturating_sub(1));
                Ok(())
            }
            (Act::Clear, _) => {
                if self.sure || self.disks[cur].parts.is_empty() {
                    self.disks[cur].clear();
                    self.sure = false;
                    self.sel = 0;
                } else {
                    self.sure = true;
                }
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = r {
            self.error = Some(e);
        }
    }

    fn set_size(&mut self, i: usize, bytes: u64) -> Result<(), String> {
        let first = self.sizing != Some((self.cur, i));
        self.sizing = Some((self.cur, i));
        self.disks[self.cur].resize(i, bytes, first)
    }

    /// The pointer is at `px` on the size bar.
    fn size_to(&mut self, px: i32) {
        let Some((bar, _)) = self.acts.iter().find(|a| a.1 == Act::Size).copied() else { return };
        let Some(Seg::Part(i)) = self.chosen() else { return };
        let Ok((_, max)) = self.disks[self.cur].limits(i) else { return };
        let step = self.disks[self.cur].step(i).min(1 << 30);
        let want = (px - bar.x).clamp(0, bar.w) as u64 * (max / bar.w.max(1) as u64);
        // the last pixels mean "all of it"
        let want = if bar.right() - px < 4 { max } else { want / step * step };
        if let Err(e) = self.set_size(i, want) {
            self.error = Some(e);
        }
    }

    // ------------------------------------------------------------ drawing

    fn button(&mut self, cv: &mut Canvas, th: &Theme, r: Rect, label: &str, a: Act, primary: bool) {
        widgets::button(cv, th, r, label, primary, self.hover == Some(a));
        if self.focus == self.acts.len() {
            cv.round_stroke(r.inset(-3), th.radius.min(8) + 3, th.accent, 255);
        }
        self.acts.push((r, a));
    }

    /// Draws the editor from `y` down; returns the y below it.
    pub fn draw(&mut self, cv: &mut Canvas, th: &Theme, x: i32, mut y: i32, w: i32) -> i32 {
        self.acts.clear();
        if self.disks.is_empty() {
            return y + font::draw_wrapped(cv, x, y, "No disk to change was found.", th.warn, Style::Body, w);
        }
        self.cur = self.cur.min(self.disks.len() - 1);
        y += font::draw_wrapped(cv, x, y, "Choose a part of the disk, then what to do with it. This is only a plan: nothing changes until you press Install.", th.dim, Style::Body, w) + 14;

        // ---- which disk
        if self.disks.len() > 1 {
            let names: Vec<String> = self.disks.iter().map(|l| l.name.clone()).collect();
            let mut bx = x;
            for (i, n) in names.iter().enumerate() {
                let bw = (font::width(n, Style::Bold) + 32).min(w);
                if bx + bw > x + w && bx > x {
                    bx = x;
                    y += 42;
                }
                self.button(cv, th, Rect::new(bx, y, bw, 34), n, Act::Disk(i), i == self.cur);
                bx += bw + 8;
            }
            y += 48;
        } else {
            font::draw_fit(cv, x, y, &self.disks[0].name, th.text, Style::Bold, w);
            y += 28;
        }

        // ---- the disk as a bar, parts in proportion (but wide enough to click)
        let l = self.disks[self.cur].clone();
        let segs = l.segs();
        self.sel = self.sel.min(segs.len().saturating_sub(1));
        let bounds = |s: &Seg| match s {
            Seg::Free(a, b) => (*a, *b),
            Seg::Part(i) => (l.parts[*i].first, l.parts[*i].last),
        };
        let bar = Rect::new(x, y, w, 54);
        cv.round_rect(bar, 6, th.bg, 255);
        let total: u64 = segs.iter().map(|s| bounds(s).1 - bounds(s).0 + 1).sum::<u64>().max(1);
        let least = 14;
        let spare = (w - least * segs.len() as i32).max(0) as u64;
        let palette = [0x7FB2FF, 0xA97CFF, 0x3DFFB0, 0xFFB547, 0xFF6B9A, 0x5BC8D8, 0xC9D36A, 0xD88BE8, 0x8FA3B8];
        let colour = |i: usize| match l.parts[i].kind {
            Kind::Ghost => th.accent,
            _ => palette[i % palette.len()],
        };
        let mut bx = x;
        for (k, s) in segs.iter().enumerate() {
            let (a, b) = bounds(s);
            let sw = least + (spare as u128 * (b - a + 1) as u128 / total as u128) as i32;
            let r = Rect::new(bx, y, sw - 2, bar.h);
            let sel = k == self.sel;
            let c = match s {
                Seg::Part(i) => blend(th.surface2, colour(*i), if sel { 170 } else { 100 }),
                Seg::Free(..) => blend(th.surface2, th.bg, if sel { 60 } else { 160 }),
            };
            cv.round_rect(r, 5, c, 255);
            if let Seg::Part(i) = s {
                // files, darker, from the left
                if let Some(u) = l.parts[*i].used {
                    let uw = (r.w as u128 * u as u128 / l.size(&l.parts[*i]).max(1) as u128) as i32;
                    cv.fill(Rect::new(r.x + 2, r.bottom() - 7, uw.clamp(0, r.w - 4), 5), colour(*i));
                }
            }
            cv.round_stroke(r, 5, if sel { th.text } else if self.hover == Some(Act::Seg(k)) { th.dim } else { th.border }, 255);
            if r.w > 60 {
                let (n, size) = match s {
                    Seg::Part(i) => (l.parts[*i].label(), l.size(&l.parts[*i])),
                    Seg::Free(a, b) => ("Free space".to_string(), (b - a + 1) * l.ss),
                };
                font::draw_fit(cv, r.x + 8, r.y + 8, &n, th.text, Style::Bold, r.w - 14);
                font::draw_fit(cv, r.x + 8, r.y + 27, &human_size(size), th.text, Style::Small, r.w - 14);
            }
            self.acts.push((r, Act::Seg(k)));
            bx += sw;
        }
        y += bar.h + 12;
        // ---- the list
        for (k, s) in segs.iter().enumerate() {
            let row = Rect::new(x, y, w, 36);
            let sel = k == self.sel;
            if sel || self.hover == Some(Act::Seg(k)) {
                cv.round_rect(row, 6, if sel { blend(th.surface2, th.accent, 40) } else { th.surface2 }, 255);
            }
            if self.focus == self.acts.len() {
                cv.round_stroke(row, 6, th.accent, 255);
            }
            self.acts.push((row, Act::Seg(k)));
            let chip = Rect::new(row.x + 12, row.y + 11, 14, 14);
            let (name, fs, size, note, warn) = match s {
                Seg::Free(a, b) => {
                    cv.round_stroke(chip, 3, th.dim, 255);
                    ("Free space".to_string(), String::new(), (b - a + 1) * l.ss, String::new(), false)
                }
                Seg::Part(i) => {
                    let p = &l.parts[*i];
                    cv.round_rect(chip, 3, colour(*i), 255);
                    let was = (p.was_last - p.first + 1) * l.ss;
                    let note = match (&p.kind, p.used) {
                        (Kind::Existing { .. }, _) if p.last != p.was_last => format!("gets smaller (now {})", human_size(was)),
                        (Kind::Existing { .. }, Some(u)) => format!("{} of files", human_size(u)),
                        (Kind::Existing { .. }, None) => String::new(),
                        (Kind::Ghost, _) => "new".into(),
                        (Kind::New(_), _) => "new, empty".into(),
                    };
                    (p.label(), p.fs.clone(), l.size(p), note, p.last != p.was_last && matches!(p.kind, Kind::Existing { .. }))
                }
            };
            font::draw_fit(cv, row.x + 38, row.y + 10, &name, if matches!(s, Seg::Free(..)) { th.dim } else { th.text }, Style::Bold, w * 38 / 100 - 44);
            font::draw_fit(cv, row.x + w * 38 / 100, row.y + 10, &fs, th.dim, Style::Body, w * 20 / 100 - 8);
            font::draw(cv, row.x + w * 58 / 100, row.y + 10, &human_size(size), th.text, Style::Body);
            font::draw_fit(cv, row.x + w * 72 / 100, row.y + 10, &note, if warn { th.accent } else { th.dim }, Style::Body, w * 28 / 100 - 12);
            y += 38;
        }
        y += 10;
        cv.hline(x, y, w, th.border);
        y += 14;

        // ---- what can be done with the chosen one
        match segs.get(self.sel) {
            Some(&Seg::Part(i)) => {
                let p = &l.parts[i];
                let limits = l.limits(i);
                match &limits {
                    Ok((min, max)) => {
                        y = self.draw_size(cv, th, x, y, w, l.size(p), *min, *max, p.used);
                        let what = if matches!(p.kind, Kind::Existing { .. }) { "It can have" } else { "Size:" };
                        font::draw_fit(cv, x, y, &format!("{what} {} to {}. Drag the bar, or use - and +.", human_size(*min), human_size(*max)), th.faint, Style::Body, w);
                        y += 28;
                    }
                    Err(why) => y += font::draw_wrapped(cv, x, y, why, th.dim, Style::Body, w) + 10,
                }
                let existing = matches!(p.kind, Kind::Existing { .. });
                if l.has_gpt() {
                    let label = if existing { "Delete" } else { "Remove from the plan" };
                    let bw = font::width(label, Style::Bold) + 36;
                    self.button(cv, th, Rect::new(x, y, bw, 34), label, Act::Delete, false);
                    if existing {
                        let mut note = "Deleting it loses everything in it.".to_string();
                        if let Some(c) = p.caution {
                            note = format!("{c} {note}");
                        }
                        font::draw_fit(cv, x + bw + 14, y + 8, &note, th.warn, Style::Body, w - bw - 14);
                    }
                    y += 46;
                }
            }
            Some(&Seg::Free(..)) => {
                let first = !self.disks.iter().any(|d| d.ghost().is_some());
                let label = "Put GH.OS.T here";
                let bw = font::width(label, Style::Bold) + 40;
                self.button(cv, th, Rect::new(x, y, bw, 38), label, Act::Ghost, first);
                font::draw_fit(cv, x + bw + 14, y + 10, "Its system partition (512 MB) and one for your files.", th.dim, Style::Body, w - bw - 14);
                y += 52;
                font::draw(cv, x, y + 8, "Or a new partition:", th.dim, Style::Body);
                let mut bx = x + font::width("Or a new partition:", Style::Body) + 14;
                for k in FsKind::ALL {
                    let short = match k {
                        FsKind::HfsPlus => "HFS+",
                        k => k.name(),
                    };
                    let bw = font::width(short, Style::Bold) + 26;
                    if bx + bw > x + w {
                        bx = x;
                        y += 40;
                    }
                    self.button(cv, th, Rect::new(bx, y, bw, 32), short, Act::New(k), false);
                    bx += bw + 8;
                }
                y += 34;
                if let Some(Act::New(k)) = self.hover.or(self.acts.get(self.focus).map(|a| a.1)) {
                    font::draw_fit(cv, x, y + 8, &format!("{}: {}", k.name(), k.about()), th.faint, Style::Body, w);
                }
                y += 32;
            }
            None => y += font::draw_wrapped(cv, x, y, if l.has_gpt() { "This disk is empty." } else { "This disk has no partition table GH.OS.T can use. Clear it to start over." }, th.dim, Style::Body, w) + 10,
        }

        // ---- the whole disk
        cv.hline(x, y, w, th.border);
        y += 14;
        if l.can_undo() {
            self.button(cv, th, Rect::new(x, y, 90, 34), "Undo", Act::Undo, false);
        }
        let label = if self.sure { "Click again: everything on this disk goes" } else { "Clear this disk" };
        let cw = font::width(label, Style::Bold) + 36;
        if !l.fresh {
            self.button(cv, th, Rect::new(x + w - cw, y, cw, 34), label, Act::Clear, false);
            if self.sure {
                cv.round_stroke(Rect::new(x + w - cw, y, cw, 34), 6, th.bad, 255);
            }
        }
        y += 48;

        // ---- the plan so far, on every disk
        font::draw(cv, x, y, "The plan", th.accent, Style::Bold);
        y += 26;
        let many = self.disks.iter().filter(|l| l.changed()).count() > 1;
        let mut any = false;
        for d in &self.disks {
            for c in d.changes() {
                any = true;
                let t = if many { format!("- {}: {c}", d.name) } else { format!("- {c}") };
                y += font::draw_wrapped(cv, x, y, &t, th.text, Style::Body, w) + 4;
            }
        }
        if !any {
            font::draw(cv, x, y, "Nothing yet.", th.faint, Style::Body);
            y += 24;
        } else if !self.disks.iter().any(|d| d.ghost().is_some()) {
            font::draw_fit(cv, x, y, "GH.OS.T still needs a place: choose free space and press \"Put GH.OS.T here\".", th.warn, Style::Body, w);
            y += 24;
        }
        self.focus = self.focus.min(self.acts.len().saturating_sub(1));
        y
    }

    /// The size bar: how much of the most it can have a partition gets. Returns the y below.
    #[allow(clippy::too_many_arguments)]
    fn draw_size(&mut self, cv: &mut Canvas, th: &Theme, x: i32, y: i32, w: i32, size: u64, min: u64, max: u64, used: Option<u64>) -> i32 {
        let bw = 34;
        let down = Rect::new(x, y, bw, 32);
        let up = Rect::new(x + w - bw, y, bw, 32);
        let bar = Rect::new(down.right() + 10, y, up.x - down.right() - 20, 32);
        for (r, a, plus) in [(down, Act::Smaller, false), (up, Act::Bigger, true)] {
            cv.round_rect(r, 6, if self.hover == Some(a) { th.hover } else { th.surface2 }, 255);
            cv.round_stroke(r, 6, th.border, 255);
            let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
            cv.fill(Rect::new(cx - 7, cy - 1, 14, 3), th.text);
            if plus {
                cv.fill(Rect::new(cx - 1, cy - 7, 3, 14), th.text);
            }
        }
        let px = |b: u64| (b as u128 * bar.w as u128 / max.max(1) as u128) as i32;
        cv.round_rect(bar, 6, th.bg, 255);
        let sw = px(size).clamp(8, bar.w);
        cv.round_rect(Rect::new(bar.x, bar.y, sw, bar.h), 6, blend(th.surface2, th.accent, 120), 255);
        if let Some(u) = used {
            cv.fill(Rect::new(bar.x, bar.bottom() - 6, px(u).min(sw), 6), th.accent);
        }
        // it can't go below here
        cv.vline(bar.x + px(min).min(bar.w - 1), bar.y, bar.h, th.warn);
        cv.fill(Rect::new(bar.x + sw - 4, bar.y + 4, 3, bar.h - 8), th.text);
        cv.round_stroke(bar, 6, if self.focus == self.acts.len() { th.accent } else { th.border }, 255);
        let mut label = human_size(size);
        if max > size {
            label = format!("{label}   ({} left free)", human_size(max - size));
        }
        font::draw_fit(cv, bar.x + 12, bar.y + 8, &label, th.text, Style::Bold, bar.w - 24);
        self.acts.push((bar, Act::Size));
        self.acts.push((down, Act::Smaller));
        self.acts.push((up, Act::Bigger));
        bar.bottom() + 10
    }

    // ------------------------------------------------------------ input

    fn at(&self, x: i32, y: i32) -> Option<usize> {
        self.acts.iter().rposition(|(r, _)| r.contains(x, y))
    }

    pub fn moved(&mut self, x: i32, y: i32) -> bool {
        if self.drag {
            self.size_to(x);
            return true;
        }
        let h = self.at(x, y).map(|i| self.acts[i].1);
        let c = h != self.hover;
        self.hover = h;
        c
    }

    pub fn down(&mut self, x: i32, y: i32) -> bool {
        let Some(i) = self.at(x, y) else { return false };
        let a = self.acts[i].1;
        self.focus = i;
        if a == Act::Size {
            self.drag = true;
            self.size_to(x);
        } else {
            self.act(a, 1);
        }
        true
    }

    pub fn up(&mut self) {
        self.drag = false;
        self.sizing = None; // the next drag is its own undo step
    }

    /// Scrolling over the size bar changes the size.
    pub fn wheel(&mut self, x: i32, y: i32, lines: i32) -> bool {
        match self.at(x, y).map(|i| self.acts[i].1) {
            Some(Act::Size | Act::Smaller | Act::Bigger) => {
                self.act(Act::Size, lines.signum());
                true
            }
            _ => false,
        }
    }

    /// Where the focused control is (to scroll to it).
    pub fn focus_rect(&self) -> Option<Rect> {
        self.acts.get(self.focus).map(|a| a.0)
    }

    pub fn key(&mut self, key: Key, shift: bool) -> bool {
        let n = self.acts.len().max(1);
        // Tab goes over the list, not over the bar that shows the same
        let bar_dup = |e: &Self, i: usize| matches!(e.acts.get(i), Some((r, Act::Seg(_))) if r.h > 40);
        let step = |e: &mut Self, d: usize| {
            for _ in 0..n {
                e.focus = (e.focus + d) % n;
                if !bar_dup(e, e.focus) {
                    break;
                }
            }
        };
        match key {
            Key::Tab if shift => step(self, n - 1),
            Key::Tab | Key::Down => step(self, 1),
            Key::Up => step(self, n - 1),
            Key::Left | Key::Right => {
                let d = if key == Key::Left { -1 } else { 1 };
                match self.acts.get(self.focus).map(|a| a.1) {
                    Some(Act::Size | Act::Smaller | Act::Bigger) => self.act(Act::Size, d),
                    _ => step(self, if d < 0 { n - 1 } else { 1 }),
                }
            }
            Key::Char(' ') | Key::Enter => {
                if let Some((_, a)) = self.acts.get(self.focus).copied() {
                    if a != Act::Size {
                        self.act(a, 1);
                    }
                }
            }
            _ => return false,
        }
        true
    }
}
