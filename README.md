# GH.OS.T

A lightweight, open-source operating system written from scratch in Rust. It focuses on storage:
reading any disk, identifying any file, and keeping you safe with a built-in scanner called **Watchdog**.

It boots straight from UEFI firmware (a USB stick with one file on it) into a desktop
with a taskbar, a Home menu, windows, File Explorer, Settings, Task Manager and more.

Website: **https://ghost-os-two.vercel.app** · Downloads: [latest release](https://github.com/ITZV0LT/GH.OS.T/releases/latest)

> **Status: version 0.3.4.** SATA, NVMe, USB disks and SD cards; Windows (NTFS, exFAT, FAT),
> Linux (ext4) and Mac (HFS+) drives read and written; Mac APFS, Linux XFS and btrfs, Windows ReFS,
> CDs, DVDs and disc images read; BitLocker, LUKS and FileVault drives unlocked; Disk Manager
> formats, partitions, checks and repairs drives; the auto-mount pop-up, saving to the boot USB stick, USB keyboards, mice and hubs, sound
> (Intel HD Audio, with a music player and recorder), Ethernet, phone tethering and USB Ethernet,
> Wi-Fi (Intel AX200, Realtek RTL8821CE, RTL8188EE and RTL8188EU USB dongles, all still being tested
> on real hardware), a web browser that goes through Tor, laptop touchpads (PS/2 and I2C), laptop
> power keys and brightness, a Device Manager with every hardware ID, and signed updates all work.
> More Wi-Fi chips and Bluetooth are next. See [Roadmap](#roadmap).

## What works today

| Area | Status |
|---|---|
| Boot | UEFI x86-64 (`BOOTX64.EFI`), boots from USB or in QEMU. Secure Boot must be off. |
| Desktop | Taskbar, Home menu with search (apps, settings, files), window manager (move, resize, snap, maximize, minimize, Alt+Tab), notifications with action buttons, dialogs, tray flyouts (calendar, network, volume, brightness), screen resolution picker |
| Look | Inter and JetBrains Mono fonts (pre-rendered, anti-aliased), subtle ~150 ms animations (windows zoom out of their icon and back into the taskbar, menus and flyouts fade in; off with Reduce motion), notification center + calendar on the clock, Spectral cyan theme, 6 accents, 6 procedural wallpapers + any picture GH.OS.T opens, transparency, glow, shadows, high contrast, night light |
| Apps | File Explorer (tabs, Quick access, 8 layouts from extra large icons to details, sort and group, multi-select, drag and drop, thumbnails, preview and details panes, Properties), Browser (HTML/CSS, images, forms; through Tor by default), Settings, Task Manager, Watchdog, Disk Manager, Archive Manager, Terminal (tabs, color schemes, cursor and background options), Text Editor (+ hex view), Image Viewer (animated GIF and WebP play; rotate, save as JPEG), Music (MP3, FLAC, WAV), Sound Recorder, Device Manager (every PCI, USB, ACPI and SMBIOS device with its IDs, driver and details; devices without a driver listed first) |
| Drivers | Modular framework: start, stop, disable at runtime; choices persist. PCI, **AHCI (SATA)**, **NVMe**, PS/2 keyboard + mouse (wheel, 200 Hz, smooth acceleration), **Synaptics and ELAN touchpads** over PS/2 and **I2C precision touchpads** (tap to click, two-finger scrolling, two-finger tap for right click, tap-and-drag), **USB (xHCI)**: hubs, flash drives, card readers, external disks, keyboards and mice, phone tethering and USB Ethernet (RNDIS, CDC-ECM, CDC-NCM), **SD cards and eMMC** (SDHCI and Realtek PCIe card readers), **Intel HD Audio** (playback, microphone, volume, system sounds), **ACPI** (battery and charger in the taskbar, power button, lid, brightness keys, temperatures), Intel backlight, **virtio** disk and network (VMs), **VM absolute pointer** (QEMU/VMware: exact, no pointer capture), CMOS clock, UEFI framebuffer, serial |
| Network | **Intel PRO/1000 (e1000)** and **Realtek RTL8111/8168/8125 / Killer** Ethernet; **Wi-Fi** with **Intel AX200**, **Realtek RTL8821CE**, **Realtek RTL8188EE** and **RTL8188EU USB dongle** drivers (firmware built in), WPA2 and WPA3 (SAE), saved networks; smoltcp TCP/IP (DHCP, DNS, TCP), HTTPS via rustls (TLS 1.2 + 1.3, certificates verified); a built-in **Tor** client for the Browser. Terminal: `net`, `wifi`, `fetch <url> [file]` |
| Updates | Settings > Update: **Check now**, plus an optional automatic check at startup (off by default). Updates are downloaded from the website, verified (size, SHA-256, **Ed25519 signature**, strictly newer version) and installed to the boot volume; the old kernel is kept as `previous.efi` |
| CPU | Interrupt table with exception reports, 1 kHz APIC timer, idle `hlt` (about 5-10% CPU at rest instead of 100%), live CPU graph |
| Filesystems | Read and write: **NTFS** (Windows drives: compressed and sparse files, attribute lists, 8.3 names; EFS files are listed but can't be opened), **exFAT**, **FAT12/16/32** (long names, FAT32 format), **ext4** (metadata checksums, extent trees, htree folders), **HFS+ / HFSX** (Mac drives: hard links, zlib-compressed files, journaled volumes). Read: **APFS** (Mac drives since 2017; one folder per volume), **ext2/ext3**. Create, overwrite, mkdir, delete, rename and move everywhere GH.OS.T writes. **Unsafe drives stay read-only and say why**: Windows hibernated or Fast Startup, an unclean Linux journal, a Mac drive not ejected, a USB stick pulled out without ejecting. Each write path is torture-tested against the platform's own tools (`fsck.exfat`, `e2fsck`, ntfs-3g, `fsck.hfsplus`, libyal) by `tools/testdisks/*-crosstest.sh` |
| Drives | Volumes are detected on every disk. New ones get a pop-up (**Open / Read-only / Ignore**, plus "Remember this drive"), or follow Settings > Storage. Mount and unmount from Disk Manager; drives appear in Explorer. Internal disks are treated like USB drives; system partitions (EFI, recovery) stay hidden unless enabled. |
| Saving | When booted from a FAT32 stick, your home folder and settings live in `\GHOST` on that stick and survive reboots |
| Install | Hybrid ISO + USB image, Kali-style boot menu (Live / Install / Safe mode), offline install wizard (region, account + password, look, drivers & Watchdog, whole disk or alongside), firmware boot entry, lock screen |
| Files | VFS with mount table, RAM filesystem, **content-based identification** of 90+ file types (images, archives, executables, disk images, filesystems, encrypted volumes...) |
| Partitions | GPT (with CRC check), MBR incl. extended/logical, Apple Partition Map, superfloppy; filesystem detection inside partitions |
| Archives | ZIP (read/write, deflate, ZIP64), TAR (ustar, GNU/pax long names; read/write), gzip / tar.gz. Path-traversal and zip-bomb protection |
| Pictures | **JPEG** (phone photos turned the right way up from EXIF), PNG (all color types), **GIF** and **WebP** (lossy, lossless, alpha, animated), **TIFF** (LZW, Deflate, PackBits, JPEG; strips and tiles), **ICO**, BMP, QOI, PPM/PGM; PNG and **JPEG** encoders. Smooth (box-filtered) shrinking for thumbnails, the viewer and web pages. **Print Screen** saves the screen to Pictures > Screenshots (PNG or JPEG). Checked against Pillow by `tools/imgtest` |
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
tools\ghostsign\target\release\ghostsign.exe release kernel\target\x86_64-unknown-uefi\release\ghost.efi 0.3.1 site\update "What changed"
cd site; vercel deploy --prod
```

Installed systems check `https://ghost-os-two.vercel.app/update/manifest.json` (falling back to the
copy in this repository) and refuse anything not signed by that key or not newer than what they run.
TLS certificates are verified, and the signature still protects updates on its own.

Real-hardware notes:
- The laptop keyboard (i8042) and USB keyboards, mice and hubs work (native xHCI driver).
- SATA, NVMe and USB disks and SD cards work, including your internal drives (you get a pop-up
  for each volume). Device Manager (Start > Device Manager) lists every device with its IDs;
  devices GH.OS.T has no driver for are listed first.
- Your home folder and settings are saved in `\GHOST` on the stick.
- Laptop touchpads work through PS/2 (Synaptics, ELAN) or I2C (Windows precision touchpads, found
  through ACPI) with tap to click and two-finger scrolling (Settings > Mouse & Keyboard > Touchpad).
- Running from an installation USB stick, GH.OS.T keeps `\GHOST\logs\boot-log.txt` and
  `hardware.txt` on the stick, so a test on another PC can be read afterwards.
- Wi-Fi: Intel AX200, Realtek RTL8821CE and RTL8188EE, and RTL8188EU USB dongles have drivers. Each start writes a detailed log to
  `\GHOST\config\boot-log.txt` on the stick; if Wi-Fi doesn't come up, that file shows why.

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
| Explorer: F2, Del, Ctrl+C/X/V, Ctrl+A, Ctrl+F, Ctrl+L, Backspace | Rename, delete, clipboard, select all, search, address bar, go up |
| Explorer: Ctrl+T / Ctrl+W / Ctrl+Tab, Ctrl+Shift+N, Alt+Enter, Ctrl+wheel | Tabs, new folder, Properties, icon size |
| Terminal: Ctrl+Shift+T / Ctrl+Shift+W / Ctrl+Tab | New tab, close tab, next tab |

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
  net/               NIC abstraction, smoltcp glue, blocking TCP, HTTP(S) client, TLS, RNG
  wifi/              802.11 scanning, joining, WPA2/WPA3 handshakes, CCMP (shared by Wi-Fi drivers)
  web/ tor/          the Browser's HTML/CSS engine, and the glue to the Tor client in libs/ghost-tor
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
  firmware/          fetches device firmware from linux-firmware (pinned SHA-256)
  rtwgen/            generates Realtek chip tables from Linux's rtw88 sources
  padtest/ tortest/  host-side tests: simulated touchpads, Tor against the live network
  imgtest/           host-side test: the kernel's picture decoders and JPEG encoder against Pillow
  wifisim/           WSL access-point simulator for testing Wi-Fi
  ghostsign/         signs update releases (the key stays outside the repo)
  fontgen/           pre-renders Inter + JetBrains Mono into kernel/src/gfx/fonts.bin
site/                the website (static, on Vercel) and update/manifest.json
  ghostimg/          host tool: build/update boot images, inspect FAT/exFAT/ext images, FAT self-test
  fstest/            host tool: the kernel's filesystem drivers on images (ls, cat, put, check, torture)
  unigen/            generates the Unicode tables HFS+ names need
  testdisks/         WSL scripts: Linux- and macOS-made test disks, cross-checks of GH.OS.T's writes
docs/                ARCHITECTURE.md, DRIVERS.md
```

## Roadmap

1. **Foundation (done):** boot, desktop, apps, driver framework, VFS, file ID, Watchdog, partitions, ZIP/TAR/gzip, PNG/BMP/QOI
2. **Storage (done):** interrupts + timer idle, AHCI, NVMe, xHCI with USB hubs, mass storage and keyboards/mice, SD cards and eMMC, block cache, volume manager, auto-mount pop-up, persistence
3. **Filesystems (in progress):** NTFS, exFAT, FAT, ext4 and HFS+ read/write; APFS (with compressed files), XFS, btrfs, ReFS, ISO 9660 and UDF read; formatting, partitions, checks and repairs; big files and disk images as drives are done. **Next:** APFS writing and formatting
4. Loadable, sandboxed driver and format modules: install or remove them from Settings without rebuilding
5. 7z, RAR (read), XZ, bzip2, Zstandard, CAB; HEIC, AVIF, SVG (JPEG, GIF, WebP, TIFF and ICO are done)
6. Writing btrfs, XFS and ReFS once proven safe (reading them is done)
7. **Encrypted volumes (in progress):** BitLocker, LUKS (with LVM) and FileVault are done, each unlocked only with your password or recovery key. **Next:** VeraCrypt
8. **Networking (in progress):** Ethernet (e1000, Realtek/Killer, virtio), phone tethering and USB Ethernet, DHCP/DNS/TCP/TLS with certificate verification, signed updates, Wi-Fi (Intel AX200, Realtek RTL8821CE, RTL8188EE and RTL8188EU) and Tor are done. **Next:** more Wi-Fi chips (Intel AX201/AX210/AX211 and 9000 series, Realtek RTL8822CE/RTL8723DE and RTL8852, MediaTek MT7921/MT7922), Bluetooth
9. **Installer (done):** hybrid ISO / USB image, boot menu, offline install wizard, dual boot, and Settings > Create bootable media (ISO file or USB drive, with optional presets)

## License

MIT. See [LICENSE](LICENSE). Third-party crates: `uefi`, `smoltcp`, `rustls`, `rustls-rustcrypto`,
`webpki-roots`, `ed25519-compact`, RustCrypto crates (`sha2`, `aes`, `p256`, ...), `zune-jpeg`,
`miniz_oxide`, `ruzstd`, `linked_list_allocator`, `spin`, `libm`. Fonts: Inter and JetBrains Mono (SIL Open
Font License, see `tools/fonts`). Wi-Fi firmware is Intel's and Realtek's redistributable firmware
from linux-firmware (their licences ship next to it); the RTL8821CE tables come from Linux's
rtw88 driver under its BSD-3-Clause option, and the RTL8188EE driver follows FreeBSD's rtwn(4)
(ISC licence, notice in `kernel/src/drivers/rtl8188e.rs`). The ACPI interpreter is rust-osdev's
`acpi` crate (MIT/Apache-2.0), vendored with changes in `libs/acpi`, and the WebP decoder is the
`image-webp` crate (MIT/Apache-2.0), vendored as `no_std` in `libs/image-webp`.
