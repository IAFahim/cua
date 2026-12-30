// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-human-recorder`: record yourself using your own desktop.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use cua_human_recorder::recorder::{Capture, Recorder, RecorderOptions, VideoOptions, STOP_FILE};
use cua_human_recorder::video::Encoder;

const HELP: &str = "\
cua-human-recorder: record yourself using your own desktop (Windows)

USAGE:
  cua-human-recorder record --out DIR [options]   Record until Ctrl+C, `stop`, or --duration
  cua-human-recorder stop   --out DIR             Ask a running recording in DIR to stop
  cua-human-recorder status --out DIR [--session N]
  cua-human-recorder export --out DIR [--session N] [--to DIR]
  cua-human-recorder frame  --out DIR --action ID --png FILE

RECORD OPTIONS:
  --duration T          Stop after T (e.g. 90s, 45m, 1h)
  --keep-text           Keep the characters you type (off by default; password
                        boxes are still hidden when they can be detected)
  --include-injected    Also group input sent by programs, not only by devices
  --no-video            Do not record the screen
  --no-trees            Do not save accessibility trees
  --no-elements         Do not look up the control under each click
  --capture MODE        auto (default): Desktop Duplication, one video per
                        monitor, when ffmpeg has it; gdi: one GDI video
                        of the whole desktop; dda: Desktop Duplication
  --encoder NAME        auto (default: first GPU encoder that works), x264,
                        nvenc, amf or qsv
  --fps N               Video frames per second (default 30)
  --segment-secs N      Length of each video piece (default 60)
  --crf N               Video quality, lower is sharper and bigger (default 23)
  --keyframe-secs N     Seconds between keyframes inside a piece (default 10)
  --move-hz N           Pointer moves kept per second (default 30, 0 = none)

Run it in the desktop session you want to record. To capture input going to
apps running as administrator, run it as administrator too.
";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CUA_RECORDER_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

struct Args(Vec<String>);
impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }
    fn value(&mut self, name: &str) -> Result<Option<String>> {
        match self.0.iter().position(|a| a == name) {
            Some(i) => {
                anyhow::ensure!(i + 1 < self.0.len(), "{name} needs a value");
                let v = self.0.remove(i + 1);
                self.0.remove(i);
                Ok(Some(v))
            }
            None => Ok(None),
        }
    }
    fn number<T: std::str::FromStr>(&mut self, name: &str) -> Result<Option<T>> {
        self.value(name)?
            .map(|v| {
                v.parse::<T>()
                    .map_err(|_| anyhow::anyhow!("{name}: not a number: {v}"))
            })
            .transpose()
    }
    fn done(self) -> Result<()> {
        if let Some(extra) = self.0.first() {
            bail!("unknown argument {extra}\n\n{HELP}");
        }
        Ok(())
    }
}

pub fn parse_duration(text: &str) -> Result<Duration> {
    let (number, unit) = text.split_at(
        text.find(|c: char| !c.is_ascii_digit())
            .unwrap_or(text.len()),
    );
    let n: u64 = number
        .parse()
        .with_context(|| format!("bad duration {text}"))?;
    Ok(Duration::from_secs(match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => bail!("bad duration {text}: use s, m or h"),
    }))
}

fn run(argv: Vec<String>) -> Result<()> {
    let Some((command, rest)) = argv.split_first() else {
        print!("{HELP}");
        return Ok(());
    };
    let mut args = Args(rest.to_vec());
    let out: Option<PathBuf> = args.value("--out")?.map(PathBuf::from);
    match command.as_str() {
        "record" => {
            let out = out.context("--out DIR is required")?;
            let duration = args
                .value("--duration")?
                .map(|d| parse_duration(&d))
                .transpose()?;
            let mut opts = RecorderOptions::new(&out);
            opts.keep_text = args.flag("--keep-text");
            opts.include_injected = args.flag("--include-injected");
            let no_video = args.flag("--no-video");
            opts.trees = !args.flag("--no-trees");
            opts.element_lookups = !args.flag("--no-elements");
            let fps = args.number("--fps")?.unwrap_or(30u32);
            let segment_secs = args.number("--segment-secs")?.unwrap_or(60u32);
            let crf = args.number("--crf")?.unwrap_or(23u32);
            let keyframe_secs = args.number("--keyframe-secs")?.unwrap_or(10u32);
            let capture = match args.value("--capture")?.as_deref() {
                None | Some("auto") => Capture::Auto,
                Some("gdi" | "gdigrab") => Capture::Gdi,
                Some("dda" | "ddagrab") => Capture::Dda,
                Some(other) => bail!("--capture: use auto, gdi or dda, not {other}"),
            };
            let encoder = match args.value("--encoder")?.as_deref() {
                None | Some("auto") => None,
                Some(name) => Some(Encoder::parse(name).with_context(|| {
                    format!("--encoder: use auto, x264, nvenc, amf or qsv, not {name}")
                })?),
            };
            opts.video = (!no_video).then_some(VideoOptions {
                fps,
                segment_secs,
                crf,
                keyframe_secs,
                capture,
                encoder,
                source_override: None,
            });
            if let Some(hz) = args.number::<u64>("--move-hz")? {
                opts.group.move_interval_us = (hz > 0).then(|| 1_000_000 / hz);
            }
            args.done()?;
            record(opts, duration)
        }
        "stop" => {
            let out = out.context("--out DIR is required")?;
            args.done()?;
            std::fs::write(out.join(STOP_FILE), b"stop\n")?;
            eprintln!("asked the recording in {} to stop", out.display());
            Ok(())
        }
        "status" => {
            let out = out.context("--out DIR is required")?;
            let session = args.number("--session")?;
            args.done()?;
            let db = out.join(cua_human_recorder::recorder::DB_FILE);
            let conn = cua_human_recorder::store::open(&db)?;
            let session = match session {
                Some(s) => s,
                None => cua_human_recorder::export::latest_session(&conn)?,
            };
            let summary = cua_human_recorder::recorder::summarize(&db, session)?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(())
        }
        "export" => {
            let out = out.context("--out DIR is required")?;
            let session = args.number("--session")?;
            let to = args
                .value("--to")?
                .map(PathBuf::from)
                .unwrap_or_else(|| out.join("export"));
            args.done()?;
            let (actions, trees) = cua_human_recorder::export::export(&out, session, &to)?;
            println!(
                "wrote {actions} actions and {trees} trees to {}",
                to.display()
            );
            Ok(())
        }
        "frame" => {
            let out = out.context("--out DIR is required")?;
            let action = args
                .number("--action")?
                .context("--action ID is required")?;
            let png = args.value("--png")?.context("--png FILE is required")?;
            args.done()?;
            let path = cua_human_recorder::export::frame(&out, action, png.as_ref())?;
            println!("{}", path.display());
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print!("{HELP}");
            Ok(())
        }
        other => bail!("unknown command {other}\n\n{HELP}"),
    }
}

fn record(opts: RecorderOptions, duration: Option<Duration>) -> Result<()> {
    let Some(platform) = cua_human_recorder::native_platform() else {
        bail!("recording your own input is only built for Windows so far");
    };
    let out = opts.out_dir.clone();
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let interrupted = interrupted.clone();
        ctrlc::set_handler(move || interrupted.store(true, Ordering::Release))
            .context("install the Ctrl+C handler")?;
    }
    let recorder = Recorder::start(platform, opts)?;
    eprintln!(
        "recording session {} into {} (Ctrl+C or `cua-human-recorder stop --out {}` to stop)",
        recorder.session_id(),
        recorder.db_path().display(),
        out.display()
    );
    if let Some(error) = recorder.video_error() {
        eprintln!("warning: recording without video: {error}");
    }
    let started = Instant::now();
    let mut last_note = Instant::now();
    let reason = loop {
        std::thread::sleep(Duration::from_millis(250));
        if interrupted.load(Ordering::Acquire) {
            break "ctrl_c";
        }
        if out.join(STOP_FILE).exists() {
            let _ = std::fs::remove_file(out.join(STOP_FILE));
            break "stop_command";
        }
        if duration.is_some_and(|d| started.elapsed() >= d) {
            break "duration";
        }
        if last_note.elapsed() >= Duration::from_secs(60) {
            last_note = Instant::now();
            eprintln!("still recording: {} min", started.elapsed().as_secs() / 60);
        }
    };
    eprintln!("stopping ({reason})...");
    let summary = recorder.stop(reason)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_in_seconds_minutes_and_hours() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("45m").unwrap(), Duration::from_secs(2700));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("1d").is_err());
    }
}
