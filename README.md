# GH.OS.T

A lightweight, open-source operating system written from scratch in Rust. It focuses on storage:
reading any disk, identifying any file, and keeping you safe with a built-in scanner called **Watchdog**.

It boots straight from UEFI firmware (a USB stick with one file on it) into a desktop
with a taskbar, a Home menu, windows, File Explorer, Settings, Task Manager and more.

Website: **https://ghost-os-two.vercel.app** · Downloads: [latest release](https://github.com/ITZV0LT/GH.OS.T/releases/latest)

> **Status: version 0.2.0.** SATA and NVMe disks, FAT read/write, exFAT and ext2/3/4 reading,
> the auto-mount pop-up, saving to the boot USB stick, Ethernet networking (DHCP, DNS, TCP, TLS 1.3)
> and signed automatic updates all work. USB controllers and Wi-Fi drivers are next. See [Roadmap](#roadmap).

## What works today

| Area | Status |
|---|---|
| Boot | UEFI x86-64 (`BOOTX64.EFI`), boots from USB or in QEMU. Secure Boot must be off. |
| Desktop | Taskbar, Home menu with search (apps, settings, files), window manager (move, resize, snap, maximize, minimize, Alt+Tab), notifications with action buttons, dialogs, tray flyouts (calendar, network) |
| Look | Inter and JetBrains Mono fonts (pre-rendered, anti-aliased), subtle ~150 ms animations (windows zoom out of their icon and back into the taskbar, menus and flyouts fade in; off with Reduce motion), notification center + calendar on the clock, Spectral cyan theme, 6 accents, 6 procedural wallpapers + any PNG/BMP/QOI/PPM image, transparency, glow, shadows, high contrast, night light |
| Apps | File Explorer, Settings (140 options, 98 already active), Task Manager, Watchdog, Disk Manager, Archive Manager, Terminal (35 commands), Text Editor (+ hex view), Image Viewer |
| Drivers | Modular framework: start, stop, disable at runtime; choices persist. PCI, **AHCI (SATA)**, **NVMe**, PS/2 keyboard + mouse (wheel, 200 Hz, smooth acceleration), **VM absolute pointer** (QEMU/VMware: exact, no pointer capture), CMOS clock, UEFI framebuffer, serial |
| Network | **Intel PRO/1000 (e1000)** and **Realtek RTL8111/8168/8125 / Killer** Ethernet, smoltcp TCP/IP (DHCP, DNS, TCP), HTTPS via embedded-tls (TLS 1.3); Wi-Fi adapters are detected (drivers later). Terminal: `net`, `fetch <url> [file]` |
| Updates | Settings > Update: automatic check at startup (toggle) and **Check now**. Updates are downloaded from the website, verified (size, SHA-256, **Ed25519 signature**, strictly newer version) and installed to the boot volume; the old kernel is kept as `previous.efi` |
| CPU | Interrupt table with exception reports, 1 kHz APIC timer, idle `hlt` (about 5-10% CPU at rest instead of 100%), live CPU graph |
| Filesystems | **FAT12/16/32 read + write** (long names, create/rename/delete/mkdir, FAT32 format), **exFAT** read, **ext2/3/4** read (extents, 64-bit). Verified against Linux `mkfs`/`fsck` |
| Drives | Volumes are detected on every disk. New ones get a pop-up (**Open / Read-only / Ignore**, plus "Remember this drive"), or follow Settings > Storage. Mount and unmount from Disk Manager; drives appear in Explorer. Internal disks are treated like USB drives; system partitions (EFI, recovery) stay hidden unless enabled. |
| Saving | When booted from a FAT32 stick, your home folder and settings live in `\GHOST` on that stick and survive reboots |
| Install | Hybrid ISO + USB image, Kali-style boot menu (Live / Install / Safe mode), offline install wizard (region, account + password, look, drivers & Watchdog, whole disk or alongside), firmware boot entry, lock screen |
| Files | VFS with mount table, RAM filesystem, **content-based identification** of 90+ file types (images, archives, executables, disk images, filesystems, encrypted volumes...) |
| Partitions | GPT (with CRC check), MBR incl. extended/logical, Apple Partition Map, superfloppy; filesystem detection inside partitions |
| Archives | ZIP (read/write, deflate, ZIP64), TAR (ustar, GNU/pax long names; read/write), gzip / tar.gz. Path-traversal and zip-bomb protection |
| Images | PNG (all color types), BMP, QOI, PPM/PGM; PNG encoder |
| Watchdog | Signature rules (incl. EICAR marker), disguised-file detection (extension vs. content), double extensions, RTL-override names, autorun files, script heuristics, scan-on-access, quarantine and restore, full and quick scans |

## Installing GH.OS.T on a computer

`tools\build.ps1` produces two installation images in `build\`:

| File | Use it for |
|---|---|
| `ghost.iso` | Hybrid image. Boot it in a VM (VirtualBox, VMware, Hyper-V Gen 2, QEMU) or burn it to a DVD. You can also write it to a USB stick with **Rufus (DD mode)**, **balenaEtcher** or `dd`. |
| `ghost-usb.img` | Raw USB-stick image (GPT + FAT32). Write it with balenaEtcher, Rufus or `dd`. |

1. Turn **Secure Boot off** in the PC's firmware settings. The target PC needs UEFI, which nearly every PC since 2012 has.
2. Boot the stick or DVD. The **boot menu** offers *Live* (try it, nothing is changed), *Install GH.OS.T*,
   *Safe mode* (minimal drivers, default settings), *Reboot* and *Power off*. Live starts after 10 seconds.
3. The installer works **completely offline** and is fully keyboard-driven (Tab, arrows, Space, Enter):
   region and time, account and password, look and feel, drivers and Watchdog, then the disk:
   - **Erase a whole disk**: GH.OS.T gets the entire disk.
   - **Install alongside**: uses only *unallocated* space on a GPT disk, next to Windows or Linux.
     GH.OS.T never resizes or modifies existing partitions. To make room, shrink a partition
     first with Windows Disk Management.
4. The installer creates a 512 MiB system partition (`GHOST-EFI`) and a data partition (`GHOSTDATA`) and
   adds **GH.OS.T** to the firmware boot menu, optionally as the default. In "alongside" mode the other
   system's EFI partition is never touched. Pick a system from the firmware's one-time boot menu
   (F12 on Acer laptops).
5. Remove the stick and restart. With a password set, a lock screen appears at startup.

Supported install targets right now are SATA and NVMe disks. Installing *to* a USB disk needs the
upcoming USB driver. Installing *from* a USB stick already works, because the installer copies itself
into memory before the firmware hands over control.

## Quick start (Windows)

Requirements: [Rust](https://rustup.rs) (stable) and QEMU (`winget install SoftwareFreedomConservancy.QEMU`).

```powershell
rustup target add x86_64-unknown-uefi
powershell -ExecutionPolicy Bypass -File tools\run.ps1
```

`run.ps1` (options: `-Display gtk|sdl`, `-Media iso|usb|none`, `-Target <disk>`, `-Net e1000|none`) builds the kernel and the `ghostimg` host tool, creates `build\ghost-boot.img` (a 256 MiB
GPT disk with a FAT32 EFI partition, like a USB stick), and boots it in QEMU with UEFI firmware.
Rebuilds only replace the kernel inside the image, so files you saved in the VM are kept
(`tools\build.ps1 -NewImage` starts fresh).

Test the installer in the VM:

```powershell
powershell -File tools\run.ps1 -Media iso -Target build\target.img   # boot the ISO with a blank 8 GiB disk
powershell -File tools\run.ps1 -NoBuild -Media none -Target build\target.img   # boot what was installed
```

Optional test disk: in WSL, `bash tools/testdisks/make-test-disk.sh` creates `build\testdisk.img`
(GPT with FAT32, exFAT and ext4 partitions). `run.ps1` attaches it to the VM as an NVMe SSD. Click inside the window to capture the mouse; **Ctrl+Alt+G** releases it.
QEMU uses Windows Hypervisor Platform acceleration when it's available. Pass `-NoAccel` to force
software emulation, which is much slower.

The kernel log goes to `build\serial.log`.

### Boot on a real PC from USB

1. Format a USB stick as **FAT32**. GPT or MBR both work.
2. `powershell -ExecutionPolicy Bypass -File tools\make-usb.ps1 -Drive E:`
   The script only adds `\EFI\BOOT\BOOTX64.EFI`. It never formats or erases anything, and it
   refuses non-USB drives.
3. In the PC's firmware setup, **turn Secure Boot off**, then pick the USB stick from the
   one-time boot menu (F12 on Acer).

## Releasing an update

Updates are signed with an Ed25519 key that lives only on the release machine
(`%USERPROFILE%\.ghost-signing\update.key`, never in this repository). Its public half is
`kernel/src/update_pubkey.txt` and is compiled into every kernel.

```powershell
cargo build --release --manifest-path tools\ghostsign\Cargo.toml
tools\ghostsign\target\release\ghostsign.exe keygen      # once; writes kernel/src/update_pubkey.txt
# bump the version in kernel/Cargo.toml, then:
powershell -File tools\build.ps1
tools\ghostsign\target\release\ghostsign.exe release kernel\target\x86_64-unknown-uefi\release\ghost.efi 0.2.1 site\update "What changed"
cd site; vercel deploy --prod
```

Installed systems check `https://ghost-os-two.vercel.app/update/manifest.json` (falling back to the
copy in this repository) and refuse anything not signed by that key or not newer than what they run.
TLS certificates aren't verified yet, so the signature is what makes updates trustworthy.

Real-hardware notes:
- The laptop keyboard (i8042) works. USB keyboards and mice work when the firmware's
  "USB legacy support" is on. Native USB (xHCI) is next on the roadmap.
- SATA and NVMe disks work, including your internal drives (you get a pop-up for each volume).
  USB sticks plugged in after boot need the USB (xHCI) driver, which is next.
- Your home folder and settings are saved in `\GHOST` on the stick.

## Using it

| Shortcut | Action |
|---|---|
| Super (tap) / ghost button | Home menu. Just start typing to search. |
| Super+E / I / R / D / L / X | Explorer / Settings / Terminal / show desktop / lock / quick menu |
| Super+Arrows | Maximize, restore/minimize, snap left/right |
| Ctrl+Shift+Esc | Task Manager |
| Alt+Tab, Alt+F4 | Switch / close windows |
| F3 | Debug screen: frame times, pointer, CPU, memory, display, disks, drivers |
| Right-click | Menus on the desktop, desktop icons, taskbar, Home apps, title bars, Explorer items and empty space, Task Manager rows |
| Desktop: arrows, Enter, F2, Del, Ctrl+V, F5 | Select, open, rename, delete, paste, refresh |
| Drag title bar to top / left / right edge | Maximize / snap half |
| Explorer: F2, Del, Ctrl+C/X/V, Ctrl+F, Backspace | Rename, delete, clipboard, filter, go up |

Pin apps to the taskbar or add them to the desktop from any app's right-click menu. "Send to >
Desktop" creates shortcuts (`.ghostlink` files) to files and folders. Settings dropdowns open a
list of every option. Task Manager follows the Windows layout (Processes, Performance, Startup
apps, Users, Details, Services) with per-app CPU, memory and disk measured by the kernel.

Things to try on first boot: open `Downloads` in File Explorer. `invoice.pdf` is really a
(harmless, do-nothing) Windows executable, and Watchdog quarantines it when you open it.
`mystery_file` has no extension but is identified as a PNG. `logs.tar.gz` contains a
`../../etc/evil` entry that the Archive Manager refuses to extract.

## Project layout

```
kernel/src/
  main.rs            boot sequence and main loop
  arch.rs            port I/O, TSC, CPUID
  heap.rs time.rs    kernel heap, timekeeping
  net/               NIC abstraction, smoltcp glue, blocking TCP, HTTP(S) client, RNG
  update.rs          update check / verify / install
  drivers/           one file per driver + the registry (see docs/DRIVERS.md)
  fs/                VFS, RAM filesystem, magic.rs (content identification)
  formats/           archive + image format handlers (pluggable)
  partition.rs       GPT / MBR / APM (any sector size)
  storage/           block devices, page cache, volume manager (mount / auto-mount / persistence)
  interrupts.rs      IDT, exceptions, APIC timer
  dma.rs             DMA memory below 4 GiB for disk controllers
  watchdog.rs        security engine
  settings.rs        every setting, declared in one table
  gfx/               canvas, font, icons, wallpapers
  ui/                desktop shell: compositor, window manager, taskbar, Home, cursor, widgets
  apps/              built-in applications
tools/               build.ps1, run.ps1, make-usb.ps1
  ghostsign/         signs update releases (the key stays outside the repo)
  fontgen/           pre-renders Inter + JetBrains Mono into kernel/src/gfx/fonts.bin
site/                the website (static, on Vercel) and update/manifest.json
  ghostimg/          host tool: build/update boot images, inspect FAT/exFAT/ext images, FAT self-test
  testdisks/         WSL scripts that build Linux-made test disks and fsck GH.OS.T's writes
docs/                ARCHITECTURE.md, DRIVERS.md
```

## Roadmap

1. **Foundation (done):** boot, desktop, apps, driver framework, VFS, file ID, Watchdog, partitions, ZIP/TAR/gzip, PNG/BMP/QOI
2. **Storage (mostly done):** interrupts + timer idle, AHCI, NVMe, block cache, volume manager, auto-mount pop-up, persistence. **Next:** xHCI, USB mass storage, USB keyboard/mouse
3. **Filesystems (in progress):** FAT read/write and exFAT + ext2/3/4 read are done. **Next:** exFAT write, ISO 9660/UDF, streaming large files
4. Loadable, sandboxed driver and format modules: install or remove them from Settings without rebuilding
5. 7z, RAR (read), XZ, bzip2, Zstandard, CAB; JPEG, GIF, WebP
6. NTFS, HFS+, APFS, btrfs, XFS, ReFS (read first, write once proven safe), using public reverse-engineered specifications
7. Encrypted volumes: LUKS, BitLocker, VeraCrypt, FileVault. Each one unlocks only with your password or recovery key.
8. **Networking (in progress):** Ethernet (e1000, Realtek/Killer), DHCP/DNS/TCP/TLS and signed updates are done. **Next:** certificate verification, virtio-net, Intel AX200 Wi-Fi (needs Intel's redistributable firmware)
9. **Installer (done):** hybrid ISO / USB image, boot menu, offline install wizard, dual boot. **Next:** a "write GH.OS.T to USB" tool inside the OS

## License

MIT. See [LICENSE](LICENSE). Third-party crates: `uefi`, `smoltcp`, `embedded-tls`, `ed25519-compact`,
`sha2`, `miniz_oxide`, `linked_list_allocator`, `spin`, `libm`. Fonts: Inter and JetBrains Mono
(SIL Open Font License, see `tools/fonts`).
