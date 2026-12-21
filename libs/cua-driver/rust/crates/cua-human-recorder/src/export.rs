// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading a recording back: one JSON line per action with its element,
//! tree and video position, and single frames cut from the video.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::store;

pub fn latest_session(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT max(id) FROM sessions", [], |r| {
        r.get::<_, Option<i64>>(0)
    })?
    .context("this recording has no sessions")
}

/// Every action of a session, in order, as JSON values.
pub fn actions(conn: &Connection, session: i64) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.kind, a.t_start_us, a.t_end_us, s.anchor_wall_us, a.origin, a.button,
                a.x, a.y, a.x2, a.y2, a.dx, a.dy, a.click_count, a.key, a.vk, a.repeat,
                a.modifiers, a.text, a.text_hidden, a.hwnd, a.pid,
                e.json, e.error, t.tree_id, v.file, v.offset_s, a.anchor_seq,
                v.stream, v.x_in_frame, v.y_in_frame
         FROM actions a
         JOIN sessions s ON s.id = a.session_id
         LEFT JOIN elements e ON e.session_id = a.session_id AND e.seq = a.anchor_seq
         LEFT JOIN tree_snapshots t ON t.session_id = a.session_id AND t.seq = a.anchor_seq
         LEFT JOIN action_video v ON v.action_id = a.id
         WHERE a.session_id = ?1
         ORDER BY a.t_start_us, a.id",
    )?;
    let rows = stmt.query_map(params![session], |r| {
        let element: Option<String> = r.get(22)?;
        let anchor: i64 = r.get(4)?;
        let start: i64 = r.get(2)?;
        Ok(json!({
            "id": r.get::<_, i64>(0)?,
            "kind": r.get::<_, String>(1)?,
            "t_start_us": start,
            "t_end_us": r.get::<_, i64>(3)?,
            "wall_us": anchor + start,
            "origin": r.get::<_, String>(5)?,
            "button": r.get::<_, Option<String>>(6)?,
            "x": r.get::<_, Option<i64>>(7)?,
            "y": r.get::<_, Option<i64>>(8)?,
            "x2": r.get::<_, Option<i64>>(9)?,
            "y2": r.get::<_, Option<i64>>(10)?,
            "dx": r.get::<_, Option<f64>>(11)?,
            "dy": r.get::<_, Option<f64>>(12)?,
            "click_count": r.get::<_, Option<i64>>(13)?,
            "key": r.get::<_, Option<String>>(14)?,
            "vk": r.get::<_, Option<i64>>(15)?,
            "repeat": r.get::<_, Option<i64>>(16)?,
            "modifiers": crate::event::Modifiers::from_bits(r.get(17)?),
            "text": r.get::<_, Option<String>>(18)?,
            "text_hidden": r.get::<_, bool>(19)?,
            "window": {"hwnd": r.get::<_, Option<i64>>(20)?, "pid": r.get::<_, Option<i64>>(21)?},
            "element": element.and_then(|e| serde_json::from_str::<Value>(&e).ok()),
            "element_error": r.get::<_, Option<String>>(23)?,
            "tree_id": r.get::<_, Option<i64>>(24)?,
            "video": r.get::<_, Option<String>>(25)?.map(|file| json!({
                "file": file,
                "offset_s": r.get::<_, Option<f64>>(26).ok().flatten(),
                "stream": r.get::<_, Option<i64>>(28).ok().flatten(),
                "x": r.get::<_, Option<i64>>(29).ok().flatten(),
                "y": r.get::<_, Option<i64>>(30).ok().flatten(),
            })),
            "seq": r.get::<_, i64>(27)?,
        }))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Write `actions.jsonl` and `trees/<id>.json` for one session.
pub fn export(dir: &Path, session: Option<i64>, out: &Path) -> Result<(usize, usize)> {
    let conn = store::open(&dir.join(crate::recorder::DB_FILE))?;
    let session = match session {
        Some(id) => id,
        None => latest_session(&conn)?,
    };
    std::fs::create_dir_all(out.join("trees"))?;
    let actions = actions(&conn, session)?;
    let mut file = std::io::BufWriter::new(std::fs::File::create(out.join("actions.jsonl"))?);
    for action in &actions {
        serde_json::to_writer(&mut file, action)?;
        file.write_all(b"\n")?;
    }
    file.flush()?;
    let tree_ids: Vec<i64> = conn
        .prepare(
            "SELECT DISTINCT tree_id FROM tree_snapshots WHERE session_id = ?1 AND tree_id IS NOT NULL",
        )?
        .query_map(params![session], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in &tree_ids {
        std::fs::write(
            out.join("trees").join(format!("{id}.json")),
            store::load_tree(&conn, *id)?,
        )?;
    }
    Ok((actions.len(), tree_ids.len()))
}

/// Cut the frame shown when an action started out of the video, as PNG.
pub fn frame(dir: &Path, action_id: i64, png: &Path) -> Result<PathBuf> {
    let conn = store::open(&dir.join(crate::recorder::DB_FILE))?;
    let Some((file, offset)) = conn
        .query_row(
            "SELECT file, offset_s FROM action_video WHERE action_id = ?1 LIMIT 1",
            params![action_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)),
        )
        .optional()?
    else {
        bail!("action {action_id} has no video frame (no video, or the piece is not finished yet)");
    };
    let ffmpeg = crate::video::find_ffmpeg().context("ffmpeg not found")?;
    let status = std::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-ss"])
        .arg(format!("{:.3}", offset.max(0.0)))
        .arg("-i")
        .arg(dir.join(&file))
        .args(["-frames:v", "1"])
        .arg(png)
        .status()?;
    anyhow::ensure!(
        status.success(),
        "ffmpeg could not cut the frame ({status})"
    );
    Ok(png.to_path_buf())
}
