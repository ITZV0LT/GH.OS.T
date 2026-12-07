//! Task Manager, laid out like the Windows one: a navigation rail with Processes, Performance,
//! Startup apps, Users, Details and Services. Per-app CPU, memory and disk numbers come from
//! the kernel's accounting (`perf`), so they are measured, not estimated.

use super::{Action, App, AppId, Level, Mouse, Sys, WinCmd};
use crate::drivers::State;
use crate::gfx::font::{self, Style};
use crate::gfx::icons::{self, Icon};
use crate::gfx::{Canvas, Color, Rect, blend};
use crate::input::{Key, KeyEvent};
use crate::perf;
use crate::settings;
use crate::ui::menu::MenuItem;
use crate::ui::theme::Theme;
use crate::ui::widgets::{self, Hits};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

const PAGES: &[(&str, Icon)] = &[
    ("Processes", Icon::Taskbar),
    ("Performance", Icon::Chart),
    ("Startup apps", Icon::Restart),
    ("Users", Icon::Accessibility),
    ("Details", Icon::Text),
    ("Services", Icon::Gear),
];
const P_PROC: usize = 0;
const P_PERF: usize = 1;
const P_START: usize = 2;
const P_USERS: usize = 3;
const P_DETAILS: usize = 4;
const P_SERVICES: usize = 5;

const T_NAV: u32 = 1;
const T_SEARCH: u32 = 20;
const T_BTN: u32 = 30;
const T_COL: u32 = 50;
const T_PERF: u32 = 80;
const T_ROW: u32 = 1000;

const RAIL: i32 = 210;
const HEAD: i32 = 64;
const ROW_H: i32 = 32;

/// Startup choices in Settings (index into the `startup_app` setting).
const STARTUP: &[(AppId, i32)] = &[(AppId::Explorer, 1), (AppId::Terminal, 2), (AppId::TaskManager, 3), (AppId::Settings, 4)];

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowKey {
    Window(u32),
    System,
    Driver(usize),
    Startup(usize),
    User,
}

#[derive(Clone, Copy, Default)]
struct Stat {
    cpu: f32,
    mem: i64,
    disk: f64,
}

#[derive(Clone)]
struct ProcRow {
    key: RowKey,
    icon: Icon,
    name: String,
    status: String,
    cpu: Option<f32>,
    mem: Option<i64>,
    disk: Option<f64>,
}

pub struct TaskManager {
    page: usize,
    sel: Option<RowKey>,
    scroll: i32,
    hits: Hits,
    hover: Option<u32>,
    last: u64,
    prev: BTreeMap<u32, (perf::Sample, u64)>,
    stats: BTreeMap<u32, Stat>,
    /// Column to sort processes by (0 name, 1 status, 2 cpu, 3 memory, 4 disk) and direction.
    sort: (usize, bool),
    query: String,
    search_focus: bool,
    perf_sel: usize,
    cpu_hist: VecDeque<f32>,
    mem_hist: VecDeque<f32>,
    disk_hist: BTreeMap<u32, VecDeque<f32>>,
    disk_prev: BTreeMap<u32, (u64, u64, u64)>,
    disk_rate: BTreeMap<u32, (f64, f64)>,
    /// Network bytes/s and the last (bytes, tsc) sample.
    net_rate: f64,
    net_prev: Option<(u64, u64)>,
    rows: Vec<RowKey>,
    list_rect: Rect,
}

impl TaskManager {
    pub fn new() -> Self {
        TaskManager {
            page: 0,
            sel: None,
            scroll: 0,
            hits: Hits::default(),
            hover: None,
            last: 0,
            prev: BTreeMap::new(),
            stats: BTreeMap::new(),
            sort: (2, true),
            query: String::new(),
            search_focus: false,
            perf_sel: 0,
            cpu_hist: VecDeque::new(),
            mem_hist: VecDeque::new(),
            disk_hist: BTreeMap::new(),
            disk_prev: BTreeMap::new(),
            disk_rate: BTreeMap::new(),
            net_rate: 0.0,
            net_prev: None,
            rows: Vec::new(),
            list_rect: Rect::default(),
        }
    }

    /// Take a new measurement (once per second).
    fn sample(&mut self, sys: &Sys) {
        let now = crate::arch::rdtsc();
        let hz = crate::time::tsc_hz().max(1) as f64;
        let mut ids: Vec<u32> = sys.windows.iter().map(|w| w.0).collect();
        ids.push(0);
        let mut stats = BTreeMap::new();
        for id in ids {
            let s = perf::sample(id);
            let st = match self.prev.get(&id) {
                Some((p, t)) => {
                    let dt = (now - t).max(1) as f64 / hz;
                    Stat {
                        cpu: ((s.cycles.saturating_sub(p.cycles)) as f64 / (dt * hz) * 100.0).min(100.0) as f32,
                        mem: s.memory.max(0),
                        disk: (s.disk.saturating_sub(p.disk)) as f64 / dt,
                    }
                }
                None => Stat { cpu: 0.0, mem: s.memory.max(0), disk: 0.0 },
            };
            stats.insert(id, st);
            self.prev.insert(id, (s, now));
        }
        self.prev.retain(|k, _| stats.contains_key(k));
        // The system row gets whatever CPU time the apps didn't use.
        let total = sys.cpu_history.back().copied().unwrap_or(0.0);
        let apps: f32 = stats.iter().filter(|(k, _)| **k != 0).map(|(_, s)| s.cpu).sum();
        if let Some(sy) = stats.get_mut(&0) {
            sy.cpu = (total - apps).max(0.0);
        }
        self.stats = stats;
        let (used, heap) = crate::heap::stats();
        push(&mut self.cpu_hist, total);
        push(&mut self.mem_hist, used as f32 * 100.0 / heap.max(1) as f32);
        for (id, d) in crate::storage::disks() {
            let h = d.lock();
            let (r, w) = (h.bytes_read, h.bytes_written);
            drop(h);
            let (rate_r, rate_w) = match self.disk_prev.get(&id) {
                Some(&(pr, pw, t)) => {
                    let dt = (now - t).max(1) as f64 / hz;
                    ((r - pr) as f64 / dt, (w - pw) as f64 / dt)
                }
                None => (0.0, 0.0),
            };
            self.disk_prev.insert(id, (r, w, now));
            self.disk_rate.insert(id, (rate_r, rate_w));
            // "Active time": share of a nominal 200 MB/s the disk was busy moving.
            let active = (((rate_r + rate_w) / 200e6) * 100.0).min(100.0) as f32;
            push(self.disk_hist.entry(id).or_default(), active);
        }
        let net_bytes: u64 = crate::net::adapters().iter().map(|a| a.counters.rx_bytes + a.counters.tx_bytes).sum();
        if let Some((pb, pt)) = self.net_prev {
            let dt = (now - pt).max(1) as f64 / hz;
            self.net_rate = net_bytes.saturating_sub(pb) as f64 / dt;
        }
        self.net_prev = Some((net_bytes, now));
    }

    fn stat(&self, id: u32) -> Stat {
        self.stats.get(&id).copied().unwrap_or_default()
    }

    fn proc_rows(&self, sys: &Sys) -> (Vec<ProcRow>, Vec<ProcRow>) {
        let q = self.query.to_lowercase();
        let keep = |n: &str| q.is_empty() || n.to_lowercase().contains(&q);
        let mut apps = Vec::new();
        for (id, title, app, min) in &sys.windows {
            if !keep(title) && !keep(app.name()) {
                continue;
            }
            let s = self.stat(*id);
            apps.push(ProcRow {
                key: RowKey::Window(*id),
                icon: app.icon(),
                name: title.clone(),
                status: if *min { "Minimized".into() } else { String::new() },
                cpu: Some(s.cpu),
                mem: Some(s.mem),
                disk: Some(s.disk),
            });
        }
        let mut bg = Vec::new();
        let sy = self.stat(0);
        if keep("GH.OS.T kernel and desktop") {
            bg.push(ProcRow { key: RowKey::System, icon: Icon::Ghost, name: "GH.OS.T kernel and desktop".into(), status: String::new(), cpu: Some(sy.cpu), mem: Some(sy.mem), disk: Some(sy.disk) });
        }
        for (i, e) in sys.drivers.entries.iter().enumerate() {
            let m = e.driver.manifest();
            if e.state != State::Running || !keep(m.name) {
                continue;
            }
            bg.push(ProcRow { key: RowKey::Driver(i), icon: Icon::Chip, name: format!("{} driver", m.name), status: String::new(), cpu: None, mem: None, disk: None });
        }
        let sort = |v: &mut Vec<ProcRow>| {
            let (col, desc) = self.sort;
            v.sort_by(|a, b| {
                let o = match col {
                    1 => a.status.cmp(&b.status),
                    2 => a.cpu.unwrap_or(-1.0).partial_cmp(&b.cpu.unwrap_or(-1.0)).unwrap_or(core::cmp::Ordering::Equal),
                    3 => a.mem.unwrap_or(-1).cmp(&b.mem.unwrap_or(-1)),
                    4 => a.disk.unwrap_or(-1.0).partial_cmp(&b.disk.unwrap_or(-1.0)).unwrap_or(core::cmp::Ordering::Equal),
                    _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                };
                if desc { o.reverse() } else { o }
            });
        };
        sort(&mut apps);
        sort(&mut bg);
        (apps, bg)
    }

    fn row_menu(&self, key: RowKey, sys: &Sys) -> Vec<MenuItem> {
        match key {
            RowKey::Window(id) => {
                let app = sys.windows.iter().find(|w| w.0 == id).map(|w| w.2);
                let mut v = alloc::vec![
                    MenuItem::new("Switch to", Action::Win(id, WinCmd::Focus)).icon(Icon::Monitor),
                    MenuItem::new("End task", Action::CloseWindow(id)).hint("Del"),
                    MenuItem::sep(),
                    MenuItem::new("Minimize", Action::Win(id, WinCmd::Minimize)),
                    MenuItem::new("Maximize / restore", Action::Win(id, WinCmd::ToggleMax)),
                ];
                if let Some(a) = app {
                    let pinned = sys.pinned.contains(&a);
                    v.push(MenuItem::sep());
                    v.push(MenuItem::new(if pinned { "Unpin from taskbar" } else { "Pin to taskbar" }, Action::Pin(a, !pinned)).icon(Icon::Taskbar));
                }
                v
            }
            RowKey::Driver(i) => {
                let running = sys.drivers.entries[i].state == State::Running;
                alloc::vec![
                    MenuItem::header(sys.drivers.entries[i].driver.manifest().name),
                    MenuItem::new("Start", Action::StartDriver(i)).enabled(!running),
                    MenuItem::new("Stop", Action::StopDriver(i, false)).enabled(running),
                    MenuItem::new("Disable", Action::StopDriver(i, true)),
                    MenuItem::sep(),
                    MenuItem::new("Driver settings", Action::Open(AppId::Settings, Some("cat:Drivers".into()))).icon(Icon::Gear),
                ]
            }
            RowKey::Startup(k) => {
                let (app, val) = STARTUP[k];
                let on = settings::get("startup_app") == val;
                alloc::vec![
                    MenuItem::header(app.name()),
                    MenuItem::new(if on { "Disable" } else { "Enable" }, Action::SetSetting("startup_app", if on { 0 } else { val })),
                    MenuItem::new("Open now", Action::Open(app, None)).icon(app.icon()),
                ]
            }
            _ => Vec::new(),
        }
    }

    /// Header buttons for the current page: (label, primary, enabled).
    fn buttons(&self, sys: &Sys) -> Vec<(&'static str, bool, bool)> {
        match self.page {
            P_PROC | P_DETAILS => {
                let can_end = matches!(self.sel, Some(RowKey::Window(_)));
                alloc::vec![("Run new task", false, true), ("End task", true, can_end)]
            }
            P_SERVICES => {
                let running = match self.sel {
                    Some(RowKey::Driver(i)) => Some(sys.drivers.entries[i].state == State::Running),
                    _ => None,
                };
                alloc::vec![("Start", false, running == Some(false)), ("Stop", false, running == Some(true)), ("Restart", true, running == Some(true))]
            }
            P_START => {
                let on = match self.sel {
                    Some(RowKey::Startup(k)) => Some(settings::get("startup_app") == STARTUP[k].1),
                    _ => None,
                };
                alloc::vec![("Enable", false, on == Some(false)), ("Disable", true, on == Some(true))]
            }
            _ => Vec::new(),
        }
    }

    fn press(&mut self, label: &str, sys: &mut Sys) {
        match (label, self.sel) {
            ("Run new task", _) => {
                let items = super::ALL_APPS.iter().map(|&a| MenuItem::new(a.name(), Action::Open(a, None)).icon(a.icon())).collect();
                sys.actions.push(Action::ContextMenu(items));
            }
            ("End task", Some(RowKey::Window(id))) => self.end_task(id, sys),
            ("Start", Some(RowKey::Driver(i))) => sys.actions.push(Action::StartDriver(i)),
            ("Stop", Some(RowKey::Driver(i))) => sys.actions.push(Action::StopDriver(i, false)),
            ("Restart", Some(RowKey::Driver(i))) => {
                sys.actions.push(Action::StopDriver(i, false));
                sys.actions.push(Action::StartDriver(i));
            }
            ("Enable", Some(RowKey::Startup(k))) => sys.actions.push(Action::SetSetting("startup_app", STARTUP[k].1)),
            ("Disable", Some(RowKey::Startup(_))) => sys.actions.push(Action::SetSetting("startup_app", 0)),
            _ => {}
        }
    }

    fn end_task(&mut self, id: u32, sys: &mut Sys) {
        if sys.windows.iter().any(|w| w.0 == id && w.2 == AppId::TaskManager) {
            return sys.notify("Task Manager", "Task Manager can't end itself. Close its window instead.", Level::Info);
        }
        sys.actions.push(Action::CloseWindow(id));
        self.sel = None;
    }

    // ------------------------------------------------------------------ drawing helpers

    fn header_cell(&mut self, cv: &mut Canvas, th: &Theme, r: Rect, label: &str, big: Option<String>, col: usize) {
        let tag = T_COL + col as u32;
        self.hits.add(r, tag);
        if self.hover == Some(tag) {
            cv.fill(r, th.hover);
        }
        let active = self.sort.0 == col;
        if let Some(b) = big {
            let bw = font::width(&b, Style::Title);
            font::draw(cv, r.right() - bw - 10, r.y + 4, &b, th.text, Style::Title);
            let lw = font::width(label, Style::Body);
            font::draw(cv, r.right() - lw - 10, r.y + 28, label, if active { th.accent } else { th.dim }, Style::Body);
        } else {
            font::draw(cv, r.x + 10, r.y + 28, label, if active { th.accent } else { th.dim }, Style::Body);
        }
        if active {
            let ax = (r.x + r.w / 2) as f32;
            let (a, b) = if self.sort.1 { (r.y as f32 + 2.0, r.y as f32 + 6.0) } else { (r.y as f32 + 6.0, r.y as f32 + 2.0) };
            cv.line(ax - 4.0, a, ax, b, 1.3, th.dim);
            cv.line(ax, b, ax + 4.0, a, 1.3, th.dim);
        }
        cv.vline(r.right() - 1, r.y + 6, r.h - 12, th.border);
    }

    fn cell_value(cv: &mut Canvas, th: &Theme, r: Rect, text: &str, heat: f32) {
        if heat > 0.02 {
            cv.fill(r, heat_color(th, heat));
        }
        let w = font::width(text, Style::Body);
        font::draw(cv, r.right() - w - 10, widgets::text_y(r, Style::Body), text, th.text, Style::Body);
    }

    fn row_bg(&self, cv: &mut Canvas, th: &Theme, r: Rect, key: RowKey) {
        let tag = T_ROW + self.rows.len() as u32 - 1;
        if self.sel == Some(key) {
            cv.fill(r, th.accent_soft());
        } else if self.hover == Some(tag) {
            cv.fill(r, th.hover);
        }
    }
}

fn push(h: &mut VecDeque<f32>, v: f32) {
    h.push_back(v);
    while h.len() > 60 {
        h.pop_front();
    }
}

/// Windows-style "heat map" shading for busy values (0..1).
fn heat_color(th: &Theme, f: f32) -> Color {
    blend(th.surface, 0xF2C14E, (12.0 + f.clamp(0.0, 1.0) * 120.0) as u32)
}

fn fmt_net(bps: f64) -> String {
    let mbit = bps * 8.0 / 1e6;
    if mbit >= 0.1 { format!("{mbit:.1} Mbps") } else { format!("{:.0} Kbps", bps * 8.0 / 1e3) }
}

fn fmt_mem(b: i64) -> String {
    let mb = b as f64 / 1_048_576.0;
    if mb >= 1000.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

fn fmt_rate(bps: f64) -> String {
    let mb = bps / 1_048_576.0;
    if mb >= 0.1 { format!("{mb:.1} MB/s") } else { format!("{:.0} KB/s", bps / 1024.0) }
}

fn graph(cv: &mut Canvas, th: &Theme, r: Rect, data: &VecDeque<f32>, max: f32, color: Color, grid: bool) {
    cv.fill(r, th.bg);
    if grid {
        for k in 1..10 {
            cv.vline(r.x + r.w * k / 10, r.y, r.h, blend(th.bg, color, 22));
        }
        for k in 1..5 {
            cv.hline(r.x, r.y + r.h * k / 5, r.w, blend(th.bg, color, 22));
        }
    }
    cv.round_stroke(r, 0, blend(th.bg, color, 120), 255);
    let n = 60usize;
    let step = r.w as f32 / (n - 1) as f32;
    let start = n - data.len().min(n);
    let pts: Vec<(f32, f32)> = data
        .iter()
        .rev()
        .take(n)
        .rev()
        .enumerate()
        .map(|(i, &v)| (r.x as f32 + (start + i) as f32 * step, r.bottom() as f32 - 1.0 - (v / max).clamp(0.0, 1.0) * (r.h - 2) as f32))
        .collect();
    for w in pts.windows(2) {
        let (x0, y0) = w[0];
        let (x1, y1) = w[1];
        for x in x0 as i32..x1 as i32 {
            let t = (x as f32 - x0) / (x1 - x0).max(0.001);
            let y = (y0 + (y1 - y0) * t) as i32;
            cv.fill_a(Rect::new(x, y, 1, r.bottom() - 1 - y), color, 50);
        }
        cv.line(x0, y0, x1, y1, 1.4, color);
    }
}

impl App for TaskManager {
    fn id(&self) -> AppId {
        AppId::TaskManager
    }
    fn default_size(&self) -> (i32, i32) {
        (1180, 760)
    }

    fn tick(&mut self, sys: &mut Sys) -> bool {
        let now = crate::time::uptime_ms();
        if now - self.last >= 1000 {
            self.last = now;
            self.sample(sys);
            return true;
        }
        false
    }

    fn draw(&mut self, cv: &mut Canvas, r: Rect, th: &Theme, sys: &mut Sys) {
        self.hits.clear();
        self.rows.clear();
        if self.stats.is_empty() {
            self.sample(sys);
        }
        cv.fill(r, th.surface);
        // ---- navigation rail
        let rail = Rect::new(r.x, r.y, RAIL, r.h);
        cv.fill(rail, th.bg);
        cv.vline(rail.right(), rail.y, rail.h, th.border);
        for (i, (name, icon)) in PAGES.iter().enumerate() {
            let row = Rect::new(rail.x + 8, rail.y + 12 + i as i32 * 44, rail.w - 16, 40);
            let tag = T_NAV + i as u32;
            self.hits.add(row, tag);
            let active = i == self.page;
            if active || self.hover == Some(tag) {
                cv.round_rect(row, 6, if active { th.accent_soft() } else { th.hover }, 255);
            }
            if active {
                cv.round_rect(Rect::new(row.x, row.y + 10, 3, 20), 1, th.accent, 255);
            }
            icons::draw(cv, *icon, Rect::new(row.x + 14, row.y + 11, 18, 18), if active { th.accent } else { th.dim });
            font::draw(cv, row.x + 44, widgets::text_y(row, Style::Body), name, th.text, if active { Style::Bold } else { Style::Body });
        }
        let up = crate::time::uptime_ms() / 1000;
        font::draw(cv, rail.x + 16, rail.bottom() - 30, &format!("Up {}:{:02}:{:02}", up / 3600, up / 60 % 60, up % 60), th.faint, Style::Body);

        // ---- header: title, search, buttons
        let body = Rect::new(rail.right() + 1, r.y, r.w - RAIL - 1, r.h);
        let head = Rect::new(body.x, body.y, body.w, HEAD);
        font::draw(cv, head.x + 24, head.y + 20, PAGES[self.page].0, th.text, Style::Title);
        let mut bx = head.right() - 16;
        let buttons = self.buttons(sys);
        for (k, (label, primary, enabled)) in buttons.iter().enumerate().rev() {
            let bw = font::width(label, Style::Bold) + 30;
            bx -= bw;
            let b = Rect::new(bx, head.y + 14, bw, 36);
            if *enabled {
                self.hits.add(b, T_BTN + k as u32);
                widgets::button(cv, th, b, label, *primary, self.hover == Some(T_BTN + k as u32));
            } else {
                cv.round_rect(b, th.radius.min(6), th.surface2, 255);
                font::draw_center(cv, b.x, b.w, widgets::text_y(b, Style::Bold), label, th.faint, Style::Bold);
            }
            bx -= 8;
        }
        if matches!(self.page, P_PROC | P_DETAILS | P_SERVICES) {
            let sw = 300.min(bx - head.x - 220);
            let sr = Rect::new(bx - sw - 8, head.y + 14, sw, 36);
            self.hits.add(sr, T_SEARCH);
            widgets::text_field(cv, th, sr, &self.query, "Type a name to search", self.search_focus, sys.blink);
        }
        cv.hline(body.x, head.bottom(), body.w, th.border);
        let content = Rect::new(body.x, head.bottom() + 1, body.w, body.h - HEAD - 1);
        let old = cv.set_clip(content.intersect(&cv.clip()));
        match self.page {
            P_PROC => self.draw_processes(cv, th, sys, content),
            P_PERF => self.draw_performance(cv, th, sys, content),
            P_START => self.draw_startup(cv, th, content),
            P_USERS => self.draw_users(cv, th, sys, content),
            P_DETAILS => self.draw_details(cv, th, sys, content),
            _ => self.draw_services(cv, th, sys, content),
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
            Mouse::Wheel { x, y, lines } => {
                if self.list_rect.contains(x, y) {
                    self.scroll = (self.scroll - lines * ROW_H).max(0);
                    return true;
                }
                false
            }
            Mouse::Down { x, y, right, double } => {
                let tag = self.hits.at(x, y).map(|(t, _)| t);
                self.search_focus = tag == Some(T_SEARCH);
                match tag {
                    Some(t) if (T_NAV..T_SEARCH).contains(&t) => {
                        self.page = (t - T_NAV) as usize;
                        self.sel = None;
                        self.scroll = 0;
                        self.query.clear();
                    }
                    Some(t) if (T_BTN..T_COL).contains(&t) => {
                        let labels: Vec<&'static str> = self.buttons(sys).iter().map(|b| b.0).collect();
                        if let Some(l) = labels.get((t - T_BTN) as usize) {
                            self.press(l, sys);
                        }
                    }
                    Some(t) if (T_COL..T_PERF).contains(&t) => {
                        let col = (t - T_COL) as usize;
                        self.sort = if self.sort.0 == col { (col, !self.sort.1) } else { (col, col >= 2) };
                    }
                    Some(t) if (T_PERF..T_ROW).contains(&t) => self.perf_sel = (t - T_PERF) as usize,
                    Some(t) if t >= T_ROW => {
                        if let Some(&key) = self.rows.get((t - T_ROW) as usize) {
                            self.sel = Some(key);
                            if right {
                                let items = self.row_menu(key, sys);
                                sys.actions.push(Action::ContextMenu(items));
                            } else if double {
                                if let RowKey::Window(id) = key {
                                    sys.actions.push(Action::Win(id, WinCmd::Focus));
                                }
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

    fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool {
        if self.search_focus {
            match k.key {
                Key::Escape | Key::Enter => self.search_focus = false,
                key => {
                    widgets::edit_line(&mut self.query, key);
                }
            }
            return true;
        }
        let pos = self.sel.and_then(|s| self.rows.iter().position(|&r| r == s));
        match k.key {
            Key::Tab if k.mods.ctrl => {
                self.page = (self.page + if k.mods.shift { PAGES.len() - 1 } else { 1 }) % PAGES.len();
                self.sel = None;
            }
            Key::Down => self.sel = self.rows.get(pos.map(|p| p + 1).unwrap_or(0).min(self.rows.len().saturating_sub(1))).copied(),
            Key::Up => self.sel = self.rows.get(pos.map(|p| p.saturating_sub(1)).unwrap_or(0)).copied(),
            Key::Delete => {
                if let Some(RowKey::Window(id)) = self.sel {
                    self.end_task(id, sys);
                }
            }
            Key::Char('f') if k.mods.ctrl => self.search_focus = true,
            _ => return false,
        }
        true
    }
}

// ---------------------------------------------------------------------- pages

impl TaskManager {
    fn draw_processes(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, area: Rect) {
        let (apps, bg) = self.proc_rows(sys);
        let num_w = 120;
        let status_w = 130;
        let name_w = area.w - status_w - num_w * 4;
        let hy = area.y;
        let cpu = sys.cpu_history.back().copied().unwrap_or(0.0);
        let (used, heap) = crate::heap::stats();
        let disk_total: f64 = self.disk_rate.values().map(|(a, b)| a + b).sum();
        let mut x = area.x;
        let cols: [(&str, i32, Option<String>); 6] = [
            ("Name", name_w, None),
            ("Status", status_w, None),
            ("CPU", num_w, Some(format!("{cpu:.0}%"))),
            ("Memory", num_w, Some(format!("{}%", used * 100 / heap.max(1)))),
            ("Disk", num_w, Some(fmt_rate(disk_total))),
            ("Network", num_w, Some(fmt_net(self.net_rate))),
        ];
        for (k, (label, w, big)) in cols.iter().enumerate() {
            self.header_cell(cv, th, Rect::new(x, hy, *w, 52), label, big.clone(), k.min(5));
            x += w;
        }
        cv.hline(area.x, hy + 52, area.w, th.border);
        let list = Rect::new(area.x, hy + 53, area.w, area.h - 53);
        self.list_rect = list;
        let old = cv.set_clip(list.intersect(&cv.clip()));
        let mut y = list.y - self.scroll;
        for (title, group) in [("Apps", apps), ("Background processes", bg)] {
            font::draw(cv, list.x + 16, y + 10, &format!("{title} ({})", group.len()), th.text, Style::Bold);
            y += 40;
            for row in group {
                let rr = Rect::new(list.x, y, list.w, ROW_H);
                self.rows.push(row.key);
                let tag = T_ROW + self.rows.len() as u32 - 1;
                self.hits.add(rr.intersect(&list), tag);
                self.row_bg(cv, th, rr, row.key);
                icons::draw(cv, row.icon, Rect::new(rr.x + 32, rr.y + 7, 18, 18), th.accent);
                font::draw_fit(cv, rr.x + 62, widgets::text_y(rr, Style::Body), &row.name, th.text, Style::Body, name_w - 72);
                font::draw_fit(cv, rr.x + name_w + 10, widgets::text_y(rr, Style::Body), &row.status, th.dim, Style::Body, status_w - 20);
                let mut cx = rr.x + name_w + status_w;
                let cells = [
                    row.cpu.map(|c| (format!("{c:.1}%"), c / 100.0 * 4.0)),
                    row.mem.map(|m| (fmt_mem(m), (m as f32 / heap.max(1) as f32) * 6.0)),
                    row.disk.map(|d| (fmt_rate(d), (d / 20e6) as f32)),
                    None,
                ];
                for c in cells {
                    let cell = Rect::new(cx, rr.y, num_w, ROW_H);
                    match c {
                        Some((t, h)) => Self::cell_value(cv, th, cell, &t, h.min(1.0)),
                        None => Self::cell_value(cv, th, cell, "-", 0.0),
                    }
                    cx += num_w;
                }
                y += ROW_H;
            }
            y += 8;
        }
        // column dividers down the whole table, like Windows Task Manager
        let mut dx = list.x + name_w;
        for w in [status_w, num_w, num_w, num_w, num_w] {
            cv.fill_a(Rect::new(dx, list.y, 1, list.h), th.border, 200);
            dx += w;
        }
        let content_h = y + self.scroll - list.y;
        cv.set_clip(old);
        self.scroll = self.scroll.clamp(0, (content_h - list.h).max(0));
        widgets::scrollbar(cv, th, list, self.scroll, content_h);
    }

    fn draw_performance(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, area: Rect) {
        let info = crate::boot_info();
        let (used, heap) = crate::heap::stats();
        let disks = crate::storage::volumes::disks();
        // left: device list with sparklines
        struct Dev {
            title: String,
            sub: String,
            hist: VecDeque<f32>,
            color: Color,
        }
        let mut devs = alloc::vec![
            Dev { title: "CPU".into(), sub: format!("{:.0}%  {:.2} GHz", self.cpu_hist.back().unwrap_or(&0.0), crate::time::tsc_hz() as f64 / 1e9), hist: self.cpu_hist.clone(), color: th.accent },
            Dev { title: "Memory".into(), sub: format!("{} / {} ({:.0}%)", fmt_mem(used as i64), fmt_mem(heap as i64), self.mem_hist.back().unwrap_or(&0.0)), hist: self.mem_hist.clone(), color: 0xA97CFF },
        ];
        for (d, _) in &disks {
            let (rr, ww) = self.disk_rate.get(&d.id).copied().unwrap_or((0.0, 0.0));
            devs.push(Dev {
                title: format!("Disk {} ({})", d.id, d.bus.name()),
                sub: format!("{}  {}", fmt_rate(rr + ww), crate::fs::human_size(d.bytes)),
                hist: self.disk_hist.get(&d.id).cloned().unwrap_or_default(),
                color: 0x3DFFB0,
            });
        }
        let nets = crate::drivers::pci::find(|p| p.class == 0x02 || p.class == 0x0D);
        let ns = crate::net::status();
        let net_title = if ns.wireless { "Wi-Fi" } else if nets.iter().any(|n| n.class == 0x0D || n.subclass == 0x80) { "Wi-Fi / Ethernet" } else { "Ethernet" };
        let net_sub = if ns.online() { format!("{}  {}", fmt_net(self.net_rate), ns.adapter.clone().unwrap_or_default()) } else { "Not connected".into() };
        devs.push(Dev { title: net_title.into(), sub: net_sub, hist: VecDeque::new(), color: 0xFFB547 });
        devs.push(Dev { title: "GPU".into(), sub: format!("Framebuffer {:.1} ms", sys.frame_us as f32 / 1000.0), hist: sys.frame_history.clone(), color: 0xFF6B9A });
        self.perf_sel = self.perf_sel.min(devs.len() - 1);
        let lw = 270;
        for (i, d) in devs.iter().enumerate() {
            let row = Rect::new(area.x + 10, area.y + 10 + i as i32 * 74, lw - 20, 68);
            let tag = T_PERF + i as u32;
            self.hits.add(row, tag);
            if i == self.perf_sel || self.hover == Some(tag) {
                cv.round_rect(row, 6, if i == self.perf_sel { th.accent_soft() } else { th.hover }, 255);
            }
            let spark = Rect::new(row.x + 8, row.y + 10, 70, 48);
            let max = if d.title == "GPU" { 33.0 } else { 100.0 };
            graph(cv, th, spark, &d.hist, max, d.color, false);
            font::draw_fit(cv, spark.right() + 12, row.y + 14, &d.title, th.text, Style::Bold, row.right() - spark.right() - 16);
            font::draw_fit(cv, spark.right() + 12, row.y + 36, &d.sub, th.dim, Style::Body, row.right() - spark.right() - 16);
        }
        cv.vline(area.x + lw, area.y, area.h, th.border);
        // right: detail view
        let x = area.x + lw + 24;
        let w = area.right() - x - 24;
        let d = &devs[self.perf_sel];
        let mut y = area.y + 18;
        font::draw_fit(cv, x, y, &d.title, th.text, Style::Huge, w - 230);
        let model = match self.perf_sel {
            0 => info.cpu.clone(),
            1 => format!("{} system memory", crate::fs::human_size(info.total_ram)),
            i if i >= 2 && i < 2 + disks.len() => disks[i - 2].0.model.clone(),
            i if i == devs.len() - 2 => nets.first().map(|n| n.friendly()).unwrap_or_else(|| "No adapter".into()),
            _ => "UEFI GOP framebuffer".into(),
        };
        let mw = font::width(&model, Style::Body).min(w - 220);
        font::draw_fit(cv, x + w - mw, y + 12, &model, th.dim, Style::Body, mw);
        y += 48;
        let gpu = self.perf_sel == devs.len() - 1;
        let unit = if gpu { "Frame time (ms), 33 ms scale" } else { "% Utilization over 60 seconds" };
        font::draw(cv, x, y, unit, th.dim, Style::Body);
        font::draw(cv, x + w - font::width("100%", Style::Body), y, if gpu { "33" } else { "100%" }, th.dim, Style::Body);
        y += 22;
        let gh = (area.bottom() - y - 190).clamp(140, 360);
        graph(cv, th, Rect::new(x, y, w, gh), &d.hist, if gpu { 33.0 } else { 100.0 }, d.color, true);
        y += gh + 20;
        // stats grid
        let up = crate::time::uptime_ms() / 1000;
        let (dma_u, dma_t) = crate::dma::stats();
        let logical = ((core::arch::x86_64::__cpuid(1).ebx >> 16) & 0xFF).max(1);
        let hv = core::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0;
        let stats: Vec<(String, String)> = match self.perf_sel {
            0 => alloc::vec![
                ("Utilization".into(), format!("{:.0}%", self.cpu_hist.back().unwrap_or(&0.0))),
                ("Speed".into(), format!("{:.2} GHz", crate::time::tsc_hz() as f64 / 1e9)),
                ("Processes".into(), format!("{}", sys.windows.len() + 1)),
                ("Up time".into(), format!("{}:{:02}:{:02}:{:02}", up / 86400, up / 3600 % 24, up / 60 % 60, up % 60)),
                ("Logical processors".into(), format!("{logical}")),
                ("Virtualization".into(), if hv { "Virtual machine".into() } else { "Physical PC".into() }),
                ("Timer interrupts".into(), format!("{}", crate::interrupts::ticks())),
                ("Drivers running".into(), format!("{}", sys.drivers.entries.iter().filter(|e| e.state == State::Running).count())),
            ],
            1 => alloc::vec![
                ("In use".into(), fmt_mem(used as i64)),
                ("Available".into(), fmt_mem((heap - used) as i64)),
                ("Heap size".into(), fmt_mem(heap as i64)),
                ("System RAM".into(), crate::fs::human_size(info.total_ram)),
                ("DMA pool".into(), format!("{} / {}", fmt_mem(dma_u as i64), fmt_mem(dma_t as i64))),
                ("Apps' memory".into(), fmt_mem(self.stats.iter().filter(|(k, _)| **k != 0).map(|(_, s)| s.mem).sum())),
            ],
            i if i >= 2 && i < 2 + disks.len() => {
                let (dv, vols) = &disks[i - 2];
                let (rr, ww) = self.disk_rate.get(&dv.id).copied().unwrap_or((0.0, 0.0));
                alloc::vec![
                    ("Active time".into(), format!("{:.0}%", d.hist.back().unwrap_or(&0.0))),
                    ("Read speed".into(), fmt_rate(rr)),
                    ("Write speed".into(), fmt_rate(ww)),
                    ("Capacity".into(), crate::fs::human_size(dv.bytes)),
                    ("Partitions".into(), format!("{} ({})", vols.len(), dv.scheme)),
                    ("Mounted".into(), format!("{}", vols.iter().filter(|v| v.mount.is_some()).count())),
                ]
            }
            i if i == devs.len() - 2 => alloc::vec![("Status".into(), "Not connected".into()), ("Adapters found".into(), format!("{}", nets.len())), ("Driver".into(), "Coming in a later update".into())],
            _ => alloc::vec![
                ("Resolution".into(), format!("{} x {}", info.fb.width, info.fb.height)),
                ("Frame time".into(), format!("{:.1} ms", sys.frame_us as f32 / 1000.0)),
                ("Pixel format".into(), if info.fb.bgr { "BGRX 32-bit".into() } else { "RGBX 32-bit".into() }),
                ("Acceleration".into(), "Software (CPU) rendering".into()),
            ],
        };
        let colw = w / 4;
        for (k, (a, b)) in stats.iter().enumerate() {
            let cx = x + (k as i32 % 4) * colw;
            let cy = y + (k as i32 / 4) * 62;
            font::draw(cv, cx, cy, a, th.dim, Style::Body);
            font::draw_fit(cv, cx, cy + 22, b, th.text, Style::Big, colw - 12);
        }
    }

    fn draw_startup(&mut self, cv: &mut Canvas, th: &Theme, area: Rect) {
        let cur = settings::get("startup_app");
        let cols = [("Name", 0.45f32), ("Publisher", 0.2), ("Status", 0.17), ("Startup impact", 0.18)];
        let mut x = area.x;
        for (k, (label, f)) in cols.iter().enumerate() {
            let w = (area.w as f32 * f) as i32;
            font::draw(cv, x + 16, area.y + 18, label, th.dim, Style::Body);
            if k > 0 {
                cv.vline(x, area.y + 10, 26, th.border);
            }
            x += w;
        }
        cv.hline(area.x, area.y + 46, area.w, th.border);
        font::draw(cv, area.x + 16, area.bottom() - 30, "One app can open automatically after GH.OS.T starts.", th.faint, Style::Body);
        let mut y = area.y + 50;
        for (k, (app, val)) in STARTUP.iter().enumerate() {
            let rr = Rect::new(area.x, y, area.w, ROW_H + 4);
            let key = RowKey::Startup(k);
            self.rows.push(key);
            self.hits.add(rr, T_ROW + self.rows.len() as u32 - 1);
            self.row_bg(cv, th, rr, key);
            icons::draw(cv, app.icon(), Rect::new(rr.x + 16, rr.y + 9, 18, 18), th.accent);
            font::draw(cv, rr.x + 46, widgets::text_y(rr, Style::Body), app.name(), th.text, Style::Body);
            let mut cx = area.x + (area.w as f32 * 0.45) as i32;
            font::draw(cv, cx + 16, widgets::text_y(rr, Style::Body), "GH.OS.T", th.dim, Style::Body);
            cx += (area.w as f32 * 0.2) as i32;
            let on = cur == *val;
            font::draw(cv, cx + 16, widgets::text_y(rr, Style::Body), if on { "Enabled" } else { "Disabled" }, if on { th.ok } else { th.dim }, Style::Body);
            cx += (area.w as f32 * 0.17) as i32;
            font::draw(cv, cx + 16, widgets::text_y(rr, Style::Body), if on { "Low" } else { "Not measured" }, th.dim, Style::Body);
            y += ROW_H + 4;
        }
    }

    fn draw_users(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, area: Rect) {
        let name = sys
            .vfs
            .read_string("/system/config/account.conf")
            .ok()
            .and_then(|c| c.lines().find_map(|l| l.strip_prefix("name=").map(|s| s.trim().to_string())))
            .unwrap_or_else(|| "ghost".into());
        let cpu = self.cpu_hist.back().copied().unwrap_or(0.0);
        let (used, heap) = crate::heap::stats();
        let hdr = ["User", "Status", "CPU", "Memory"];
        let xs = [area.x + 16, area.x + area.w / 2, area.right() - 280, area.right() - 140];
        for (k, h) in hdr.iter().enumerate() {
            font::draw(cv, xs[k], area.y + 18, h, th.dim, Style::Body);
        }
        cv.hline(area.x, area.y + 46, area.w, th.border);
        let rr = Rect::new(area.x, area.y + 50, area.w, 40);
        self.rows.push(RowKey::User);
        self.hits.add(rr, T_ROW);
        self.row_bg(cv, th, rr, RowKey::User);
        cv.circle((rr.x + 30) as f32, (rr.y + 20) as f32, 13.0, th.accent_soft(), 255);
        icons::draw(cv, Icon::Ghost, Rect::new(rr.x + 21, rr.y + 11, 18, 18), th.accent);
        font::draw(cv, rr.x + 54, widgets::text_y(rr, Style::Body), &format!("{name} ({} apps)", sys.windows.len()), th.text, Style::Body);
        font::draw(cv, xs[1], widgets::text_y(rr, Style::Body), "Active", th.ok, Style::Body);
        Self::cell_value(cv, th, Rect::new(xs[2] - 20, rr.y, 120, rr.h), &format!("{cpu:.1}%"), cpu / 100.0 * 3.0);
        Self::cell_value(cv, th, Rect::new(xs[3] - 20, rr.y, 120, rr.h), &fmt_mem(used as i64), used as f32 / heap.max(1) as f32 * 3.0);
    }

    fn draw_details(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, area: Rect) {
        let (apps, bg) = self.proc_rows(sys);
        let cols = ["Name", "PID", "Status", "User name", "CPU", "Memory", "Architecture", "Description"];
        let ws = [220, 70, 110, 120, 80, 110, 110, area.w - 820];
        let mut x = area.x;
        for (k, c) in cols.iter().enumerate() {
            font::draw(cv, x + 12, area.y + 16, c, th.dim, Style::Body);
            if k > 0 {
                cv.vline(x, area.y + 10, 26, th.border);
            }
            x += ws[k];
        }
        cv.hline(area.x, area.y + 44, area.w, th.border);
        let list = Rect::new(area.x, area.y + 45, area.w, area.h - 45);
        self.list_rect = list;
        let old = cv.set_clip(list.intersect(&cv.clip()));
        let mut y = list.y - self.scroll;
        let user = "ghost";
        for row in apps.iter().chain(bg.iter()) {
            let rr = Rect::new(list.x, y, list.w, 28);
            self.rows.push(row.key);
            self.hits.add(rr.intersect(&list), T_ROW + self.rows.len() as u32 - 1);
            self.row_bg(cv, th, rr, row.key);
            let (exe, pid, desc) = match row.key {
                RowKey::Window(id) => {
                    let app = sys.windows.iter().find(|w| w.0 == id).map(|w| w.2).unwrap_or(AppId::Explorer);
                    (format!("{}.app", app.key()), format!("{}", 1000 + id), app.name().to_string())
                }
                RowKey::System => ("kernel".into(), "4".into(), "GH.OS.T kernel, compositor and window manager".into()),
                RowKey::Driver(i) => (format!("{}.drv", sys.drivers.entries[i].driver.manifest().id), format!("{}", 100 + i), sys.drivers.entries[i].driver.manifest().description.to_string()),
                _ => (String::new(), String::new(), String::new()),
            };
            let vals = [
                exe,
                pid,
                if row.status.is_empty() { "Running".into() } else { row.status.clone() },
                if matches!(row.key, RowKey::Window(_)) { user.into() } else { "SYSTEM".into() },
                row.cpu.map(|c| format!("{c:.0}")).unwrap_or_else(|| "00".into()),
                row.mem.map(|m| format!("{} K", m / 1024)).unwrap_or_else(|| "-".into()),
                "x64".into(),
                desc,
            ];
            let mut cx = rr.x;
            for (k, v) in vals.iter().enumerate() {
                font::draw_fit(cv, cx + 12, widgets::text_y(rr, Style::Body), v, if k == 0 { th.text } else { th.dim }, Style::Body, ws[k] - 18);
                cx += ws[k];
            }
            y += 28;
        }
        let content_h = y + self.scroll - list.y;
        cv.set_clip(old);
        self.scroll = self.scroll.clamp(0, (content_h - list.h).max(0));
        widgets::scrollbar(cv, th, list, self.scroll, content_h);
    }

    fn draw_services(&mut self, cv: &mut Canvas, th: &Theme, sys: &Sys, area: Rect) {
        let cols = ["Name", "PID", "Description", "Status", "Group"];
        let ws = [160, 70, area.w - 160 - 70 - 140 - 140, 140, 140];
        let mut x = area.x;
        for (k, c) in cols.iter().enumerate() {
            font::draw(cv, x + 12, area.y + 16, c, th.dim, Style::Body);
            if k > 0 {
                cv.vline(x, area.y + 10, 26, th.border);
            }
            x += ws[k];
        }
        cv.hline(area.x, area.y + 44, area.w, th.border);
        let q = self.query.to_lowercase();
        let mut y = area.y + 46;
        for (i, e) in sys.drivers.entries.iter().enumerate() {
            let m = e.driver.manifest();
            if !q.is_empty() && !m.name.to_lowercase().contains(&q) && !m.id.contains(&q) {
                continue;
            }
            let rr = Rect::new(area.x, y, area.w, 30);
            let key = RowKey::Driver(i);
            self.rows.push(key);
            self.hits.add(rr, T_ROW + self.rows.len() as u32 - 1);
            self.row_bg(cv, th, rr, key);
            let running = e.state == State::Running;
            let vals = [m.id.to_string(), if running { format!("{}", 100 + i) } else { String::new() }, format!("{} - {}", m.name, m.description), e.state.label(), m.kind.name().to_string()];
            let mut cx = rr.x;
            for (k, v) in vals.iter().enumerate() {
                let c = if k == 3 { if running { th.ok } else { th.dim } } else if k == 0 { th.text } else { th.dim };
                font::draw_fit(cv, cx + 12, widgets::text_y(rr, Style::Body), v, c, Style::Body, ws[k] - 18);
                cx += ws[k];
            }
            y += 30;
        }
    }
}
