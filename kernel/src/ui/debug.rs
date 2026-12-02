//! F3 debug screen (inspired by Minecraft's): live details about rendering, input, the screen,
//! the CPU, memory, storage and the system, plus a frame-time graph.

use super::Desktop;
use super::theme::Theme;
use crate::gfx::font::{self, Style};
use crate::gfx::{Canvas, Rect};
use crate::settings;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

fn cpu_details() -> Vec<String> {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let l1 = __cpuid(1);
    let fam = (l1.eax >> 8) & 0xF;
    let ext_fam = (l1.eax >> 20) & 0xFF;
    let family = if fam == 0xF { fam + ext_fam } else { fam };
    let model = ((l1.eax >> 4) & 0xF) | (((l1.eax >> 16) & 0xF) << 4);
    let stepping = l1.eax & 0xF;
    let logical = ((l1.ebx >> 16) & 0xFF).max(1);
    let l7 = __cpuid_count(7, 0);
    let mut feats = Vec::new();
    for (bit, reg, name) in [
        (26, l1.edx, "SSE2"),
        (0, l1.ecx, "SSE3"),
        (19, l1.ecx, "SSE4.1"),
        (20, l1.ecx, "SSE4.2"),
        (25, l1.ecx, "AES"),
        (28, l1.ecx, "AVX"),
        (5, l7.ebx, "AVX2"),
        (16, l7.ebx, "AVX-512"),
        (29, l7.ebx, "SHA"),
        (30, l1.ecx, "RDRAND"),
        (31, l1.ecx, "Hypervisor"),
    ] {
        if reg & (1 << bit) != 0 {
            feats.push(name);
        }
    }
    alloc::vec![
        format!("CPU: {}", crate::boot_info().cpu),
        format!("{}  family {family:#x} model {model:#x} stepping {stepping}  {logical} logical CPU(s)", crate::arch::cpu_vendor()),
        format!("Features: {}", feats.join(" ")),
    ]
}

impl Desktop {
    fn debug_left(&mut self) -> Vec<String> {
        let st = &self.stats;
        let fps = st.frames.len();
        let total = (self.w * self.h) as u64;
        let pct = st.damage_px * 100 / total.max(1);
        let mut v = alloc::vec![
            format!("GH.OS.T {} ({:?} boot from {:?} media)", env!("CARGO_PKG_VERSION"), crate::bootmedia::mode(), crate::bootmedia::media()),
            format!("{fps} fps  frame {:.2} ms (compose {:.2} ms, present {:.2} ms)", self.sys.frame_us as f32 / 1000.0, st.compose_us as f32 / 1000.0, st.present_us as f32 / 1000.0),
            format!("Last update: {} px redrawn ({pct}% of the screen)", st.damage_px),
            String::new(),
            format!("Pointer: {}, {}  buttons {:03b}  source: {}", self.mx, self.my, self.buttons, if crate::drivers::vmmouse::ACTIVE.load(core::sync::atomic::Ordering::Relaxed) { "VM absolute" } else { "PS/2 relative" }),
            format!("Input: {} events/s, {} total", st.events_per_s, st.events),
        ];
        match self.window_at(self.mx, self.my) {
            Some(i) => {
                let w = &self.windows[i];
                v.push(format!("Under pointer: \"{}\" #{} at {},{} {}x{}", w.app.title(), w.id, w.rect.x, w.rect.y, w.rect.w, w.rect.h));
            }
            None => v.push(format!("Under pointer: {}", if self.my >= self.h - self.taskbar_h() { "taskbar" } else { "desktop" })),
        }
        match self.focused() {
            Some(i) => v.push(format!("Focused: {} ({:?})", self.windows[i].app.title(), self.windows[i].app.id())),
            None => v.push("Focused: desktop".to_string()),
        }
        let minimized = self.windows.iter().filter(|w| w.minimized).count();
        v.push(format!("Windows: {} open, {minimized} minimized", self.windows.len()));
        v.push(String::new());
        let t = super::local_time();
        v.push(format!("Time: {} {:02}:{:02}:{:02}  ({})", super::format_date(&t), t.hour, t.minute, t.second, crate::tz::current_label()));
        let up = crate::time::uptime_ms() / 1000;
        v.push(format!("Uptime: {}h {:02}m {:02}s  timer ticks {}", up / 3600, up / 60 % 60, up % 60, crate::interrupts::ticks()));
        v.push(format!("Settings generation {}  VFS version {}", settings::generation(), self.sys.vfs.version));
        v.push(String::new());
        v.push("F3 to close".to_string());
        v
    }

    fn debug_right(&self) -> Vec<String> {
        let info = crate::boot_info();
        let (used, total) = crate::heap::stats();
        let (dma_u, dma_t) = crate::dma::stats();
        let cpu = self.sys.cpu_history.back().copied().unwrap_or(0.0);
        let mut v = cpu_details();
        v.push(format!("TSC {} MHz  load {cpu:.0}%", crate::time::tsc_hz() / 1_000_000));
        v.push(String::new());
        v.push(format!("Heap: {} / {} ({}%)", crate::fs::human_size(used as u64), crate::fs::human_size(total as u64), used * 100 / total.max(1)));
        v.push(format!("System RAM: {}", crate::fs::human_size(info.total_ram)));
        v.push(format!("DMA pool: {} / {}", crate::fs::human_size(dma_u as u64), crate::fs::human_size(dma_t as u64)));
        v.push(String::new());
        v.push(format!("Display: {}x{} stride {} {} 32 bpp (UEFI GOP)", info.fb.width, info.fb.height, info.fb.stride, if info.fb.bgr { "BGRX" } else { "RGBX" }));
        v.push(format!("Firmware: {} (UEFI {})", info.firmware, info.uefi_rev));
        v.push(String::new());
        for (d, vols) in crate::storage::volumes::disks() {
            let mounted = vols.iter().filter(|x| x.mount.is_some()).count();
            v.push(format!("disk{} {} {} {} ({} part, {mounted} mounted)", d.id, d.bus.name(), d.model, crate::fs::human_size(d.bytes), vols.len()));
        }
        v.push(format!("Mounts: {}", self.sys.vfs.mounts.len()));
        let running = self.sys.drivers.entries.iter().filter(|e| e.state == crate::drivers::State::Running).count();
        v.push(format!("Drivers: {running}/{} running  PCI devices: {}", self.sys.drivers.entries.len(), crate::drivers::pci::DEVICES.lock().len()));
        let wd = crate::watchdog::STATS.lock();
        v.push(format!("Watchdog: {} scanned, {} threats, {} quarantined", wd.scanned, wd.threats, wd.quarantined));
        v
    }

    pub(super) fn draw_debug(&mut self, th: &Theme) {
        let left = self.debug_left();
        let right = self.debug_right();
        let cv = &mut self.back;
        let lh = 19;
        for (i, l) in left.iter().enumerate() {
            if l.is_empty() {
                continue;
            }
            let w = font::width(l, Style::Body) + 8;
            let y = 6 + i as i32 * lh;
            cv.fill_a(Rect::new(4, y, w, lh), 0x000000, 150);
            font::draw(cv, 8, y + 1, l, 0xE8F4FF, Style::Body);
        }
        for (i, l) in right.iter().enumerate() {
            if l.is_empty() {
                continue;
            }
            let w = font::width(l, Style::Body) + 8;
            let y = 6 + i as i32 * lh;
            let x = self.w - w - 4;
            cv.fill_a(Rect::new(x, y, w, lh), 0x000000, 150);
            font::draw(cv, x + 4, y + 1, l, 0xE8F4FF, Style::Body);
        }
        let gr = Rect::new(4, self.h - self.taskbar_h() - 130, 480, 120);
        frame_graph(&mut self.back, th, &self.stats.frame_times, gr);
    }
}

fn frame_graph(cv: &mut Canvas, th: &Theme, times: &alloc::collections::VecDeque<u32>, r: Rect) {
    cv.fill_a(r, 0x000000, 150);
    let max_ms = 50.0f32;
    let y_of = |ms: f32| r.bottom() - 4 - ((ms / max_ms).min(1.0) * (r.h - 20) as f32) as i32;
    for (ms, label) in [(16.7f32, "60 fps"), (33.3, "30 fps")] {
        let y = y_of(ms);
        cv.fill_a(Rect::new(r.x, y, r.w, 1), 0xFFFFFF, 60);
        font::draw(cv, r.right() - 60, y - 17, label, 0xA0B0C0, Style::Body);
    }
    let n = times.len().max(1);
    let bw = (r.w as usize / 240).max(1) as i32;
    for (i, &us) in times.iter().enumerate() {
        let ms = us as f32 / 1000.0;
        let x = r.x + 2 + (240 - n as i32 + i as i32) * bw;
        let y = y_of(ms);
        let c = if ms < 16.7 { th.ok } else if ms < 33.3 { th.warn } else { th.bad };
        cv.fill(Rect::new(x, y, bw, r.bottom() - 4 - y), c);
    }
    font::draw(cv, r.x + 6, r.y + 4, "Frame time (last 240 frames)", 0xE8F4FF, Style::Body);
}
