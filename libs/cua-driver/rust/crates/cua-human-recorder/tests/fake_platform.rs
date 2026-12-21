// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The whole recorder, threads and SQLite included, driven by scripted
//! input instead of Windows hooks.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_human_recorder::event::{Button, KeyData, Modifiers, Origin, RawInput, RawKind, WindowRef};
use cua_human_recorder::platform::{InputHandle, InputSink, Platform, TreeSnapshot, WindowInfo};
use cua_human_recorder::recorder::{Recorder, RecorderOptions};
use rusqlite::Connection;

const WIN: WindowRef = WindowRef {
    hwnd: 0xABC,
    pid: 77,
};

struct Script {
    /// Sent inside `start_input`, before the grouping thread exists, so a
    /// tiny queue drops input every time.
    burst: Vec<RawKind>,
    /// Sent from a thread, paced like a person.
    paced: Vec<(u64, RawKind)>,
    foreground: Mutex<Vec<Option<WindowInfo>>>,
    tree_calls: AtomicUsize,
}

struct Fake(Arc<Script>);
struct Stopper(Option<std::thread::JoinHandle<()>>);
impl InputHandle for Stopper {
    fn stop(mut self: Box<Self>) {
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }
}

fn input(sink: &InputSink, kind: RawKind) -> RawInput {
    RawInput {
        t_us: sink.now_us(),
        os_time_ms: 0,
        kind,
        x: 50,
        y: 60,
        origin: Origin::Hardware,
        window: Some(WIN),
    }
}

impl Platform for Fake {
    fn start_input(&self, sink: InputSink) -> anyhow::Result<Box<dyn InputHandle>> {
        for kind in &self.0.burst {
            sink.send(input(&sink, *kind));
        }
        let script = self.0.clone();
        Ok(Box::new(Stopper(Some(std::thread::spawn(move || {
            for (wait_ms, kind) in &script.paced {
                std::thread::sleep(Duration::from_millis(*wait_ms));
                sink.send(input(&sink, *kind));
            }
        })))))
    }
    fn element_at(&self, x: i32, y: i32, _keep_text: bool) -> Result<String, String> {
        Ok(format!(
            r#"{{"element":{{"control_type":"Button","name":"OK","rect":[{x},{y},{},{}]}}}}"#,
            x + 10,
            y + 10
        ))
    }
    fn window_tree(&self, _window: WindowRef, _keep_text: bool) -> Result<TreeSnapshot, String> {
        self.0.tree_calls.fetch_add(1, Ordering::Relaxed);
        Ok(TreeSnapshot {
            json: r#"{"outline":"- Window \"Demo\""}"#.into(),
            complete: true,
        })
    }
    fn focused_is_password(&self) -> Option<bool> {
        Some(false)
    }
    fn foreground(&self) -> Option<WindowInfo> {
        let mut list = self.0.foreground.lock().unwrap();
        if list.len() > 1 {
            list.remove(0)
        } else {
            list.first().cloned().flatten()
        }
    }
    fn self_elevated(&self) -> bool {
        false
    }
    fn screen_json(&self) -> Option<String> {
        Some(r#"{"monitors":[]}"#.into())
    }
    fn char_for(&self, _key: &KeyData) -> Option<char> {
        Some('x')
    }
}

fn key(vk: u16, down: bool, modifiers: Modifiers) -> RawKind {
    let data = KeyData {
        vk,
        scan: 0,
        extended: false,
        modifiers,
        caps_lock: false,
        layout: 0,
    };
    if down {
        RawKind::KeyDown(data)
    } else {
        RawKind::KeyUp(data)
    }
}

fn info(elevated: bool) -> Option<WindowInfo> {
    Some(WindowInfo {
        window: WIN,
        process: Some(
            if elevated {
                "regedit.exe"
            } else {
                "notepad.exe"
            }
            .into(),
        ),
        title: Some(if elevated { "Registry" } else { "Untitled" }.into()),
        class: None,
        elevated: Some(elevated),
        rect: Some([0, 0, 800, 600]),
    })
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn a_short_session_lands_in_sqlite_with_gaps_and_no_typed_keys() {
    let none = Modifiers::default();
    let script = Arc::new(Script {
        burst: vec![RawKind::MouseMove; 20],
        paced: vec![
            (20, RawKind::MouseDown(Button::Left)),
            (30, RawKind::MouseUp(Button::Left)),
            (20, key(0x48, true, none)),
            (5, key(0x48, false, none)),
            (20, key(0x49, true, none)),
            (5, key(0x49, false, none)),
            (20, key(0x0D, true, none)),
            (5, key(0x0D, false, none)),
            (
                20,
                RawKind::Wheel {
                    delta: -120,
                    horizontal: false,
                },
            ),
            (
                20,
                RawKind::Wheel {
                    delta: -120,
                    horizontal: false,
                },
            ),
            (300, RawKind::MouseDown(Button::Left)),
            (30, RawKind::MouseUp(Button::Left)),
        ],
        foreground: Mutex::new(vec![
            info(false),
            info(false),
            None,
            None,
            info(true),
            info(true),
            info(false),
        ]),
        tree_calls: AtomicUsize::new(0),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut opts = RecorderOptions::new(dir.path());
    opts.video = None;
    opts.input_queue = 4;
    opts.foreground_poll_ms = 40;
    let recorder = Recorder::start(Arc::new(Fake(script.clone())), opts).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    let summary = recorder.stop("test").unwrap();

    assert_eq!(summary.clicks, 2, "{summary:?}");
    assert_eq!(summary.typing_runs, 1);
    assert_eq!(summary.keys, 1);
    assert_eq!(summary.scrolls, 1);
    assert_eq!(summary.elements, 3, "two clicks and one scroll");
    assert_eq!(
        summary.dropped_inputs, 16,
        "the queue held 4 of the 20-move burst"
    );

    let conn = Connection::open(dir.path().join("recording.sqlite")).unwrap();
    // Typed letters left no raw rows; Enter did.
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM raw_events WHERE vk IN (72, 73)"
        ),
        0
    );
    assert_eq!(
        count(&conn, "SELECT count(*) FROM raw_events WHERE vk = 13"),
        2
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM actions WHERE kind='text' AND text IS NULL AND text_hidden=1"
        ),
        1
    );
    // Both clicks went to the same window within a second: one tree.
    assert_eq!(script.tree_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM gaps WHERE kind='input_dropped'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM gaps WHERE kind='no_foreground_window' AND t_end_us IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM gaps WHERE kind='elevated_window' AND t_end_us IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM windows WHERE process='regedit.exe'"
        ),
        1
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM sessions WHERE end_reason='test' AND ended_wall_us IS NOT NULL"
        ),
        1
    );
    // Clicks are linked to the control under them.
    assert_eq!(
        count(&conn, "SELECT count(*) FROM actions a JOIN elements e ON e.seq = a.anchor_seq WHERE a.kind='click'"),
        2
    );

    let out = dir.path().join("export");
    let (actions, trees) = cua_human_recorder::export::export(dir.path(), None, &out).unwrap();
    assert_eq!((actions, trees), (5, 1));
    let first: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(out.join("actions.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["kind"], "click");
    assert_eq!(first["element"]["element"]["name"], "OK");
}

#[test]
fn video_pieces_are_listed_while_recording() {
    if cua_driver_core::video_ffmpeg::find_ffmpeg().is_none() {
        eprintln!("skipped: no ffmpeg");
        return;
    }
    let script = Arc::new(Script {
        burst: vec![],
        paced: vec![],
        foreground: Mutex::new(vec![info(false)]),
        tree_calls: AtomicUsize::new(0),
    });
    let dir = tempfile::tempdir().unwrap();
    let mut opts = RecorderOptions::new(dir.path());
    opts.video = Some(cua_human_recorder::recorder::VideoOptions {
        fps: 10,
        segment_secs: 1,
        crf: 23,
        keyframe_secs: 10,
        input_override: Some(
            ["-re", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=10"]
                .map(str::to_owned)
                .to_vec(),
        ),
    });
    let recorder = Recorder::start(Arc::new(Fake(script)), opts).unwrap();
    assert!(recorder.video_error().is_none());
    std::thread::sleep(Duration::from_millis(3600));
    let summary = recorder.stop("test").unwrap();
    assert!(summary.video_error.is_none(), "{summary:?}");
    assert!(summary.video_segments >= 4, "{summary:?}");
    let conn = Connection::open(dir.path().join("recording.sqlite")).unwrap();
    let (file, source): (String, String) = conn
        .query_row(
            "SELECT g.file, v.start_source FROM video_segments g JOIN video v USING(session_id) ORDER BY idx LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(dir.path().join(&file).is_file(), "{file}");
    // lavfi stamps frames from zero, so the clock falls back to the launch.
    assert_eq!(source, "ffmpeg_launch");
}
