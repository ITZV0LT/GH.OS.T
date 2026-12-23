//! GH.OS.T kernel entry point.
//!
//! Boot flow: UEFI firmware loads BOOTX64.EFI -> we reserve a heap, calibrate the clock, pick a
//! display mode, show the splash, exit boot services, start drivers, and run the desktop loop.

#![no_std]
#![no_main]

extern crate alloc;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

mod acpi;
mod audio;
mod bigmem;
mod bootmaker;
mod apps;
mod arch;
mod bootmedia;
mod bootmgr;
mod install;
mod devinfo;
mod dma;
mod drivers;
mod firmware;
mod formats;
mod fs;
mod gfx;
mod heap;
mod hwmon;
mod hwreport;
mod input;
mod interrupts;
mod paging;
mod net;
mod partition;
mod partplan;
mod perf;
mod power;
mod serial;
mod settings;
mod smbios;
mod setup;
mod storage;
mod syslog;
mod task;
mod time;
mod timesync;
mod tz;
mod update;
mod ui;
mod watchdog;
mod web;
mod tor;
mod wifi;
mod winremove;

use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use gfx::FrameBuffer;
use uefi::boot::{self, MemoryType};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::console::gop::{GraphicsOutput, PixelFormat};

pub struct BootInfo {
    pub fb: FrameBuffer,
    pub firmware: String,
    pub uefi_rev: String,
    pub total_ram: u64,
    pub cpu: String,
}

static BOOT: spin::Once<BootInfo> = spin::Once::new();
static FB_FOR_PANIC: spin::Once<FrameBuffer> = spin::Once::new();

pub fn boot_info() -> &'static BootInfo {
    BOOT.get().expect("boot info not initialized")
}

/// Display modes the firmware offers (width, height), for Settings > Display.
pub static DISPLAY_MODES: spin::Once<Vec<(usize, usize)>> = spin::Once::new();

/// The resolution chosen in Settings > Display (\GHOST\config\display.txt, "1366x768"), read
/// from the boot drive while the firmware can still do it.
fn wanted_mode() -> Option<(usize, usize)> {
    let sfs = boot::get_image_file_system(boot::image_handle()).ok()?;
    let mut fs = uefi::fs::FileSystem::new(sfs);
    let d = fs.read(uefi::cstr16!("GHOST\\config\\display.txt")).ok()?;
    let s = core::str::from_utf8(&d).ok()?.trim();
    let (w, h) = s.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Pick the display mode (the one chosen in Settings, else the largest up to 1920x1080) and
/// return the framebuffer.
fn setup_display() -> Option<FrameBuffer> {
    let want = wanted_mode();
    let handle = boot::get_handle_for_protocol::<GraphicsOutput>().ok()?;
    let mut gop = boot::open_protocol_exclusive::<GraphicsOutput>(handle).ok()?;
    let usable = |m: &uefi::proto::console::gop::Mode| matches!(m.info().pixel_format(), PixelFormat::Rgb | PixelFormat::Bgr);
    let mut modes: Vec<(usize, usize)> = gop.modes().filter(usable).map(|m| m.info().resolution()).collect();
    modes.sort_unstable();
    modes.dedup();
    DISPLAY_MODES.call_once(|| modes);
    let chosen = want.and_then(|w| gop.modes().filter(usable).find(|m| m.info().resolution() == w));
    let best = chosen.or_else(|| {
        gop.modes()
            .filter(|m| {
                let (w, h) = m.info().resolution();
                w <= 1920 && h <= 1080 && usable(m)
            })
            .max_by_key(|m| {
                let (w, h) = m.info().resolution();
                w * h
            })
    });
    if let Some(m) = best {
        let _ = gop.set_mode(&m);
    }
    let info = gop.current_mode_info();
    let (width, height) = info.resolution();
    let bgr = info.pixel_format() == PixelFormat::Bgr;
    let ptr = gop.frame_buffer().as_mut_ptr() as *mut u32;
    Some(FrameBuffer { ptr, width, height, stride: info.stride(), bgr })
}

fn splash(fb: &FrameBuffer) {
    use gfx::{Canvas, Rect, font::Style, icons};
    let (w, h) = (fb.width as i32, fb.height as i32);
    let mut c = Canvas::new(w, h);
    c.fill(c.bounds(), 0x07090D);
    let (cx, cy) = (w / 2, h / 2);
    for k in 0..6 {
        c.circle(cx as f32, (cy - 40) as f32, 90.0 + k as f32 * 18.0, 0x3EE6FF, 10);
    }
    icons::draw(&mut c, icons::Icon::Ghost, Rect::new(cx - 56, cy - 96, 112, 112), 0x3EE6FF);
    gfx::font::draw_center(&mut c, 0, w, cy + 40, "GH.OS.T", 0xCFEFFF, Style::Huge);
    gfx::font::draw_center(&mut c, 0, w, cy + 84, "starting...", 0x86A3B4, Style::Body);
    fb.present(&c, c.bounds());
}

#[entry]
fn main() -> Status {
    let heap_size = heap::init();
    dma::init();
    time::calibrate();
    serial::init();
    klog!("GH.OS.T {} booting", env!("CARGO_PKG_VERSION"));
    klog!("heap: {} MiB, TSC: {} MHz", heap_size / 1024 / 1024, time::tsc_hz() / 1_000_000);

    let Some(fb) = setup_display() else {
        klog!("no graphics output available; halting");
        return Status::UNSUPPORTED;
    };
    FB_FOR_PANIC.call_once(|| fb);
    klog!("display: {}x{} stride {} {}", fb.width, fb.height, fb.stride, if fb.bgr { "BGR" } else { "RGB" });
    settings::init();
    if settings::on("boot_splash") {
        splash(&fb);
    }
    let probe = bootmedia::probe();
    klog!("boot volume id: {}", probe.boot_id.as_deref().unwrap_or("(none)"));
    storage::volumes::set_boot_id(probe.boot_id.clone());
    storage::volumes::set_install_cfg(probe.install_cfg.clone());
    let mode = if probe.media == bootmedia::Media::Installer { bootmedia::menu(&fb) } else { bootmedia::Mode::Normal };
    bootmedia::set_mode(probe.media, mode);
    klog!("boot mode: {:?} from {:?} media", mode, probe.media);
    if mode != bootmedia::Mode::Normal && settings::on("boot_splash") {
        splash(&fb);
    }
    let firmware = uefi::system::firmware_vendor().to_string();
    let uefi_rev = alloc::format!("{}", uefi::system::uefi_revision());

    // ACPI tables (for touchpads and the battery), found through the UEFI configuration table
    uefi::system::with_config_table(|t| {
        let e = t.iter().find(|e| e.guid == uefi::table::cfg::ConfigTableEntry::ACPI2_GUID).or_else(|| t.iter().find(|e| e.guid == uefi::table::cfg::ConfigTableEntry::ACPI_GUID));
        if let Some(e) = e {
            acpi::set_rsdp(e.address as usize);
        }
        // SMBIOS (maker, model, serial numbers, memory modules) for Device Manager
        if let Some(e) = t.iter().find(|e| e.guid == uefi::table::cfg::ConfigTableEntry::SMBIOS3_GUID) {
            smbios::capture(e.address as usize, true);
        } else if let Some(e) = t.iter().find(|e| e.guid == uefi::table::cfg::ConfigTableEntry::SMBIOS_GUID) {
            smbios::capture(e.address as usize, false);
        }
    });

    // Leave the firmware behind. From here on we own the machine.
    let mmap = unsafe { boot::exit_boot_services(Some(MemoryType::LOADER_DATA)) };
    arch::cli();
    let total_ram: u64 = mmap
        .entries()
        .filter(|d| {
            matches!(
                d.ty,
                MemoryType::CONVENTIONAL
                    | MemoryType::BOOT_SERVICES_CODE
                    | MemoryType::BOOT_SERVICES_DATA
                    | MemoryType::LOADER_CODE
                    | MemoryType::LOADER_DATA
            )
        })
        .map(|d| d.page_count * 4096)
        .sum();
    bigmem::record(&mmap);
    core::mem::forget(mmap);
    BOOT.call_once(|| BootInfo { fb, firmware, uefi_rev, total_ram, cpu: arch::cpu_brand() });
    klog!("exited boot services; {} MiB RAM, {} MiB free in one piece for big jobs", total_ram / 1024 / 1024, bigmem::largest() >> 20);
    interrupts::init();

    let mut vfs = fs::Vfs::new();
    let mut registry = drivers::Registry::new();
    let safe = mode == bootmedia::Mode::Safe;
    if safe {
        // Safe mode: bus, display, input and clock only.
        let skip: Vec<String> = registry
            .entries
            .iter()
            .filter(|e| !matches!(e.driver.manifest().kind, drivers::Kind::Bus | drivers::Kind::Display | drivers::Kind::Input | drivers::Kind::Clock))
            .map(|e| e.driver.manifest().id.to_string())
            .collect();
        registry.start_all(&skip);
        for k in ["transparency", "glow", "shadows"] {
            settings::set(k, 0);
        }
    } else {
        registry.start_all(&[]);
    }

    // Find disks and volumes; if we booted from a writable FAT volume, keep home + settings there.
    let (new_volumes, _) = storage::volumes::rescan();
    let persistent = setup::mount_persistence(&mut vfs);
    setup::seed(&mut vfs, persistent);
    bootmedia::apply_presets(&mut vfs);
    match vfs.read_string("/system/config/settings.conf") {
        Ok(text) if !safe => settings::load(&text),
        Ok(_) => {}
        Err(_) => {
            let _ = vfs.write("/system/config/settings.conf", settings::serialize().as_bytes());
        }
    }
    // draw to the screen write-combining instead of uncached (not in Safe mode)
    if !safe && settings::on("screen_wc") {
        let f = &boot_info().fb;
        klog!("display: {}", paging::screen_write_combining(f.ptr as u64, (f.stride * f.height * 4) as u64));
    }
    // keep the previous boot's log next to the new one
    if let Ok(old) = vfs.read("/system/config/boot-log.txt") {
        let _ = vfs.write("/system/config/boot-log-previous.txt", &old);
    }
    tor::load_state(&vfs);
    web::store::load(&vfs);
    if let Ok(text) = vfs.read_string("/system/config/wifi.conf") {
        wifi::load_known(&text);
    }
    // Drivers the user disabled stay disabled.
    let disabled: Vec<String> = vfs
        .read_string("/system/config/drivers.conf")
        .map(|s| s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default();
    for id in disabled.iter().filter(|_| !safe) {
        if let Some(i) = registry.find(id) {
            registry.stop(i, true);
        }
    }
    // ACPI needs the boot drive mounted (it leaves a marker there while it starts)
    let acpi_running = registry.find("acpi").is_some_and(|i| matches!(registry.entries[i].state, drivers::State::Running));
    let acpi_note = if !safe && acpi_running { acpi::boot(&mut vfs) } else { None };
    setup::write_driver_manifests(&mut vfs, &registry);

    let sys = apps::Sys {
        vfs,
        drivers: registry,
        actions: Vec::new(),
        recent: VecDeque::new(),
        clipboard: None,
        frame_us: 0,
        mem_history: VecDeque::new(),
        frame_history: VecDeque::new(),
        cpu_history: VecDeque::new(),
        windows: Vec::new(),
        blink: false,
        term_history: Vec::new(),
        last_explorer_dir: String::new(),
        pinned: Vec::new(),
        desktop_entries: Vec::new(),
        transfers: Default::default(),
    };
    let mut desktop = ui::Desktop::new(fb, sys);
    desktop.offer_volumes(new_volumes, true);
    if mode == bootmedia::Mode::Normal {
        desktop.lock_if_protected();
    }
    if mode == bootmedia::Mode::Install {
        desktop.open(apps::AppId::Installer, None);
    }
    match settings::get("startup_app") {
        1 => desktop.open(apps::AppId::Explorer, None),
        2 => desktop.open(apps::AppId::Terminal, None),
        3 => desktop.open(apps::AppId::TaskManager, None),
        4 => desktop.open(apps::AppId::Settings, None),
        _ => {}
    }
    if let Some(note) = acpi_note {
        desktop.sys.notify("ACPI was skipped", &note, apps::Level::Warning);
    }
    if persistent && settings::on("notif_storage") {
        // (an installed GH.OS.T saves to the PC's own drive; that needs no announcement)
        if storage::volumes::install_value("data").is_none() {
            desktop.sys.notify("Saving to your USB stick", "Your home folder and settings are stored in \\GHOST on the boot drive.", apps::Level::Success);
        }
    }
    if mode == bootmedia::Mode::Live {
        desktop.sys.notify("Live session", "Nothing is saved. Open 'Install GH.OS.T' on the desktop to install.", apps::Level::Info);
    }
    if settings::on("boot_welcome") && mode != bootmedia::Mode::Install {
        desktop.sys.notify(
            "Welcome to GH.OS.T",
            "Press the ghost button or the Super key for Home. Try Downloads in Files to see Watchdog in action.",
            apps::Level::Info,
        );
    }
    klog!("desktop ready");
    audio::sounds::play(audio::sounds::Sys::Startup);

    let mut events = Vec::with_capacity(64);
    // Loop timing, logged to the serial port once a second while the F3 screen is open.
    let mut tr = [0u64; 6]; // loops, max gap, max poll, max input, max tick, max render (TSC ticks)
    let mut tr_mark = time::uptime_ms();
    let mut tr_events = 0u64;
    let mut last = arch::rdtsc();
    let mut last_input_tsc = 0u64;
    // While you're actively using the mouse/keyboard, don't sleep at all: poll continuously so
    // the next event is handled within microseconds instead of waiting for a timer tick.
    let active_window = time::tsc_hz() / 4; // 250 ms
    loop {
        let t0 = arch::rdtsc();
        tr[1] = tr[1].max(t0 - last);
        events.clear();
        desktop.sys.drivers.poll(&mut events);
        input::coalesce(&mut events);
        let busy = !events.is_empty();
        if busy {
            last_input_tsc = arch::rdtsc();
        }
        tr_events += events.len() as u64;
        let t1 = arch::rdtsc();
        for ev in events.drain(..) {
            desktop.input(ev);
        }
        // the pointer goes on screen now; Wi-Fi, networking, background work and redraws after
        desktop.present_pointer();
        wifi::poll();
        net::poll();
        let tasks = task::run();
        let t2 = arch::rdtsc();
        desktop.tick();
        let t3 = arch::rdtsc();
        desktop.render();
        let t4 = arch::rdtsc();
        tr[0] += 1;
        tr[2] = tr[2].max(t1 - t0);
        tr[3] = tr[3].max(t2 - t1);
        tr[4] = tr[4].max(t3 - t2);
        tr[5] = tr[5].max(t4 - t3);
        let now = time::uptime_ms();
        if now - tr_mark >= 1000 {
            let (pn, pmax) = desktop.take_partial();
            if pn > 0 {
                serial::_print(format_args!("[trace] hover redraws {pn}, slowest {:.2} ms
", pmax as f32 / 1000.0));
            }
            if desktop.tracing() {
                let ms = |t: u64| time::ticks_to_us(t) as f32 / 1000.0;
                serial::_print(format_args!(
                    "[trace] loops {} events {} | max ms: gap {:.1} poll {:.2} input {:.2} tick {:.2} render {:.2}
",
                    tr[0], tr_events, ms(tr[1]), ms(tr[2]), ms(tr[3]), ms(tr[4]), ms(tr[5])
                ));
                let p = desktop.take_profile();
                serial::_print(format_args!(
                    "[trace] compose max us: wallpaper {} icons {} windows {} taskbar {} popups {} overlays {} diff {}
",
                    p[0], p[1], p[2], p[3], p[4], p[5], p[6]
                ));
            }
            tr = [0; 6];
            tr_events = 0;
            tr_mark = now;
        }
        last = arch::rdtsc();
        let interactive = arch::rdtsc().saturating_sub(last_input_tsc) < active_window;
        if !busy && !interactive && !tasks && settings::on("cpu_idle") {
            // Nothing happened: sleep until the next timer tick (1 ms) instead of spinning.
            interrupts::idle();
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    let msg = alloc::format!("{info}");
    let _ = write!(serial::SERIAL.lock(), "\n[ghost] PANIC: {msg}\n");
    if let Some(fb) = FB_FOR_PANIC.get() {
        let w = fb.width.min(900) as i32;
        let mut c = gfx::Canvas::new(w, 164);
        c.fill(c.bounds(), 0x3A0A12);
        c.text(20, 16, "GH.OS.T stopped: kernel panic", 0xFFFFFF, gfx::font::Style::Title);
        for (i, line) in ui::widgets::wrap(&msg, w - 40).iter().take(4).enumerate() {
            c.text(20, 52 + i as i32 * 20, line, 0xFFC9D2, gfx::font::Style::Body);
        }
        c.text(20, 136, "Hold the power button to turn the PC off. A photo of this screen helps find the cause.", 0xC8A0A8, gfx::font::Style::Body);
        fb.present_at(&c, 20, 20);
    }
    arch::halt_forever()
}
