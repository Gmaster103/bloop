//! Parsing is pure, so everything about the syntax is pinned here.

use bloop_hotkeys::{parse_bind, BindError, Key, Modifier, MouseButton, NamedKey};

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
