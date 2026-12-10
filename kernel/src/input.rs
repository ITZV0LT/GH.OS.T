//! Hardware-independent input events produced by input drivers.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Insert,
    F(u8),
    Super,
    /// The Super (Windows) key was released.
    SuperUp,
    VolumeUp,
    VolumeDown,
    Mute,
    PrintScreen,
    Other,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub caps: bool,
    /// Super (Windows) key held.
    pub sup: bool,
}

static HELD: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
static MOD_CHANGES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Remember which modifier keys are held (keyboard drivers call this).
pub fn set_held(m: Mods) {
    let v = m.shift as u8 | (m.ctrl as u8) << 1 | (m.alt as u8) << 2 | (m.sup as u8) << 3;
    if HELD.swap(v, core::sync::atomic::Ordering::Relaxed) != v {
        MOD_CHANGES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Counts modifier presses and releases, which produce no event of their own (so a
/// lone Shift can wake the screen).
pub fn modifier_changes() -> u32 {
    MOD_CHANGES.load(core::sync::atomic::Ordering::Relaxed)
}

/// Modifier keys held right now (for Ctrl/Shift-click).
pub fn held() -> Mods {
    let v = HELD.load(core::sync::atomic::Ordering::Relaxed);
    Mods { shift: v & 1 != 0, ctrl: v & 2 != 0, alt: v & 4 != 0, caps: false, sup: v & 8 != 0 }
}

#[derive(Clone, Copy, Debug)]
pub struct KeyEvent {
    pub key: Key,
    pub mods: Mods,
}

#[derive(Clone, Copy, Debug)]
pub enum InputEvent {
    Key(KeyEvent),
    /// Relative mouse motion; `buttons` bit0=left bit1=right bit2=middle.
    Mouse { dx: i32, dy: i32, wheel: i32, buttons: u8 },
    /// Absolute position (0..=65535 across the screen), from VM pointer integration.
    MouseAbs { x: u16, y: u16, wheel: i32, buttons: u8 },
    /// Precise scrolling from a touchpad: lines to scroll (positive = toward the top).
    Scroll { lines: i32 },
}

/// Merge back-to-back pointer events that don't change buttons or the wheel, so the desktop
/// handles one position per frame instead of falling behind a backlog of tiny moves.
pub fn coalesce(events: &mut alloc::vec::Vec<InputEvent>) {
    let mut out: alloc::vec::Vec<InputEvent> = alloc::vec::Vec::with_capacity(events.len());
    for ev in events.drain(..) {
        match (out.last_mut(), ev) {
            (Some(InputEvent::Mouse { dx, dy, wheel: 0, buttons }), InputEvent::Mouse { dx: ndx, dy: ndy, wheel: 0, buttons: nb }) if *buttons == nb => {
                *dx += ndx;
                *dy += ndy;
            }
            (Some(InputEvent::MouseAbs { x, y, wheel: 0, buttons }), InputEvent::MouseAbs { x: nx, y: ny, wheel: 0, buttons: nb }) if *buttons == nb => {
                *x = nx;
                *y = ny;
            }
            (_, ev) => out.push(ev),
        }
    }
    *events = out;
}
