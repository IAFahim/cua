// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whole-screen video in short MP4 pieces, placed on the session's clock.
//!
//! This is the driver's own ffmpeg recording (`video_ffmpeg.rs`: `gdigrab`
//! on Windows, `x11grab` on Linux, libx264 `ultrafast`, `q` on stdin to
//! finish), with two changes:
//!
//! 1. ffmpeg's segment muxer cuts the video into pieces (one minute by
//!    default) and lists each finished piece with its start and end time.
//!    A finished piece is a complete MP4 that can be uploaded or read while
//!    the recording goes on, and a crash loses at most the open piece.
//! 2. The video's start is read from ffmpeg itself. `gdigrab` and `x11grab`
//!    stamp each frame with the wall-clock time it was grabbed, and ffmpeg
//!    prints the first stamp as the input's `start:`. That stamp, not the
//!    time ffmpeg was launched, puts frames on the session's clock, which is
//!    what the ~1.5 s offset in trycua/cua#6210 comes from.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use cua_driver_core::process::ManagedChild;

use crate::store::Record;

pub const SEGMENTS_CSV: &str = "segments.csv";

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub dir: PathBuf,
    pub fps: u32,
    pub segment_secs: u32,
    /// x264 quality: lower is sharper and bigger (18 to 30 is sensible).
    pub crf: u32,
    /// Seconds between keyframes inside a piece. Keyframes are most of the
    /// size of a mostly still desktop, so they are spaced out; each piece
    /// still starts on one.
    pub keyframe_secs: u32,
    /// Overrides the ffmpeg input, for tests: `["-f", "lavfi", "-i", ...]`.
    pub input_override: Option<Vec<String>>,
    /// Put before each piece's file name when it is stored, so the database
    /// holds paths relative to the recording folder.
    pub file_prefix: String,
}

/// The ffmpeg input arguments for this OS's desktop.
pub fn desktop_input_args(fps: u32) -> Vec<String> {
    let fps = fps.to_string();
    if cfg!(target_os = "windows") {
        [
            "-f",
            "gdigrab",
            "-framerate",
            &fps,
            "-draw_mouse",
            "1",
            "-i",
            "desktop",
        ]
        .map(str::to_owned)
        .to_vec()
    } else {
        let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0.0".into());
        [
            "-f",
            "x11grab",
            "-framerate",
            &fps,
            "-draw_mouse",
            "1",
            "-i",
            &display,
        ]
        .map(str::to_owned)
        .to_vec()
    }
}

/// The whole ffmpeg argument list, without the program.
pub fn ffmpeg_args(cfg: &VideoConfig) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "info", "-y"]
        .map(str::to_owned)
        .to_vec();
    args.extend(
        cfg.input_override
            .clone()
            .unwrap_or_else(|| desktop_input_args(cfg.fps)),
    );
    let gop = (cfg.fps.max(1) * cfg.keyframe_secs.max(1)).to_string();
    let seg = cfg.segment_secs.max(1).to_string();
    let crf = cfg.crf.to_string();
    let force = format!("expr:gte(t,n_forced*{seg})");
    args.extend(
        [
            // yuv420p needs even sizes; pad rather than crop (as the driver).
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            &crf,
            "-pix_fmt",
            "yuv420p",
            "-g",
            &gop,
            // A keyframe exactly where each piece should start, so pieces
            // are cut on time even with keyframes far apart.
            "-force_key_frames",
            &force,
            "-f",
            "segment",
            "-segment_time",
            &seg,
            "-reset_timestamps",
            "1",
            "-segment_format",
            "mp4",
            "-segment_list",
            SEGMENTS_CSV,
            "-segment_list_type",
            "csv",
            "seg_%05d.mp4",
        ]
        .map(str::to_owned),
    );
    args
}

/// The first input's start time from ffmpeg's log, in microseconds since
/// the Unix epoch: `Duration: N/A, start: 1734789000.123456, bitrate: ...`.
/// `None` for a line without one, or a start that is not a wall-clock time
/// (devices that stamp frames from zero).
pub fn parse_input_start_us(line: &str) -> Option<u64> {
    let rest = line.split("start:").nth(1)?;
    let value = rest.trim_start().split([',', ' ']).next()?;
    let seconds: f64 = value.parse().ok()?;
    // Before 2001 is not a wall-clock stamp.
    (seconds > 978_307_200.0).then(|| (seconds * 1e6).round() as u64)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub idx: u32,
    pub file: String,
    pub start_s: f64,
    pub end_s: f64,
}

/// Segments listed in ffmpeg's CSV segment list: `name,start,end` per line.
pub fn parse_segment_list(text: &str) -> Vec<Segment> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.trim().rsplitn(3, ',');
            let end_s: f64 = parts.next()?.parse().ok()?;
            let start_s: f64 = parts.next()?.parse().ok()?;
            let name = parts.next()?.trim_matches('"');
            let file = Path::new(name).file_name()?.to_str()?.to_owned();
            let idx = file
                .trim_start_matches("seg_")
                .trim_end_matches(".mp4")
                .parse()
                .ok()?;
            Some(Segment {
                idx,
                file,
                start_s,
                end_s,
            })
        })
        .collect()
}

pub struct SegmentedVideo {
    child: ManagedChild,
    stop: Arc<AtomicBool>,
    stderr_thread: Option<std::thread::JoinHandle<Vec<String>>>,
    list_thread: Option<std::thread::JoinHandle<()>>,
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CUA_RECORDER_FFMPEG") {
        return Some(PathBuf::from(path));
    }
    cua_driver_core::video_ffmpeg::find_ffmpeg()
}

impl SegmentedVideo {
    pub fn start(cfg: &VideoConfig, records: Sender<Record>) -> Result<Self> {
        let ffmpeg = find_ffmpeg().context(
            "ffmpeg not found on PATH. Install it with: winget install Gyan.FFmpeg \
             (or set CUA_RECORDER_FFMPEG to its path)",
        )?;
        std::fs::create_dir_all(&cfg.dir)
            .with_context(|| format!("create {}", cfg.dir.display()))?;
        let args = ffmpeg_args(cfg);
        let _ = records.send(Record::VideoStarted {
            fps: cfg.fps,
            segment_secs: cfg.segment_secs,
            command_json: serde_json::to_string(&args)?,
        });

        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args)
            .current_dir(&cfg.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let launched_us = wall_us();
        let mut child = ManagedChild::builder()
            .kill_with_owner()
            .reap_on_drop()
            .spawn(&mut cmd)
            .with_context(|| format!("start {}", ffmpeg.display()))?;

        let stderr = child.take_stderr().context("ffmpeg stderr")?;
        let clock_tx = records.clone();
        let stderr_thread = std::thread::Builder::new()
            .name("cua-recorder-ffmpeg-log".into())
            .spawn(move || {
                let mut tail = Vec::new();
                let mut clock_sent = false;
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !clock_sent {
                        if let Some(start) = parse_input_start_us(&line) {
                            clock_sent = true;
                            let _ = clock_tx.send(Record::VideoClock {
                                start_wall_us: start,
                                source: "ffmpeg_input_start".into(),
                            });
                        }
                    }
                    if tail.len() == 40 {
                        tail.remove(0);
                    }
                    tail.push(line);
                }
                if !clock_sent {
                    // Last resort: when ffmpeg was launched. Off by its start-up time.
                    let _ = clock_tx.send(Record::VideoClock {
                        start_wall_us: launched_us,
                        source: "ffmpeg_launch".into(),
                    });
                }
                tail
            })?;

        let stop = Arc::new(AtomicBool::new(false));
        let list_stop = stop.clone();
        let list_path = cfg.dir.join(SEGMENTS_CSV);
        let prefix = cfg.file_prefix.clone();
        let list_thread = std::thread::Builder::new()
            .name("cua-recorder-segments".into())
            .spawn(move || {
                let mut sent = 0usize;
                loop {
                    let done = list_stop.load(Ordering::Acquire);
                    if let Ok(text) = std::fs::read_to_string(&list_path) {
                        let segments = parse_segment_list(&text);
                        for segment in segments.iter().skip(sent) {
                            let _ = records.send(Record::VideoSegment {
                                idx: segment.idx,
                                file: format!("{prefix}{}", segment.file),
                                start_s: segment.start_s,
                                end_s: segment.end_s,
                            });
                        }
                        sent = sent.max(segments.len());
                    }
                    if done {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;

        // ffmpeg that fails on its input exits at once; say so now.
        let probe_until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < probe_until {
            if let Some(status) = child.try_wait()? {
                stop.store(true, Ordering::Release);
                let tail = stderr_thread.join().unwrap_or_default().join("\n");
                bail!("ffmpeg exited at once ({status}):\n{tail}");
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        Ok(Self {
            child,
            stop,
            stderr_thread: Some(stderr_thread),
            list_thread: Some(list_thread),
        })
    }

    /// Ask ffmpeg to finish the open piece, then wait for the last entry in
    /// the segment list.
    pub fn stop(mut self) -> Result<()> {
        if let Some(mut stdin) = self.child.take_stdin() {
            let _ = stdin.write_all(b"q\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let result = loop {
            match self.child.try_wait()? {
                Some(status) if status.success() => break Ok(()),
                Some(status) => break Err(anyhow::anyhow!("ffmpeg exited with {status}")),
                None if Instant::now() > deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break Err(anyhow::anyhow!("ffmpeg did not finish within 15 s"));
                }
                None => std::thread::sleep(Duration::from_millis(80)),
            }
        };
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.list_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr_thread.take() {
            let tail = thread.join().unwrap_or_default();
            if result.is_err() {
                tracing::warn!("ffmpeg log tail:\n{}", tail.join("\n"));
            }
        }
        result
    }
}

pub fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_wall_clock_start_of_the_grabbed_desktop() {
        let line = "  Duration: N/A, start: 1766323512.345678, bitrate: 1990656 kb/s";
        assert_eq!(parse_input_start_us(line), Some(1_766_323_512_345_678));
        assert_eq!(
            parse_input_start_us("  Duration: 00:00:05.00, start: 0.000000, bitrate: 5 kb/s"),
            None
        );
        assert_eq!(parse_input_start_us("Stream #0:0: Video: bmp"), None);
    }

    #[test]
    fn reads_finished_pieces_from_the_segment_list() {
        let text = "seg_00000.mp4,0.000000,60.033333\nseg_00001.mp4,60.033333,120.000000\nseg_0000";
        assert_eq!(
            parse_segment_list(text),
            vec![
                Segment {
                    idx: 0,
                    file: "seg_00000.mp4".into(),
                    start_s: 0.0,
                    end_s: 60.033333
                },
                Segment {
                    idx: 1,
                    file: "seg_00001.mp4".into(),
                    start_s: 60.033333,
                    end_s: 120.0
                },
            ]
        );
    }

    #[test]
    fn ffmpeg_cuts_pieces_and_lists_them() {
        let args = ffmpeg_args(&VideoConfig {
            dir: "v".into(),
            fps: 30,
            segment_secs: 60,
            crf: 23,
            keyframe_secs: 10,
            input_override: None,
            file_prefix: String::new(),
        });
        let joined = args.join(" ");
        assert!(joined.contains("-f segment -segment_time 60 -reset_timestamps 1"));
        assert!(joined.contains("-segment_list segments.csv -segment_list_type csv seg_%05d.mp4"));
        assert!(
            joined.contains("-loglevel info"),
            "the input's start is logged at info"
        );
        if cfg!(target_os = "windows") {
            assert!(joined.contains("-f gdigrab -framerate 30 -draw_mouse 1 -i desktop"));
        }
    }
}
