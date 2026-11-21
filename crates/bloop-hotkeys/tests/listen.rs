//! Smoke test for the real hook. It injects a keystroke, so it is ignored by
//! default; run it explicitly on an interactive desktop:
//!
//! `cargo test -p bloop-hotkeys --test listen -- --ignored`
//!
//! Raw mouse input cannot be injected with `SendInput` (raw input sees devices,
//! not injected events), so `mouse4` still needs a physical press to verify.

use std::mem::size_of;
use std::time::Duration;

use bloop_hotkeys::{parse_bind, Action, HotkeyListener};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
    VIRTUAL_KEY, VK_F13,
};

/// Inject one keyboard event.
fn send(key: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS) {
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
    assert_eq!(sent, 1, "SendInput must inject exactly one event");
}

#[test]
#[ignore = "injects a real keystroke; run explicitly on an interactive desktop"]
fn keyboard_hook_delivers_the_bound_action() {
    let (listener, actions) = HotkeyListener::start(vec![(
        Action::SaveClip,
        parse_bind("f13").expect("f13 parses"),
    )])
    .expect("the listener starts");

    send(VK_F13, KEYBD_EVENT_FLAGS(0));
    let action = actions
        .recv_timeout(Duration::from_secs(2))
        .expect("F13 reaches the listener");
    assert_eq!(action, Action::SaveClip);

    send(VK_F13, KEYEVENTF_KEYUP);
    drop(listener);
}
