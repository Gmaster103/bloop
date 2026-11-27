//! Parsing is pure, so everything about the syntax is pinned here.

use bloop_hotkeys::{
    detect_conflicts, parse_bind, Action, BindError, Key, Modifier, MouseButton, NamedKey,
};

#[test]
fn parses_function_keys_above_f12() {
    assert_eq!(
        parse_bind("f13").expect("f13 is a function key"),
        bloop_hotkeys::Bind {
            keys: vec![Key::Function(13)],
            mouse: None,
        }
    );
    assert_eq!(
        parse_bind("F24").expect("f24 is a function key"),
        bloop_hotkeys::Bind {
            keys: vec![Key::Function(24)],
            mouse: None,
        }
    );
}

#[test]
fn parses_modifier_combinations() {
    let bind = parse_bind("ctrl+shift+f9").expect("a modifier combination parses");
    assert_eq!(bind.keys.len(), 3);
    assert_eq!(bind.keys[0], Key::Modifier(Modifier::Ctrl));
    assert_eq!(bind.keys[1], Key::Modifier(Modifier::Shift));
    assert_eq!(bind.keys[2], Key::Function(9));
    assert_eq!(bind.mouse, None);
}

#[test]
fn parses_mouse_buttons() {
    let bind = parse_bind("mouse4").expect("mouse4 parses");
    assert_eq!(bind.mouse, Some(MouseButton::Four));
    assert!(bind.keys.is_empty());

    let chord = parse_bind("ctrl+mouse5").expect("a mouse chord parses");
    assert_eq!(chord.mouse, Some(MouseButton::Five));
    assert_eq!(chord.keys, vec![Key::Modifier(Modifier::Ctrl)]);
}

#[test]
fn rejects_unknown_keys() {
    assert_eq!(
        parse_bind("hyper+f9").expect_err("hyper is not a key"),
        BindError::UnknownKey("hyper".to_string())
    );
    assert!(matches!(
        parse_bind("f25"),
        Err(BindError::UnknownKey(name)) if name == "f25"
    ));
}

#[test]
fn rejects_empty() {
    assert_eq!(
        parse_bind("").expect_err("empty is not a bind"),
        BindError::Empty
    );
    assert_eq!(
        parse_bind("   ").expect_err("whitespace is not a bind"),
        BindError::Empty
    );
    assert_eq!(
        parse_bind("ctrl+").expect_err("a dangling plus is not a bind"),
        BindError::Empty
    );
}

#[test]
fn is_case_insensitive_and_tolerates_spaces() {
    let bind = parse_bind(" Ctrl + Shift + F9 ").expect("case and spaces do not matter");
    assert_eq!(bind.keys.len(), 3);
    assert_eq!(bind.keys[2], Key::Function(9));
}

#[test]
fn parses_named_keys_and_characters() {
    assert_eq!(
        parse_bind("alt+space").expect("space is named"),
        bloop_hotkeys::Bind {
            keys: vec![Key::Modifier(Modifier::Alt), Key::Named(NamedKey::Space)],
            mouse: None,
        }
    );
    assert_eq!(
        parse_bind("win+a").expect("a character parses"),
        bloop_hotkeys::Bind {
            keys: vec![Key::Modifier(Modifier::Win), Key::Char('a')],
            mouse: None,
        }
    );
}

#[test]
fn rejects_more_keys_than_a_hand_can_hold() {
    assert_eq!(
        parse_bind("ctrl+alt+shift+win+a+b").expect_err("six keys is too many"),
        BindError::TooManyKeys
    );
    assert!(parse_bind("ctrl+alt+shift+win+f13").is_ok());
}

#[test]
fn normalizes_formats_and_detects_conflicts_across_modifier_order() {
    let a = parse_bind("shift+ctrl+f9").expect("parses");
    let b = parse_bind("ctrl+shift+f9").expect("parses");
    assert_eq!(a.normalized(), b.normalized());
    assert_eq!(a.format_display(), "Ctrl+Shift+F9");

    let c = parse_bind("ctrl+mouse4").expect("parses");
    assert_eq!(c.format_display(), "Ctrl+Mouse4");

    let conflicts = detect_conflicts(&[
        (Action::SaveClip, a),
        (Action::ToggleRecording, b),
        (Action::OpenLibrary, c),
    ]);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].bind, "Ctrl+Shift+F9");
    assert_eq!(
        conflicts[0].actions,
        vec![Action::SaveClip, Action::ToggleRecording]
    );
}

#[test]
fn parses_and_normalizes_numpad_bindings() {
    let a = parse_bind("ALT + NumPad7").expect("Alt+Numpad7 parses");
    let b = parse_bind("ALT + NumPad8").expect("Alt+Numpad8 parses");
    let c = parse_bind("ALT + NumPad9").expect("Alt+Numpad9 parses");
    assert_eq!(a.format_display(), "Alt+Numpad7");
    assert_eq!(b.format_display(), "Alt+Numpad8");
    assert_eq!(c.format_display(), "Alt+Numpad9");

    assert_eq!(parse_bind("num0").unwrap().format_display(), "Numpad0");
    assert_eq!(
        parse_bind("ctrl+numpadadd").unwrap().format_display(),
        "Ctrl+NumpadAdd"
    );
    assert_eq!(
        parse_bind("shift+numpaddecimal").unwrap().format_display(),
        "Shift+NumpadDecimal"
    );

    let dup = parse_bind("numpad7+alt").expect("reverse modifier order parses");
    let conflicts = detect_conflicts(&[(Action::SaveClip, a), (Action::OpenLibrary, dup)]);
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].bind, "Alt+Numpad7");
}
