// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One SQLite file per recording folder.
//!
//! A single writer thread owns the connection and commits in small batches.
//! Every other thread only sends it [`Record`]s, so nothing that listens to
//! input or talks to UI Automation ever waits on the disk.
//!
//! Times are microseconds since the session's anchor (`sessions.anchor_wall_us`
//! is the wall-clock time of that anchor), so `anchor_wall_us + t_us` is the
//! wall-clock time of anything in the session. Video segments are placed on
//! the same clock by `video.start_wall_us`; the `action_video` view does the
//! arithmetic.

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::event::WindowRef;
use crate::group::{Action, ActionKind, StoredRaw};

pub const SCHEMA_VERSION: i64 = 2;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sessions(
    id INTEGER PRIMARY KEY,
    uuid TEXT NOT NULL,
    anchor_wall_us INTEGER NOT NULL,
    ended_wall_us INTEGER,
    end_reason TEXT,
    recorder_version TEXT NOT NULL,
    os TEXT NOT NULL,
    elevated INTEGER NOT NULL,
    options_json TEXT NOT NULL,
    screen_json TEXT
);
CREATE TABLE IF NOT EXISTS raw_events(
    session_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    t_us INTEGER NOT NULL,
    os_time_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    origin TEXT NOT NULL,
    button TEXT,
    x INTEGER, y INTEGER,
    wheel_delta INTEGER, horizontal INTEGER,
    vk INTEGER, scan INTEGER, modifiers INTEGER,
    hwnd INTEGER, pid INTEGER,
    PRIMARY KEY(session_id, seq)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS actions(
    id INTEGER PRIMARY KEY,
    session_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    t_start_us INTEGER NOT NULL,
    t_end_us INTEGER NOT NULL,
    anchor_seq INTEGER NOT NULL,
    end_seq INTEGER NOT NULL,
    origin TEXT NOT NULL,
    button TEXT,
    x INTEGER, y INTEGER, x2 INTEGER, y2 INTEGER,
    dx REAL, dy REAL,
    click_count INTEGER,
    key TEXT, vk INTEGER, repeat INTEGER,
    modifiers INTEGER NOT NULL,
    text TEXT,
    text_hidden INTEGER NOT NULL DEFAULT 0,
    hwnd INTEGER, pid INTEGER,
    UNIQUE(session_id, anchor_seq)
);
CREATE INDEX IF NOT EXISTS actions_by_time ON actions(session_id, t_start_us);
CREATE TABLE IF NOT EXISTS elements(
    session_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    t_us INTEGER NOT NULL,
    lookup_us INTEGER NOT NULL,
    x INTEGER NOT NULL, y INTEGER NOT NULL,
    json TEXT,
    error TEXT,
    PRIMARY KEY(session_id, seq)
);
CREATE TABLE IF NOT EXISTS trees(
    id INTEGER PRIMARY KEY,
    sha256 BLOB NOT NULL UNIQUE,
    codec TEXT NOT NULL,
    raw_len INTEGER NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS tree_snapshots(
    session_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    t_us INTEGER NOT NULL,
    walk_us INTEGER NOT NULL,
    hwnd INTEGER NOT NULL, pid INTEGER NOT NULL,
    tree_id INTEGER REFERENCES trees(id),
    complete INTEGER,
    error TEXT,
    PRIMARY KEY(session_id, seq)
);
CREATE TABLE IF NOT EXISTS focus_checks(
    session_id INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    is_password INTEGER,
    PRIMARY KEY(session_id, seq)
);
CREATE TABLE IF NOT EXISTS windows(
    session_id INTEGER NOT NULL,
    t_us INTEGER NOT NULL,
    hwnd INTEGER, pid INTEGER,
    process TEXT, title TEXT, class TEXT,
    elevated INTEGER,
    rect_json TEXT
);
CREATE TABLE IF NOT EXISTS gaps(
    session_id INTEGER NOT NULL,
    kind TEXT NOT NULL,
    t_start_us INTEGER NOT NULL,
    t_end_us INTEGER,
    detail TEXT
);
CREATE TABLE IF NOT EXISTS video(
    session_id INTEGER NOT NULL,
    stream INTEGER NOT NULL,
    capture TEXT NOT NULL,
    encoder TEXT NOT NULL,
    x INTEGER, y INTEGER, width INTEGER, height INTEGER,
    is_primary INTEGER NOT NULL,
    start_wall_us INTEGER,
    start_source TEXT,
    fps INTEGER NOT NULL,
    segment_secs INTEGER NOT NULL,
    command_json TEXT NOT NULL,
    error TEXT,
    PRIMARY KEY(session_id, stream)
);
CREATE TABLE IF NOT EXISTS video_segments(
    session_id INTEGER NOT NULL,
    stream INTEGER NOT NULL,
    idx INTEGER NOT NULL,
    file TEXT NOT NULL,
    start_s REAL NOT NULL,
    end_s REAL NOT NULL,
    PRIMARY KEY(session_id, stream, idx)
);
CREATE TABLE IF NOT EXISTS stats(
    session_id INTEGER NOT NULL,
    key TEXT NOT NULL,
    json TEXT NOT NULL,
    PRIMARY KEY(session_id, key)
);
-- Each action's frame: in the stream whose monitor holds the action's point
-- (the primary stream for keys and typing, which have none), in the piece
-- that covers its start. `x_in_frame`/`y_in_frame` place the point in it.
CREATE VIEW IF NOT EXISTS action_video AS
SELECT a.id AS action_id,
       a.session_id,
       v.stream,
       g.file,
       ((s.anchor_wall_us + a.t_start_us - v.start_wall_us) / 1e6) - g.start_s AS offset_s,
       a.x - COALESCE(v.x, 0) AS x_in_frame,
       a.y - COALESCE(v.y, 0) AS y_in_frame
FROM actions a
JOIN sessions s ON s.id = a.session_id
JOIN video v ON v.session_id = a.session_id AND v.start_wall_us IS NOT NULL
 AND CASE
       WHEN a.x IS NULL OR v.x IS NULL THEN v.is_primary = 1
       ELSE a.x >= v.x AND a.x < v.x + v.width AND a.y >= v.y AND a.y < v.y + v.height
     END
JOIN video_segments g ON g.session_id = a.session_id AND g.stream = v.stream
 AND (s.anchor_wall_us + a.t_start_us - v.start_wall_us) / 1e6 >= g.start_s
 AND (s.anchor_wall_us + a.t_start_us - v.start_wall_us) / 1e6 < g.end_s;
"#;

/// Everything the writer stores. Other threads build these and send them.
#[derive(Debug, Clone)]
pub enum Record {
    Raw(StoredRaw),
    Action(Action),
    KeyRepeat {
        anchor_seq: u64,
        end_seq: u64,
        t_end_us: u64,
        repeat: u32,
    },
    Element {
        seq: u64,
        t_us: u64,
        lookup_us: u64,
        x: i32,
        y: i32,
        result: Result<String, String>,
    },
    Tree {
        seq: u64,
        t_us: u64,
        walk_us: u64,
        window: WindowRef,
        /// The tree as JSON, or why it could not be read.
        result: Result<TreeJson, String>,
    },
    Focus {
        seq: u64,
        is_password: Option<bool>,
    },
    Window {
        t_us: u64,
        info: Option<crate::platform::WindowInfo>,
    },
    GapStart {
        kind: String,
        t_us: u64,
        detail: Option<String>,
    },
    GapEnd {
        kind: String,
        t_us: u64,
    },
    VideoStarted {
        stream: u32,
        rect: Option<[i32; 4]>,
        primary: bool,
        capture: String,
        encoder: String,
        fps: u32,
        segment_secs: u32,
        command_json: String,
    },
    VideoClock {
        stream: u32,
        start_wall_us: u64,
        source: String,
    },
    VideoSegment {
        stream: u32,
        idx: u32,
        file: String,
        start_s: f64,
        end_s: f64,
    },
    VideoError {
        stream: Option<u32>,
        error: String,
    },
    Stat {
        key: String,
        json: String,
    },
    End {
        wall_us: u64,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct TreeJson {
    pub json: String,
    pub complete: bool,
}

pub struct SessionInfo {
    pub uuid: String,
    pub anchor_wall_us: u64,
    pub elevated: bool,
    pub options_json: String,
    pub screen_json: Option<String>,
}

pub struct Store {
    conn: Connection,
    session_id: i64,
}

pub fn open(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(version) = existing {
        anyhow::ensure!(
            version == SCHEMA_VERSION.to_string(),
            "{} was made by another version of the recorder (schema {version}, this one writes {SCHEMA_VERSION}); \
             record into a new folder",
            path.display()
        );
    }
    conn.execute_batch(SCHEMA)?;
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', ?1)",
        params![SCHEMA_VERSION.to_string()],
    )?;
    Ok(conn)
}

impl Store {
    pub fn create(path: &Path, info: &SessionInfo) -> Result<Self> {
        let conn = open(path)?;
        conn.execute(
            "INSERT INTO sessions(uuid, anchor_wall_us, recorder_version, os, elevated, options_json, screen_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                info.uuid,
                info.anchor_wall_us as i64,
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                info.elevated,
                info.options_json,
                info.screen_json,
            ],
        )?;
        let session_id = conn.last_insert_rowid();
        Ok(Self { conn, session_id })
    }

    pub fn session_id(&self) -> i64 {
        self.session_id
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Store a batch in one transaction.
    pub fn write(&mut self, batch: &[Record]) -> Result<()> {
        let sid = self.session_id;
        let tx = self.conn.transaction()?;
        for record in batch {
            write_one(&tx, sid, record)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Run the writer loop until every sender is gone. Commits at least every
    /// `flush` so a crash loses little.
    pub fn run(mut self, rx: Receiver<Record>, flush: Duration) -> Result<Self> {
        let mut batch = Vec::with_capacity(1024);
        let mut last = Instant::now();
        loop {
            match rx.recv_timeout(flush) {
                Ok(record) => {
                    batch.push(record);
                    while batch.len() < 4096 {
                        match rx.try_recv() {
                            Ok(record) => batch.push(record),
                            Err(_) => break,
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if !batch.is_empty() && (batch.len() >= 4096 || last.elapsed() >= flush) {
                if let Err(error) = self.write(&batch) {
                    tracing::error!("could not store {} records: {error:#}", batch.len());
                }
                batch.clear();
                last = Instant::now();
            }
        }
        if !batch.is_empty() {
            self.write(&batch)?;
        }
        // Fold the WAL back into the main file so one file holds everything.
        let _ = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(self)
    }
}

fn hwnd_pid(window: Option<WindowRef>) -> (Option<i64>, Option<i64>) {
    (
        window.map(|w| w.hwnd as i64),
        window.map(|w| i64::from(w.pid)),
    )
}

fn write_one(tx: &rusqlite::Transaction<'_>, sid: i64, record: &Record) -> Result<()> {
    match record {
        Record::Raw(r) => {
            let (hwnd, pid) = hwnd_pid(r.window);
            tx.prepare_cached(
                "INSERT OR REPLACE INTO raw_events(session_id, seq, t_us, os_time_ms, kind, origin, button,
                 x, y, wheel_delta, horizontal, vk, scan, modifiers, hwnd, pid)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            )?
            .execute(params![
                sid,
                r.seq as i64,
                r.t_us as i64,
                r.os_time_ms,
                r.kind,
                r.origin.as_str(),
                r.button.map(|b| b.as_str()),
                r.x,
                r.y,
                r.wheel_delta,
                r.horizontal,
                r.vk,
                r.scan,
                r.modifiers.map(|m| m.bits()),
                hwnd,
                pid,
            ])?;
        }
        Record::Action(a) => {
            let (hwnd, pid) = hwnd_pid(a.window);
            let mut button = None;
            let (mut x2, mut y2, mut dx, mut dy) = (None, None, None, None);
            let (mut click_count, mut key, mut vk, mut repeat) = (None, None, None, None);
            let (mut text, mut hidden) = (None, false);
            match &a.kind {
                ActionKind::Click {
                    button: b,
                    click_count: c,
                } => {
                    button = Some(b.as_str());
                    click_count = Some(*c);
                }
                ActionKind::Drag {
                    button: b,
                    x2: bx,
                    y2: by,
                } => {
                    button = Some(b.as_str());
                    x2 = Some(*bx);
                    y2 = Some(*by);
                }
                ActionKind::Scroll { dx: sx, dy: sy } => {
                    dx = Some(*sx);
                    dy = Some(*sy);
                }
                ActionKind::Key {
                    key: k,
                    vk: v,
                    repeat: r,
                } => {
                    key = Some(k.clone());
                    vk = Some(*v);
                    repeat = Some(*r);
                }
                ActionKind::Text { text: t } => {
                    hidden = t.is_none();
                    text = t.clone();
                }
            }
            tx.prepare_cached(
                "INSERT OR REPLACE INTO actions(session_id, kind, t_start_us, t_end_us, anchor_seq, end_seq, origin,
                 button, x, y, x2, y2, dx, dy, click_count, key, vk, repeat, modifiers, text, text_hidden, hwnd, pid)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23)",
            )?
            .execute(params![
                sid,
                a.kind.name(),
                a.t_start_us as i64,
                a.t_end_us as i64,
                a.anchor_seq as i64,
                a.end_seq as i64,
                a.origin.as_str(),
                button,
                a.x,
                a.y,
                x2,
                y2,
                dx,
                dy,
                click_count,
                key,
                vk,
                repeat,
                a.modifiers.bits(),
                text,
                hidden,
                hwnd,
                pid,
            ])?;
            // A password check may have answered before the run ended.
            hide_password_text(tx, sid, a.anchor_seq)?;
        }
        Record::KeyRepeat {
            anchor_seq,
            end_seq,
            t_end_us,
            repeat,
        } => {
            tx.prepare_cached(
                "UPDATE actions SET repeat = ?1, end_seq = ?2, t_end_us = ?3
                 WHERE session_id = ?4 AND anchor_seq = ?5",
            )?
            .execute(params![
                repeat,
                *end_seq as i64,
                *t_end_us as i64,
                sid,
                *anchor_seq as i64
            ])?;
        }
        Record::Element {
            seq,
            t_us,
            lookup_us,
            x,
            y,
            result,
        } => {
            let (json, error) = match result {
                Ok(json) => (Some(json.as_str()), None),
                Err(error) => (None, Some(error.as_str())),
            };
            tx.prepare_cached(
                "INSERT OR REPLACE INTO elements(session_id, seq, t_us, lookup_us, x, y, json, error)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?
            .execute(params![sid, *seq as i64, *t_us as i64, *lookup_us as i64, x, y, json, error])?;
        }
        Record::Tree {
            seq,
            t_us,
            walk_us,
            window,
            result,
        } => {
            let (tree_id, complete, error) = match result {
                Ok(tree) => (Some(store_tree(tx, &tree.json)?), Some(tree.complete), None),
                Err(error) => (None, None, Some(error.as_str())),
            };
            tx.prepare_cached(
                "INSERT OR REPLACE INTO tree_snapshots(session_id, seq, t_us, walk_us, hwnd, pid, tree_id, complete, error)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?
            .execute(params![
                sid,
                *seq as i64,
                *t_us as i64,
                *walk_us as i64,
                window.hwnd as i64,
                window.pid,
                tree_id,
                complete,
                error
            ])?;
        }
        Record::Focus { seq, is_password } => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO focus_checks(session_id, seq, is_password) VALUES(?1,?2,?3)",
            )?
            .execute(params![sid, *seq as i64, is_password])?;
            hide_password_text(tx, sid, *seq)?;
        }
        Record::Window { t_us, info } => {
            let info = info.as_ref();
            tx.prepare_cached(
                "INSERT INTO windows(session_id, t_us, hwnd, pid, process, title, class, elevated, rect_json)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?
            .execute(params![
                sid,
                *t_us as i64,
                info.map(|i| i.window.hwnd as i64),
                info.map(|i| i.window.pid),
                info.and_then(|i| i.process.clone()),
                info.and_then(|i| i.title.clone()),
                info.and_then(|i| i.class.clone()),
                info.and_then(|i| i.elevated),
                info.and_then(|i| i.rect).map(|r| format!("[{},{},{},{}]", r[0], r[1], r[2], r[3])),
            ])?;
        }
        Record::GapStart { kind, t_us, detail } => {
            tx.prepare_cached(
                "INSERT INTO gaps(session_id, kind, t_start_us, detail) VALUES(?1,?2,?3,?4)",
            )?
            .execute(params![sid, kind, *t_us as i64, detail])?;
        }
        Record::GapEnd { kind, t_us } => {
            tx.prepare_cached(
                "UPDATE gaps SET t_end_us = ?1 WHERE rowid = (
                    SELECT rowid FROM gaps WHERE session_id = ?2 AND kind = ?3 AND t_end_us IS NULL
                    ORDER BY t_start_us DESC LIMIT 1)",
            )?
            .execute(params![*t_us as i64, sid, kind])?;
        }
        Record::VideoStarted {
            stream,
            rect,
            primary,
            capture,
            encoder,
            fps,
            segment_secs,
            command_json,
        } => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO video(session_id, stream, capture, encoder, x, y, width, height, is_primary,
                 fps, segment_secs, command_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?
            .execute(params![
                sid,
                stream,
                capture,
                encoder,
                rect.map(|r| r[0]),
                rect.map(|r| r[1]),
                rect.map(|r| r[2]),
                rect.map(|r| r[3]),
                primary,
                fps,
                segment_secs,
                command_json
            ])?;
        }
        Record::VideoClock {
            stream,
            start_wall_us,
            source,
        } => {
            tx.prepare_cached(
                "UPDATE video SET start_wall_us = ?1, start_source = ?2 WHERE session_id = ?3 AND stream = ?4",
            )?
            .execute(params![*start_wall_us as i64, source, sid, stream])?;
        }
        Record::VideoSegment {
            stream,
            idx,
            file,
            start_s,
            end_s,
        } => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO video_segments(session_id, stream, idx, file, start_s, end_s)
                 VALUES(?1,?2,?3,?4,?5,?6)",
            )?
            .execute(params![sid, stream, idx, file, start_s, end_s])?;
        }
        Record::VideoError { stream, error } => match stream {
            Some(stream) => {
                tx.prepare_cached(
                    "UPDATE video SET error = COALESCE(error || char(10), '') || ?1
                     WHERE session_id = ?2 AND stream = ?3",
                )?
                .execute(params![error, sid, stream])?;
            }
            None => {
                tx.prepare_cached("INSERT OR REPLACE INTO stats(session_id, key, json) VALUES(?1, 'video_error', ?2)")?
                    .execute(params![sid, serde_json::to_string(error)?])?;
            }
        },
        Record::Stat { key, json } => {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO stats(session_id, key, json) VALUES(?1,?2,?3)",
            )?
            .execute(params![sid, key, json])?;
        }
        Record::End { wall_us, reason } => {
            tx.prepare_cached(
                "UPDATE gaps SET t_end_us = (?1 - (SELECT anchor_wall_us FROM sessions WHERE id = ?2))
                 WHERE session_id = ?2 AND t_end_us IS NULL",
            )?
            .execute(params![*wall_us as i64, sid])?;
            tx.prepare_cached(
                "UPDATE sessions SET ended_wall_us = ?1, end_reason = ?2 WHERE id = ?3",
            )?
            .execute(params![*wall_us as i64, reason, sid])?;
        }
    }
    Ok(())
}

/// Clear the text of the typing run anchored at `seq` when its focus check
/// found a password box. Runs on both orders of arrival.
fn hide_password_text(tx: &rusqlite::Transaction<'_>, sid: i64, seq: u64) -> Result<()> {
    tx.prepare_cached(
        "UPDATE actions SET text = NULL, text_hidden = 1
         WHERE session_id = ?1 AND anchor_seq = ?2 AND kind = 'text' AND text IS NOT NULL
           AND EXISTS(SELECT 1 FROM focus_checks f WHERE f.session_id = ?1 AND f.seq = ?2 AND f.is_password = 1)",
    )?
    .execute(params![sid, seq as i64])?;
    Ok(())
}

/// Store a tree once, however often it is seen: identical trees share a row.
fn store_tree(tx: &rusqlite::Transaction<'_>, json: &str) -> Result<i64> {
    let hash = Sha256::digest(json.as_bytes()).to_vec();
    if let Some(id) = tx
        .prepare_cached("SELECT id FROM trees WHERE sha256 = ?1")?
        .query_row(params![hash], |row| row.get(0))
        .optional()?
    {
        return Ok(id);
    }
    let data = zstd::encode_all(json.as_bytes(), 9)?;
    tx.prepare_cached(
        "INSERT INTO trees(sha256, codec, raw_len, data) VALUES(?1, 'zstd', ?2, ?3)",
    )?
    .execute(params![hash, json.len() as i64, data])?;
    Ok(tx.last_insert_rowid())
}

/// Read a stored tree back as JSON text.
pub fn load_tree(conn: &Connection, tree_id: i64) -> Result<String> {
    let (codec, data): (String, Vec<u8>) = conn.query_row(
        "SELECT codec, data FROM trees WHERE id = ?1",
        params![tree_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    anyhow::ensure!(codec == "zstd", "unknown tree codec {codec}");
    Ok(String::from_utf8(zstd::decode_all(data.as_slice())?)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Button, Modifiers, Origin};

    pub(crate) fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::create(
            &dir.path().join("recording.sqlite"),
            &SessionInfo {
                uuid: "test".into(),
                anchor_wall_us: 1_000_000_000,
                elevated: false,
                options_json: "{}".into(),
                screen_json: None,
            },
        )
        .unwrap();
        (dir, store)
    }

    fn text_action(seq: u64, text: Option<&str>) -> Action {
        Action {
            kind: ActionKind::Text {
                text: text.map(str::to_owned),
            },
            t_start_us: 0,
            t_end_us: 10,
            anchor_seq: seq,
            end_seq: seq + 3,
            x: None,
            y: None,
            modifiers: Modifiers::default(),
            window: None,
            origin: Origin::Hardware,
        }
    }

    fn text_of(store: &Store, seq: u64) -> (Option<String>, bool) {
        store
            .connection()
            .query_row(
                "SELECT text, text_hidden FROM actions WHERE anchor_seq = ?1",
                params![seq as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn schema_is_versioned() {
        let (_dir, store) = temp_store();
        let v: String = store
            .connection()
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
        let mode: String = store
            .connection()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn password_box_hides_kept_text_whichever_answer_comes_first() {
        let (_dir, mut store) = temp_store();
        store
            .write(&[
                Record::Action(text_action(1, Some("hunter2"))),
                Record::Focus {
                    seq: 1,
                    is_password: Some(true),
                },
                Record::Focus {
                    seq: 10,
                    is_password: Some(true),
                },
                Record::Action(text_action(10, Some("letmein"))),
                Record::Focus {
                    seq: 20,
                    is_password: Some(false),
                },
                Record::Action(text_action(20, Some("hello"))),
            ])
            .unwrap();
        assert_eq!(text_of(&store, 1), (None, true));
        assert_eq!(text_of(&store, 10), (None, true));
        assert_eq!(text_of(&store, 20), (Some("hello".into()), false));
    }

    #[test]
    fn identical_trees_are_stored_once_and_read_back() {
        let (_dir, mut store) = temp_store();
        let window = WindowRef { hwnd: 7, pid: 9 };
        let tree = |seq| Record::Tree {
            seq,
            t_us: seq,
            walk_us: 5,
            window,
            result: Ok(TreeJson {
                json: r#"{"nodes":[1,2,3]}"#.into(),
                complete: true,
            }),
        };
        store.write(&[tree(1), tree(2)]).unwrap();
        let (trees, snaps): (i64, i64) = store
            .connection()
            .query_row(
                "SELECT (SELECT count(*) FROM trees), (SELECT count(*) FROM tree_snapshots)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((trees, snaps), (1, 2));
        assert_eq!(
            load_tree(store.connection(), 1).unwrap(),
            r#"{"nodes":[1,2,3]}"#
        );
    }

    #[test]
    fn actions_map_to_the_monitor_video_piece_and_offset() {
        let (_dir, mut store) = temp_store();
        let click = |seq: u64, t_us: u64, x: Option<i32>| {
            Record::Action(Action {
                kind: ActionKind::Click {
                    button: Button::Left,
                    click_count: 1,
                },
                t_start_us: t_us,
                t_end_us: t_us,
                anchor_seq: seq,
                end_seq: seq,
                x,
                y: x.map(|_| 10),
                modifiers: Modifiers::default(),
                window: None,
                origin: Origin::Hardware,
            })
        };
        let started = |stream: u32, x: i32, primary: bool| Record::VideoStarted {
            stream,
            rect: Some([x, 0, 1920, 1080]),
            primary,
            capture: "ddagrab".into(),
            encoder: "h264_nvenc".into(),
            fps: 30,
            segment_secs: 60,
            command_json: "[]".into(),
        };
        let segment = |stream: u32, idx: u32, file: &str, start_s: f64| Record::VideoSegment {
            stream,
            idx,
            file: file.into(),
            start_s,
            end_s: start_s + 60.0,
        };
        store
            .write(&[
                // Monitor 1's first frame came 2.5 s after the session anchor,
                // monitor 2's at 3 s.
                started(0, 0, true),
                Record::VideoClock {
                    stream: 0,
                    start_wall_us: 1_002_500_000,
                    source: "t".into(),
                },
                segment(0, 0, "a.mp4", 0.0),
                segment(0, 1, "b.mp4", 60.0),
                started(1, 1920, false),
                Record::VideoClock {
                    stream: 1,
                    start_wall_us: 1_003_000_000,
                    source: "t".into(),
                },
                segment(1, 0, "m2.mp4", 0.0),
                click(1, 12_500_000, Some(100)),
                click(2, 72_500_000, Some(100)),
                click(3, 1_000_000, Some(100)),
                click(4, 13_000_000, Some(2000)),
                click(5, 14_500_000, None),
            ])
            .unwrap();
        let rows: Vec<(i64, i64, String, f64, Option<i64>)> = store
            .connection()
            .prepare("SELECT action_id, stream, file, offset_s, x_in_frame FROM action_video ORDER BY action_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows.len(),
            4,
            "the click before the first frame has no frame: {rows:?}"
        );
        assert_eq!(
            (rows[0].1, rows[0].2.as_str(), rows[0].4),
            (0, "a.mp4", Some(100))
        );
        assert!((rows[0].3 - 10.0).abs() < 1e-9);
        assert_eq!(rows[1].2, "b.mp4");
        assert!((rows[1].3 - 10.0).abs() < 1e-9);
        assert_eq!(
            (rows[2].0, rows[2].1, rows[2].2.as_str(), rows[2].4),
            (4, 1, "m2.mp4", Some(80))
        );
        assert!((rows[2].3 - 10.0).abs() < 1e-9);
        assert_eq!(
            (rows[3].0, rows[3].1),
            (5, 0),
            "a click with no point uses the primary monitor"
        );
    }

    #[test]
    fn a_folder_from_another_schema_is_refused() {
        let (dir, store) = temp_store();
        store
            .connection()
            .execute(
                "UPDATE meta SET value = '1' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        drop(store);
        let error = open(&dir.path().join("recording.sqlite"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("new folder"), "{error}");
    }

    #[test]
    fn open_gaps_close_at_the_end() {
        let (_dir, mut store) = temp_store();
        store
            .write(&[
                Record::GapStart {
                    kind: "elevated_window".into(),
                    t_us: 5,
                    detail: None,
                },
                Record::GapEnd {
                    kind: "elevated_window".into(),
                    t_us: 9,
                },
                Record::GapStart {
                    kind: "input_dropped".into(),
                    t_us: 20,
                    detail: Some("3".into()),
                },
                Record::End {
                    wall_us: 1_000_000_100,
                    reason: "stop".into(),
                },
            ])
            .unwrap();
        let ends: Vec<i64> = store
            .connection()
            .prepare("SELECT t_end_us FROM gaps ORDER BY t_start_us")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ends, [9, 100]);
    }
}
