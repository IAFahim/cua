// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Raw input as the platform listener sees it, before any grouping.
//!
//! The listener (the Windows low-level hooks, or a test) only builds one of
//! these and hands it off. Everything else, including redaction, happens on
//! the grouping thread, so nothing here is ever written to disk as is.

use serde::{Deserialize, Serialize};

/// Where an input came from. Adapted from trycua/cua#8618: input without the
/// OS "injected" flag came from a device; injected input carrying the
/// driver's `SendInput` tag is the driver's own; any other injected input
/// came from some other program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Hardware,
    Driver,
    Injected,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Driver => "driver",
            Self::Injected => "injected",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl Button {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
            Self::X1 => "x1",
            Self::X2 => "x2",
        }
    }
}

/// Modifier keys held when a key went down.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    /// Right Alt with left Ctrl, which is how Windows reports AltGr. AltGr
    /// types characters on many layouts, so it is not a shortcut.
    pub altgr: bool,
}

impl Modifiers {
    /// True when the held modifiers make a key a shortcut rather than text.
    /// Shift alone only changes case.
    pub fn is_command(self) -> bool {
        if self.altgr && !self.meta {
            return false;
        }
        self.ctrl || self.alt || self.meta
    }

    pub fn bits(self) -> i64 {
        (self.ctrl as i64)
            | (self.alt as i64) << 1
            | (self.shift as i64) << 2
            | (self.meta as i64) << 3
            | (self.altgr as i64) << 4
    }

    pub fn from_bits(bits: i64) -> Self {
        Self {
            ctrl: bits & 1 != 0,
            alt: bits & 2 != 0,
            shift: bits & 4 != 0,
            meta: bits & 8 != 0,
            altgr: bits & 16 != 0,
        }
    }

    /// "Ctrl+Shift" style prefix, empty when nothing is held.
    pub fn label(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl && !self.altgr {
            parts.push("Ctrl");
        }
        if self.altgr {
            parts.push("AltGr");
        } else if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push("Win");
        }
        parts.join("+")
    }
}

/// A key as the listener saw it. `layout` is the keyboard layout handle of
/// the foreground thread (Windows `HKL`), used only when typed text is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyData {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
    pub modifiers: Modifiers,
    pub caps_lock: bool,
    pub layout: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawKind {
    MouseMove,
    MouseDown(Button),
    MouseUp(Button),
    /// `delta` in Windows wheel units (120 per notch).
    Wheel {
        delta: i32,
        horizontal: bool,
    },
    KeyDown(KeyData),
    KeyUp(KeyData),
}

/// The top-level window an input went to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowRef {
    pub hwnd: u64,
    pub pid: u32,
}

/// One raw input. `t_us` is microseconds since the session's anchor, read
/// from a monotonic clock in the listener. `os_time_ms` is the OS's own
/// timestamp on the input (Windows: the hook struct's `time`), kept for
/// checking the listener's lag.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RawInput {
    pub t_us: u64,
    pub os_time_ms: u32,
    pub kind: RawKind,
    pub x: i32,
    pub y: i32,
    pub origin: Origin,
    pub window: Option<WindowRef>,
}

impl RawInput {
    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            RawKind::MouseMove => "mouse_move",
            RawKind::MouseDown(_) => "mouse_down",
            RawKind::MouseUp(_) => "mouse_up",
            RawKind::Wheel { .. } => "wheel",
            RawKind::KeyDown(_) => "key_down",
            RawKind::KeyUp(_) => "key_up",
        }
    }

    pub fn is_pointer(&self) -> bool {
        !matches!(self.kind, RawKind::KeyDown(_) | RawKind::KeyUp(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_alone_is_not_a_shortcut_but_altgr_is_text() {
        assert!(!Modifiers {
            shift: true,
            ..Default::default()
        }
        .is_command());
        assert!(Modifiers {
            ctrl: true,
            ..Default::default()
        }
        .is_command());
        assert!(!Modifiers {
            ctrl: true,
            alt: true,
            altgr: true,
            ..Default::default()
        }
        .is_command());
        assert!(Modifiers {
            altgr: true,
            meta: true,
            ..Default::default()
        }
        .is_command());
    }

    #[test]
    fn modifier_bits_round_trip() {
        let m = Modifiers {
            ctrl: true,
            shift: true,
            meta: true,
            ..Default::default()
        };
        assert_eq!(Modifiers::from_bits(m.bits()), m);
        assert_eq!(m.label(), "Ctrl+Shift+Win");
    }
}
