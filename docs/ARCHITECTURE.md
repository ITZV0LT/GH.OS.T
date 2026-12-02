# Architecture

## Boot

```
UEFI firmware
  -> loads \EFI\BOOT\BOOTX64.EFI (the GH.OS.T kernel, a PE32+ UEFI application)
  -> main(): reserve 256 MiB heap (AllocatePages), calibrate TSC against Stall(),
             pick the best GOP mode <= 1920x1080, show splash
  -> ExitBootServices: the firmware is gone; interrupts off
  -> seed RAM filesystem, start drivers, create the desktop
  -> main loop: poll drivers -> dispatch input -> tick (clock, notifications, apps) -> render
```

GH.OS.T runs in the identity mapping the firmware leaves behind, in ring 0 with a single address space.
UEFI runtime services stay available after boot and are used for shutdown and restart.

Phase 2 adds GDT/IDT, the local APIC timer, `hlt`-based idling and a scheduler. After that come
user-mode apps with their own address spaces.

## Rendering

- `gfx::Canvas` is a software back buffer (`0x00RRGGBB`). Primitives: fills, alpha blending,
  anti-aliased lines, circles and rounded rects, text, plus a margin-only SDF drop shadow.
- The desktop recomposes the frame only when something changed (`dirty`). The wallpaper is
  rendered once into its own canvas and copied in.
- The pointer is drawn directly on the framebuffer from a 48x48 buffer. Moving it restores
  only that small area and never forces a recomposite.
- Text uses pre-rasterized, anti-aliased Noto Sans Mono at 16/20/24/32 px.

## UI model

Apps implement `apps::App`:

```rust
fn draw(&mut self, cv: &mut Canvas, area: Rect, theme: &Theme, sys: &mut Sys);
fn mouse(&mut self, ev: Mouse, area: Rect, sys: &mut Sys) -> bool; // true = redraw
fn key(&mut self, k: KeyEvent, sys: &mut Sys) -> bool;
fn tick(&mut self, sys: &mut Sys) -> bool;                         // ~10 Hz
```

Widgets are immediate-mode. While drawing, an app records clickable regions in a `Hits` list,
and its event handlers look clicks up there. Apps never act on the shell directly. They push
`Action`s (open an app, notify, prompt, change a setting, stop a driver, set the wallpaper...),
and the desktop carries them out after the event.

`Sys` is the shared system state handed to apps: the VFS, the driver registry, the clipboard,
recent files and stats.

## Storage stack

```
apps / Explorer / Terminal
        |
      Vfs  (mount table: longest-prefix routing, cross-fs copy/move)
        |
   FileSystem trait  <- ramfs today; FAT/exFAT/ext4/NTFS/... later
        |
   (block devices)   <- AHCI / NVMe / USB mass storage in Phase 2
        |
   partition.rs      <- GPT / MBR / APM, works on any byte source
```

`fs::magic` identifies content (files, partitions and whole disks) and is shared by Explorer,
the Terminal (`file`), Disk Manager and Watchdog.

## Security (Watchdog)

Every file goes through `Sys::open_file`, which calls `watchdog::check_access` before any app
sees it. Archive extraction scans each entry before it's written. The policy (quarantine, block,
ask, log) and every detection stage are configurable in Settings. Quarantined files move to
`/system/watchdog/quarantine` with a `.origin` sidecar, so they can be restored.

## Settings

`settings.rs` declares every option in one table (`key`, category, section, label, description,
kind, default, `live`). Settings and Home search are generated from that table. `live: false`
marks options whose feature hasn't shipped yet. Their values are still stored, and the UI labels
them "coming soon".
