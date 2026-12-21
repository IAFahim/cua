// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Runs a recording: the threads, how they hand work on, and how they stop.
//!
//! ```text
//!  OS listener ──try_send──▶ grouping ──▶ writer (SQLite)
//!  (hook thread)    │          │   ▲          ▲  ▲
//!                   │          ▼   │          │  │
//!               dropped    lookups ─▶ accessibility worker
//!               counter               (UIA ElementFromPoint, tree walk)
//!  foreground watcher (every 250 ms) ──────────┘  │
//!  ffmpeg (segments, clock) ──────────────────────┘
//! ```
//!
//! The listener only builds a [`RawInput`] and hands it off without
//! waiting. If the grouping thread falls behind, input is dropped and the
//! loss is stored as a gap, never hidden. UI Automation, which can take
//! seconds against a busy app, runs only on its own worker; when that worker
//! falls behind, lookups are skipped and counted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::event::{KeyData, RawInput};
use crate::group::{CharSource, GroupConfig, Grouper, Lookup, Out};
use crate::platform::{InputHandle, InputSink, Platform};
use crate::store::{Record, SessionInfo, Store, TreeJson};
use crate::video::{wall_us, SegmentedVideo, VideoConfig};

pub const DB_FILE: &str = "recording.sqlite";
pub const STOP_FILE: &str = "STOP";

#[derive(Debug, Clone, Serialize)]
pub struct VideoOptions {
    pub fps: u32,
    pub segment_secs: u32,
    pub crf: u32,
    pub keyframe_secs: u32,
    #[serde(skip)]
    pub input_override: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecorderOptions {
    pub out_dir: PathBuf,
    #[serde(skip)]
    pub group: GroupConfig,
    pub keep_text: bool,
    pub include_injected: bool,
    pub video: Option<VideoOptions>,
    pub element_lookups: bool,
    pub trees: bool,
    pub input_queue: usize,
    pub lookup_queue: usize,
    pub foreground_poll_ms: u64,
}

impl RecorderOptions {
    pub fn new(out_dir: impl Into<PathBuf>) -> Self {
        Self {
            out_dir: out_dir.into(),
            group: GroupConfig::default(),
            keep_text: false,
            include_injected: false,
            video: Some(VideoOptions {
                fps: 30,
                segment_secs: 60,
                crf: 23,
                keyframe_secs: 10,
                input_override: None,
            }),
            element_lookups: true,
            trees: true,
            input_queue: 65_536,
            lookup_queue: 256,
            foreground_poll_ms: 250,
        }
    }

    fn group_config(&self) -> GroupConfig {
        let mut cfg = self.group.clone();
        cfg.keep_text = self.keep_text;
        cfg.include_injected = self.include_injected;
        if !self.trees {
            cfg.tree_interval_us = None;
        }
        cfg
    }
}

struct PlatformChars(Arc<dyn Platform>);
impl CharSource for PlatformChars {
    fn char_for(&self, key: &KeyData) -> Option<char> {
        self.0.char_for(key)
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Summary {
    pub session_id: i64,
    pub seconds: f64,
    pub raw_events: i64,
    pub actions: i64,
    pub clicks: i64,
    pub typing_runs: i64,
    pub keys: i64,
    pub scrolls: i64,
    pub drags: i64,
    pub elements: i64,
    pub trees_seen: i64,
    pub trees_stored: i64,
    pub gaps: i64,
    /// Each stored gap: what could not be seen, when (seconds into the
    /// session) and for how long.
    pub gap_list: Vec<serde_json::Value>,
    pub video_segments: i64,
    pub dropped_inputs: u64,
    pub skipped_lookups: u64,
    pub video_error: Option<String>,
    /// Monitors and DPI as the recorder saw them, to compare with the video.
    pub screen: Option<serde_json::Value>,
}

pub struct Recorder {
    platform: Arc<dyn Platform>,
    db_path: PathBuf,
    session_id: i64,
    started: Instant,
    stop: Arc<AtomicBool>,
    records: Sender<Record>,
    input: Arc<Mutex<Option<Box<dyn InputHandle>>>>,
    grouping: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
    watcher: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<Result<()>>>,
    video: Option<SegmentedVideo>,
    video_error: Option<String>,
    dropped: Arc<AtomicU64>,
    skipped: Arc<AtomicU64>,
}

impl Recorder {
    pub fn start(platform: Arc<dyn Platform>, opts: RecorderOptions) -> Result<Self> {
        std::fs::create_dir_all(&opts.out_dir)
            .with_context(|| format!("create {}", opts.out_dir.display()))?;
        let _ = std::fs::remove_file(opts.out_dir.join(STOP_FILE));
        let db_path = opts.out_dir.join(DB_FILE);

        // The session's clock: a monotonic anchor and the wall time it
        // stands for, read back to back.
        let anchor = Instant::now();
        let anchor_wall_us = wall_us();
        let store = Store::create(
            &db_path,
            &SessionInfo {
                uuid: uuid::Uuid::new_v4().to_string(),
                anchor_wall_us,
                elevated: platform.self_elevated(),
                options_json: serde_json::to_string(&opts)?,
                screen_json: platform.screen_json(),
            },
        )?;
        let session_id = store.session_id();

        let (records, records_rx) = mpsc::channel::<Record>();
        let writer = std::thread::Builder::new()
            .name("cua-recorder-writer".into())
            .spawn(move || {
                store
                    .run(records_rx, Duration::from_millis(250))
                    .map(|_| ())
            })?;

        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let skipped = Arc::new(AtomicU64::new(0));

        // Accessibility worker.
        let (lookups, lookups_rx) = mpsc::sync_channel::<Lookup>(opts.lookup_queue.max(1));
        let worker = {
            let platform = platform.clone();
            let records = records.clone();
            let keep_text = opts.keep_text;
            let elements = opts.element_lookups;
            std::thread::Builder::new()
                .name("cua-recorder-uia".into())
                .spawn(move || {
                    run_worker(platform, lookups_rx, records, anchor, keep_text, elements)
                })?
        };

        // Listener, then grouping.
        let (raw_tx, raw_rx) = mpsc::sync_channel::<RawInput>(opts.input_queue.max(1));
        let sink = InputSink::new(raw_tx, dropped.clone(), anchor);
        let input = Arc::new(Mutex::new(Some(
            platform
                .start_input(sink.clone())
                .context("start the input listener")?,
        )));
        let grouping = {
            let ctx = GroupingContext {
                platform: platform.clone(),
                records: records.clone(),
                lookups,
                stop: stop.clone(),
                dropped: dropped.clone(),
                skipped: skipped.clone(),
                input: input.clone(),
                sink,
                anchor,
            };
            let grouper = Grouper::new(
                opts.group_config(),
                Box::new(PlatformChars(platform.clone())),
            );
            std::thread::Builder::new()
                .name("cua-recorder-group".into())
                .spawn(move || run_grouping(ctx, grouper, raw_rx))?
        };

        let watcher = {
            let platform = platform.clone();
            let records = records.clone();
            let stop = stop.clone();
            let poll = Duration::from_millis(opts.foreground_poll_ms.max(10));
            std::thread::Builder::new()
                .name("cua-recorder-foreground".into())
                .spawn(move || run_watcher(platform, records, stop, anchor, poll))?
        };

        let mut video_error = None;
        let video = match &opts.video {
            None => None,
            Some(v) => {
                let dir_name = format!("video/session_{session_id}");
                let cfg = VideoConfig {
                    dir: opts.out_dir.join(&dir_name),
                    fps: v.fps,
                    segment_secs: v.segment_secs,
                    crf: v.crf,
                    keyframe_secs: v.keyframe_secs,
                    input_override: v.input_override.clone(),
                    file_prefix: format!("{dir_name}/"),
                };
                match SegmentedVideo::start(&cfg, records.clone()) {
                    Ok(video) => Some(video),
                    Err(error) => {
                        // Input and accessibility still record without video.
                        let message = format!("{error:#}");
                        tracing::error!("video did not start: {message}");
                        let _ = records.send(Record::VideoError(message.clone()));
                        video_error = Some(message);
                        None
                    }
                }
            }
        };

        Ok(Self {
            platform,
            db_path,
            session_id,
            started: anchor,
            stop,
            records,
            input,
            grouping: Some(grouping),
            worker: Some(worker),
            watcher: Some(watcher),
            writer: Some(writer),
            video,
            video_error,
            dropped,
            skipped,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn session_id(&self) -> i64 {
        self.session_id
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn video_error(&self) -> Option<&str> {
        self.video_error.as_deref()
    }

    /// Stop everything in order and wait until the database is complete.
    pub fn stop(mut self, reason: &str) -> Result<Summary> {
        let seconds = self.started.elapsed().as_secs_f64();
        if let Some(input) = self.input.lock().unwrap_or_else(|e| e.into_inner()).take() {
            input.stop();
        }
        self.stop.store(true, Ordering::Release);
        for handle in [self.grouping.take(), self.watcher.take()]
            .into_iter()
            .flatten()
        {
            let _ = handle.join();
        }
        // The grouping thread owned the only lookup sender, so the worker
        // ends once it has answered what was queued.
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if let Some(video) = self.video.take() {
            if let Err(error) = video.stop() {
                let message = format!("{error:#}");
                let _ = self.records.send(Record::VideoError(message.clone()));
                self.video_error = Some(message);
            }
        }
        let _ = self.records.send(Record::End {
            wall_us: wall_us(),
            reason: reason.to_owned(),
        });
        // Dropping the last sender lets the writer finish.
        let (dead, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.records, dead));
        if let Some(writer) = self.writer.take() {
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("the writer thread panicked"))??;
        }
        let _ = &self.platform;
        let mut summary = summarize(&self.db_path, self.session_id)?;
        summary.seconds = seconds;
        summary.dropped_inputs = self.dropped.load(Ordering::Relaxed);
        summary.skipped_lookups = self.skipped.load(Ordering::Relaxed);
        summary.video_error = self.video_error.take();
        Ok(summary)
    }
}

pub fn summarize(db: &Path, session_id: i64) -> Result<Summary> {
    let conn = crate::store::open(db)?;
    let count =
        |sql: &str| -> Result<i64> { Ok(conn.query_row(sql, [session_id], |row| row.get(0))?) };
    let kind = |k: &str| -> Result<i64> {
        Ok(conn.query_row(
            "SELECT count(*) FROM actions WHERE session_id = ?1 AND kind = ?2",
            rusqlite::params![session_id, k],
            |row| row.get(0),
        )?)
    };
    let gap_list: Vec<serde_json::Value> = conn
            .prepare(
                "SELECT kind, t_start_us, t_end_us, detail FROM gaps WHERE session_id = ?1 ORDER BY t_start_us",
            )?
            .query_map([session_id], |row| {
                let start: i64 = row.get(1)?;
                let end: Option<i64> = row.get(2)?;
                Ok(serde_json::json!({
                    "kind": row.get::<_, String>(0)?,
                    "at_s": start as f64 / 1e6,
                    "seconds": end.map(|e| (e - start) as f64 / 1e6),
                    "detail": row.get::<_, Option<String>>(3)?,
                }))
            })?
            .collect::<Result<_, _>>()?;
    Ok(Summary {
        session_id,
        raw_events: count("SELECT count(*) FROM raw_events WHERE session_id = ?1")?,
        actions: count("SELECT count(*) FROM actions WHERE session_id = ?1")?,
        clicks: kind("click")?,
        typing_runs: kind("text")?,
        keys: kind("key")?,
        scrolls: kind("scroll")?,
        drags: kind("drag")?,
        elements: count("SELECT count(*) FROM elements WHERE session_id = ?1 AND json IS NOT NULL")?,
        trees_seen: count("SELECT count(*) FROM tree_snapshots WHERE session_id = ?1 AND tree_id IS NOT NULL")?,
        trees_stored: count(
            "SELECT count(DISTINCT tree_id) FROM tree_snapshots WHERE session_id = ?1 AND tree_id IS NOT NULL",
        )?,
        gaps: count("SELECT count(*) FROM gaps WHERE session_id = ?1")?,
        gap_list,
        video_segments: count("SELECT count(*) FROM video_segments WHERE session_id = ?1")?,
        screen: conn
            .query_row("SELECT screen_json FROM sessions WHERE id = ?1", [session_id], |row| {
                row.get::<_, Option<String>>(0)
            })?
            .and_then(|s| serde_json::from_str(&s).ok()),
        ..Default::default()
    })
}

struct GroupingContext {
    platform: Arc<dyn Platform>,
    records: Sender<Record>,
    lookups: SyncSender<Lookup>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    skipped: Arc<AtomicU64>,
    input: Arc<Mutex<Option<Box<dyn InputHandle>>>>,
    sink: InputSink,
    anchor: Instant,
}

fn now_us(anchor: Instant) -> u64 {
    anchor.elapsed().as_micros() as u64
}

fn run_grouping(ctx: GroupingContext, mut grouper: Grouper, raw_rx: Receiver<RawInput>) {
    let mut seen_dropped = 0u64;
    let mut last_input_us: Option<u64> = None;
    let mut last_health = Instant::now();
    let mut lookups_skipped_reported = 0u64;
    let handle = |outs: Vec<Out>, ctx: &GroupingContext| {
        for out in outs {
            let record = match out {
                Out::Raw(raw) => Record::Raw(raw),
                Out::Action(action) => Record::Action(action),
                Out::KeyRepeat {
                    anchor_seq,
                    end_seq,
                    t_end_us,
                    repeat,
                } => Record::KeyRepeat {
                    anchor_seq,
                    end_seq,
                    t_end_us,
                    repeat,
                },
                Out::Lookup(lookup) => {
                    if let Err(TrySendError::Full(_)) = ctx.lookups.try_send(lookup) {
                        ctx.skipped.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
            };
            let _ = ctx.records.send(record);
        }
    };
    loop {
        let stopping = ctx.stop.load(Ordering::Acquire);
        match raw_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(raw) => {
                // Input was lost before this one: end open runs so nothing
                // is joined across the loss, and store the loss.
                let dropped = ctx.dropped.load(Ordering::Relaxed);
                if dropped > seen_dropped {
                    handle(grouper.finish(), &ctx);
                    let t = last_input_us.unwrap_or(raw.t_us);
                    let _ = ctx.records.send(Record::GapStart {
                        kind: "input_dropped".into(),
                        t_us: t,
                        detail: Some(format!("{} inputs", dropped - seen_dropped)),
                    });
                    let _ = ctx.records.send(Record::GapEnd {
                        kind: "input_dropped".into(),
                        t_us: raw.t_us,
                    });
                    seen_dropped = dropped;
                }
                last_input_us = Some(raw.t_us);
                handle(grouper.push(raw), &ctx);
            }
            Err(RecvTimeoutError::Timeout) => {
                if stopping {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
        handle(grouper.tick(now_us(ctx.anchor)), &ctx);

        if last_health.elapsed() >= Duration::from_secs(1) {
            last_health = Instant::now();
            let skipped = ctx.skipped.load(Ordering::Relaxed);
            if skipped > lookups_skipped_reported {
                let t = now_us(ctx.anchor);
                let _ = ctx.records.send(Record::GapStart {
                    kind: "lookups_skipped".into(),
                    t_us: t,
                    detail: Some(format!("{} lookups", skipped - lookups_skipped_reported)),
                });
                let _ = ctx.records.send(Record::GapEnd {
                    kind: "lookups_skipped".into(),
                    t_us: t,
                });
                lookups_skipped_reported = skipped;
            }
            if !stopping && ctx.platform.input_missed_since_last_check(last_input_us) {
                // Windows removes a low-level hook that stalls, without
                // telling it. Put a new one in and store the hole.
                let t = now_us(ctx.anchor);
                handle(grouper.finish(), &ctx);
                let _ = ctx.records.send(Record::GapStart {
                    kind: "listener_lost".into(),
                    t_us: last_input_us.unwrap_or(0),
                    detail: Some(
                        "the OS saw input that the listener did not; listener restarted".into(),
                    ),
                });
                let mut input = ctx.input.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(old) = input.take() {
                    old.stop();
                }
                match ctx.platform.restart_input(ctx.sink.clone()) {
                    Ok(new) => *input = Some(new),
                    Err(error) => tracing::error!("could not restart the listener: {error:#}"),
                }
                let _ = ctx.records.send(Record::GapEnd {
                    kind: "listener_lost".into(),
                    t_us: t,
                });
            }
        }
    }
    handle(grouper.finish(), &ctx);
}

fn run_worker(
    platform: Arc<dyn Platform>,
    lookups: Receiver<Lookup>,
    records: Sender<Record>,
    anchor: Instant,
    keep_text: bool,
    elements: bool,
) {
    platform.init_worker_thread();
    for lookup in lookups {
        let record = match lookup {
            Lookup::ElementAt { seq, t_us, x, y } => {
                if !elements {
                    continue;
                }
                let result = platform.element_at(x, y, keep_text);
                Record::Element {
                    seq,
                    t_us,
                    lookup_us: now_us(anchor).saturating_sub(t_us),
                    x,
                    y,
                    result,
                }
            }
            Lookup::Tree { seq, t_us, window } => {
                let started = Instant::now();
                let result = platform
                    .window_tree(window, keep_text)
                    .map(|tree| TreeJson {
                        json: tree.json,
                        complete: tree.complete,
                    });
                Record::Tree {
                    seq,
                    t_us,
                    walk_us: started.elapsed().as_micros() as u64,
                    window,
                    result,
                }
            }
            Lookup::Focus { seq, .. } => Record::Focus {
                seq,
                is_password: platform.focused_is_password(),
            },
        };
        let _ = records.send(record);
    }
}

fn run_watcher(
    platform: Arc<dyn Platform>,
    records: Sender<Record>,
    stop: Arc<AtomicBool>,
    anchor: Instant,
    poll: Duration,
) {
    let self_elevated = platform.self_elevated();
    let mut last: Option<Option<(u64, Option<String>)>> = None;
    let mut elevated_gap = false;
    let mut none_gap = false;
    while !stop.load(Ordering::Acquire) {
        let info = platform.foreground();
        let key = info.as_ref().map(|i| (i.window.hwnd, i.title.clone()));
        if last.as_ref() != Some(&key) {
            let t = now_us(anchor);
            let elevated = info.as_ref().and_then(|i| i.elevated) == Some(true) && !self_elevated;
            if elevated != elevated_gap {
                let _ = records.send(if elevated {
                    Record::GapStart {
                        kind: "elevated_window".into(),
                        t_us: t,
                        detail: info.as_ref().and_then(|i| i.process.clone()),
                    }
                } else {
                    Record::GapEnd {
                        kind: "elevated_window".into(),
                        t_us: t,
                    }
                });
                elevated_gap = elevated;
            }
            let none = info.is_none();
            if none != none_gap {
                let _ = records.send(if none {
                    Record::GapStart {
                        kind: "no_foreground_window".into(),
                        t_us: t,
                        detail: Some("secure desktop, lock screen or desktop switch".into()),
                    }
                } else {
                    Record::GapEnd {
                        kind: "no_foreground_window".into(),
                        t_us: t,
                    }
                });
                none_gap = none;
            }
            let _ = records.send(Record::Window { t_us: t, info });
            last = Some(key);
        }
        std::thread::sleep(poll);
    }
}
