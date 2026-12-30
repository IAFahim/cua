// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Measures how far a video frame's computed wall-clock time is from when
//! the screen actually changed, on a real X server grabbed by `x11grab`,
//! which stamps frames from the same wall clock as Windows' `gdigrab`.
//!
//! Needs Xvfb, xsetroot, ffmpeg and ffprobe. Run with:
//! `CUA_RECORDER_X11_TEST=1 cargo test -p cua-human-recorder --test video_clock_x11 -- --nocapture`

use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use cua_human_recorder::store::Record;
use cua_human_recorder::video::{wall_us, Encoder, SegmentedVideo, Source, Stream, VideoConfig};

const W: usize = 160;
const H: usize = 120;

fn red_frame_times(path: &std::path::Path) -> Option<f64> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v",
            "-show_entries",
            "frame=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .ok()?;
    let times: Vec<f64> = String::from_utf8_lossy(&probe.stdout)
        .lines()
        .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .collect();
    let raw = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .ok()?;
    let frame = W * H * 3;
    raw.stdout
        .chunks_exact(frame)
        .enumerate()
        .find_map(|(i, f)| {
            let p = &f[(H / 2 * W + W / 2) * 3..][..3];
            (p[0] > 200 && p[1] < 60 && p[2] < 60).then(|| times[i])
        })
}

#[test]
fn a_frame_lands_within_a_frame_or_two_of_the_screen_change() {
    if std::env::var_os("CUA_RECORDER_X11_TEST").is_none() {
        eprintln!("skipped: set CUA_RECORDER_X11_TEST=1");
        return;
    }
    let number = 100 + std::process::id() % 800;
    let display = &format!(":{number}");
    let mut xvfb = Command::new("Xvfb")
        .args([display.as_str(), "-screen", "0", &format!("{W}x{H}x24")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("Xvfb");
    let socket = std::path::PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
    for _ in 0..50 {
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(200));
    let set = |color: &str| {
        assert!(Command::new("xsetroot")
            .args(["-display", display, "-solid", color])
            .status()
            .unwrap()
            .success())
    };
    set("black");

    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel::<Record>();
    let video = SegmentedVideo::start(
        &VideoConfig {
            dir: dir.path().to_path_buf(),
            stream: Stream {
                index: 0,
                source: Source::Input(
                    [
                        "-f",
                        "x11grab",
                        "-framerate",
                        "30",
                        "-draw_mouse",
                        "0",
                        "-i",
                        display.as_str(),
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                ),
                rect: None,
                primary: true,
            },
            encoder: Encoder::X264,
            fps: 30,
            segment_secs: 1,
            crf: 23,
            keyframe_secs: 10,
            file_prefix: String::new(),
        },
        tx,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(2300));
    let before = wall_us();
    set("red");
    let after = wall_us();
    std::thread::sleep(Duration::from_millis(1500));
    video.stop().unwrap();
    // SIGTERM lets Xvfb remove its lock file.
    let _ = Command::new("kill").arg(xvfb.id().to_string()).status();
    let _ = xvfb.wait();

    let mut start = None;
    let mut segments = Vec::new();
    for record in rx.try_iter() {
        match record {
            Record::VideoClock {
                start_wall_us,
                source,
                ..
            } => {
                assert_eq!(source, "ffmpeg_input_start");
                start = Some(start_wall_us);
            }
            Record::VideoSegment { file, start_s, .. } => segments.push((file, start_s)),
            _ => {}
        }
    }
    let start = start.expect("video clock");
    assert!(segments.len() >= 3, "{segments:?}");
    let (file, seg_start, pts) = segments
        .iter()
        .find_map(|(file, s)| {
            red_frame_times(&dir.path().join(file)).map(|t| (file.clone(), *s, t))
        })
        .expect("a red frame");
    let frame_wall = start as f64 + (seg_start + pts) * 1e6;
    let lag_ms = (frame_wall - after as f64) / 1000.0;
    let lead_ms = (before as f64 - frame_wall) / 1000.0;
    eprintln!(
        "first red frame in {file} at {:.3}s: {lag_ms:.1} ms after the change finished (xsetroot took {:.1} ms)",
        seg_start + pts,
        (after - before) as f64 / 1000.0
    );
    assert!(
        lead_ms < 5.0,
        "frame computed {lead_ms:.1} ms before the screen changed"
    );
    assert!(
        lag_ms < 100.0,
        "frame computed {lag_ms:.1} ms after the screen changed"
    );
}
