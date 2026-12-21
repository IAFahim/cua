# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
#
# Builds and checks cua-human-recorder on a real, signed-in Windows desktop,
# then prints a Markdown report to paste into the GitHub issue that asked
# for the run.
#
#   powershell -ExecutionPolicy Bypass -File libs\cua-driver\rust\crates\cua-human-recorder\scripts\windows-check.ps1 [-Run N] [-Mode auto|human] [-Seconds 45]
#
# The report is also saved as $Out\report.md (default %TEMP%\cua-recorder-check\report.md),
# whether the run passes or fails. Post it as-is: it starts with the
# <!-- windows-result: N --> marker when -Run N is given.
#
# auto:  drives Notepad with injected input (SendInput) while recording with
#        --include-injected. Checks the whole pipeline; it cannot prove that
#        real device input is seen, because injected input is marked as such.
# human: records for -Seconds while a person uses the PC. Proves real input.
# status: records nothing; reports the summary (with its gaps) of the last
#         recording left in -Out by an earlier run.
#
# Needs: Rust (rustup, MSVC toolchain), ffmpeg and ffprobe on PATH, and an
# interactive desktop session (not a service, not a locked screen).

param(
    [int] $Run = 0,
    [ValidateSet("auto", "human", "status")] [string] $Mode = "auto",
    [int] $Seconds = 45,
    # Screen capture: auto (Desktop Duplication when available), gdi or dda.
    [ValidateSet("auto", "gdi", "dda")] [string] $Capture = "auto",
    # Record twice, with GDI capture and then with -Capture, to compare.
    [switch] $Compare,
    [string] $Out = "$env:TEMP\cua-recorder-check"
)

$ErrorActionPreference = "Continue"
$root = Resolve-Path "$PSScriptRoot\..\..\.."   # libs\cua-driver\rust
$report = New-Object System.Collections.Generic.List[string]
function Note($line) { $report.Add($line); Write-Host $line }
# Run a native command and capture stdout and stderr as plain text, without
# PowerShell turning stderr lines into error records.
function Native($command) {
    $text = cmd /c "$command 2>&1" | Out-String
    return @{ Text = $text; Ok = ($LASTEXITCODE -eq 0) }
}
function Finish($code) {
    New-Item -ItemType Directory -Force $Out | Out-Null
    # UTF-8 without a byte-order mark, so the comment starts with the marker.
    [System.IO.File]::WriteAllText("$Out\report.md", ($report -join "`n"), (New-Object System.Text.UTF8Encoding($false)))
    Write-Host "Report saved to $Out\report.md"
    exit $code
}
function Block($title, $text) { Note "<details><summary>$title</summary>`n`n``````text`n$text`n```````n</details>`n" }

# The workspace's cua-driver crate depends on two crates in libs\cua, and
# Cargo loads every member's dependencies even to build one crate. A sparse
# checkout of libs\cua-driver alone cannot build, so add libs\cua to it.
$top = (git -C $root rev-parse --show-toplevel) 2>$null
if ($top -and -not (Test-Path (Join-Path $top "libs\cua\crates\cua-telemetry\Cargo.toml"))) {
    if ((git -C $top config --get core.sparseCheckout) -eq "true") {
        git -C $top sparse-checkout add libs/cua 2>&1 | Out-Null
        Write-Host "Added libs/cua to the sparse checkout"
    }
}

$commit = (git -C $root rev-parse --short HEAD) 2>$null
if ($Run -gt 0) { Note "<!-- windows-result: $Run -->" }
Note "## cua-human-recorder Windows check ($Mode)"
Note ""
Note "- Commit: $commit"
Note "- Windows: $((Get-CimInstance Win32_OperatingSystem).Caption) $([Environment]::OSVersion.Version)"
Note "- Elevated: $(([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))"
Note "- Session: $([System.Diagnostics.Process]::GetCurrentProcess().SessionId), interactive: $([Environment]::UserInteractive)"
Note "- ffmpeg: $((Get-Command ffmpeg -ErrorAction SilentlyContinue).Source)"
Note ""

Push-Location $root
$build = Native "cargo build --release -p cua-human-recorder"
Note "- Build: $(if ($build.Ok) { 'PASS' } else { 'FAIL' })"
if (-not $build.Ok) {
    Block "build output (tail)" ($build.Text.Substring([Math]::Max(0, $build.Text.Length - 6000)))
    Pop-Location
    Finish 1
}

$tests = Native "cargo test -p cua-human-recorder"
Note "- Tests: $(if ($tests.Ok) { 'PASS' } else { 'FAIL' })"
Block "test summary" (($tests.Text -split "`n" | Select-String "test result|FAILED|panicked|error\[|error:") -join "`n")
Pop-Location

$exe = Join-Path $root "target\release\cua-human-recorder.exe"
if ($Mode -eq "status") {
    $status = & $exe status --out $Out | Out-String
    Block "summary of the last recording in $Out" $status
    Note ""
    Note "Report ends."
    Finish 0
}
Remove-Item -Recurse -Force $Out -ErrorAction SilentlyContinue
function RecordOnce($Cap, $Dir) {
    $recArgs = @("record", "--out", $Dir, "--duration", "$($Seconds)s", "--capture", $Cap)
    if ($Mode -eq "auto") { $recArgs += "--include-injected" }
    $log = Join-Path $env:TEMP "cua-recorder-check.log"
    $proc = Start-Process -FilePath $exe -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput "$log.out" -RedirectStandardError $log
    # Hold the handle now, or ExitCode and CPU time read as empty after exit.
    $null = $proc.Handle
    Start-Sleep -Seconds 3

    if ($Mode -eq "auto") {
        if (-not ("In" -as [type])) { Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class In {
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, int data, UIntPtr extra);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr extra);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  public static void Click(int x, int y) { SetCursorPos(x, y); mouse_event(2,0,0,0,UIntPtr.Zero); mouse_event(4,0,0,0,UIntPtr.Zero); }
  public static void Key(byte vk) { keybd_event(vk,0,0,UIntPtr.Zero); keybd_event(vk,0,2,UIntPtr.Zero); }
  public static void Wheel(int d) { mouse_event(0x800,0,0,d,UIntPtr.Zero); }
  public static void Move(int dx, int dy) { mouse_event(1,dx,dy,0,UIntPtr.Zero); }
  // Returns the slowest single move, in ms: how long Windows held up
  // handing one pointer move on (hooks included), the stutter a person feels.
  public static double Drag(int x, int y, int dx, int steps) {
    SetCursorPos(x, y); mouse_event(2,0,0,0,UIntPtr.Zero);
    double worst = 0;
    var sw = new System.Diagnostics.Stopwatch();
    for (int i = 0; i < steps; i++) {
      sw.Restart(); mouse_event(1,dx,0,0,UIntPtr.Zero); sw.Stop();
      worst = Math.Max(worst, sw.Elapsed.TotalMilliseconds);
      System.Threading.Thread.Sleep(8);
    }
    mouse_event(4,0,0,0,UIntPtr.Zero);
    return worst;
  }
}
"@ }
        $notepad = Start-Process notepad -PassThru
        Start-Sleep -Seconds 3
        $win = Get-Process | Where-Object { $_.MainWindowTitle -match "Notepad|Editor|Bloc" -and $_.MainWindowHandle -ne 0 } | Select-Object -First 1
        if ($win) {
            $r = New-Object In+RECT
            [In]::GetWindowRect($win.MainWindowHandle, [ref]$r) | Out-Null
            [In]::SetForegroundWindow($win.MainWindowHandle) | Out-Null
            $cx = [int](($r.L + $r.R) / 2); $cy = [int](($r.T + $r.B) / 2)
            Start-Sleep -Milliseconds 500
            [In]::Click($cx, $cy); Start-Sleep -Milliseconds 700
            foreach ($vk in 0x48, 0x45, 0x4C, 0x4C, 0x4F) { [In]::Key([byte]$vk); Start-Sleep -Milliseconds 80 }
            Start-Sleep -Seconds 2
            [In]::Key(0x0D); Start-Sleep -Milliseconds 500
            [In]::Wheel(-120); [In]::Wheel(-120); Start-Sleep -Milliseconds 500
            [In]::Click($cx + 40, $cy + 20); Start-Sleep -Milliseconds 120; [In]::Click($cx + 40, $cy + 20)
            # Drag the window by its title bar to the right and back, about 2 s
            # of 125 Hz pointer moves each way, like a person moving a window.
            $w1 = [In]::Drag($cx, $r.T + 15, 6, 250); Start-Sleep -Milliseconds 300
            $w2 = [In]::Drag($cx + 1500, $r.T + 15, -6, 250)
            Note "- Drove Notepad at ($cx, $cy): click, typed 5 letters, Enter, 2 wheel notches, double click, two window drags of 250 moves (slowest single move: $([Math]::Round([Math]::Max($w1, $w2), 2)) ms)"
        } else {
            Note "- Could not find the Notepad window; no input was sent"
        }
        Start-Sleep -Seconds 2
        Get-Process | Where-Object { $_.MainWindowTitle -match "Notepad|Editor|Bloc" } | Stop-Process -Force -ErrorAction SilentlyContinue
    } else {
        Note "- Waiting $Seconds s for a person to use the PC"
    }

    $proc.WaitForExit(($Seconds + 30) * 1000) | Out-Null
    if (-not $proc.HasExited) { & $exe stop --out $Dir; $proc.WaitForExit(30000) | Out-Null }
    Note "- Capture: $Cap"
    Note "- Recorder exit code: $($proc.ExitCode)"
    Note "- Recorder CPU time: $([Math]::Round($proc.TotalProcessorTime.TotalSeconds, 1)) s over about $Seconds s"

    $summary = Get-Content "$log.out" -Raw -ErrorAction SilentlyContinue
    Block "summary" $summary
    Block "recorder log (tail)" ((Get-Content $log -Tail 40 -ErrorAction SilentlyContinue) -join "`n")

    & $exe export --out $Dir | Out-Null
    $actions = Get-Content "$Dir\export\actions.jsonl" -ErrorAction SilentlyContinue
    Block "first 25 actions" (($actions | Select-Object -First 25) -join "`n")

    $db = "$Dir\recording.sqlite"
    $segs = Get-ChildItem "$Dir\video" -Recurse -Filter *.mp4 -ErrorAction SilentlyContinue
    $size = ($segs | Measure-Object Length -Sum).Sum
    Note "- Database: $([Math]::Round((Get-Item $db).Length / 1KB)) KB, video: $($segs.Count) pieces, $([Math]::Round($size / 1MB, 1)) MB"
    if ($segs) {
        $probe = ($segs | Group-Object DirectoryName | ForEach-Object {
            $f = $_.Group[0].FullName
            "$($_.Name | Split-Path -Leaf): " + ((ffprobe -v error -select_streams v -show_entries stream=codec_name,width,height,r_frame_rate:format=duration -of csv=p=0 $f 2>&1) -join " ")
        }) -join "`n"
        Block "first piece of each video stream (codec, size, rate, seconds)" $probe
    }
    $first = $actions | Select-Object -First 1 | ConvertFrom-Json -ErrorAction SilentlyContinue
    if ($first -and $first.video) {
        $png = "$Dir\first-action.png"
        & $exe frame --out $Dir --action $first.id --png $png | Out-Null
        Note "- Frame for the first action: $(if (Test-Path $png) { 'cut OK' } else { 'FAILED' })"
    }
}

if ($Compare) {
    Note ""
    Note "### Run A: GDI capture"
    RecordOnce "gdi" "$Out\gdi"
    Note ""
    Note "### Run B: $Capture capture"
    RecordOnce $Capture "$Out\$Capture"
} else {
    RecordOnce $Capture $Out
}
Note ""
Note "Report ends."
Finish 0
