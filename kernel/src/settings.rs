//! System settings: one declarative table, values stored as integers.
//!
//! Add a setting by adding a `Def` line. `live: false` marks settings whose feature has not
//! landed yet; they are stored and shown with a "coming soon" tag.

use alloc::collections::BTreeMap;
use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

pub enum Kind {
    Toggle,
    Choice(&'static [&'static str]),
    Slider { min: i32, max: i32, step: i32, unit: &'static str },
}

pub struct Def {
    pub key: &'static str,
    pub cat: Cat,
    pub section: &'static str,
    pub label: &'static str,
    pub desc: &'static str,
    pub kind: Kind,
    pub default: i32,
    pub live: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cat {
    System,
    Display,
    Personalization,
    Taskbar,
    Notifications,
    Input,
    Storage,
    Files,
    Archives,
    Network,
    Watchdog,
    Privacy,
    Drivers,
    DateTime,
    Accessibility,
    Power,
    Terminal,
    Developer,
    Sound,
    Media,
    Update,
    About,
}

pub const CATEGORIES: &[(Cat, &str, crate::gfx::icons::Icon)] = {
    use crate::gfx::icons::Icon::*;
    &[
        (Cat::System, "System", Monitor),
        (Cat::Display, "Display", Monitor),
        (Cat::Personalization, "Personalization", Palette),
        (Cat::Taskbar, "Taskbar & Home", Taskbar),
        (Cat::Notifications, "Notifications", Bell),
        (Cat::Input, "Mouse & Keyboard", Mouse),
        (Cat::Storage, "Storage & Auto-mount", Disk),
        (Cat::Files, "Files", Folder),
        (Cat::Archives, "Archives", Archive),
        (Cat::Network, "Network & Internet", Wifi),
        (Cat::Watchdog, "Watchdog & Security", Shield),
        (Cat::Privacy, "Privacy", Lock),
        (Cat::Drivers, "Drivers", Chip),
        (Cat::DateTime, "Date & Time", Clock),
        (Cat::Accessibility, "Accessibility", Accessibility),
        (Cat::Power, "Power", Power),
        (Cat::Terminal, "Terminal", Terminal),
        (Cat::Developer, "Developer", Code),
        (Cat::Sound, "Sound", Speaker),
        (Cat::Media, "Create bootable media", Usb),
        (Cat::Update, "Update", Restart),
        (Cat::About, "About", Info),
    ]
};

pub const ACCENTS: &[(&str, u32)] = &[
    ("Spectral Cyan", 0x3EE6FF),
    ("Phantom Violet", 0xA97CFF),
    ("Ecto Mint", 0x3DFFB0),
    ("Ember Amber", 0xFFB547),
    ("Wraith Rose", 0xFF6B9A),
    ("Ice White", 0xE8F7FF),
];

const ON: i32 = 1;
const OFF: i32 = 0;

macro_rules! d {
    ($key:expr, $cat:ident, $sec:expr, $label:expr, $desc:expr, $kind:expr, $def:expr, $live:expr) => {
        Def { key: $key, cat: Cat::$cat, section: $sec, label: $label, desc: $desc, kind: $kind, default: $def, live: $live }
    };
}

const fn sl(min: i32, max: i32, step: i32, unit: &'static str) -> Kind {
    Kind::Slider { min, max, step, unit }
}

use Kind::{Choice as C, Toggle as T};

pub static DEFS: &[Def] = &[
    // ---------------------------------------------------------------- System
    d!("startup_app", System, "Startup", "Open at startup", "App launched automatically after boot.", C(&["Nothing", "Files", "Terminal", "Task Manager", "Settings"]), 0, true),
    d!("boot_welcome", System, "Startup", "Welcome notification", "Show a greeting when the desktop is ready.", T, ON, true),
    d!("boot_splash", System, "Startup", "Boot splash", "Show the GH.OS.T logo while starting.", T, ON, true),
    d!("multitask_snap", System, "Multitasking", "Snap windows", "Drag a window to a screen edge to tile it.", T, ON, true),
    d!("multitask_alt_tab", System, "Multitasking", "Alt+Tab switching", "Cycle windows with Alt+Tab.", T, ON, true),
    d!("multitask_center_new", System, "Multitasking", "Center new windows", "Otherwise new windows cascade.", T, OFF, true),
    d!("clipboard_history", System, "Clipboard", "Clipboard history", "Remember the last 25 copied items.", T, OFF, false),
    // ---------------------------------------------------------------- Display
    d!("night_light", Display, "Color", "Night light", "Warm the screen colors to reduce blue light.", T, OFF, true),
    d!("night_light_strength", Display, "Color", "Night light strength", "", sl(10, 80, 5, "%"), 35, true),
    d!("display_brightness", Display, "Brightness", "Brightness", "The screen backlight (laptops with Intel graphics, or firmware brightness control).", sl(5, 100, 5, "%"), 80, true),
    d!("dim_level", Display, "Brightness", "Software dimming", "Darken the image (for panels without brightness control).", sl(0, 70, 5, "%"), 0, true),
    d!("show_fps", Display, "Overlay", "Performance overlay", "Show frame time in the corner.", T, OFF, true),
    d!("refresh_policy", Display, "Rendering", "Redraw policy", "When the compositor repaints.", C(&["On change (efficient)", "Every frame"]), 0, true),
    d!("gpu_driver", Display, "Rendering", "GPU acceleration", "Native GPU drivers (AMD/NVIDIA/Intel).", T, OFF, false),
    d!("screen_wc", Display, "Rendering", "Fast screen memory", "Write-combining for the screen: much faster drawing on real PCs. Takes effect after a restart; Safe mode never uses it.", T, ON, false),
    d!("ui_scale", Display, "Scale", "Interface scale", "Size of text and UI elements.", C(&["100%", "125%", "150%"]), 0, false),
    // ---------------------------------------------------------------- Personalization
    d!("wallpaper", Personalization, "Background", "Wallpaper", "Pick an image in Image Viewer > Set as wallpaper for a custom one.", C(crate::gfx::wallpaper::NAMES), 0, true),
    d!("accent", Personalization, "Colors", "Accent color", "Highlight color used across the system.", C(&["Spectral Cyan", "Phantom Violet", "Ecto Mint", "Ember Amber", "Wraith Rose", "Ice White"]), 0, true),
    d!("transparency", Personalization, "Effects", "Transparency effects", "Translucent taskbar, menus and windows.", T, ON, true),
    d!("panel_opacity", Personalization, "Effects", "Panel opacity", "How solid translucent surfaces look.", sl(50, 100, 5, "%"), 86, true),
    d!("glow", Personalization, "Effects", "Accent glow", "Soft glow around the active window.", T, ON, true),
    d!("shadows", Personalization, "Effects", "Window shadows", "", T, ON, true),
    d!("corners", Personalization, "Shape", "Corner style", "", C(&["Square", "Subtle", "Rounded", "Extra round"]), 2, true),
    d!("desktop_icons", Personalization, "Desktop", "Show desktop icons", "", T, ON, true),
    d!("desktop_icon_size", Personalization, "Desktop", "Desktop icon size", "", C(&["Small", "Medium", "Large"]), 1, true),
    d!("cursor_style", Personalization, "Pointer", "Pointer style", "", C(&["Arrow", "Ghost", "Crosshair", "Dot"]), 0, true),
    d!("cursor_size", Personalization, "Pointer", "Pointer size", "", C(&["Normal", "Large", "Extra large"]), 0, true),
    // ---------------------------------------------------------------- Taskbar & Home
    d!("taskbar_align", Taskbar, "Taskbar", "Alignment", "", C(&["Center", "Left"]), 0, true),
    d!("taskbar_labels", Taskbar, "Taskbar", "Show window titles", "Label open apps on the taskbar.", T, OFF, true),
    d!("taskbar_size", Taskbar, "Taskbar", "Taskbar height", "", C(&["Compact", "Normal", "Tall"]), 1, true),
    d!("tray_clock", Taskbar, "System tray", "Show clock", "", T, ON, true),
    d!("tray_seconds", Taskbar, "System tray", "Show seconds", "", T, OFF, true),
    d!("tray_24h", Taskbar, "System tray", "24-hour clock", "", T, ON, true),
    d!("tray_date", Taskbar, "System tray", "Show date", "", T, ON, true),
    d!("tray_watchdog", Taskbar, "System tray", "Show Watchdog status", "", T, ON, true),
    d!("tray_network", Taskbar, "System tray", "Show network status", "", T, ON, true),
    d!("tray_memory", Taskbar, "System tray", "Show memory usage", "", T, OFF, true),
    d!("home_recent", Taskbar, "Home menu", "Show recent files", "", T, ON, true),
    d!("home_search_files", Taskbar, "Home menu", "Search files too", "Home search also matches file names.", T, ON, true),
    d!("home_power_confirm", Taskbar, "Home menu", "Confirm power actions", "Ask before shutting down or restarting.", T, ON, true),
    // ---------------------------------------------------------------- Notifications
    d!("notif_enabled", Notifications, "General", "Notifications", "", T, ON, true),
    d!("notif_dnd", Notifications, "General", "Do not disturb", "Only security alerts and prompts are shown.", T, OFF, true),
    d!("notif_duration", Notifications, "General", "Display time", "", sl(2, 30, 1, " s"), 6, true),
    d!("notif_position", Notifications, "General", "Position", "", C(&["Bottom right", "Top right"]), 0, true),
    d!("notif_watchdog", Notifications, "Sources", "Watchdog alerts", "", T, ON, true),
    d!("notif_drivers", Notifications, "Sources", "Driver events", "When drivers start, stop or fail.", T, ON, true),
    d!("notif_storage", Notifications, "Sources", "Storage events", "Drives connected or removed.", T, ON, true),
    d!("notif_files", Notifications, "Sources", "File operations", "Copy, move and delete results.", T, OFF, true),
    // ---------------------------------------------------------------- Input
    d!("mouse_speed", Input, "Mouse", "Pointer speed", "", sl(1, 20, 1, ""), 10, true),
    d!("mouse_accel", Input, "Mouse", "Enhance pointer precision", "Acceleration for fast movements.", T, ON, true),
    d!("vm_host_pointer", Input, "Mouse", "Use the host pointer in virtual machines", "In QEMU/VMware the host draws the pointer: no lag. No effect on real PCs.", T, ON, true),
    d!("mouse_swap", Input, "Mouse", "Swap primary button", "Use the right button as primary.", T, OFF, true),
    d!("scroll_invert", Input, "Mouse", "Reverse scrolling", "", T, OFF, true),
    d!("scroll_lines", Input, "Mouse", "Scroll amount", "Lines per wheel notch.", sl(1, 10, 1, " lines"), 3, true),
    d!("double_click", Input, "Mouse", "Double-click speed", "", sl(200, 800, 50, " ms"), 450, true),
    d!("touchpad", Input, "Touchpad", "Touchpad gestures", "I2C precision touchpads and Synaptics / ELAN PS/2 touchpads. Off = basic mouse mode (after a restart).", T, ON, true),
    d!("touchpad_speed", Input, "Touchpad", "Touchpad speed", "", sl(1, 20, 1, ""), 10, true),
    d!("touchpad_tap", Input, "Touchpad", "Tap to click", "Tap twice and drag to move things.", T, ON, true),
    d!("touchpad_tap2", Input, "Touchpad", "Tap with two fingers to right-click", "", T, ON, true),
    d!("touchpad_scroll", Input, "Touchpad", "Drag two fingers to scroll", "", T, ON, true),
    d!("touchpad_natural", Input, "Touchpad", "Natural scrolling", "Content follows your fingers, like Windows.", T, ON, true),
    d!("touchpad_scroll_speed", Input, "Touchpad", "Scrolling speed", "", sl(2, 30, 1, ""), 10, true),
    d!("kbd_layout", Input, "Keyboard", "Layout", "", C(&["English (US)", "English (UK)", "German", "French", "Spanish"]), 0, false),
    d!("kbd_repeat", Input, "Keyboard", "Repeat rate", "", sl(5, 40, 5, "/s"), 25, false),
    d!("kbd_super_home", Input, "Keyboard", "Super key opens Home", "", T, ON, true),
    // ---------------------------------------------------------------- Storage
    d!("automount", Storage, "Auto-mount", "When a drive is connected", "Default: a pop-up asks you to allow it.", C(&["Ask with a pop-up", "Mount read-only automatically", "Mount read-write (tested filesystems)", "Never mount"]), 0, true),
    d!("automount_noexec", Storage, "Auto-mount", "Block running programs from external drives", "", T, ON, false),
    d!("automount_scan", Storage, "Auto-mount", "Scan files on access", "Watchdog checks every file opened from the drive.", T, ON, true),
    d!("automount_hidden", Storage, "Auto-mount", "Show hidden/system partitions", "EFI, recovery and reserved partitions.", T, OFF, true),
    d!("foreign_write", Storage, "Filesystems", "Write to foreign filesystems", "NTFS, APFS, HFS+, btrfs, ...", C(&["Never (read-only)", "Ask each time", "Allow tested drivers"]), 0, false),
    d!("eject_warn", Storage, "Filesystems", "Warn before unsafe removal", "", T, ON, false),
    d!("trim", Storage, "Filesystems", "SSD TRIM", "", T, ON, false),
    d!("fs_cache", Storage, "Filesystems", "Read cache size", "", sl(8, 512, 8, " MiB"), 64, false),
    d!("unlock_prompt", Storage, "Encryption", "Offer to unlock encrypted volumes", "LUKS, BitLocker, VeraCrypt - requires your key.", T, ON, false),
    d!("unlock_remember", Storage, "Encryption", "Remember unlocked volumes until shutdown", "", T, OFF, false),
    // ---------------------------------------------------------------- Files
    d!("show_hidden", Files, "View", "Show hidden files", "Files starting with a dot.", T, OFF, true),
    d!("delete_to_bin", Files, "Deleting", "When you delete files", "The Recycle Bin keeps deleted files for 30 days on the drive they were on, then deletes them for good.", C(&["Delete them permanently", "Move them to the Recycle Bin (kept 30 days)"]), 0, true),
    d!("show_ext", Files, "View", "Show file extensions", "", T, ON, true),
    d!("content_type", Files, "View", "Identify files by content", "Type column comes from the file's real contents.", T, ON, true),
    d!("explorer_layout", Files, "View", "Layout", "Ctrl + mouse wheel also changes it.", C(&["Extra large icons", "Large icons", "Medium icons", "Small icons", "List", "Details", "Tiles", "Content"]), 5, true),
    d!("explorer_pane", Files, "View", "Side pane", "", C(&["None", "Preview", "Details"]), 0, true),
    d!("explorer_thumbs", Files, "View", "Show thumbnails for pictures", "", T, ON, true),
    d!("item_checkboxes", Files, "View", "Item check boxes", "Tick boxes to select several items.", T, OFF, true),
    d!("sort_by", Files, "Sorting", "Sort by", "", C(&["Name", "Size", "Type", "Date modified"]), 0, true),
    d!("sort_desc", Files, "Sorting", "Descending order", "", T, OFF, true),
    d!("folders_first", Files, "Sorting", "Folders first", "", T, ON, true),
    d!("explorer_group", Files, "Sorting", "Group by", "", C(&["(None)", "Type", "Date modified", "Size"]), 0, true),
    d!("size_units", Files, "View", "Size units", "", C(&["Binary (KiB, MiB)", "Decimal (KB, MB)"]), 0, true),
    d!("confirm_delete", Files, "Behavior", "Confirm before deleting", "", T, ON, true),
    d!("single_click", Files, "Behavior", "Open items with a single click", "", T, OFF, true),
    d!("explorer_start", Files, "Behavior", "Explorer opens to", "", C(&["Home", "This PC", "Last location"]), 0, true),
    // ---------------------------------------------------------------- Archives
    d!("arc_extract_to", Archives, "Extraction", "Extract to", "", C(&["Folder named after archive", "Same folder", "Ask every time"]), 0, true),
    d!("arc_overwrite", Archives, "Extraction", "When files already exist", "", C(&["Ask", "Skip", "Overwrite", "Keep both"]), 0, true),
    d!("arc_preserve_paths", Archives, "Extraction", "Preserve folder structure", "", T, ON, true),
    d!("arc_preserve_time", Archives, "Extraction", "Preserve timestamps", "", T, ON, false),
    d!("arc_scan", Archives, "Safety", "Scan archive contents", "Watchdog checks files before extraction.", T, ON, true),
    d!("arc_bomb_ratio", Archives, "Safety", "Zip-bomb protection ratio", "Stop if data expands more than this.", sl(10, 1000, 10, "x"), 200, true),
    d!("arc_path_traversal", Archives, "Safety", "Block path traversal (../)", "", T, ON, true),
    d!("arc_nested_depth", Archives, "Safety", "Max nested archive depth", "", sl(1, 10, 1, ""), 4, false),
    // ---------------------------------------------------------------- Update
    d!("auto_update", Update, "Updates", "Automatic updates", "Check for a new version every time GH.OS.T starts.", T, OFF, true),
    // ---------------------------------------------------------------- Network
    d!("browser_tor", Network, "Browser", "Browse through Tor", "The Browser sends pages through Tor so sites don't see your IP address (slower). The Tor switch in the toolbar changes it.", T, ON, true),
    d!("browser_block_ads", Network, "Browser", "Block ads", "Built-in EasyList filtering (pages also load faster).", T, ON, true),
    d!("browser_block_trackers", Network, "Browser", "Block trackers", "Built-in EasyPrivacy filtering; third-party cookies are always off.", T, ON, true),
    d!("browser_https_only", Network, "Browser", "HTTPS-only", "Always load sites over HTTPS; ask before showing a plain-HTTP page.", T, ON, true),
    d!("browser_history", Network, "Browser", "Remember history", "Visited pages are kept on this PC only, for the History page and address suggestions. Private tabs are never remembered.", T, ON, true),
    d!("browser_restore", Network, "Browser", "Continue where you left off", "Open the tabs from last time when the Browser starts.", T, ON, true),
    d!("browser_bar", Network, "Browser", "Show the bookmarks bar", "", T, ON, true),
    d!("browser_side_tabs", Network, "Browser", "Tabs on the side", "List the tabs down the left edge instead of along the top.", T, OFF, true),
    d!("browser_home_clock", Network, "Browser", "Clock on the new-tab page", "", T, ON, true),
    d!("browser_home_tiles", Network, "Browser", "Shortcuts on the new-tab page", "Yours, or the sites you visit most.", T, ON, true),
    d!("browser_home_back", Network, "Browser", "New-tab background", "", C(&["Plain", "Glow", "Wallpaper"]), 1, true),
    d!("net_enabled", Network, "General", "Networking", "", T, ON, false),
    d!("eth_enabled", Network, "Ethernet", "Ethernet", "Killer E2600 / Realtek / Intel / virtio.", T, ON, false),
    d!("wifi_enabled", Network, "Wi-Fi", "Wi-Fi", "Intel AX200 (needs firmware module).", T, ON, false),
    d!("wifi_autoconnect", Network, "Wi-Fi", "Connect to known networks", "Join saved networks automatically when they're in range.", T, ON, true),
    d!("dhcp", Network, "Addressing", "Automatic IP (DHCP)", "", T, ON, false),
    d!("ipv6", Network, "Addressing", "IPv6", "", T, ON, false),
    d!("dns", Network, "Addressing", "DNS server", "", C(&["Automatic", "Cloudflare 1.1.1.1", "Quad9 9.9.9.9", "Google 8.8.8.8"]), 0, false),
    d!("mac_random", Network, "Privacy", "Random hardware addresses", "", T, ON, false),
    d!("metered", Network, "Privacy", "Metered connection", "Limit background traffic.", T, OFF, false),
    d!("firewall", Network, "Firewall", "Firewall", "Block all inbound connections by default.", T, ON, false),
    // ---------------------------------------------------------------- Watchdog
    d!("wd_enabled", Watchdog, "Protection", "Watchdog protection", "Real-time scanning of files you open.", T, ON, true),
    d!("wd_on_access", Watchdog, "Protection", "Scan on access", "Check files when they are opened.", T, ON, true),
    d!("wd_mismatch", Watchdog, "Detection", "Disguised file detection", "Extension does not match real content.", T, ON, true),
    d!("wd_double_ext", Watchdog, "Detection", "Double-extension detection", "e.g. invoice.pdf.exe", T, ON, true),
    d!("wd_signatures", Watchdog, "Detection", "Signature rules", "Known-malware patterns (incl. EICAR test).", T, ON, true),
    d!("wd_heuristics", Watchdog, "Detection", "Heuristic analysis", "Suspicious strings and structure.", T, ON, true),
    d!("wd_sensitivity", Watchdog, "Detection", "Sensitivity", "", C(&["Low", "Balanced", "High", "Paranoid"]), 1, true),
    d!("wd_action", Watchdog, "Response", "When a threat is found", "", C(&["Quarantine", "Block access", "Ask me", "Log only"]), 0, true),
    d!("wd_autorun", Watchdog, "Response", "Block autorun files", "Neutralize autorun.inf on drives.", T, ON, true),
    d!("wd_removable", Watchdog, "Removable media", "Treat external drives as untrusted", "", T, ON, false),
    d!("wd_exec_policy", Watchdog, "Removable media", "Programs from external drives", "", C(&["Block", "Ask", "Allow after scan"]), 0, false),
    d!("wd_max_size", Watchdog, "Performance", "Max file size to scan", "", sl(1, 4096, 1, " MiB"), 256, true),
    d!("wd_archives", Watchdog, "Performance", "Scan inside archives", "", T, ON, false),
    d!("wd_log_days", Watchdog, "Logs", "Keep event log", "", sl(1, 365, 1, " days"), 30, true),
    // ---------------------------------------------------------------- Privacy
    d!("recent_files", Privacy, "History", "Remember recent files", "", T, ON, true),
    d!("term_history_keep", Privacy, "History", "Keep terminal history", "", T, OFF, true),
    d!("telemetry", Privacy, "Data", "Telemetry", "GH.OS.T never sends data anywhere. This cannot be turned on.", C(&["Off (always)"]), 0, true),
    d!("crash_logs", Privacy, "Data", "Save crash logs locally", "", T, ON, false),
    d!("lock_on_wake", Privacy, "Lock", "Lock when the screen turns off", "Ask for the password after the lid closes or the screen turns off (accounts with a password).", T, ON, true),
    // ---------------------------------------------------------------- Date & time
    d!("timezone", DateTime, "Time zone", "Time zone", "Daylight saving time is applied automatically.", C(crate::tz::NAMES), crate::tz::UTC_INDEX, true),
    d!("rtc_local", DateTime, "Time zone", "Hardware clock uses local time", "On for PCs that also run Windows.", T, ON, true),
    d!("date_format", DateTime, "Format", "Date format", "", C(&["2026-11-27", "27/11/2026", "11/27/2026", "Nov 27, 2026"]), 0, true),
    d!("show_weekday", DateTime, "Format", "Show weekday", "", T, OFF, true),
    d!("ntp", DateTime, "Time", "Set time automatically", "Syncs the clock with an internet time server whenever you're online.", T, ON, true),
    // ---------------------------------------------------------------- Accessibility
    d!("high_contrast", Accessibility, "Vision", "High contrast", "Pure black surfaces, white text, solid borders.", T, OFF, true),
    d!("focus_ring", Accessibility, "Vision", "Strong focus outline", "Thick outline around the active window.", T, OFF, true),
    d!("reduce_motion", Accessibility, "Vision", "Reduce motion", "", T, OFF, true),
    d!("sticky_keys", Accessibility, "Keyboard", "Sticky keys", "", T, OFF, false),
    d!("screen_reader", Accessibility, "Hearing", "Screen reader", "Needs audio drivers.", T, OFF, false),
    // ---------------------------------------------------------------- Power
    d!("idle_dim", Power, "Screen", "Dim screen after", "Dims the screen when the computer isn't used for a while.", sl(0, 60, 1, " min"), 0, true),
    d!("power_button", Power, "Buttons", "When I press the power button", "", C(&["Ask what to do", "Shut down", "Turn off the screen and lock", "Do nothing"]), 0, true),
    d!("lid_action", Power, "Buttons", "When I close the lid", "", C(&["Turn off the screen and lock", "Do nothing", "Shut down"]), 0, true),
    d!("cpu_idle", Power, "Processor", "Idle CPU when nothing happens", "Halt the CPU between timer ticks (saves power and heat).", T, ON, true),
    // ---------------------------------------------------------------- Terminal
    d!("term_prompt", Terminal, "Appearance", "Prompt style", "", C(&["ghost:/path >", "$", "ghost@gh.os.t:/path$"]), 0, true),
    d!("term_scheme", Terminal, "Appearance", "Color scheme", "Colors for text, prompt and background.", C(&["Ghost", "Campbell", "One Half Dark", "Solarized Dark", "Matrix", "Light"]), 0, true),
    d!("term_brightness", Terminal, "Appearance", "Text brightness", "", sl(40, 100, 5, "%"), 100, true),
    d!("term_line_height", Terminal, "Appearance", "Line height", "Space between lines of text.", sl(16, 30, 1, " px"), 20, true),
    d!("term_cursor", Terminal, "Cursor", "Cursor shape", "", C(&["Block", "Underline", "Bar", "Outline box"]), 0, true),
    d!("term_cursor_color", Terminal, "Cursor", "Cursor color", "", C(&["Scheme", "Text color", "White", "Amber", "Green"]), 0, true),
    d!("term_blink", Terminal, "Cursor", "Blinking cursor", "", T, ON, true),
    d!("term_opacity", Terminal, "Background", "Background opacity", "Lower values let the desktop show through.", sl(40, 100, 5, "%"), 92, true),
    d!("term_effect", Terminal, "Background", "Background effect", "", C(&["None", "Scanlines (retro)", "Vignette"]), 0, true),
    d!("term_padding", Terminal, "Edges", "Padding", "Space between the text and the window edge.", sl(0, 40, 2, " px"), 12, true),
    d!("term_edge", Terminal, "Edges", "Edge style", "", C(&["None", "Subtle line", "Accent outline", "Accent glow"]), 0, true),
    d!("term_scrollbar", Terminal, "Edges", "Show scrollbar", "", T, ON, true),
    d!("term_history", Terminal, "Behavior", "History size", "", sl(10, 500, 10, " commands"), 100, true),
    d!("term_scrollback", Terminal, "Behavior", "Scrollback", "", sl(100, 5000, 100, " lines"), 1000, true),
    // ---------------------------------------------------------------- Developer
    d!("dev_serial", Developer, "Debugging", "Mirror log to serial port", "", T, ON, true),
    d!("screenshot_format", Files, "Screenshots", "Save screenshots as", "Print Screen saves the whole screen to Pictures > Screenshots.", C(&["PNG (exact, larger)", "JPEG (smaller)"]), 0, true),
    d!("dev_show_upcoming", Developer, "Settings", "Show settings that aren't available yet", "Lists planned options, marked \"coming soon\", in every category.", T, OFF, true),
    d!("dev_slow_anim", Developer, "Debugging", "Slow-motion animations", "Plays every animation 10x slower.", T, OFF, true),
    d!("dev_redraw", Developer, "Debugging", "Flash redrawn regions", "", T, OFF, true),
    d!("dev_driver_notify", Developer, "Drivers", "Allow disabling essential drivers", "Without confirmation.", T, OFF, true),
    d!("dev_modules", Developer, "Drivers", "Allow unsigned driver modules", "", T, OFF, false),
    d!("sound_volume", Sound, "Output", "Volume", "Also: volume keys, or the mouse wheel over the quick settings button.", sl(0, 100, 2, "%"), 50, true),
    d!("sound_mute", Sound, "Output", "Mute", "", T, OFF, true),
    d!("sound_system", Sound, "System sounds", "Play system sounds", "", T, ON, true),
    d!("sound_startup", Sound, "System sounds", "Startup sound", "When the desktop appears.", T, ON, true),
    d!("sound_notify", Sound, "System sounds", "Notification sounds", "A chime for notifications, a lower tone for warnings.", T, ON, true),
    d!("sound_devices", Sound, "System sounds", "Device sounds", "When something is plugged in or unplugged.", T, ON, true),
    d!("sound_volume_tick", Sound, "System sounds", "Volume feedback", "A short tick when the volume changes.", T, ON, true),
    d!("sound_mic_level", Sound, "Input", "Microphone level", "", sl(0, 200, 5, "%"), 100, true),
    d!("media_settings", Media, "Carry over to the new media", "Include my settings", "Theme, wallpaper, date and time, taskbar and every other option in Settings.", T, OFF, true),
    d!("media_wifi", Media, "Carry over to the new media", "Include saved Wi-Fi networks", "Network names and passwords. Anyone with the ISO can read them.", T, OFF, true),
    d!("media_account", Media, "Carry over to the new media", "Include my user account", "Your user name and password (as a salted hash), so setup skips the account step.", T, OFF, true),
    d!("media_drivers", Media, "Carry over to the new media", "Include driver choices", "Drivers you switched off stay off.", T, OFF, true),
];

pub struct Store {
    vals: BTreeMap<&'static str, i32>,
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);
/// Bumped on every change so the UI knows to re-read settings.
static GEN: AtomicU64 = AtomicU64::new(1);

pub fn init() {
    let mut vals = BTreeMap::new();
    for d in DEFS {
        vals.insert(d.key, d.default);
    }
    *STORE.lock() = Some(Store { vals });
}

pub fn def(key: &str) -> Option<&'static Def> {
    DEFS.iter().find(|d| d.key == key)
}

pub fn get(key: &str) -> i32 {
    STORE.lock().as_ref().and_then(|s| s.vals.get(key).copied()).unwrap_or_else(|| {
        def(key).map(|d| d.default).unwrap_or(0)
    })
}

pub fn on(key: &str) -> bool {
    get(key) != 0
}

pub fn set(key: &str, v: i32) {
    let Some(d) = def(key) else { return };
    let v = match d.kind {
        Kind::Toggle => (v != 0) as i32,
        Kind::Choice(opts) => v.rem_euclid(opts.len() as i32),
        Kind::Slider { min, max, .. } => v.clamp(min, max),
    };
    if let Some(s) = STORE.lock().as_mut() {
        s.vals.insert(d.key, v);
    }
    GEN.fetch_add(1, Ordering::Relaxed);
}

pub fn generation() -> u64 {
    GEN.load(Ordering::Relaxed)
}

pub fn value_label(d: &Def, v: i32) -> String {
    match d.kind {
        Kind::Toggle => if v != 0 { "On" } else { "Off" }.into(),
        Kind::Choice(opts) => opts.get(v as usize).copied().unwrap_or("?").into(),
        Kind::Slider { .. } if v == 0 && d.key == "idle_dim" => "Never".into(),
        Kind::Slider { unit, .. } => alloc::format!("{v}{unit}"),
    }
}

/// Serialize to `key=value` lines.
pub fn serialize() -> String {
    let mut s = String::from("# GH.OS.T settings\n");
    if let Some(st) = STORE.lock().as_ref() {
        for (k, v) in &st.vals {
            s.push_str(&alloc::format!("{k}={v}\n"));
        }
    }
    s
}

/// Load `key=value` lines (used once settings persist to disk).
#[allow(dead_code)]
pub fn load(text: &str) {
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            if let (Some(d), Ok(v)) = (def(k.trim()), v.trim().parse::<i32>()) {
                set(d.key, v);
            }
        }
    }
}

pub fn reset_all() {
    for d in DEFS {
        set(d.key, d.default);
    }
}
