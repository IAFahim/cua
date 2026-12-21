// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Passive recording of a person working on their own desktop: their real
//! mouse and keyboard, the control under each click with its window's
//! accessibility tree, and whole-screen video, all on one clock.
//!
//! Built from two open Cua pull requests, so the code can be replaced by
//! theirs once they land:
//!
//! - trycua/cua#8618: desktop-wide low-level mouse and keyboard hooks that
//!   tell device input from injected and driver input, and the window each
//!   input went to (`windows.rs`, `event.rs`).
//! - trycua/cua#7475: grouping raw input into clicks, drags, scrolls,
//!   shortcuts and redacted typing (`group.rs`, `keys.rs`).
//!
//! New here: the hand-off that keeps the hook callback to a queue push, the
//! accessibility worker, SQLite storage, segmented video on the same clock,
//! and gaps stored for whatever could not be seen.

pub mod event;
pub mod export;
pub mod group;
pub mod keys;
pub mod platform;
pub mod recorder;
pub mod store;
pub mod tree;
pub mod video;

#[cfg(target_os = "windows")]
pub mod windows;

/// The platform for this OS, or `None` where recording is not supported.
pub fn native_platform() -> Option<std::sync::Arc<dyn platform::Platform>> {
    #[cfg(target_os = "windows")]
    {
        Some(std::sync::Arc::new(windows::WindowsPlatform::new()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}
