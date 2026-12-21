// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows virtual-key codes, classified without calling Windows, so the
//! grouping and redaction rules run (and are tested) on any OS.
//!
//! Named keys follow trycua/cua#7475 (`Enter`, `ArrowLeft`, `F5`, ...).

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_PAUSE: u16 = 0x13;
pub const VK_CAPITAL: u16 = 0x14;
pub const VK_ESCAPE: u16 = 0x1B;
pub const VK_SPACE: u16 = 0x20;
pub const VK_PRIOR: u16 = 0x21;
pub const VK_NEXT: u16 = 0x22;
pub const VK_END: u16 = 0x23;
pub const VK_HOME: u16 = 0x24;
pub const VK_LEFT: u16 = 0x25;
pub const VK_UP: u16 = 0x26;
pub const VK_RIGHT: u16 = 0x27;
pub const VK_DOWN: u16 = 0x28;
pub const VK_SNAPSHOT: u16 = 0x2C;
pub const VK_INSERT: u16 = 0x2D;
pub const VK_DELETE: u16 = 0x2E;
pub const VK_LWIN: u16 = 0x5B;
pub const VK_RWIN: u16 = 0x5C;
pub const VK_APPS: u16 = 0x5D;
pub const VK_NUMPAD0: u16 = 0x60;
pub const VK_DIVIDE: u16 = 0x6F;
pub const VK_F1: u16 = 0x70;
pub const VK_F24: u16 = 0x87;
pub const VK_NUMLOCK: u16 = 0x90;
pub const VK_SCROLL: u16 = 0x91;
pub const VK_LSHIFT: u16 = 0xA0;
pub const VK_RSHIFT: u16 = 0xA1;
pub const VK_LCONTROL: u16 = 0xA2;
pub const VK_RCONTROL: u16 = 0xA3;
pub const VK_LMENU: u16 = 0xA4;
pub const VK_RMENU: u16 = 0xA5;

pub fn is_modifier(vk: u16) -> bool {
    matches!(
        vk,
        VK_SHIFT | VK_CONTROL | VK_MENU | VK_LWIN | VK_RWIN | VK_LSHIFT..=VK_RMENU
    )
}

/// Keys that type a character when no shortcut modifier is held: letters,
/// digits, space, the number pad and the punctuation (OEM) keys. These are
/// the keys whose identity is hidden unless typed text is kept.
pub fn is_text_key(vk: u16) -> bool {
    matches!(
        vk,
        VK_SPACE | 0x30..=0x39 | 0x41..=0x5A | VK_NUMPAD0..=VK_DIVIDE | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2
    )
}

/// A readable name for a key that is not text, or `None` for text keys.
pub fn named_key(vk: u16) -> Option<String> {
    let name = match vk {
        VK_BACK => "Backspace",
        VK_TAB => "Tab",
        VK_RETURN => "Enter",
        VK_PAUSE => "Pause",
        VK_CAPITAL => "CapsLock",
        VK_ESCAPE => "Escape",
        VK_PRIOR => "PageUp",
        VK_NEXT => "PageDown",
        VK_END => "End",
        VK_HOME => "Home",
        VK_LEFT => "ArrowLeft",
        VK_UP => "ArrowUp",
        VK_RIGHT => "ArrowRight",
        VK_DOWN => "ArrowDown",
        VK_SNAPSHOT => "PrintScreen",
        VK_INSERT => "Insert",
        VK_DELETE => "Delete",
        VK_APPS => "ContextMenu",
        VK_NUMLOCK => "NumLock",
        VK_SCROLL => "ScrollLock",
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => "Shift",
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => "Ctrl",
        VK_MENU | VK_LMENU | VK_RMENU => "Alt",
        VK_LWIN | VK_RWIN => "Win",
        VK_F1..=VK_F24 => return Some(format!("F{}", vk - VK_F1 + 1)),
        0xA6..=0xB7 => return Some(format!("Media_{vk:02X}")),
        _ if is_text_key(vk) => return None,
        _ => return Some(format!("VK_{vk:02X}")),
    };
    Some(name.to_owned())
}

/// The label of a text key when it is part of a shortcut such as Ctrl+C.
/// Uses the key's position on a US layout; the stored `vk` is exact.
pub fn shortcut_label(vk: u16) -> String {
    match vk {
        VK_SPACE => "Space".into(),
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        VK_NUMPAD0..=0x69 => format!("Num{}", vk - VK_NUMPAD0),
        0x6A => "Num*".into(),
        0x6B => "Num+".into(),
        0x6D => "Num-".into(),
        0x6E => "Num.".into(),
        0x6F => "Num/".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => named_key(vk).unwrap_or_else(|| format!("VK_{vk:02X}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_space_and_punctuation_are_text() {
        for vk in [0x41, 0x5A, 0x30, VK_SPACE, 0xBE, VK_NUMPAD0 + 5] {
            assert!(is_text_key(vk), "{vk:#x}");
            assert_eq!(named_key(vk), None);
        }
    }

    #[test]
    fn named_keys_are_not_text() {
        assert_eq!(named_key(VK_RETURN).as_deref(), Some("Enter"));
        assert_eq!(named_key(VK_F1 + 4).as_deref(), Some("F5"));
        assert_eq!(named_key(VK_LCONTROL).as_deref(), Some("Ctrl"));
        assert!(!is_text_key(VK_RETURN));
        assert!(is_modifier(VK_RMENU));
        assert!(!is_modifier(0x41));
    }

    #[test]
    fn shortcut_labels_read_like_the_keycap() {
        assert_eq!(shortcut_label(0x43), "C");
        assert_eq!(shortcut_label(0xBF), "/");
        assert_eq!(shortcut_label(VK_TAB), "Tab");
    }
}
