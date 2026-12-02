# Writing drivers and format handlers

Everything that touches hardware, and every file format, is a small self-contained module.
Each one can be added, disabled or removed without touching the rest of the system.

## Hardware drivers

A driver is one file in `kernel/src/drivers/` that implements the `Driver` trait:

```rust
use super::{Driver, Kind, Manifest};
use alloc::string::String;

static MANIFEST: Manifest = Manifest {
    id: "rtl8169",                 // stable id: used in config files and the `driver` command
    name: "Realtek RTL8111/8168",
    version: "0.1.0",
    kind: Kind::Network,
    description: "Gigabit Ethernet (incl. Killer E2600).",
    essential: false,              // essential drivers ask for confirmation before disabling
};

#[derive(Default)]
pub struct Rtl8169 { /* device state */ }

impl Driver for Rtl8169 {
    fn manifest(&self) -> &'static Manifest { &MANIFEST }

    /// Return false if the hardware isn't present; the driver then shows "No device".
    fn probe(&mut self) -> bool {
        crate::drivers::pci::DEVICES.lock().iter().any(|d| d.vendor == 0x10EC && matches!(d.device, 0x8168 | 0x2600))
    }

    fn start(&mut self) -> Result<(), String> { /* init hardware */ Ok(()) }
    fn stop(&mut self) { /* quiesce hardware */ }

    /// Optional: called every main-loop iteration while running (polled devices).
    fn poll(&mut self, _out: &mut alloc::vec::Vec<crate::input::InputEvent>) {}

    /// Optional: one line of live detail for Settings > Drivers.
    fn details(&self) -> String { String::new() }
}
```

Then register it with **one line** in `builtin_drivers()` in `drivers/mod.rs`:

```rust
Box::new(rtl8169::Rtl8169::default()),
```

That's all you need. Once registered, the driver automatically:
- appears in **Settings > Drivers** (with an on/off toggle), **Task Manager > Drivers**, and `drivers` in the Terminal
- gets a manifest file at `/system/drivers/<id>.manifest`
- can be disabled, and the choice is remembered in `/system/config/drivers.conf`

To remove a driver, delete its file and its line in `builtin_drivers()`.

Phase 4 turns this into **loadable modules**. The same `Manifest` plus a binary in
`/system/modules`, installed and removed from Settings at runtime.

## Storage drivers

A disk driver implements `storage::BlockDevice` (info, read/write whole sectors, flush,
max sectors per request) for each disk it finds and calls `storage::register(Box::new(disk))`
from `start()`. In `stop()` it calls `storage::unregister_driver(id)`. Everything above that is
automatic: the page cache, partition scanning, filesystem detection, the auto-mount pop-up,
Disk Manager and Explorer. See `drivers/ahci.rs` and `drivers/nvme.rs`. Put controller
structures and bounce buffers in `dma::alloc` (below 4 GiB, physical = virtual).

## Format handlers

### Archives
Implement `ArchiveReader` (list entries, read one entry with a size limit) and add one line to
`ARCHIVE_HANDLERS` in `formats/mod.rs`:

```rust
ArchiveHandler { id: "7z", name: "7-Zip", detect: sevenz::detect, open: sevenz::open },
```

The Archive Manager, Explorer's "open" behavior and the extraction safety checks pick it up
automatically: path-traversal blocking, zip-bomb ratio limits, and Watchdog scanning of
extracted files.

### Images
Add a branch to `formats/image.rs::decode` and list it in `DECODERS`. The Image Viewer and
"Set as wallpaper" will then accept the format.

### File identification
Signatures live in one table in `fs/magic.rs`: `(offset, bytes, FileType)`. Add a row to teach
GH.OS.T a new file type. Container formats that need a second look (ZIP-based Office files,
RIFF, ISO-BMFF) have small refinement functions next to the table.

## Filesystems (Phase 3+)

Implement `fs::FileSystem` (`list`, `stat`, `read`, `write`, `mkdir`, `remove`, `rename`,
`read_only`) on top of a block device, then mount it:

```rust
vfs.mounts.push(Mount { point: "/mnt/usb0p1".into(), label: "BACKUP".into(), fs: Box::new(fat) });
```

New filesystem drivers must start **read-only**. Write support is enabled per filesystem only after
it passes the test suite. The Settings option "Write to foreign filesystems" controls this.
