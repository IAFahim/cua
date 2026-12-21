// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the recorder needs from the OS. Windows implements it in
//! `windows.rs`; tests implement it with scripted input.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;

use crate::event::{KeyData, RawInput, WindowRef};

/// Hands raw input from the listener to the grouping thread. `send` never
/// blocks: when the queue is full the input is counted as dropped, because
/// Windows removes a low-level hook that keeps the system waiting.
#[derive(Clone)]
pub struct InputSink {
    tx: SyncSender<RawInput>,
    dropped: Arc<AtomicU64>,
    anchor: Instant,
}

impl InputSink {
    pub fn new(tx: SyncSender<RawInput>, dropped: Arc<AtomicU64>, anchor: Instant) -> Self {
        Self {
            tx,
            dropped,
            anchor,
        }
    }

    /// Microseconds since the session's anchor.
    pub fn now_us(&self) -> u64 {
        self.anchor.elapsed().as_micros() as u64
    }

    pub fn send(&self, input: RawInput) {
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) = self.tx.try_send(input)
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Stops the listener when dropped or stopped.
pub trait InputHandle: Send {
    fn stop(self: Box<Self>);
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowInfo {
    pub window: WindowRef,
    pub process: Option<String>,
    pub title: Option<String>,
    pub class: Option<String>,
    /// Whether the window's process runs elevated (as administrator).
    pub elevated: Option<bool>,
    /// `[left, top, right, bottom]` in physical screen pixels.
    pub rect: Option<[i32; 4]>,
}

/// One monitor as Desktop Duplication sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Display {
    /// DXGI adapter index (ffmpeg `d3d11va=name:N`).
    pub adapter: u32,
    /// Output index on that adapter (`ddagrab=output_idx=N`).
    pub output: u32,
    /// `[x, y, width, height]` on the virtual desktop, physical pixels.
    pub rect: [i32; 4],
    pub primary: bool,
}

pub struct TreeSnapshot {
    pub json: String,
    pub complete: bool,
}

pub trait Platform: Send + Sync + 'static {
    /// Start listening to the whole desktop's input.
    fn start_input(&self, sink: InputSink) -> anyhow::Result<Box<dyn InputHandle>>;
    /// The control under a screen point, as JSON.
    fn element_at(&self, x: i32, y: i32, keep_text: bool) -> Result<String, String>;
    /// A window's accessibility tree, as JSON.
    fn window_tree(&self, window: WindowRef, keep_text: bool) -> Result<TreeSnapshot, String>;
    /// Whether the focused control is a password box.
    fn focused_is_password(&self) -> Option<bool>;
    /// The foreground window, `None` when there is none (for example while
    /// the secure desktop of a UAC prompt or Ctrl+Alt+Del is up).
    fn foreground(&self) -> Option<WindowInfo>;
    /// Whether this recorder runs elevated.
    fn self_elevated(&self) -> bool;
    /// Monitors, DPI and similar, as JSON, stored once per session.
    fn screen_json(&self) -> Option<String>;
    /// The character a key types, used only when text is kept.
    fn char_for(&self, key: &KeyData) -> Option<char>;
    /// Called on the accessibility worker thread before its first lookup.
    fn init_worker_thread(&self) {}
    /// Whether the OS saw device input since the last call that the
    /// listener did not receive, which is how a silently removed hook shows.
    /// The default never reports one.
    fn input_missed_since_last_check(&self, _last_hook_us: Option<u64>) -> bool {
        false
    }
    /// Fill in the window a mouse input went to. Called on the grouping
    /// thread for presses, releases and wheel turns, so the listener never
    /// waits on a window lookup.
    fn resolve_window(&self, _input: &mut RawInput) {}
    /// How long the listener's callbacks took, as JSON.
    fn listener_stats(&self) -> Option<serde_json::Value> {
        None
    }
    /// Monitors that Desktop Duplication can grab, one video each.
    fn displays(&self) -> Vec<Display> {
        Vec::new()
    }
    /// CPU seconds a process has used so far.
    fn process_cpu_seconds(&self, _pid: u32) -> Option<f64> {
        None
    }
    /// Reinstall the listener after it was lost.
    fn restart_input(&self, sink: InputSink) -> anyhow::Result<Box<dyn InputHandle>> {
        self.start_input(sink)
    }
}
