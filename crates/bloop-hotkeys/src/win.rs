//! The Windows listener: a low-level keyboard hook and raw mouse input.
//!
//! Both live on one dedicated thread with its own message loop. The hook
//! callback stays tiny: it updates a fixed key-state array, compares the held
//! keys against the prebuilt matchers, and does a non-blocking `try_send`. It
//! never allocates and never waits, because Windows removes a hook that takes
//! too long.

use std::cell::RefCell;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VkKeyScanW, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    UnregisterClassW, HC_ACTION, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, RI_MOUSE_BUTTON_4_DOWN,
    RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_LEFT_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_DOWN,
    RI_MOUSE_RIGHT_BUTTON_DOWN, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};

use crate::{Action, Bind, Key, Modifier, MouseButton, NamedKey};

/// Actions the listener sends to the application.
pub type ActionReceiver = Receiver<Action>;

/// One listener per process: raw input registration is per window, and two
/// listeners would silently steal each other's mouse buttons.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The binding table and the channel to the application, for the hook thread.
struct Binds {
    matchers: Vec<Matcher>,
    sender: SyncSender<Action>,
}

/// A binding reduced to virtual-key codes and a modifier mask.
struct Matcher {
    keys: Vec<usize>,
    modifiers: u8,
    mouse: Option<MouseButton>,
    action: Action,
}

const MOD_CTRL: u8 = 1 << 0;
const MOD_SHIFT: u8 = 1 << 1;
const MOD_ALT: u8 = 1 << 2;
const MOD_WIN: u8 = 1 << 3;

const CLASS_NAME: PCWSTR = w!("bloop-hotkeys");

thread_local! {
    /// The active table, present only on the hook thread.
    static ACTIVE: RefCell<Option<Rc<Binds>>> = const { RefCell::new(None) };
    /// Which virtual keys are down. Fixed size, so the hook never allocates.
    static HELD: RefCell<[bool; 256]> = const { RefCell::new([false; 256]) };
}

/// Why the listener could not start.
#[derive(Debug)]
pub enum HotkeyError {
    /// A listener is already running in this process.
    AlreadyRunning,
    /// The listener thread could not be created.
    Spawn(io::Error),
    /// Windows refused a hook, a window or raw input.
    Windows(windows::core::Error),
    /// The listener thread stopped before it was ready.
    Stopped,
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HotkeyError::AlreadyRunning => {
                formatter.write_str("a hotkey listener is already running")
            }
            HotkeyError::Spawn(error) => {
                write!(formatter, "could not start the hotkey thread: {error}")
            }
            HotkeyError::Windows(error) => {
                write!(formatter, "windows refused the hotkey listener: {error}")
            }
            HotkeyError::Stopped => {
                formatter.write_str("the hotkey listener stopped before it was ready")
            }
        }
    }
}

impl StdError for HotkeyError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            HotkeyError::Spawn(error) => Some(error),
            HotkeyError::Windows(error) => Some(error),
            HotkeyError::AlreadyRunning | HotkeyError::Stopped => None,
        }
    }
}

impl From<windows::core::Error> for HotkeyError {
    fn from(error: windows::core::Error) -> Self {
        HotkeyError::Windows(error)
    }
}

/// A running global listener. Dropping it stops the hooks.
pub struct HotkeyListener {
    thread: Option<JoinHandle<()>>,
    thread_id: Arc<AtomicU32>,
}

impl HotkeyListener {
    /// Install the hooks and start delivering matching actions.
    ///
    /// The call returns only once the hooks are installed, so an action that
    /// happens immediately after `start` is not lost.
    pub fn start(binds: Vec<(Action, Bind)>) -> Result<(Self, ActionReceiver), HotkeyError> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return Err(HotkeyError::AlreadyRunning);
        }

        // Bounded so a stalled application cannot grow the hook thread without limit.
        let (sender, receiver) = mpsc::sync_channel(64);
        let thread_id = Arc::new(AtomicU32::new(0));
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);

        let shared_id = Arc::clone(&thread_id);
        let spawned = thread::Builder::new()
            .name("bloop-hotkeys".to_string())
            .spawn(move || run(binds, sender, shared_id, ready_sender));

        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                RUNNING.store(false, Ordering::SeqCst);
                return Err(HotkeyError::Spawn(error));
            }
        };

        match ready_receiver.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    thread: Some(handle),
                    thread_id,
                },
                receiver,
            )),
            Ok(Err(error)) => {
                let _ = handle.join();
                RUNNING.store(false, Ordering::SeqCst);
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                RUNNING.store(false, Ordering::SeqCst);
                Err(HotkeyError::Stopped)
            }
        }
    }
}

impl Drop for HotkeyListener {
    fn drop(&mut self) {
        let thread_id = self.thread_id.load(Ordering::SeqCst);
        if thread_id != 0 {
            // SAFETY: posting a quit message to a live thread is always valid;
            // the thread ignores it if it has already stopped.
            unsafe {
                let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        RUNNING.store(false, Ordering::SeqCst);
    }
}

/// The listener thread: build the table, install everything, pump messages.
fn run(
    binds: Vec<(Action, Bind)>,
    sender: SyncSender<Action>,
    thread_id: Arc<AtomicU32>,
    ready: SyncSender<Result<(), HotkeyError>>,
) {
    let table = Rc::new(Binds {
        matchers: binds
            .iter()
            .map(|(action, bind)| matcher(*action, bind))
            .collect(),
        sender,
    });
    ACTIVE.with(|slot| *slot.borrow_mut() = Some(table));

    // SAFETY: the setup calls only use handles that stay alive inside `setup`;
    // the hook and window are torn down before the thread returns.
    let setup = unsafe { Setup::install() };
    let setup = match setup {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready.send(Err(error));
            ACTIVE.with(|slot| slot.borrow_mut().take());
            return;
        }
    };

    thread_id.store(setup.thread_id, Ordering::SeqCst);
    let _ = ready.send(Ok(()));

    let mut message = MSG::default();
    // SAFETY: `message` is a valid MSG and the thread owns a message queue
    // because it created a window.
    unsafe {
        while GetMessageW(&mut message, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    // Dropping the setup unhooks, destroys the window and unregisters the class.
    drop(setup);
    ACTIVE.with(|slot| slot.borrow_mut().take());
    HELD.with(|held| *held.borrow_mut() = [false; 256]);
}

/// The Windows resources the thread owns, torn down on drop.
struct Setup {
    instance: HINSTANCE,
    window: HWND,
    hook: HHOOK,
    thread_id: u32,
}

impl Setup {
    /// SAFETY: must be called on the thread that will pump messages.
    unsafe fn install() -> Result<Self, HotkeyError> {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(HotkeyError::Windows(windows::core::Error::from_win32()));
        }

        let mut setup = Self {
            instance,
            window: HWND::default(),
            hook: HHOOK::default(),
            thread_id: GetCurrentThreadId(),
        };

        setup.window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("bloop-hotkeys"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            None,
            instance,
            None,
        )?;

        let devices = [RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: setup.window,
        }];
        RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)?;

        setup.hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), instance, 0)?;
        Ok(setup)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        // SAFETY: every handle checked here was created by `install`.
        unsafe {
            if !self.hook.0.is_null() {
                let _ = UnhookWindowsHookEx(self.hook);
            }
            if !self.window.0.is_null() {
                let _ = DestroyWindow(self.window);
            }
            let _ = UnregisterClassW(CLASS_NAME, self.instance);
        }
    }
}

/// Reduce a parsed binding to what the hook needs to compare against.
fn matcher(action: Action, bind: &Bind) -> Matcher {
    let mut keys = Vec::new();
    let mut modifiers = 0;
    for key in &bind.keys {
        match key {
            Key::Modifier(Modifier::Ctrl) => modifiers |= MOD_CTRL,
            Key::Modifier(Modifier::Shift) => modifiers |= MOD_SHIFT,
            Key::Modifier(Modifier::Alt) => modifiers |= MOD_ALT,
            Key::Modifier(Modifier::Win) => modifiers |= MOD_WIN,
            other => keys.push(vk_of(other)),
        }
    }
    Matcher {
        keys,
        modifiers,
        mouse: bind.mouse,
        action,
    }
}

/// The virtual-key code a non-modifier key is matched by.
fn vk_of(key: &Key) -> usize {
    match key {
        Key::Named(named) => named_vk(*named),
        // F1 is 0x70, so F13 is 0x7C and F24 is 0x87.
        Key::Function(number) => 0x70 + *number as usize - 1,
        Key::Char(character) => char_vk(*character),
        // Modifiers are folded into the mask before this is reached.
        Key::Modifier(_) => 0,
    }
}

/// The virtual-key code of a named key.
fn named_vk(named: NamedKey) -> usize {
    match named {
        NamedKey::Escape => 0x1B,
        NamedKey::Tab => 0x09,
        NamedKey::Enter => 0x0D,
        NamedKey::Space => 0x20,
        NamedKey::Backspace => 0x08,
        NamedKey::Delete => 0x2E,
        NamedKey::Insert => 0x2D,
        NamedKey::Home => 0x24,
        NamedKey::End => 0x23,
        NamedKey::PageUp => 0x21,
        NamedKey::PageDown => 0x22,
        NamedKey::Left => 0x25,
        NamedKey::Right => 0x27,
        NamedKey::Up => 0x26,
        NamedKey::Down => 0x28,
        NamedKey::PrintScreen => 0x2C,
        NamedKey::Pause => 0x13,
        NamedKey::ScrollLock => 0x91,
        NamedKey::CapsLock => 0x14,
        NamedKey::NumLock => 0x90,
        NamedKey::Numpad0 => 0x60,
        NamedKey::Numpad1 => 0x61,
        NamedKey::Numpad2 => 0x62,
        NamedKey::Numpad3 => 0x63,
        NamedKey::Numpad4 => 0x64,
        NamedKey::Numpad5 => 0x65,
        NamedKey::Numpad6 => 0x66,
        NamedKey::Numpad7 => 0x67,
        NamedKey::Numpad8 => 0x68,
        NamedKey::Numpad9 => 0x69,
        NamedKey::NumpadMultiply => 0x6A,
        NamedKey::NumpadAdd => 0x6B,
        NamedKey::NumpadSubtract => 0x6D,
        NamedKey::NumpadDecimal => 0x6E,
        NamedKey::NumpadDivide => 0x6F,
    }
}

/// Normalize Numpad virtual-key codes when NumLock is off (or Shift alters
/// Numpad state), leaving extended navigation-cluster keys intact.
fn normalize_hook_vk(vk: usize, flags: u32) -> usize {
    const LLKHF_EXTENDED: u32 = 0x01;
    if (flags & LLKHF_EXTENDED) != 0 {
        return vk;
    }
    match vk {
        0x2D => 0x60, // VK_INSERT -> VK_NUMPAD0
        0x23 => 0x61, // VK_END -> VK_NUMPAD1
        0x28 => 0x62, // VK_DOWN -> VK_NUMPAD2
        0x22 => 0x63, // VK_NEXT -> VK_NUMPAD3
        0x25 => 0x64, // VK_LEFT -> VK_NUMPAD4
        0x0C => 0x65, // VK_CLEAR -> VK_NUMPAD5
        0x27 => 0x66, // VK_RIGHT -> VK_NUMPAD6
        0x24 => 0x67, // VK_HOME -> VK_NUMPAD7
        0x26 => 0x68, // VK_UP -> VK_NUMPAD8
        0x21 => 0x69, // VK_PRIOR -> VK_NUMPAD9
        0x2E => 0x6E, // VK_DELETE -> VK_DECIMAL
        _ => vk,
    }
}

const MODIFIER_VKS: [VIRTUAL_KEY; 11] = [
    VK_LCONTROL,
    VK_RCONTROL,
    VK_CONTROL,
    VK_LSHIFT,
    VK_RSHIFT,
    VK_SHIFT,
    VK_LMENU,
    VK_RMENU,
    VK_MENU,
    VK_LWIN,
    VK_RWIN,
];

/// Synchronize modifier slots against live Win32 state so keys held before the
/// hook installed or released outside the hook never linger as stale state.
fn sync_modifiers(held: &mut [bool; 256], skip_vk: Option<usize>) {
    for &key in &MODIFIER_VKS {
        let idx = key.0 as usize;
        if Some(idx) == skip_vk || idx >= held.len() {
            continue;
        }
        // SAFETY: `GetAsyncKeyState` queries async virtual-key bitmask with no side effects.
        let down = (unsafe { GetAsyncKeyState(i32::from(key.0)) } as u16 & 0x8000) != 0;
        held[idx] = down;
    }
}

/// The virtual-key code of a character, honouring the keyboard layout.
fn char_vk(character: char) -> usize {
    match character {
        'a'..='z' => character as usize - 'a' as usize + 0x41,
        '0'..='9' => character as usize - '0' as usize + 0x30,
        ' ' => 0x20,
        // SAFETY: `VkKeyScanW` takes a UTF-16 code unit and has no side effects.
        _ => {
            let scan = unsafe { VkKeyScanW(character as u16) };
            if scan == -1 {
                0
            } else {
                (scan as u16 & 0xFF) as usize
            }
        }
    }
}

/// Which modifiers are held, from the key-state array.
fn mask_of(held: &[bool; 256]) -> u8 {
    let down = |key: VIRTUAL_KEY| held.get(key.0 as usize).copied().unwrap_or(false);
    let mut mask = 0;
    if down(VK_LCONTROL) || down(VK_RCONTROL) || down(VK_CONTROL) {
        mask |= MOD_CTRL;
    }
    if down(VK_LSHIFT) || down(VK_RSHIFT) || down(VK_SHIFT) {
        mask |= MOD_SHIFT;
    }
    if down(VK_LMENU) || down(VK_RMENU) || down(VK_MENU) {
        mask |= MOD_ALT;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        mask |= MOD_WIN;
    }
    mask
}

/// Which modifiers are held right now.
fn modifier_mask() -> u8 {
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        sync_modifiers(&mut held, None);
        mask_of(&held)
    })
}

/// The low-level keyboard hook.
unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = normalize_hook_vk((key.vkCode & 0xFF) as usize, key.flags.0);
        match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => key_down(vk),
            WM_KEYUP | WM_SYSKEYUP => key_up(vk),
            _ => {}
        }
    }

    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

/// Note a key going down and fire every binding it completes.
fn key_down(vk: usize) {
    if vk >= 256 {
        return;
    }

    HELD.with(|held| {
        let mut held = held.borrow_mut();
        if held[vk] {
            // Auto-repeat: the binding already fired when the key went down.
            return;
        }
        held[vk] = true;
        sync_modifiers(&mut held, Some(vk));
        let modifiers = mask_of(&held);
        let down = |key: usize| held.get(key).copied().unwrap_or(false);

        ACTIVE.with(|slot| {
            let slot = slot.borrow();
            let Some(binds) = slot.as_ref() else {
                return;
            };
            for matcher in &binds.matchers {
                if matcher.mouse.is_none()
                    && !matcher.keys.is_empty()
                    && matcher.modifiers == modifiers
                    && matcher.keys.iter().all(|key| down(*key))
                {
                    let _ = binds.sender.try_send(matcher.action);
                }
            }
        });
    });
}

/// Note a key going up.
fn key_up(vk: usize) {
    if vk >= 256 {
        return;
    }
    HELD.with(|held| held.borrow_mut()[vk] = false);
}

/// The hidden window's procedure: raw input arrives here, everything else is
/// left to Windows.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_INPUT {
        raw_mouse(lparam);
        return LRESULT(0);
    }
    DefWindowProcW(window, message, wparam, lparam)
}

/// Read one raw input packet and fire a mouse binding when a button went down.
unsafe fn raw_mouse(lparam: LPARAM) {
    let mut raw = RAWINPUT::default();
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let read = GetRawInputData(
        HRAWINPUT(lparam.0 as *mut core::ffi::c_void),
        RID_INPUT,
        Some(&mut raw as *mut _ as *mut core::ffi::c_void),
        &mut size,
        std::mem::size_of::<RAWINPUTHEADER>() as u32,
    );
    if read == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE.0 {
        return;
    }

    let buttons = raw.data.mouse.Anonymous.Anonymous.usButtonFlags;
    let pressed = [
        (RI_MOUSE_LEFT_BUTTON_DOWN as u16, MouseButton::Left),
        (RI_MOUSE_RIGHT_BUTTON_DOWN as u16, MouseButton::Right),
        (RI_MOUSE_MIDDLE_BUTTON_DOWN as u16, MouseButton::Middle),
        (RI_MOUSE_BUTTON_4_DOWN as u16, MouseButton::Four),
        (RI_MOUSE_BUTTON_5_DOWN as u16, MouseButton::Five),
    ];

    for (flag, button) in pressed {
        if buttons & flag != 0 {
            mouse_down(button);
        }
    }
}

/// Fire every binding that uses `button`, with exactly its modifiers held.
fn mouse_down(button: MouseButton) {
    let modifiers = modifier_mask();
    let held = HELD.with(|held| *held.borrow());

    ACTIVE.with(|slot| {
        let slot = slot.borrow();
        let Some(binds) = slot.as_ref() else {
            return;
        };
        for matcher in &binds.matchers {
            if matcher.mouse == Some(button)
                && matcher.modifiers == modifiers
                && matcher
                    .keys
                    .iter()
                    .all(|key| held.get(*key).copied().unwrap_or(false))
            {
                let _ = binds.sender.try_send(matcher.action);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_numpad_named_keys_to_windows_virtual_keys() {
        assert_eq!(named_vk(NamedKey::Numpad0), 0x60);
        assert_eq!(named_vk(NamedKey::Numpad7), 0x67);
        assert_eq!(named_vk(NamedKey::Numpad8), 0x68);
        assert_eq!(named_vk(NamedKey::Numpad9), 0x69);
        assert_eq!(named_vk(NamedKey::NumpadMultiply), 0x6A);
        assert_eq!(named_vk(NamedKey::NumpadAdd), 0x6B);
        assert_eq!(named_vk(NamedKey::NumpadSubtract), 0x6D);
        assert_eq!(named_vk(NamedKey::NumpadDecimal), 0x6E);
        assert_eq!(named_vk(NamedKey::NumpadDivide), 0x6F);
    }

    #[test]
    fn normalizes_numlock_off_numpad_keys_without_breaking_extended_nav_keys() {
        // Non-extended (LLKHF_EXTENDED = 0): NumLock-OFF / Shift-Numpad maps to Numpad VK.
        assert_eq!(normalize_hook_vk(0x24, 0), 0x67); // Home -> Numpad7
        assert_eq!(normalize_hook_vk(0x26, 0), 0x68); // Up -> Numpad8
        assert_eq!(normalize_hook_vk(0x21, 0), 0x69); // PageUp -> Numpad9
        assert_eq!(normalize_hook_vk(0x2D, 0), 0x60); // Insert -> Numpad0
        assert_eq!(normalize_hook_vk(0x2E, 0), 0x6E); // Delete -> NumpadDecimal

        // Extended (LLKHF_EXTENDED = 1): real Home/Up/PageUp/Delete stay untouched.
        assert_eq!(normalize_hook_vk(0x24, 1), 0x24);
        assert_eq!(normalize_hook_vk(0x26, 1), 0x26);
        assert_eq!(normalize_hook_vk(0x21, 1), 0x21);
        assert_eq!(normalize_hook_vk(0x2E, 1), 0x2E);
    }
}
