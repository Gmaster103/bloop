//! Global hotkeys: parse a binding, then listen for it system-wide.
//!
//! `RegisterHotKey` cannot see mouse buttons or reserved keys such as F13-F24,
//! which is exactly what gaming keyboards and Stream Decks emit. The listener
//! therefore uses a low-level keyboard hook for the keyboard and raw input for
//! mouse buttons, and never needs the bloop window to be focused.

use std::error::Error as StdError;
use std::fmt;

#[cfg(windows)]
pub mod win;

#[cfg(windows)]
pub use win::{ActionReceiver, HotkeyError, HotkeyListener};

/// What a hotkey asks the application to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Save the last replay length as a clip.
    SaveClip,
    /// Start recording if buffering, stop and keep the recording if recording.
    ToggleRecording,
    /// Capture the whole display as a screenshot.
    ScreenshotFull,
    /// Capture a region as a screenshot.
    ScreenshotRegion,
    /// Show the library window.
    OpenLibrary,
}

/// A mouse button a binding can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// Left mouse button, `mouse1`.
    Left,
    /// Right mouse button, `mouse2`.
    Right,
    /// Middle mouse button, `mouse3`.
    Middle,
    /// Fourth mouse button, `mouse4`.
    Four,
    /// Fifth mouse button, `mouse5`.
    Five,
}

/// A modifier a binding can require.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Modifier {
    /// Ctrl, left or right.
    Ctrl,
    /// Shift, left or right.
    Shift,
    /// Alt, left or right.
    Alt,
    /// The Windows key, left or right.
    Win,
}

/// A named key, for keys that are not letters, digits or function keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NamedKey {
    /// Escape.
    Escape,
    /// Tab.
    Tab,
    /// Enter (the main Return key).
    Enter,
    /// Space.
    Space,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Insert.
    Insert,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Print Screen.
    PrintScreen,
    /// Pause.
    Pause,
    /// Scroll Lock.
    ScrollLock,
    /// Caps Lock.
    CapsLock,
    /// Num Lock.
    NumLock,
}

/// One key in a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// A named key.
    Named(NamedKey),
    /// A function key, F1 through F24.
    Function(u8),
    /// A character key, as it appears on the keyboard.
    Char(char),
    /// A modifier.
    Modifier(Modifier),
}

/// A parsed binding: every key must be held, plus the mouse button if any, and
/// no other modifier may be squeezed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    /// Keys that must be held, in the order they were written.
    pub keys: Vec<Key>,
    /// Mouse button that must be pressed, if the binding uses one.
    pub mouse: Option<MouseButton>,
}

/// Why a binding could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    /// A component is not a key this build knows.
    UnknownKey(String),
    /// The binding is empty, or a `+` has nothing on one side.
    Empty,
    /// The binding has more keys than a hand can hold.
    TooManyKeys,
}

impl fmt::Display for BindError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BindError::UnknownKey(name) => write!(formatter, "unknown key `{name}`"),
            BindError::Empty => formatter.write_str("a binding cannot be empty"),
            BindError::TooManyKeys => {
                formatter.write_str("a binding cannot hold more than five keys")
            }
        }
    }
}

impl StdError for BindError {}

/// Most keys a binding may hold. Four modifiers plus one key is the widest
/// combination a person can press.
pub const MAX_BIND_KEYS: usize = 5;

/// Parse `ctrl+shift+f9`, `f13`, or `mouse4` into a binding.
///
/// The syntax is case-insensitive: components are separated by `+`, modifiers
/// are `ctrl`, `shift`, `alt` and `win`, mouse buttons are `mouse1` through
/// `mouse5`, function keys are `f1` through `f24`, and a single character is
/// itself.
pub fn parse_bind(s: &str) -> Result<Bind, BindError> {
    if s.trim().is_empty() {
        return Err(BindError::Empty);
    }

    let mut keys = Vec::new();
    let mut mouse = None;

    for component in s.split('+') {
        let token = component.trim().to_lowercase();
        if token.is_empty() {
            return Err(BindError::Empty);
        }
        if let Some(button) = parse_mouse(&token) {
            if mouse.replace(button).is_some() {
                // Two mouse buttons cannot be pressed meaningfully as one bind.
                return Err(BindError::TooManyKeys);
            }
            continue;
        }
        let key = parse_key(&token).ok_or(BindError::UnknownKey(token))?;
        keys.push(key);
    }

    if keys.len() > MAX_BIND_KEYS {
        return Err(BindError::TooManyKeys);
    }
    if keys.is_empty() && mouse.is_none() {
        return Err(BindError::Empty);
    }

    Ok(Bind { keys, mouse })
}

/// Parse one `mouseN` component.
fn parse_mouse(token: &str) -> Option<MouseButton> {
    match token {
        "mouse1" => Some(MouseButton::Left),
        "mouse2" => Some(MouseButton::Right),
        "mouse3" => Some(MouseButton::Middle),
        "mouse4" => Some(MouseButton::Four),
        "mouse5" => Some(MouseButton::Five),
        _ => None,
    }
}

/// Parse one non-mouse component.
fn parse_key(token: &str) -> Option<Key> {
    match token {
        "ctrl" | "control" => return Some(Key::Modifier(Modifier::Ctrl)),
        "shift" => return Some(Key::Modifier(Modifier::Shift)),
        "alt" => return Some(Key::Modifier(Modifier::Alt)),
        "win" | "windows" | "super" | "meta" => return Some(Key::Modifier(Modifier::Win)),
        _ => {}
    }

    let named = match token {
        "esc" | "escape" => Some(NamedKey::Escape),
        "tab" => Some(NamedKey::Tab),
        "enter" | "return" => Some(NamedKey::Enter),
        "space" => Some(NamedKey::Space),
        "backspace" => Some(NamedKey::Backspace),
        "delete" | "del" => Some(NamedKey::Delete),
        "insert" | "ins" => Some(NamedKey::Insert),
        "home" => Some(NamedKey::Home),
        "end" => Some(NamedKey::End),
        "pageup" | "pgup" => Some(NamedKey::PageUp),
        "pagedown" | "pgdn" => Some(NamedKey::PageDown),
        "left" => Some(NamedKey::Left),
        "right" => Some(NamedKey::Right),
        "up" => Some(NamedKey::Up),
        "down" => Some(NamedKey::Down),
        "printscreen" | "prtsc" | "prtscr" => Some(NamedKey::PrintScreen),
        "pause" | "break" => Some(NamedKey::Pause),
        "scrolllock" => Some(NamedKey::ScrollLock),
        "capslock" => Some(NamedKey::CapsLock),
        "numlock" => Some(NamedKey::NumLock),
        _ => None,
    };
    if let Some(named) = named {
        return Some(Key::Named(named));
    }

    if let Some(number) = token.strip_prefix('f') {
        if let Ok(number) = number.parse::<u8>() {
            if (1..=24).contains(&number) {
                return Some(Key::Function(number));
            }
        }
        // `f0`, `f25` and `foo` are not function keys.
        return None;
    }

    let mut characters = token.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => Some(Key::Char(character)),
        _ => None,
    }
}
