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
pub use win::{ActionReceiver, EventReceiver, HotkeyError, HotkeyListener};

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
    /// Toggle mic mute or drive Push-to-Talk / Push-to-Mute on press/release.
    MicControl,
}

/// Press or release transition for a global hotkey binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionEvent {
    pub action: Action,
    pub pressed: bool,
}

impl Action {
    /// All configurable hotkey actions in canonical UI/settings order.
    pub fn all() -> [Action; 6] {
        [
            Action::SaveClip,
            Action::ToggleRecording,
            Action::ScreenshotFull,
            Action::ScreenshotRegion,
            Action::OpenLibrary,
            Action::MicControl,
        ]
    }

    /// Stable machine identifier for serialization and IPC.
    pub fn id(self) -> &'static str {
        match self {
            Action::SaveClip => "save_clip",
            Action::ToggleRecording => "toggle_recording",
            Action::ScreenshotFull => "screenshot_full",
            Action::ScreenshotRegion => "screenshot_region",
            Action::OpenLibrary => "open_library",
            Action::MicControl => "mic_control",
        }
    }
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
    /// Numpad 0 through 9.
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    /// Numpad arithmetic and decimal keys.
    NumpadAdd,
    NumpadSubtract,
    NumpadMultiply,
    NumpadDivide,
    NumpadDecimal,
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

/// Two or more actions bound to the same physical key/mouse combination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindConflict {
    pub bind: String,
    pub actions: Vec<Action>,
}

impl Bind {
    /// Return a canonical representation with modifiers ordered (`Ctrl`, `Shift`,
    /// `Alt`, `Win`) and duplicate keys removed so equivalent bindings compare equal.
    pub fn normalized(&self) -> Bind {
        let mut modifiers = [false; 4];
        let mut others = Vec::new();
        for key in &self.keys {
            match key {
                Key::Modifier(Modifier::Ctrl) => modifiers[0] = true,
                Key::Modifier(Modifier::Shift) => modifiers[1] = true,
                Key::Modifier(Modifier::Alt) => modifiers[2] = true,
                Key::Modifier(Modifier::Win) => modifiers[3] = true,
                other => {
                    if !others.contains(other) {
                        others.push(*other);
                    }
                }
            }
        }
        others.sort_by_key(key_sort_key);

        let mut keys = Vec::new();
        if modifiers[0] {
            keys.push(Key::Modifier(Modifier::Ctrl));
        }
        if modifiers[1] {
            keys.push(Key::Modifier(Modifier::Shift));
        }
        if modifiers[2] {
            keys.push(Key::Modifier(Modifier::Alt));
        }
        if modifiers[3] {
            keys.push(Key::Modifier(Modifier::Win));
        }
        keys.extend(others);

        Bind {
            keys,
            mouse: self.mouse,
        }
    }

    /// Format this binding in canonical human-readable form (e.g. `Ctrl+Shift+F9`).
    pub fn format_display(&self) -> String {
        let norm = self.normalized();
        let mut parts: Vec<String> = norm.keys.iter().map(format_key).collect();
        if let Some(btn) = norm.mouse {
            parts.push(format_mouse(btn).to_string());
        }
        parts.join("+")
    }
}

/// Find every normalized binding shared by two or more distinct actions.
pub fn detect_conflicts(binds: &[(Action, Bind)]) -> Vec<BindConflict> {
    let mut groups: Vec<(Bind, Vec<Action>)> = Vec::new();
    for (action, bind) in binds {
        let norm = bind.normalized();
        if let Some((_, actions)) = groups.iter_mut().find(|(b, _)| *b == norm) {
            if !actions.contains(action) {
                actions.push(*action);
            }
        } else {
            groups.push((norm, vec![*action]));
        }
    }

    groups
        .into_iter()
        .filter(|(_, actions)| actions.len() >= 2)
        .map(|(bind, actions)| BindConflict {
            bind: bind.format_display(),
            actions,
        })
        .collect()
}

fn key_sort_key(key: &Key) -> (u8, u16) {
    match key {
        Key::Modifier(m) => (
            0,
            match m {
                Modifier::Ctrl => 0,
                Modifier::Shift => 1,
                Modifier::Alt => 2,
                Modifier::Win => 3,
            },
        ),
        Key::Function(n) => (1, u16::from(*n)),
        Key::Named(n) => (2, *n as u16),
        Key::Char(c) => (3, *c as u16),
    }
}

fn format_key(key: &Key) -> String {
    match key {
        Key::Modifier(Modifier::Ctrl) => "Ctrl".to_string(),
        Key::Modifier(Modifier::Shift) => "Shift".to_string(),
        Key::Modifier(Modifier::Alt) => "Alt".to_string(),
        Key::Modifier(Modifier::Win) => "Win".to_string(),
        Key::Function(n) => format!("F{n}"),
        Key::Char(c) => c.to_ascii_uppercase().to_string(),
        Key::Named(named) => match named {
            NamedKey::Escape => "Esc",
            NamedKey::Tab => "Tab",
            NamedKey::Enter => "Enter",
            NamedKey::Space => "Space",
            NamedKey::Backspace => "Backspace",
            NamedKey::Delete => "Delete",
            NamedKey::Insert => "Insert",
            NamedKey::Home => "Home",
            NamedKey::End => "End",
            NamedKey::PageUp => "PageUp",
            NamedKey::PageDown => "PageDown",
            NamedKey::Left => "Left",
            NamedKey::Right => "Right",
            NamedKey::Up => "Up",
            NamedKey::Down => "Down",
            NamedKey::PrintScreen => "PrintScreen",
            NamedKey::Pause => "Pause",
            NamedKey::ScrollLock => "ScrollLock",
            NamedKey::CapsLock => "CapsLock",
            NamedKey::NumLock => "NumLock",
            NamedKey::Numpad0 => "Numpad0",
            NamedKey::Numpad1 => "Numpad1",
            NamedKey::Numpad2 => "Numpad2",
            NamedKey::Numpad3 => "Numpad3",
            NamedKey::Numpad4 => "Numpad4",
            NamedKey::Numpad5 => "Numpad5",
            NamedKey::Numpad6 => "Numpad6",
            NamedKey::Numpad7 => "Numpad7",
            NamedKey::Numpad8 => "Numpad8",
            NamedKey::Numpad9 => "Numpad9",
            NamedKey::NumpadAdd => "NumpadAdd",
            NamedKey::NumpadSubtract => "NumpadSubtract",
            NamedKey::NumpadMultiply => "NumpadMultiply",
            NamedKey::NumpadDivide => "NumpadDivide",
            NamedKey::NumpadDecimal => "NumpadDecimal",
        }
        .to_string(),
    }
}

fn format_mouse(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "Mouse1",
        MouseButton::Right => "Mouse2",
        MouseButton::Middle => "Mouse3",
        MouseButton::Four => "Mouse4",
        MouseButton::Five => "Mouse5",
    }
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
        "numpad0" | "num0" | "kp0" => Some(NamedKey::Numpad0),
        "numpad1" | "num1" | "kp1" => Some(NamedKey::Numpad1),
        "numpad2" | "num2" | "kp2" => Some(NamedKey::Numpad2),
        "numpad3" | "num3" | "kp3" => Some(NamedKey::Numpad3),
        "numpad4" | "num4" | "kp4" => Some(NamedKey::Numpad4),
        "numpad5" | "num5" | "kp5" => Some(NamedKey::Numpad5),
        "numpad6" | "num6" | "kp6" => Some(NamedKey::Numpad6),
        "numpad7" | "num7" | "kp7" => Some(NamedKey::Numpad7),
        "numpad8" | "num8" | "kp8" => Some(NamedKey::Numpad8),
        "numpad9" | "num9" | "kp9" => Some(NamedKey::Numpad9),
        "numpadadd" | "numadd" | "numpadplus" => Some(NamedKey::NumpadAdd),
        "numpadsubtract" | "numsub" | "numpadminus" => Some(NamedKey::NumpadSubtract),
        "numpadmultiply" | "nummul" => Some(NamedKey::NumpadMultiply),
        "numpaddivide" | "numdiv" => Some(NamedKey::NumpadDivide),
        "numpaddecimal" | "numdec" => Some(NamedKey::NumpadDecimal),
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
