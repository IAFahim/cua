// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Screen video in short MP4 pieces, placed on the session's clock.
//!
//! Two ways to grab the screen, both through ffmpeg:
//!
//! - **Desktop Duplication (`ddagrab`)**, the default on Windows when ffmpeg
//!   has it: one ffmpeg per monitor, frames taken from the compositor on the
//!   GPU and handed to the GPU's encoder (NVENC, AMF or Quick Sync) without
//!   leaving it, or converted and copied down when that does not start.
//!   This does not stall the compositor the way a GDI copy does.
//! - **The driver's own path (`gdigrab`, or `x11grab` on Linux)**: one ffmpeg
//!   copying the whole virtual desktop with GDI, encoded with libx264
//!   `ultrafast`, as `video_ffmpeg.rs` does. The fallback.
//!
//! Each ffmpeg cuts its video into pieces with the segment muxer (one minute
//! by default) and lists each finished piece with its start and end. A
//! finished piece is a complete MP4, and a crash loses at most the open one.
//!
//! The video's start is read from ffmpeg itself, not from when it was
//! launched (that difference is the ~1.5 s offset in trycua/cua#6210):
//! `gdigrab` and `x11grab` stamp frames with wall-clock time and ffmpeg logs
//! the first stamp as the input's `start:`; for `ddagrab`, whose stamps
//! start at zero, the filter graph restamps each frame with the wall clock
//! (`setpts=RTCTIME`) right after the grab and logs the first one with
//! `showinfo`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use cua_driver_core::process::ManagedChild;
use serde::Serialize;

use crate::store::Record;

pub const SEGMENTS_CSV: &str = "segments.csv";

/// What one ffmpeg grabs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// The whole desktop: `gdigrab desktop` on Windows, `x11grab` elsewhere.
    Desktop,
    /// One monitor through Desktop Duplication: DXGI adapter and output
    /// index, and where its frames become what the encoder takes.
    Ddagrab {
        adapter: u32,
        output: u32,
        convert: Convert,
    },
    /// Plain ffmpeg input arguments whose frames carry wall-clock stamps.
    Input(Vec<String>),
    /// A filter-graph source (tests): restamped like `ddagrab`.
    Graph(String),
}

impl Source {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Desktop if cfg!(target_os = "windows") => "gdigrab",
            Self::Desktop => "x11grab",
            Self::Ddagrab { .. } => "ddagrab",
            Self::Input(_) => "input",
            Self::Graph(_) => "graph",
        }
    }
}

/// Where Desktop Duplication's GPU frames are made ready for the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Convert {
    /// Handed to a GPU encoder as they are; the encoder converts them on the
    /// GPU. No copy to the CPU at all.
    ZeroCopy,
    /// Converted to NV12 on the GPU (`scale_d3d11`), then copied down.
    Gpu,
    /// Copied down as BGRA and converted on the CPU.
    Cpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoder {
    X264,
    Nvenc,
    Amf,
    Qsv,
}

impl Encoder {
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::X264 => "libx264",
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "x264" | "libx264" => Self::X264,
            "nvenc" => Self::Nvenc,
            "amf" => Self::Amf,
            "qsv" => Self::Qsv,
            _ => return None,
        })
    }

    /// The pixel format the encoder is fed.
    fn pix_fmt(self) -> &'static str {
        match self {
            Self::X264 => "yuv420p",
            _ => "nv12",
        }
    }

    fn args(self, quality: u32) -> Vec<String> {
        let q = quality.to_string();
        let v: Vec<&str> = match self {
            Self::X264 => vec!["-c:v", "libx264", "-preset", "ultrafast", "-crf", &q],
            Self::Nvenc => vec![
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p2",
                "-rc",
                "vbr",
                "-cq",
                &q,
                "-b:v",
                "0",
            ],
            Self::Amf => vec![
                "-c:v", "h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", &q, "-qp_p", &q,
            ],
            Self::Qsv => vec![
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-global_quality",
                &q,
            ],
        };
        v.into_iter().map(str::to_owned).collect()
    }
}

/// One video stream of a session: what it grabs and where that sits on the
/// virtual desktop.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Stream {
    pub index: u32,
    pub source: Source,
    /// `[x, y, width, height]` on the virtual desktop, physical pixels.
    pub rect: Option<[i32; 4]>,
    pub primary: bool,
}

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub dir: PathBuf,
    pub stream: Stream,
    pub encoder: Encoder,
    pub fps: u32,
    pub segment_secs: u32,
    /// Quality: x264 CRF, or the GPU encoder's equivalent. Lower is sharper.
    pub crf: u32,
    /// Seconds between keyframes inside a piece. Keyframes are most of the
    /// size of a mostly still desktop; each piece still starts on one.
    pub keyframe_secs: u32,
    /// Put before each piece's file name when it is stored, so the database
    /// holds paths relative to the recording folder.
    pub file_prefix: String,
}

/// The ffmpeg input arguments for this OS's whole desktop.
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

/// A filter graph that restamps `head`'s frames with the wall clock right
/// after they are made, logs the first stamp, and hands the rest on as
/// `[out]` starting from zero, through the filters in `tail` (none to hand
/// the frames on as they are).
pub fn clocked_graph(head: &str, tail: &[&str]) -> String {
    let mut out = vec!["setpts=PTS-STARTPTS"];
    out.extend_from_slice(tail);
    format!(
        "{head},settb=1/1000000,setpts=RTCTIME,split[v][i];\
         [i]select=eq(n\\,0),showinfo,nullsink;\
         [v]{}[out]",
        out.join(",")
    )
}

/// The whole ffmpeg argument list, without the program.
pub fn ffmpeg_args(cfg: &VideoConfig) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostats", "-loglevel", "info", "-y"]
        .map(str::to_owned)
        .to_vec();
    let fps = cfg.fps.max(1);
    let pix = cfg.encoder.pix_fmt();
    match &cfg.stream.source {
        Source::Desktop | Source::Input(_) => {
            args.extend(match &cfg.stream.source {
                Source::Input(input) => input.clone(),
                _ => desktop_input_args(fps),
            });
            // yuv420p and nv12 need even sizes; pad rather than crop.
            args.extend([
                "-vf".into(),
                format!("pad=ceil(iw/2)*2:ceil(ih/2)*2,format={pix}"),
            ]);
        }
        Source::Ddagrab {
            adapter,
            output,
            convert,
        } => {
            args.extend([
                "-init_hw_device".into(),
                format!("d3d11va=dda:{adapter}"),
                "-filter_hw_device".into(),
                "dda".into(),
            ]);
            let head = format!("ddagrab=output_idx={output}:framerate={fps}:draw_mouse=1");
            let pix_filter = format!("format={pix}");
            let tail: Vec<&str> = match convert {
                Convert::ZeroCopy => vec![],
                Convert::Gpu if pix == "nv12" => {
                    vec!["scale_d3d11=format=nv12", "hwdownload", "format=nv12"]
                }
                Convert::Gpu => vec![
                    "scale_d3d11=format=nv12",
                    "hwdownload",
                    "format=nv12",
                    &pix_filter,
                ],
                Convert::Cpu => vec!["hwdownload", "format=bgra", &pix_filter],
            };
            args.extend([
                "-filter_complex".into(),
                clocked_graph(&head, &tail),
                "-map".into(),
                "[out]".into(),
            ]);
        }
        Source::Graph(head) => {
            args.extend([
                "-filter_complex".into(),
                clocked_graph(head, &[&format!("format={pix}")]),
                "-map".into(),
                "[out]".into(),
            ]);
        }
    }
    let gop = (fps * cfg.keyframe_secs.max(1)).to_string();
    let seg = cfg.segment_secs.max(1).to_string();
    args.extend(cfg.encoder.args(cfg.crf));
    args.extend(
        [
            "-g",
            &gop,
            // A keyframe exactly where each piece should start, so pieces
            // are cut on time even with keyframes far apart.
            "-force_key_frames",
            &format!("expr:gte(t,n_forced*{seg})"),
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

/// A wall-clock time in seconds from a log line, after `key`, as epoch
/// microseconds. `None` when there is none or it is not a wall-clock time.
fn wall_after(line: &str, key: &str) -> Option<u64> {
    let rest = line.split(key).nth(1)?;
    let value = rest.trim_start().split([',', ' ']).next()?;
    let seconds: f64 = value.parse().ok()?;
    // Before 2001 is not a wall-clock stamp.
    (seconds > 978_307_200.0).then(|| (seconds * 1e6).round() as u64)
}

/// The first input's start from ffmpeg's log:
/// `Duration: N/A, start: 1734789000.123456, bitrate: ...`.
pub fn parse_input_start_us(line: &str) -> Option<u64> {
    wall_after(line, "start:")
}

/// The first restamped frame from `showinfo`. The graph sets the time base
/// to microseconds, so `pts` is the wall clock in microseconds
/// (`pts_time` is printed with too few digits to use):
/// `n:   0 pts:1734789000123456 pts_time:1.73479e+09 ...`.
pub fn parse_showinfo_start_us(line: &str) -> Option<u64> {
    if !line.contains("showinfo") {
        return None;
    }
    let n = line.split(" n:").nth(1)?.split_whitespace().next()?;
    if n != "0" {
        return None;
    }
    let pts: u64 = line
        .split(" pts:")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    // Before 2001 is not a wall-clock stamp.
    (pts > 978_307_200_000_000).then_some(pts)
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

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CUA_RECORDER_FFMPEG") {
        return Some(PathBuf::from(path));
    }
    cua_driver_core::recording::video::ffmpeg::find_ffmpeg()
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
}

/// Whether ffmpeg has a filter (`ddagrab`, `scale_d3d11`).
pub fn has_filter(ffmpeg: &Path, name: &str) -> bool {
    quiet(Command::new(ffmpeg).args(["-hide_banner", "-filters"]))
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(name))
        })
        .unwrap_or(false)
}

/// Whether an encoder really works here: listed is not enough, since NVENC
/// is built into ffmpeg whether or not an NVIDIA GPU is present.
pub fn encoder_works(ffmpeg: &Path, encoder: Encoder) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=black:s=256x256:d=0.2",
        "-frames:v",
        "2",
    ])
    .args(["-pix_fmt", encoder.pix_fmt()])
    .args(encoder.args(23))
    .args(["-f", "null", "-"]);
    quiet(&mut cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The best encoder that works: NVENC, AMF, Quick Sync, then x264.
pub fn pick_encoder(ffmpeg: &Path) -> Encoder {
    [Encoder::Nvenc, Encoder::Amf, Encoder::Qsv]
        .into_iter()
        .find(|e| encoder_works(ffmpeg, *e))
        .unwrap_or(Encoder::X264)
}

pub struct SegmentedVideo {
    child: ManagedChild,
    stop: Arc<AtomicBool>,
    stderr_thread: Option<std::thread::JoinHandle<Vec<String>>>,
    list_thread: Option<std::thread::JoinHandle<()>>,
    pid: u32,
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
        let stream = cfg.stream.index;
        let _ = records.send(Record::VideoStarted {
            stream,
            rect: cfg.stream.rect,
            primary: cfg.stream.primary,
            capture: cfg.stream.source.name().into(),
            encoder: cfg.encoder.ffmpeg_name().into(),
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
        let pid = child.id();

        let stderr = child.take_stderr().context("ffmpeg stderr")?;
        let clock_tx = records.clone();
        let restamped = matches!(cfg.stream.source, Source::Ddagrab { .. } | Source::Graph(_));
        let stderr_thread = std::thread::Builder::new()
            .name(format!("cua-recorder-ffmpeg-log-{stream}"))
            .spawn(move || {
                let mut tail = Vec::new();
                let mut clock_sent = false;
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if !clock_sent {
                        let found = if restamped {
                            parse_showinfo_start_us(&line)
                                .map(|t| (t, "ffmpeg_first_frame_rtctime"))
                        } else {
                            parse_input_start_us(&line).map(|t| (t, "ffmpeg_input_start"))
                        };
                        if let Some((start, source)) = found {
                            clock_sent = true;
                            let _ = clock_tx.send(Record::VideoClock {
                                stream,
                                start_wall_us: start,
                                source: source.into(),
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
                        stream,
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
            .name(format!("cua-recorder-segments-{stream}"))
            .spawn(move || {
                let mut sent = 0usize;
                loop {
                    let done = list_stop.load(Ordering::Acquire);
                    if let Ok(text) = std::fs::read_to_string(&list_path) {
                        let segments = parse_segment_list(&text);
                        for segment in segments.iter().skip(sent) {
                            let _ = records.send(Record::VideoSegment {
                                stream,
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
        let probe_until = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < probe_until {
            if let Some(status) = child.try_wait()? {
                stop.store(true, Ordering::Release);
                let _ = list_thread.join();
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
            pid,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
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

    fn cfg(source: Source, encoder: Encoder) -> VideoConfig {
        VideoConfig {
            dir: "v".into(),
            stream: Stream {
                index: 0,
                source,
                rect: None,
                primary: true,
            },
            encoder,
            fps: 30,
            segment_secs: 60,
            crf: 23,
            keyframe_secs: 10,
            file_prefix: String::new(),
        }
    }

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
    fn reads_the_first_restamped_frame_from_showinfo() {
        let line = "[Parsed_showinfo_6 @ 000001] n:   0 pts:1766323512345678 pts_time:1766323512.345678 duration:33333";
        assert_eq!(parse_showinfo_start_us(line), Some(1_766_323_512_345_678));
        assert_eq!(
            parse_showinfo_start_us("[Parsed_showinfo_6 @ 1] n: 0 pts:0 pts_time:0"),
            None
        );
        assert_eq!(parse_showinfo_start_us("pts_time:1766323512.3"), None);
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
    fn gdi_capture_cuts_pieces_and_lists_them() {
        let joined = ffmpeg_args(&cfg(Source::Desktop, Encoder::X264)).join(" ");
        assert!(joined.contains("-f segment -segment_time 60 -reset_timestamps 1"));
        assert!(joined.contains("-segment_list segments.csv -segment_list_type csv seg_%05d.mp4"));
        assert!(
            joined.contains("-loglevel info"),
            "the input's start is logged at info"
        );
        assert!(joined.contains("-c:v libx264 -preset ultrafast -crf 23 -g 300 -force_key_frames expr:gte(t,n_forced*60)"));
        assert!(joined.contains("format=yuv420p"));
        if cfg!(target_os = "windows") {
            assert!(joined.contains("-f gdigrab -framerate 30 -draw_mouse 1 -i desktop"));
        }
    }

    #[test]
    fn desktop_duplication_grabs_one_monitor_on_its_adapter_and_restamps_it() {
        let dda = |convert| Source::Ddagrab {
            adapter: 1,
            output: 0,
            convert,
        };
        let graph = |args: Vec<String>| {
            args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1].clone()
        };
        let args = ffmpeg_args(&cfg(dda(Convert::ZeroCopy), Encoder::Nvenc));
        let joined = args.join(" ");
        assert!(joined.contains("-init_hw_device d3d11va=dda:1 -filter_hw_device dda"));
        assert!(joined.contains("-map [out] -c:v h264_nvenc"));
        // The graph run 7's probe on an RTX 3060 showed working.
        assert_eq!(
            graph(args),
            "ddagrab=output_idx=0:framerate=30:draw_mouse=1,settb=1/1000000,setpts=RTCTIME,split[v][i];\
             [i]select=eq(n\\,0),showinfo,nullsink;[v]setpts=PTS-STARTPTS[out]"
        );
        assert!(
            graph(ffmpeg_args(&cfg(dda(Convert::Gpu), Encoder::Nvenc))).ends_with(
                "[v]setpts=PTS-STARTPTS,scale_d3d11=format=nv12,hwdownload,format=nv12[out]"
            )
        );
        assert!(graph(ffmpeg_args(&cfg(dda(Convert::Cpu), Encoder::X264)))
            .ends_with("[v]setpts=PTS-STARTPTS,hwdownload,format=bgra,format=yuv420p[out]"));
    }
}
