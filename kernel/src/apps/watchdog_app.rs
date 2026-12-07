//! Watchdog security center: status, scans, events and quarantine.

use super::{Action, App, AppId, Level, Mouse, Sys};
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Rect};
use crate::input::KeyEvent;
use crate::settings;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use crate::watchdog::{self, Finding, QUARANTINE};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

const T_QUICK: u32 = 1;
const T_FULL: u32 = 2;
const T_TOGGLE: u32 = 3;
const T_SETTINGS: u32 = 4;
const T_TAB: u32 = 10;
const T_RESTORE: u32 = 100;
const T_DELETE: u32 = 300;

const TABS: &[&str] = &["Last scan", "Event log", "Quarantine", "Engine"];

pub struct WatchdogApp {
    tab: usize,
    hits: Hits,
    hover: Option<u32>,
    last_scan: Option<(String, u64, Vec<(String, Finding)>)>,
    scroll: i32,
}

impl WatchdogApp {
    pub fn new() -> Self {
        WatchdogApp { tab: 0, hits: Hits::default(), hover: None, last_scan: None, scroll: 0 }
    }

    fn run_scan(&mut self, root: &str, sys: &mut Sys) {
        let (n, hits) = watchdog::scan_tree(&sys.vfs, root);
        if !hits.is_empty() {
            let mut st = watchdog::STATS.lock();
            st.threats += hits.len() as u64;
            for (p, f) in &hits {
                st.events.push(watchdog::Event { ms: crate::time::uptime_ms(), path: p.clone(), finding: f.clone(), action: "detected (scan)" });
            }
        }
        let level = if hits.is_empty() { Level::Success } else { Level::Warning };
        sys.notify("Scan complete", &format!("{n} files scanned, {} findings in {root}", hits.len()), level);
        self.last_scan = Some((root.into(), n, hits));
        self.tab = 0;
    }
}

impl App for WatchdogApp {
    fn id(&self) -> AppId {
        AppId::Watchdog
    }
    fn default_size(&self) -> (i32, i32) {
        (980, 660)
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        cv.fill(r, th.surface);
        let on = settings::on("wd_enabled");
        // hero
        let hero = Rect::new(r.x + 20, r.y + 20, r.w - 40, 150);
        cv.round_rect(hero, th.radius, th.surface2, 255);
        cv.round_stroke(hero, th.radius, th.border, 255);
        let c = if on { th.ok } else { th.bad };
        cv.circle((hero.x + 80) as f32, (hero.y + 75) as f32, 52.0, c, 30);
        icons::draw(cv, Icon::Shield, Rect::new(hero.x + 44, hero.y + 39, 72, 72), c);
        font::draw_fit(cv, hero.x + 156, hero.y + 30, if on { "You're protected" } else { "Protection is off" }, th.text, Style::Huge, hero.w - 176);
        let (scanned, threats, quarantined) = {
            let s = watchdog::STATS.lock();
            (s.scanned, s.threats, s.quarantined)
        };
        let sub = format!("{scanned} files scanned  ·  {threats} threats found  ·  {quarantined} quarantined");
        font::draw_fit(cv, hero.x + 156, hero.y + 74, &sub, th.dim, Style::Body, hero.w - 176);
        let mut bx = hero.x + 156;
        for (tag, label, primary) in [
            (T_QUICK, "Quick scan (home)", true),
            (T_FULL, "Full scan", false),
            (T_TOGGLE, if on { "Turn off" } else { "Turn on" }, false),
            (T_SETTINGS, "Settings", false),
        ] {
            let w = font::width(label, Style::Bold) + 30;
            let b = Rect::new(bx, hero.y + 102, w, 34);
            self.hits.add(b, tag);
            widgets::button(cv, th, b, label, primary, self.hover == Some(tag));
            bx += w + 8;
        }
        // tabs
        let mut x = r.x + 20;
        let ty = hero.bottom() + 16;
        for (i, t) in TABS.iter().enumerate() {
            let w = font::width(t, Style::Bold) + 28;
            let tr = Rect::new(x, ty, w, 34);
            let tag = T_TAB + i as u32;
            self.hits.add(tr, tag);
            if i == self.tab || self.hover == Some(tag) {
                cv.round_rect(tr, 6, if i == self.tab { th.accent_soft() } else { th.hover }, 255);
            }
            font::draw(cv, tr.x + 14, widgets::text_y(tr, Style::Bold), t, if i == self.tab { th.accent } else { th.text }, Style::Bold);
            x += w + 6;
        }
        let body = Rect::new(r.x + 20, ty + 46, r.w - 40, r.bottom() - ty - 60);
        let old = cv.set_clip(body.intersect(&cv.clip()));
        let mut y = body.y - self.scroll;
        let line = |cv: &mut Canvas, y: &mut i32, sev: &str, a: &str, b: &str, col: u32| {
            widgets::pill(cv, body.x, *y, sev, 0x0, col);
            font::draw_fit(cv, body.x + 90, *y + 2, a, th.text, Style::Body, body.w - 100);
            font::draw_fit(cv, body.x + 90, *y + 22, b, th.dim, Style::Body, body.w - 100);
            *y += 50;
        };
        let sev_color = |s: watchdog::Severity| match s {
            watchdog::Severity::Critical | watchdog::Severity::High => th.bad,
            watchdog::Severity::Medium => th.warn,
            _ => th.accent,
        };
        match self.tab {
            0 => match &self.last_scan {
                None => {
                    font::draw(cv, body.x, y, "No scan has been run yet this session.", th.dim, Style::Body);
                    font::draw(cv, body.x, y + 22, "Scan-on-access checks every file when it is opened.", th.faint, Style::Body);
                }
                Some((root, n, hits)) => {
                    font::draw_fit(cv, body.x, y, &format!("Scanned {n} files in {root}"), th.text, Style::Bold, body.w);
                    y += 32;
                    if hits.is_empty() {
                        font::draw(cv, body.x, y, "No threats found.", th.ok, Style::Body);
                    }
                    for (p, f) in hits {
                        line(cv, &mut y, f.severity.label(), &format!("{} - {}", f.rule, p), &f.detail, sev_color(f.severity));
                    }
                }
            },
            1 => {
                let events = watchdog::STATS.lock().events.clone();
                if events.is_empty() {
                    font::draw(cv, body.x, y, "No security events.", th.dim, Style::Body);
                }
                for e in events.iter().rev() {
                    let when = crate::apps::explorer::fmt_uptime(e.ms);
                    line(cv, &mut y, e.finding.severity.label(), &format!("{} - {}", e.finding.rule, e.path), &format!("{when}  ·  {}  ·  {}", e.action, e.finding.detail), sev_color(e.finding.severity));
                }
            }
            2 => {
                let items: Vec<String> = sys
                    .vfs
                    .list(QUARANTINE)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| e.name.ends_with(".quarantined"))
                    .map(|e| e.name)
                    .collect();
                if items.is_empty() {
                    font::draw(cv, body.x, y, "Quarantine is empty.", th.dim, Style::Body);
                }
                for (i, name) in items.iter().enumerate() {
                    let qp = format!("{QUARANTINE}/{name}");
                    let origin = sys.vfs.read_string(&format!("{qp}.origin")).unwrap_or_default();
                    icons::draw(cv, Icon::Lock, Rect::new(body.x, y + 4, 24, 24), th.warn);
                    font::draw_fit(cv, body.x + 40, y, &origin, th.text, Style::Body, body.w - 300);
                    font::draw_fit(cv, body.x + 40, y + 20, name, th.faint, Style::Body, body.w - 300);
                    let rb = Rect::new(body.right() - 230, y + 2, 110, 32);
                    let db = Rect::new(body.right() - 112, y + 2, 110, 32);
                    self.hits.add(rb, T_RESTORE + i as u32);
                    self.hits.add(db, T_DELETE + i as u32);
                    widgets::button(cv, th, rb, "Restore", false, self.hover == Some(T_RESTORE + i as u32));
                    widgets::button(cv, th, db, "Delete", false, self.hover == Some(T_DELETE + i as u32));
                    y += 52;
                }
            }
            _ => {
                let rows = [
                    ("Signature rules", "Byte patterns of known threats, including the EICAR test file"),
                    ("Disguise detection", "Extension vs. real content, double extensions, RTL-override names"),
                    ("Heuristics", "Suspicious commands in scripts (shadow-copy deletion, reverse shells, ...)"),
                    ("Autorun neutralizer", "autorun.inf files are flagged and never executed"),
                    ("Scan on access", "Explorer, Terminal and apps ask Watchdog before opening any file"),
                    ("Quarantine", "Threats are moved to /system/watchdog/quarantine and can be restored"),
                ];
                for (a, b) in rows {
                    icons::draw(cv, Icon::Shield, Rect::new(body.x, y + 4, 22, 22), th.accent);
                    font::draw(cv, body.x + 36, y, a, th.text, Style::Bold);
                    font::draw_fit(cv, body.x + 36, y + 20, b, th.dim, Style::Body, body.w - 40);
                    y += 50;
                }
                font::draw_wrapped(cv, body.x, y + 6, "Planned: archive deep-scan, YARA-compatible rules, signed rule updates.", th.faint, Style::Body, body.w);
            }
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
                self.scroll = (self.scroll - lines * 20).max(0);
                true
            }
            Mouse::Down { x, y, .. } => {
                match self.hits.at(x, y).map(|(t, _)| t) {
                    Some(T_QUICK) => self.run_scan("/home/ghost", sys),
                    Some(T_FULL) => self.run_scan("/", sys),
                    Some(T_TOGGLE) => sys.actions.push(Action::SetSetting("wd_enabled", !settings::on("wd_enabled") as i32)),
                    Some(T_SETTINGS) => sys.actions.push(Action::Open(AppId::Settings, Some("cat:Watchdog & Security".into()))),
                    Some(t) if (T_TAB..T_RESTORE).contains(&t) => {
                        self.tab = (t - T_TAB) as usize;
                        self.scroll = 0;
                    }
                    Some(t) if t >= T_RESTORE => {
                        let items: Vec<String> = sys
                            .vfs
                            .list(QUARANTINE)
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|e| e.name.ends_with(".quarantined"))
                            .map(|e| e.name)
                            .collect();
                        let restore = t < T_DELETE;
                        let i = (t - if restore { T_RESTORE } else { T_DELETE }) as usize;
                        if let Some(name) = items.get(i) {
                            let qp = format!("{QUARANTINE}/{name}");
                            if restore {
                                match watchdog::restore(&mut sys.vfs, &qp) {
                                    Ok(p) => sys.notify("Restored", &p, Level::Info),
                                    Err(e) => sys.notify("Restore failed", &e.msg(), Level::Warning),
                                }
                            } else {
                                let _ = sys.vfs.remove(&qp);
                                let _ = sys.vfs.remove(&format!("{qp}.origin"));
                                sys.notify("Deleted from quarantine", name, Level::Success);
                            }
                        }
                    }
                    _ => {}
                }
                true
            }
            Mouse::Up { .. } => false,
        }
    }

    fn key(&mut self, _k: KeyEvent, _sys: &mut Sys) -> bool {
        false
    }
}
