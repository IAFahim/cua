// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Turns raw input into the actions a person took: clicks, drags, scrolls,
//! named keys and shortcuts, and runs of typed text.
//!
//! The rules follow trycua/cua#7475's Windows capture and its `Coalescer`
//! (drag threshold, 150 ms scroll runs, 1.5 s text runs, Backspace editing a
//! run, shortcuts keeping their modifiers), moved out of the hook callback
//! so that they run on an ordinary thread and work on raw input from the
//! whole desktop rather than from one chosen window.
//!
//! This is also where typed text is hidden. Unless the recording keeps text,
//! raw rows for keys that type characters are not stored at all, and a run
//! of typing becomes one `text` action with no characters and no length.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::event::{Button, KeyData, Modifiers, Origin, RawInput, RawKind, WindowRef};
use crate::keys;

#[derive(Debug, Clone)]
pub struct GroupConfig {
    /// Keep the characters typed. Off by default.
    pub keep_text: bool,
    /// Group injected and driver input as well as device input.
    pub include_injected: bool,
    /// Store at most one pointer move per interval; `None` stores none.
    pub move_interval_us: Option<u64>,
    pub text_idle_us: u64,
    pub scroll_idle_us: u64,
    pub drag_px: i32,
    pub double_click_us: u64,
    pub double_click_px: i32,
    /// Ask for at most one accessibility tree per window per interval.
    /// `None` asks for none.
    pub tree_interval_us: Option<u64>,
}

impl Default for GroupConfig {
    fn default() -> Self {
        Self {
            keep_text: false,
            include_injected: false,
            move_interval_us: Some(33_333),
            text_idle_us: 1_500_000,
            scroll_idle_us: 150_000,
            drag_px: 4,
            double_click_us: 500_000,
            double_click_px: 4,
            tree_interval_us: Some(1_000_000),
        }
    }
}

/// A raw input as it is stored, after redaction.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredRaw {
    pub seq: u64,
    pub t_us: u64,
    pub os_time_ms: u32,
    pub kind: &'static str,
    pub origin: Origin,
    pub button: Option<Button>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub wheel_delta: Option<i32>,
    pub horizontal: Option<bool>,
    pub vk: Option<u16>,
    pub scan: Option<u16>,
    pub modifiers: Option<Modifiers>,
    pub window: Option<WindowRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionKind {
    Click {
        button: Button,
        click_count: u32,
    },
    Drag {
        button: Button,
        x2: i32,
        y2: i32,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    /// A named key or a shortcut. `repeat` counts auto-repeats while held.
    Key {
        key: String,
        vk: u16,
        repeat: u32,
    },
    /// A run of typing. `text` is `None` unless the recording keeps text.
    Text {
        text: Option<String>,
    },
}

impl ActionKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Click { .. } => "click",
            Self::Drag { .. } => "drag",
            Self::Scroll { .. } => "scroll",
            Self::Key { .. } => "key",
            Self::Text { .. } => "text",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Action {
    pub kind: ActionKind,
    pub t_start_us: u64,
    pub t_end_us: u64,
    /// The raw input that started the action. Element and tree lookups for
    /// the action are stored under the same number.
    pub anchor_seq: u64,
    pub end_seq: u64,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub modifiers: Modifiers,
    pub window: Option<WindowRef>,
    pub origin: Origin,
}

/// Work for the accessibility worker. It never runs on the listener or the
/// grouping thread.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Lookup {
    /// The control under a point, asked as the button goes down.
    ElementAt { seq: u64, t_us: u64, x: i32, y: i32 },
    /// A window's whole tree.
    Tree {
        seq: u64,
        t_us: u64,
        window: WindowRef,
    },
    /// Whether the focused control is a password box; asked only when text
    /// is kept, so a password typed into it can be hidden after all.
    Focus { seq: u64, t_us: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    Raw(StoredRaw),
    Action(Action),
    /// A held key repeated: update the key action anchored at `anchor_seq`.
    KeyRepeat {
        anchor_seq: u64,
        end_seq: u64,
        t_end_us: u64,
        repeat: u32,
    },
    Lookup(Lookup),
}

/// Turns a key into the character it types. Windows asks the layout of the
/// foreground thread; tests map letters directly.
pub trait CharSource: Send {
    fn char_for(&self, key: &KeyData) -> Option<char>;
}

/// Hides every character: used when text is not kept.
pub struct NoChars;
impl CharSource for NoChars {
    fn char_for(&self, _key: &KeyData) -> Option<char> {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct Down {
    seq: u64,
    t_us: u64,
    x: i32,
    y: i32,
    modifiers: Modifiers,
    window: Option<WindowRef>,
    origin: Origin,
}

#[derive(Debug, Clone, Copy)]
struct LastClick {
    button: Button,
    x: i32,
    y: i32,
    t_up_us: u64,
    count: u32,
}

#[derive(Debug, Clone)]
struct TextRun {
    anchor_seq: u64,
    end_seq: u64,
    start_us: u64,
    last_us: u64,
    chars: Vec<char>,
    count: usize,
    window: Option<WindowRef>,
    origin: Origin,
}

#[derive(Debug, Clone)]
struct ScrollRun {
    anchor_seq: u64,
    end_seq: u64,
    start_us: u64,
    last_us: u64,
    x: i32,
    y: i32,
    dx: f64,
    dy: f64,
    window: Option<WindowRef>,
    origin: Origin,
}

#[derive(Debug, Clone, Copy)]
struct HeldKey {
    anchor_seq: u64,
    repeat: u32,
}

pub struct Grouper {
    cfg: GroupConfig,
    chars: Box<dyn CharSource>,
    next_seq: u64,
    last_move_us: Option<u64>,
    downs: HashMap<Button, Down>,
    last_click: Option<LastClick>,
    text: Option<TextRun>,
    scroll: Option<ScrollRun>,
    held: HashMap<u16, HeldKey>,
    keys_down: HashSet<u16>,
    last_tree_us: HashMap<u64, u64>,
}

impl Grouper {
    pub fn new(cfg: GroupConfig, chars: Box<dyn CharSource>) -> Self {
        Self {
            cfg,
            chars,
            next_seq: 1,
            last_move_us: None,
            downs: HashMap::new(),
            last_click: None,
            text: None,
            scroll: None,
            held: HashMap::new(),
            keys_down: HashSet::new(),
            last_tree_us: HashMap::new(),
        }
    }

    pub fn config(&self) -> &GroupConfig {
        &self.cfg
    }

    /// The number the next raw input will get.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Flush runs that have gone idle by `now_us`.
    pub fn tick(&mut self, now_us: u64) -> Vec<Out> {
        let mut out = Vec::new();
        if self
            .text
            .as_ref()
            .is_some_and(|run| now_us.saturating_sub(run.last_us) >= self.cfg.text_idle_us)
        {
            self.flush_text(&mut out);
        }
        if self
            .scroll
            .as_ref()
            .is_some_and(|run| now_us.saturating_sub(run.last_us) >= self.cfg.scroll_idle_us)
        {
            self.flush_scroll(&mut out);
        }
        out
    }

    /// Flush everything at the end of a recording, or before a gap in which
    /// input was lost.
    pub fn finish(&mut self) -> Vec<Out> {
        let mut out = Vec::new();
        self.flush_text(&mut out);
        self.flush_scroll(&mut out);
        self.downs.clear();
        self.held.clear();
        self.keys_down.clear();
        self.last_click = None;
        out
    }

    pub fn push(&mut self, raw: RawInput) -> Vec<Out> {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut out = Vec::new();
        let grouped = raw.origin == Origin::Hardware || self.cfg.include_injected;

        // Idle runs end before this input, so the order of actions follows
        // the order things happened.
        out.extend(self.tick(raw.t_us));

        if let Some(row) = self.stored_row(seq, &raw) {
            out.push(Out::Raw(row));
        }
        if !grouped {
            return out;
        }
        match raw.kind {
            RawKind::MouseMove => {}
            RawKind::MouseDown(button) => self.mouse_down(seq, &raw, button, &mut out),
            RawKind::MouseUp(button) => self.mouse_up(seq, &raw, button, &mut out),
            RawKind::Wheel { delta, horizontal } => {
                self.wheel(seq, &raw, delta, horizontal, &mut out)
            }
            RawKind::KeyDown(key) => self.key_down(seq, &raw, key, &mut out),
            RawKind::KeyUp(key) => {
                self.keys_down.remove(&key.vk);
                self.held.remove(&key.vk);
            }
        }
        out
    }

    /// Whether a key's identity may be stored.
    fn key_is_secret(&self, key: &KeyData) -> bool {
        !self.cfg.keep_text && keys::is_text_key(key.vk) && !key.modifiers.is_command()
    }

    fn stored_row(&mut self, seq: u64, raw: &RawInput) -> Option<StoredRaw> {
        let mut row = StoredRaw {
            seq,
            t_us: raw.t_us,
            os_time_ms: raw.os_time_ms,
            kind: raw.kind_str(),
            origin: raw.origin,
            button: None,
            x: None,
            y: None,
            wheel_delta: None,
            horizontal: None,
            vk: None,
            scan: None,
            modifiers: None,
            window: raw.window,
        };
        match raw.kind {
            RawKind::MouseMove => {
                let interval = self.cfg.move_interval_us?;
                if self
                    .last_move_us
                    .is_some_and(|last| raw.t_us.saturating_sub(last) < interval)
                {
                    return None;
                }
                self.last_move_us = Some(raw.t_us);
                row.x = Some(raw.x);
                row.y = Some(raw.y);
            }
            RawKind::MouseDown(button) | RawKind::MouseUp(button) => {
                row.button = Some(button);
                row.x = Some(raw.x);
                row.y = Some(raw.y);
            }
            RawKind::Wheel { delta, horizontal } => {
                row.x = Some(raw.x);
                row.y = Some(raw.y);
                row.wheel_delta = Some(delta);
                row.horizontal = Some(horizontal);
            }
            RawKind::KeyDown(key) | RawKind::KeyUp(key) => {
                // Not even the timing of a typed character is stored.
                if self.key_is_secret(&key) {
                    return None;
                }
                row.vk = Some(key.vk);
                row.scan = Some(key.scan);
                row.modifiers = Some(key.modifiers);
            }
        }
        Some(row)
    }

    fn want_tree(&mut self, window: Option<WindowRef>, t_us: u64) -> Option<WindowRef> {
        let interval = self.cfg.tree_interval_us?;
        let window = window?;
        match self.last_tree_us.get(&window.hwnd) {
            Some(last) if t_us.saturating_sub(*last) < interval => None,
            _ => {
                self.last_tree_us.insert(window.hwnd, t_us);
                Some(window)
            }
        }
    }

    fn mouse_down(&mut self, seq: u64, raw: &RawInput, button: Button, out: &mut Vec<Out>) {
        self.flush_text(out);
        self.flush_scroll(out);
        self.downs.insert(
            button,
            Down {
                seq,
                t_us: raw.t_us,
                x: raw.x,
                y: raw.y,
                modifiers: self.current_modifiers(),
                window: raw.window,
                origin: raw.origin,
            },
        );
        out.push(Out::Lookup(Lookup::ElementAt {
            seq,
            t_us: raw.t_us,
            x: raw.x,
            y: raw.y,
        }));
        if let Some(window) = self.want_tree(raw.window, raw.t_us) {
            out.push(Out::Lookup(Lookup::Tree {
                seq,
                t_us: raw.t_us,
                window,
            }));
        }
    }

    fn mouse_up(&mut self, seq: u64, raw: &RawInput, button: Button, out: &mut Vec<Out>) {
        let Some(down) = self.downs.remove(&button) else {
            return;
        };
        let moved =
            (raw.x - down.x).abs() > self.cfg.drag_px || (raw.y - down.y).abs() > self.cfg.drag_px;
        let kind = if moved {
            self.last_click = None;
            ActionKind::Drag {
                button,
                x2: raw.x,
                y2: raw.y,
            }
        } else {
            let count = match self.last_click {
                Some(last)
                    if last.button == button
                        && down.t_us.saturating_sub(last.t_up_us) <= self.cfg.double_click_us
                        && (down.x - last.x).abs() <= self.cfg.double_click_px
                        && (down.y - last.y).abs() <= self.cfg.double_click_px =>
                {
                    last.count + 1
                }
                _ => 1,
            };
            self.last_click = Some(LastClick {
                button,
                x: down.x,
                y: down.y,
                t_up_us: raw.t_us,
                count,
            });
            ActionKind::Click {
                button,
                click_count: count,
            }
        };
        out.push(Out::Action(Action {
            kind,
            t_start_us: down.t_us,
            t_end_us: raw.t_us,
            anchor_seq: down.seq,
            end_seq: seq,
            x: Some(down.x),
            y: Some(down.y),
            modifiers: down.modifiers,
            window: down.window,
            origin: down.origin,
        }));
    }

    fn wheel(
        &mut self,
        seq: u64,
        raw: &RawInput,
        delta: i32,
        horizontal: bool,
        out: &mut Vec<Out>,
    ) {
        self.flush_text(out);
        let notches = f64::from(delta) / 120.0;
        let (dx, dy) = if horizontal {
            (notches, 0.0)
        } else {
            (0.0, notches)
        };
        if let Some(run) = self.scroll.as_mut() {
            if run.window == raw.window {
                run.dx += dx;
                run.dy += dy;
                run.last_us = raw.t_us;
                run.end_seq = seq;
                return;
            }
        }
        self.flush_scroll(out);
        self.scroll = Some(ScrollRun {
            anchor_seq: seq,
            end_seq: seq,
            start_us: raw.t_us,
            last_us: raw.t_us,
            x: raw.x,
            y: raw.y,
            dx,
            dy,
            window: raw.window,
            origin: raw.origin,
        });
        out.push(Out::Lookup(Lookup::ElementAt {
            seq,
            t_us: raw.t_us,
            x: raw.x,
            y: raw.y,
        }));
    }

    fn current_modifiers(&self) -> Modifiers {
        let held = |vks: &[u16]| vks.iter().any(|vk| self.keys_down.contains(vk));
        let ctrl = held(&[keys::VK_CONTROL, keys::VK_LCONTROL, keys::VK_RCONTROL]);
        let alt = held(&[keys::VK_MENU, keys::VK_LMENU, keys::VK_RMENU]);
        Modifiers {
            ctrl,
            alt,
            shift: held(&[keys::VK_SHIFT, keys::VK_LSHIFT, keys::VK_RSHIFT]),
            meta: held(&[keys::VK_LWIN, keys::VK_RWIN]),
            altgr: self.keys_down.contains(&keys::VK_RMENU)
                && self.keys_down.contains(&keys::VK_LCONTROL),
        }
    }

    fn key_down(&mut self, seq: u64, raw: &RawInput, key: KeyData, out: &mut Vec<Out>) {
        let repeat = !self.keys_down.insert(key.vk);
        if keys::is_modifier(key.vk) {
            return;
        }
        self.flush_scroll(out);

        let is_text = keys::is_text_key(key.vk) && !key.modifiers.is_command();
        if is_text {
            self.type_char(seq, raw, &key, out);
            return;
        }
        if key.vk == keys::VK_BACK && !key.modifiers.is_command() {
            if let Some(run) = self.text.as_mut() {
                run.chars.pop();
                run.count = run.count.saturating_sub(1);
                run.last_us = raw.t_us;
                run.end_seq = seq;
                return;
            }
        }

        if repeat {
            if let Some(held) = self.held.get_mut(&key.vk) {
                held.repeat += 1;
                out.push(Out::KeyRepeat {
                    anchor_seq: held.anchor_seq,
                    end_seq: seq,
                    t_end_us: raw.t_us,
                    repeat: held.repeat,
                });
                return;
            }
        }

        self.flush_text(out);
        let base = if keys::is_text_key(key.vk) {
            keys::shortcut_label(key.vk)
        } else {
            keys::named_key(key.vk).unwrap_or_else(|| keys::shortcut_label(key.vk))
        };
        let prefix = key.modifiers.label();
        let label = if prefix.is_empty() {
            base
        } else {
            format!("{prefix}+{base}")
        };
        self.held.insert(
            key.vk,
            HeldKey {
                anchor_seq: seq,
                repeat: 0,
            },
        );
        out.push(Out::Action(Action {
            kind: ActionKind::Key {
                key: label,
                vk: key.vk,
                repeat: 0,
            },
            t_start_us: raw.t_us,
            t_end_us: raw.t_us,
            anchor_seq: seq,
            end_seq: seq,
            x: None,
            y: None,
            modifiers: key.modifiers,
            window: raw.window,
            origin: raw.origin,
        }));
        if let Some(window) = self.want_tree(raw.window, raw.t_us) {
            out.push(Out::Lookup(Lookup::Tree {
                seq,
                t_us: raw.t_us,
                window,
            }));
        }
    }

    fn type_char(&mut self, seq: u64, raw: &RawInput, key: &KeyData, out: &mut Vec<Out>) {
        if self
            .text
            .as_ref()
            .is_some_and(|run| run.window != raw.window)
        {
            self.flush_text(out);
        }
        let ch = if self.cfg.keep_text {
            self.chars.char_for(key)
        } else {
            None
        };
        match self.text.as_mut() {
            Some(run) => {
                run.last_us = raw.t_us;
                run.end_seq = seq;
                run.count += 1;
                run.chars.extend(ch);
            }
            None => {
                self.text = Some(TextRun {
                    anchor_seq: seq,
                    end_seq: seq,
                    start_us: raw.t_us,
                    last_us: raw.t_us,
                    chars: ch.into_iter().collect(),
                    count: 1,
                    window: raw.window,
                    origin: raw.origin,
                });
                if self.cfg.keep_text {
                    out.push(Out::Lookup(Lookup::Focus {
                        seq,
                        t_us: raw.t_us,
                    }));
                }
            }
        }
    }

    fn flush_text(&mut self, out: &mut Vec<Out>) {
        let Some(run) = self.text.take() else {
            return;
        };
        if run.count == 0 {
            return;
        }
        let text = self
            .cfg
            .keep_text
            .then(|| run.chars.iter().collect::<String>());
        out.push(Out::Action(Action {
            kind: ActionKind::Text { text },
            t_start_us: run.start_us,
            t_end_us: run.last_us,
            anchor_seq: run.anchor_seq,
            end_seq: run.end_seq,
            x: None,
            y: None,
            modifiers: Modifiers::default(),
            window: run.window,
            origin: run.origin,
        }));
    }

    fn flush_scroll(&mut self, out: &mut Vec<Out>) {
        let Some(run) = self.scroll.take() else {
            return;
        };
        out.push(Out::Action(Action {
            kind: ActionKind::Scroll {
                dx: run.dx,
                dy: run.dy,
            },
            t_start_us: run.start_us,
            t_end_us: run.last_us,
            anchor_seq: run.anchor_seq,
            end_seq: run.end_seq,
            x: Some(run.x),
            y: Some(run.y),
            modifiers: Modifiers::default(),
            window: run.window,
            origin: run.origin,
        }));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const WIN: Option<WindowRef> = Some(WindowRef {
        hwnd: 0x1234,
        pid: 42,
    });

    pub(crate) struct Letters;
    impl CharSource for Letters {
        fn char_for(&self, key: &KeyData) -> Option<char> {
            match key.vk {
                0x41..=0x5A => {
                    let c = char::from(key.vk as u8);
                    Some(if key.modifiers.shift {
                        c
                    } else {
                        c.to_ascii_lowercase()
                    })
                }
                0x20 => Some(' '),
                _ => None,
            }
        }
    }

    pub(crate) fn mouse(t_ms: u64, kind: RawKind, x: i32, y: i32) -> RawInput {
        RawInput {
            t_us: t_ms * 1000,
            os_time_ms: t_ms as u32,
            kind,
            x,
            y,
            origin: Origin::Hardware,
            window: WIN,
        }
    }

    pub(crate) fn key(t_ms: u64, vk: u16, down: bool, modifiers: Modifiers) -> RawInput {
        let data = KeyData {
            vk,
            scan: vk,
            extended: false,
            modifiers,
            caps_lock: false,
            layout: 0x0409,
        };
        RawInput {
            t_us: t_ms * 1000,
            os_time_ms: t_ms as u32,
            kind: if down {
                RawKind::KeyDown(data)
            } else {
                RawKind::KeyUp(data)
            },
            x: 0,
            y: 0,
            origin: Origin::Hardware,
            window: WIN,
        }
    }

    pub(crate) fn tap(g: &mut Grouper, t_ms: u64, vk: u16, m: Modifiers) -> Vec<Out> {
        let mut out = g.push(key(t_ms, vk, true, m));
        out.extend(g.push(key(t_ms + 1, vk, false, m)));
        out
    }

    fn actions(out: &[Out]) -> Vec<&Action> {
        out.iter()
            .filter_map(|o| match o {
                Out::Action(a) => Some(a),
                _ => None,
            })
            .collect()
    }

    fn grouper(keep_text: bool) -> Grouper {
        Grouper::new(
            GroupConfig {
                keep_text,
                ..Default::default()
            },
            Box::new(Letters),
        )
    }

    #[test]
    fn press_and_release_in_place_is_a_click_with_its_element_lookup() {
        let mut g = grouper(false);
        let mut out = g.push(mouse(0, RawKind::MouseDown(Button::Left), 100, 200));
        assert!(out.contains(&Out::Lookup(Lookup::ElementAt {
            seq: 1,
            t_us: 0,
            x: 100,
            y: 200
        })));
        assert!(out
            .iter()
            .any(|o| matches!(o, Out::Lookup(Lookup::Tree { seq: 1, .. }))));
        out = g.push(mouse(80, RawKind::MouseUp(Button::Left), 102, 201));
        let a = actions(&out);
        assert_eq!(a.len(), 1);
        assert_eq!(
            a[0].kind,
            ActionKind::Click {
                button: Button::Left,
                click_count: 1
            }
        );
        assert_eq!((a[0].anchor_seq, a[0].end_seq), (1, 2));
        assert_eq!((a[0].x, a[0].y), (Some(100), Some(200)));
        assert_eq!(a[0].window, WIN);
    }

    #[test]
    fn quick_second_click_counts_as_a_double_click() {
        let mut g = grouper(false);
        g.push(mouse(0, RawKind::MouseDown(Button::Left), 10, 10));
        g.push(mouse(50, RawKind::MouseUp(Button::Left), 10, 10));
        g.push(mouse(200, RawKind::MouseDown(Button::Left), 11, 10));
        let out = g.push(mouse(250, RawKind::MouseUp(Button::Left), 11, 10));
        assert_eq!(
            actions(&out)[0].kind,
            ActionKind::Click {
                button: Button::Left,
                click_count: 2
            }
        );
        g.push(mouse(2000, RawKind::MouseDown(Button::Left), 11, 10));
        let out = g.push(mouse(2050, RawKind::MouseUp(Button::Left), 11, 10));
        assert_eq!(
            actions(&out)[0].kind,
            ActionKind::Click {
                button: Button::Left,
                click_count: 1
            }
        );
    }

    #[test]
    fn moving_past_the_threshold_is_a_drag() {
        let mut g = grouper(false);
        g.push(mouse(0, RawKind::MouseDown(Button::Left), 10, 10));
        let out = g.push(mouse(300, RawKind::MouseUp(Button::Left), 300, 40));
        assert_eq!(
            actions(&out)[0].kind,
            ActionKind::Drag {
                button: Button::Left,
                x2: 300,
                y2: 40
            }
        );
    }

    #[test]
    fn wheel_notches_close_together_are_one_scroll() {
        let mut g = grouper(false);
        let mut out = Vec::new();
        for i in 0..5 {
            out.extend(g.push(mouse(
                i * 40,
                RawKind::Wheel {
                    delta: -120,
                    horizontal: false,
                },
                5,
                5,
            )));
        }
        assert!(actions(&out).is_empty());
        out = g.tick((160 + 150) * 1000);
        let a = actions(&out);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].kind, ActionKind::Scroll { dx: 0.0, dy: -5.0 });
        assert_eq!((a[0].anchor_seq, a[0].end_seq), (1, 5));
    }

    #[test]
    fn typing_is_hidden_by_default_and_not_even_stored_as_raw_keys() {
        let mut g = grouper(false);
        let mut out = Vec::new();
        for (i, vk) in [0x53u16, 0x45, 0x43].into_iter().enumerate() {
            out.extend(tap(&mut g, i as u64 * 100, vk, Modifiers::default()));
        }
        assert!(out.iter().all(|o| !matches!(o, Out::Raw(_))));
        out.extend(tap(&mut g, 500, keys::VK_RETURN, Modifiers::default()));
        let a = actions(&out);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].kind, ActionKind::Text { text: None });
        assert_eq!(a[0].anchor_seq, 1);
        assert!(matches!(&a[1].kind, ActionKind::Key { key, .. } if key == "Enter"));
        assert!(!format!("{out:?}").contains("Focus"));
    }

    #[test]
    fn kept_text_follows_backspace_and_asks_about_password_boxes() {
        let mut g = grouper(true);
        let mut out = Vec::new();
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        out.extend(tap(&mut g, 0, 0x48, shift));
        out.extend(tap(&mut g, 100, 0x49, Modifiers::default()));
        out.extend(tap(&mut g, 200, 0x58, Modifiers::default()));
        out.extend(tap(&mut g, 300, keys::VK_BACK, Modifiers::default()));
        assert!(out.contains(&Out::Lookup(Lookup::Focus { seq: 1, t_us: 0 })));
        out.extend(g.tick((300 + 1500) * 1000));
        assert_eq!(
            actions(&out)[0].kind,
            ActionKind::Text {
                text: Some("Hi".into())
            }
        );
        assert!(out
            .iter()
            .any(|o| matches!(o, Out::Raw(r) if r.vk == Some(0x48))));
    }

    #[test]
    fn shortcuts_keep_their_key_and_end_a_text_run() {
        let mut g = grouper(false);
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let mut out = tap(&mut g, 0, 0x41, Modifiers::default());
        out.extend(g.push(key(10, keys::VK_LCONTROL, true, Modifiers::default())));
        out.extend(tap(&mut g, 20, 0x43, ctrl));
        let a = actions(&out);
        assert_eq!(a[0].kind, ActionKind::Text { text: None });
        assert_eq!(
            a[1].kind,
            ActionKind::Key {
                key: "Ctrl+C".into(),
                vk: 0x43,
                repeat: 0
            }
        );
        assert!(out
            .iter()
            .any(|o| matches!(o, Out::Raw(r) if r.vk == Some(0x43))));
    }

    #[test]
    fn a_held_arrow_key_is_one_action_with_repeats() {
        let mut g = grouper(false);
        let m = Modifiers::default();
        let mut out = g.push(key(0, keys::VK_DOWN, true, m));
        out.extend(g.push(key(500, keys::VK_DOWN, true, m)));
        out.extend(g.push(key(530, keys::VK_DOWN, true, m)));
        out.extend(g.push(key(540, keys::VK_DOWN, false, m)));
        assert_eq!(actions(&out).len(), 1);
        assert!(out.contains(&Out::KeyRepeat {
            anchor_seq: 1,
            end_seq: 3,
            t_end_us: 530_000,
            repeat: 2
        }));
    }

    #[test]
    fn injected_input_is_stored_but_not_grouped_unless_asked() {
        let mut g = grouper(false);
        let mut down = mouse(0, RawKind::MouseDown(Button::Left), 1, 1);
        down.origin = Origin::Injected;
        let mut up = mouse(10, RawKind::MouseUp(Button::Left), 1, 1);
        up.origin = Origin::Injected;
        let mut out = g.push(down);
        out.extend(g.push(up));
        assert!(actions(&out).is_empty());
        assert_eq!(out.iter().filter(|o| matches!(o, Out::Raw(_))).count(), 2);
    }

    #[test]
    fn pointer_moves_are_thinned_and_trees_are_rate_limited() {
        let mut g = grouper(false);
        let mut raws = 0;
        for i in 0..100 {
            raws += g
                .push(mouse(i, RawKind::MouseMove, i as i32, 0))
                .iter()
                .filter(|o| matches!(o, Out::Raw(_)))
                .count();
        }
        assert_eq!(raws, 3); // at 0, 34 and 68 ms
        let trees = |out: Vec<Out>| {
            out.iter()
                .filter(|o| matches!(o, Out::Lookup(Lookup::Tree { .. })))
                .count()
        };
        assert_eq!(
            trees(g.push(mouse(1000, RawKind::MouseDown(Button::Left), 0, 0))),
            1
        );
        g.push(mouse(1010, RawKind::MouseUp(Button::Left), 0, 0));
        assert_eq!(
            trees(g.push(mouse(1200, RawKind::MouseDown(Button::Left), 0, 0))),
            0
        );
        g.push(mouse(1210, RawKind::MouseUp(Button::Left), 0, 0));
        assert_eq!(
            trees(g.push(mouse(2100, RawKind::MouseDown(Button::Left), 0, 0))),
            1
        );
    }

    #[test]
    fn a_click_ends_typing_first_so_order_is_kept() {
        let mut g = grouper(false);
        let mut out = tap(&mut g, 0, 0x41, Modifiers::default());
        out.extend(g.push(mouse(100, RawKind::MouseDown(Button::Left), 1, 1)));
        out.extend(g.push(mouse(150, RawKind::MouseUp(Button::Left), 1, 1)));
        let kinds: Vec<_> = actions(&out).iter().map(|a| a.kind.name()).collect();
        assert_eq!(kinds, ["text", "click"]);
    }
}
