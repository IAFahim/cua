# cua-human-recorder

Records a person using their own Windows desktop, with no AI in the loop:
their real mouse and keyboard, the UI Automation control under each click
and its window's accessibility tree, and the whole screen as video, all on
one clock, in one SQLite file plus one-minute MP4 pieces.

Built from two open Cua pull requests, kept in this one crate so a fork
stays easy to rebase (the only change outside it is one line in the
workspace `Cargo.toml`):

| Piece | From |
| --- | --- |
| Desktop-wide `WH_MOUSE_LL` / `WH_KEYBOARD_LL`, device vs driver vs injected input, target window | trycua/cua#8618 |
| Grouping into clicks, drags, scrolls, shortcuts and redacted typing | trycua/cua#7475 |
| ffmpeg capture args and lookup, `ManagedChild`, control-type names, DPI setup | current `main` |
| Hook hand-off, UIA worker and cached tree walk, SQLite, segmented video clock, gaps | new |

The crate uses `cua-driver-core` without its default features and does not
depend on `platform-windows`, so it builds with a plain Visual Studio Build
Tools install. The full driver needs the optional Spectre-mitigated libraries,
because `regorus` asks for them.

## Use

```powershell
cd libs\cua-driver\rust
cargo build --release -p cua-human-recorder
$rec = "target\release\cua-human-recorder.exe"

& $rec record --out C:\rec\day1 --duration 1h      # or Ctrl+C
& $rec stop   --out C:\rec\day1                     # from another terminal
& $rec status --out C:\rec\day1
& $rec export --out C:\rec\day1                     # export\actions.jsonl + export\trees\*.json
& $rec frame  --out C:\rec\day1 --action 12 --png click12.png
```

Options: `--keep-text` (off by default), `--include-injected`, `--no-video`,
`--no-trees`, `--no-elements`, `--capture auto|gdi|dda`,
`--encoder auto|x264|nvenc|amf|qsv`, `--fps 30`, `--segment-secs 60`,
`--crf 23`, `--keyframe-secs 10`, `--move-hz 30`.
Needs `ffmpeg` on PATH for video (`winget install Gyan.FFmpeg`).

Run it in the signed-in desktop session you want to record. Run it as
administrator to also see input going to apps that run as administrator.

## How it works

```
hook thread ──try_send──▶ grouping ──▶ writer (SQLite, WAL, 250 ms batches)
                │           │   ▲             ▲
            dropped →     lookups ─▶ UIA worker (ElementFromPoint, tree walk)
            gap row       (bounded; skipped → gap row)
foreground watcher (250 ms) ─────────────────┤
ffmpeg segment muxer (clock, finished pieces) ┘
```

- The hook callback reads a few cheap values, pushes onto a bounded queue
  and returns. It never asks which window is under the pointer
  (`WindowFromPoint` can wait on a busy app, and every mouse on the desktop
  waits with it); the grouping thread does that for presses and wheel
  turns. The summary reports how long the callbacks took. Windows silently removes a low-level hook that stalls, so
  UI Automation never runs there. If the OS saw input the hooks did not
  (`GetLastInputInfo`), the hooks are reinstalled and a `listener_lost` gap
  is stored.
- On mouse down the worker asks for the control under the point at once
  (before the app reacts), plus the window's tree at most once a second per
  window. The tree is the window's control view, read with UI Automation
  caching (one request where the app allows it), bounded to 5000 nodes,
  depth 25 and two seconds. Identical trees are stored once (SHA-256, zstd).
- Video: by default Desktop Duplication (`ddagrab`), one ffmpeg per
  monitor, converted to NV12 on the GPU and encoded with the first GPU
  encoder that works (NVENC, AMF, Quick Sync), else x264. This avoids the
  whole-desktop GDI copy (`gdigrab`) that stalls the compositor; `gdigrab`
  stays as the fallback (`--capture gdi`). ffmpeg's segment muxer writes
  `video/session_N/stream_M/seg_00000.mp4` ... and lists each finished
  piece. The video's start is ffmpeg's own first
  frame stamp (`gdigrab` and `x11grab` stamp frames with wall-clock time), not
  the launch time, which is what the ~1.5 s offset in trycua/cua#6210 comes
  from. Desktop Duplication stamps from zero, so its graph restamps each
  frame with the wall clock right after the grab (`setpts=RTCTIME`). The
  `action_video` view gives each action's monitor stream, piece, offset and
  position in the frame.

## Privacy

- Typed characters are not kept by default: a typing run is one `text`
  action with no characters and no length, and key rows for character keys
  are not stored at all. Shortcuts (Ctrl+C) and named keys (Enter) are kept.
- With `--keep-text`, a run typed into a password box is still hidden when
  UI Automation reports the box as a password field.
- Tree and element values of text boxes are dropped unless text is kept;
  password values always.
- Window titles and process names are stored.

## Tables

`sessions`, `raw_events`, `actions`, `elements`, `trees`, `tree_snapshots`,
`focus_checks`, `windows`, `gaps`, `video`, `video_segments`, view
`action_video`. Times are microseconds since `sessions.anchor_wall_us`.
Gap kinds: `input_dropped`, `lookups_skipped`, `listener_lost`,
`elevated_window`, `no_foreground_window` (only when no window is in front
for over a second: every switch between apps has a brief moment with none).

## Tested

On Linux: unit tests (grouping, redaction, storage, video list and clock
parsing), the whole recorder on scripted input, segmented video on real
ffmpeg, and a timing test on a real X server: the frame computed for a
screen change lands 3 to 66 ms after it (one or two frames at 30 fps).
Windows code type-checks and links for `x86_64-pc-windows-gnu`.

Not yet run on a real Windows desktop: the hooks, UI Automation, DPI and
video size, elevated windows, the secure desktop, and the CPU and disk cost
of a long run. `scripts/windows-check.ps1` runs those checks and prints a
report.
