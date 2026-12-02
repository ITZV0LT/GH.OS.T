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
