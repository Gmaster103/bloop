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
    RI_MOUSE_BUTTON_4_UP, RI_MOUSE_BUTTON_5_DOWN, RI_MOUSE_BUTTON_5_UP, RI_MOUSE_LEFT_BUTTON_DOWN,
    RI_MOUSE_LEFT_BUTTON_UP, RI_MOUSE_MIDDLE_BUTTON_DOWN, RI_MOUSE_MIDDLE_BUTTON_UP,
    RI_MOUSE_RIGHT_BUTTON_DOWN, RI_MOUSE_RIGHT_BUTTON_UP, WH_KEYBOARD_LL, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};

use crate::{Action, ActionEvent, Bind, Key, Modifier, MouseButton, NamedKey};

/// Actions the listener sends to the application (press transitions only).
pub type ActionReceiver = Receiver<Action>;
/// Press and release events the listener sends to the application.
pub type EventReceiver = Receiver<ActionEvent>;

/// One listener per process: raw input registration is per window, and two
/// listeners would silently steal each other's mouse buttons.
static RUNNING: AtomicBool = AtomicBool::new(false);

enum EventSink {
    PressOnly(SyncSender<Action>),
    Events(SyncSender<ActionEvent>),
}

impl EventSink {
    fn emit(&self, event: ActionEvent) {
        match self {
            EventSink::PressOnly(tx) => {
                if event.pressed {
                    let _ = tx.try_send(event.action);
                }
            }
            EventSink::Events(tx) => {
                let _ = tx.try_send(event);
            }
        }
    }
}

/// The binding table and the channel to the application, for the hook thread.
struct Binds {
    matchers: Vec<Matcher>,
    sink: EventSink,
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
    /// Which mouse buttons are down (Left, Right, Middle, Four, Five).
    static MOUSE_HELD: RefCell<[bool; 5]> = const { RefCell::new([false; 5]) };
    /// Per-matcher pressed state pre-allocated when installing the binding table.
    static MATCHER_ACTIVE: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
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
        let (sender, receiver) = mpsc::sync_channel(64);
        let listener = Self::start_with_sink(binds, EventSink::PressOnly(sender))?;
        Ok((listener, receiver))
    }

    /// Install the hooks and deliver both press and release transitions.
    pub fn start_events(binds: Vec<(Action, Bind)>) -> Result<(Self, EventReceiver), HotkeyError> {
        let (sender, receiver) = mpsc::sync_channel(64);
        let listener = Self::start_with_sink(binds, EventSink::Events(sender))?;
        Ok((listener, receiver))
    }

    fn start_with_sink(binds: Vec<(Action, Bind)>, sink: EventSink) -> Result<Self, HotkeyError> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return Err(HotkeyError::AlreadyRunning);
        }

        // Bounded so a stalled application cannot grow the hook thread without limit.
        let thread_id = Arc::new(AtomicU32::new(0));
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);

        let shared_id = Arc::clone(&thread_id);
        let spawned = thread::Builder::new()
            .name("bloop-hotkeys".to_string())
            .spawn(move || run(binds, sink, shared_id, ready_sender));

        let handle = match spawned {
            Ok(handle) => handle,
            Err(error) => {
                RUNNING.store(false, Ordering::SeqCst);
                return Err(HotkeyError::Spawn(error));
            }
        };

        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                thread: Some(handle),
                thread_id,
            }),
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
    sink: EventSink,
    thread_id: Arc<AtomicU32>,
    ready: SyncSender<Result<(), HotkeyError>>,
) {
    let table = Rc::new(Binds {
        matchers: binds
            .iter()
            .map(|(action, bind)| matcher(*action, bind))
            .collect(),
        sink,
    });
    let matcher_len = table.matchers.len();
    ACTIVE.with(|slot| *slot.borrow_mut() = Some(table));
    MATCHER_ACTIVE.with(|slot| *slot.borrow_mut() = vec![false; matcher_len]);
    MOUSE_HELD.with(|slot| *slot.borrow_mut() = [false; 5]);

    // SAFETY: the setup calls only use handles that stay alive inside `setup`;
    // the hook and window are torn down before the thread returns.
    let setup = unsafe { Setup::install() };
    let setup = match setup {
        Ok(setup) => setup,
        Err(error) => {
            let _ = ready.send(Err(error));
            ACTIVE.with(|slot| slot.borrow_mut().take());
            MATCHER_ACTIVE.with(|slot| slot.borrow_mut().clear());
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
    MATCHER_ACTIVE.with(|slot| slot.borrow_mut().clear());
    MOUSE_HELD.with(|slot| *slot.borrow_mut() = [false; 5]);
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
        held[idx] = is_vk_async_down(idx);
    }
}

fn is_modifier_vk(vk: usize) -> bool {
    MODIFIER_VKS.iter().any(|key| key.0 as usize == vk)
}

fn is_vk_async_down(vk: usize) -> bool {
    if vk >= 256 {
        return false;
    }
    // SAFETY: `GetAsyncKeyState` queries async virtual-key bitmask with no side effects.
    (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0
}

/// Reconcile non-modifier keys referenced by active bindings against live Win32
/// state so a missed key-up (for example across focus switches) cannot keep a
/// target key stuck in `HELD`.
fn sync_matcher_keys(held: &mut [bool; 256], matchers: &[Matcher], skip_vk: Option<usize>) {
    for matcher in matchers {
        for &key in &matcher.keys {
            if Some(key) == skip_vk || key >= held.len() {
                continue;
            }
            held[key] = is_vk_async_down(key);
        }
    }
}

fn mouse_index(button: MouseButton) -> usize {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Four => 3,
        MouseButton::Five => 4,
    }
}

fn matcher_is_satisfied(matcher: &Matcher, held: &[bool; 256], mouse_held: &[bool; 5]) -> bool {
    let modifiers = mask_of(held);
    if matcher.modifiers != modifiers {
        return false;
    }
    if let Some(button) = matcher.mouse {
        if !mouse_held[mouse_index(button)] {
            return false;
        }
    }
    matcher
        .keys
        .iter()
        .all(|key| held.get(*key).copied().unwrap_or(false))
}

fn update_releases(
    matchers: &[Matcher],
    active: &mut [bool],
    held: &[bool; 256],
    mouse_held: &[bool; 5],
    mut on_event: impl FnMut(ActionEvent),
) {
    for (idx, matcher) in matchers.iter().enumerate() {
        if let Some(slot) = active.get_mut(idx) {
            if *slot && !matcher_is_satisfied(matcher, held, mouse_held) {
                *slot = false;
                on_event(ActionEvent {
                    action: matcher.action,
                    pressed: false,
                });
            }
        }
    }
}

/// Evaluate keyboard bindings for a newly pressed `trigger_vk` without allocating.
#[cfg(test)]
fn for_each_key_match(
    matchers: &[Matcher],
    held: &[bool; 256],
    trigger_vk: usize,
    mut on_match: impl FnMut(Action),
) {
    if is_modifier_vk(trigger_vk) {
        return;
    }
    let modifiers = mask_of(held);
    let down = |key: usize| held.get(key).copied().unwrap_or(false);
    for matcher in matchers {
        if matcher.mouse.is_none()
            && !matcher.keys.is_empty()
            && matcher.keys.contains(&trigger_vk)
            && matcher.modifiers == modifiers
            && matcher.keys.iter().all(|key| down(*key))
        {
            on_match(matcher.action);
        }
    }
}

fn handle_key_press_transition(
    matchers: &[Matcher],
    active: &mut [bool],
    held: &[bool; 256],
    mouse_held: &[bool; 5],
    trigger_vk: usize,
    mut on_event: impl FnMut(ActionEvent),
) {
    if is_modifier_vk(trigger_vk) {
        return;
    }
    for (idx, matcher) in matchers.iter().enumerate() {
        if matcher.mouse.is_none()
            && !matcher.keys.is_empty()
            && matcher.keys.contains(&trigger_vk)
            && matcher_is_satisfied(matcher, held, mouse_held)
        {
            if let Some(slot) = active.get_mut(idx) {
                if !*slot {
                    *slot = true;
                    on_event(ActionEvent {
                        action: matcher.action,
                        pressed: true,
                    });
                }
            }
        }
    }
}

fn handle_mouse_press_transition(
    matchers: &[Matcher],
    active: &mut [bool],
    held: &[bool; 256],
    mouse_held: &[bool; 5],
    button: MouseButton,
    mut on_event: impl FnMut(ActionEvent),
) {
    for (idx, matcher) in matchers.iter().enumerate() {
        if matcher.mouse == Some(button) && matcher_is_satisfied(matcher, held, mouse_held) {
            if let Some(slot) = active.get_mut(idx) {
                if !*slot {
                    *slot = true;
                    on_event(ActionEvent {
                        action: matcher.action,
                        pressed: true,
                    });
                }
            }
        }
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
        if held[vk] && is_vk_async_down(vk) {
            // Auto-repeat: the binding already fired when the key went down.
            return;
        }
        held[vk] = true;
        sync_modifiers(&mut held, Some(vk));

        ACTIVE.with(|slot| {
            let slot = slot.borrow();
            let Some(binds) = slot.as_ref() else {
                return;
            };
            sync_matcher_keys(&mut held, &binds.matchers, Some(vk));
            MOUSE_HELD.with(|mouse| {
                let mouse_held = mouse.borrow();
                MATCHER_ACTIVE.with(|act| {
                    let mut active = act.borrow_mut();
                    handle_key_press_transition(
                        &binds.matchers,
                        &mut active,
                        &held,
                        &mouse_held,
                        vk,
                        |ev| binds.sink.emit(ev),
                    );
                });
            });
        });
    });
}

/// Note a key going up and release any active bindings invalidated by it.
fn key_up(vk: usize) {
    if vk >= 256 {
        return;
    }
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        held[vk] = false;
        if vk == VK_LMENU.0 as usize || vk == VK_RMENU.0 as usize {
            held[VK_MENU.0 as usize] = false;
        } else if vk == VK_LCONTROL.0 as usize || vk == VK_RCONTROL.0 as usize {
            held[VK_CONTROL.0 as usize] = false;
        } else if vk == VK_LSHIFT.0 as usize || vk == VK_RSHIFT.0 as usize {
            held[VK_SHIFT.0 as usize] = false;
        }

        ACTIVE.with(|slot| {
            let slot = slot.borrow();
            let Some(binds) = slot.as_ref() else {
                return;
            };
            MOUSE_HELD.with(|mouse| {
                let mouse_held = mouse.borrow();
                MATCHER_ACTIVE.with(|act| {
                    let mut active = act.borrow_mut();
                    update_releases(&binds.matchers, &mut active, &held, &mouse_held, |ev| {
                        binds.sink.emit(ev)
                    });
                });
            });
        });
    });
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

/// Read one raw input packet and handle mouse button press and release transitions.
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
    let released = [
        (RI_MOUSE_LEFT_BUTTON_UP as u16, MouseButton::Left),
        (RI_MOUSE_RIGHT_BUTTON_UP as u16, MouseButton::Right),
        (RI_MOUSE_MIDDLE_BUTTON_UP as u16, MouseButton::Middle),
        (RI_MOUSE_BUTTON_4_UP as u16, MouseButton::Four),
        (RI_MOUSE_BUTTON_5_UP as u16, MouseButton::Five),
    ];

    for (flag, button) in pressed {
        if buttons & flag != 0 {
            mouse_down(button);
        }
    }
    for (flag, button) in released {
        if buttons & flag != 0 {
            mouse_up(button);
        }
    }
}

/// Fire every binding that uses `button`, with exactly its modifiers held.
fn mouse_down(button: MouseButton) {
    MOUSE_HELD.with(|mouse| {
        let mut mouse_held = mouse.borrow_mut();
        mouse_held[mouse_index(button)] = true;
        ACTIVE.with(|slot| {
            let slot = slot.borrow();
            let Some(binds) = slot.as_ref() else {
                return;
            };
            HELD.with(|held| {
                let mut held = held.borrow_mut();
                sync_modifiers(&mut held, None);
                sync_matcher_keys(&mut held, &binds.matchers, None);
                MATCHER_ACTIVE.with(|act| {
                    let mut active = act.borrow_mut();
                    handle_mouse_press_transition(
                        &binds.matchers,
                        &mut active,
                        &held,
                        &mouse_held,
                        button,
                        |ev| binds.sink.emit(ev),
                    );
                });
            });
        });
    });
}

/// Record a mouse button release and emit release events for active matchers.
fn mouse_up(button: MouseButton) {
    MOUSE_HELD.with(|mouse| {
        let mut mouse_held = mouse.borrow_mut();
        mouse_held[mouse_index(button)] = false;
        ACTIVE.with(|slot| {
            let slot = slot.borrow();
            let Some(binds) = slot.as_ref() else {
                return;
            };
            HELD.with(|held| {
                let held = held.borrow();
                MATCHER_ACTIVE.with(|act| {
                    let mut active = act.borrow_mut();
                    update_releases(&binds.matchers, &mut active, &held, &mouse_held, |ev| {
                        binds.sink.emit(ev)
                    });
                });
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_bind;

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

    #[test]
    fn modifier_keydown_never_fires_combo_even_if_target_key_is_held() {
        let matchers = vec![matcher(
            Action::ScreenshotFull,
            &parse_bind("Alt+F8").expect("Alt+F8 parses"),
        )];
        let mut held = [false; 256];
        held[VK_LMENU.0 as usize] = true;
        held[0x77] = true; // VK_F8

        let mut fired = Vec::new();
        for_each_key_match(&matchers, &held, VK_LMENU.0 as usize, |a| fired.push(a));
        assert!(
            fired.is_empty(),
            "pressing Alt alone must not fire Alt+F8 even if F8 is held"
        );

        for_each_key_match(&matchers, &held, 0x77, |a| fired.push(a));
        assert_eq!(fired, vec![Action::ScreenshotFull]);
    }

    #[test]
    fn unrelated_key_never_refires_held_combo() {
        let matchers = vec![matcher(
            Action::ScreenshotFull,
            &parse_bind("Alt+F8").expect("Alt+F8 parses"),
        )];
        let mut held = [false; 256];
        held[VK_LMENU.0 as usize] = true;
        held[0x77] = true; // VK_F8
        held[0x51] = true; // 'Q'

        let mut fired = Vec::new();
        for_each_key_match(&matchers, &held, 0x51, |a| fired.push(a));
        assert!(fired.is_empty());
    }

    #[test]
    fn multi_key_chord_fires_only_on_chord_keys() {
        let matchers = vec![matcher(
            Action::SaveClip,
            &parse_bind("A+B").expect("A+B parses"),
        )];
        let mut held = [false; 256];
        held[0x41] = true; // 'A'
        held[0x42] = true; // 'B'
        held[0x43] = true; // 'C'

        let mut fired_a = Vec::new();
        for_each_key_match(&matchers, &held, 0x41, |a| fired_a.push(a));
        assert_eq!(fired_a, vec![Action::SaveClip]);

        let mut fired_b = Vec::new();
        for_each_key_match(&matchers, &held, 0x42, |a| fired_b.push(a));
        assert_eq!(fired_b, vec![Action::SaveClip]);

        let mut fired_c = Vec::new();
        for_each_key_match(&matchers, &held, 0x43, |a| fired_c.push(a));
        assert!(fired_c.is_empty());
    }

    #[test]
    fn press_release_transitions_cover_keyboard_modifiers_and_mouse_ptt() {
        let matchers = vec![
            matcher(Action::MicControl, &parse_bind("Ctrl+V").expect("Ctrl+V")),
            matcher(Action::MicControl, &parse_bind("Mouse4").expect("Mouse4")),
        ];
        let mut active = vec![false; matchers.len()];
        let mut held = [false; 256];
        let mut mouse_held = [false; 5];
        let mut events = Vec::new();

        // Keyboard PTT press + duplicate press suppression.
        held[VK_LCONTROL.0 as usize] = true;
        held[0x56] = true; // 'V'
        handle_key_press_transition(&matchers, &mut active, &held, &mouse_held, 0x56, |e| {
            events.push(e)
        });
        handle_key_press_transition(&matchers, &mut active, &held, &mouse_held, 0x56, |e| {
            events.push(e)
        });
        assert_eq!(
            events,
            vec![ActionEvent {
                action: Action::MicControl,
                pressed: true,
            }]
        );

        // Releasing the modifier releases the active chord.
        held[VK_LCONTROL.0 as usize] = false;
        update_releases(&matchers, &mut active, &held, &mouse_held, |e| {
            events.push(e)
        });
        held[0x56] = false;
        update_releases(&matchers, &mut active, &held, &mouse_held, |e| {
            events.push(e)
        });
        assert_eq!(events.len(), 2);
        assert!(!events[1].pressed);

        // Mouse4 press & release.
        events.clear();
        mouse_held[mouse_index(MouseButton::Four)] = true;
        handle_mouse_press_transition(
            &matchers,
            &mut active,
            &held,
            &mouse_held,
            MouseButton::Four,
            |e| events.push(e),
        );
        assert_eq!(
            events,
            vec![ActionEvent {
                action: Action::MicControl,
                pressed: true,
            }]
        );
        mouse_held[mouse_index(MouseButton::Four)] = false;
        update_releases(&matchers, &mut active, &held, &mouse_held, |e| {
            events.push(e)
        });
        assert_eq!(
            events,
            vec![
                ActionEvent {
                    action: Action::MicControl,
                    pressed: true,
                },
                ActionEvent {
                    action: Action::MicControl,
                    pressed: false,
                },
            ]
        );
    }
}
