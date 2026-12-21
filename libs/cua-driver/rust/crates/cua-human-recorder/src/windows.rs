// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows: desktop-wide low-level hooks, UI Automation lookups, and the
//! foreground window.
//!
//! The hooks are trycua/cua#8618's (`WH_MOUSE_LL` and `WH_KEYBOARD_LL` on a
//! thread of their own; device, driver or injected origin from the injected
//! flag and the driver's `dwExtraInfo` tag; the target window from mouse
//! capture, the point, or wheel routing). Each callback reads a few cheap
//! values, builds a [`RawInput`], pushes it onto a bounded queue without
//! waiting, and passes the input on. Windows silently removes a low-level
//! hook whose callback takes too long (`LowLevelHooksTimeout`, about a
//! second at most), so nothing else may happen here: UI Automation runs on
//! the recorder's worker thread.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;

use serde_json::json;
use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetProcessTimes, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationValuePattern,
    TreeScope, TreeScope_Children, TreeScope_Element, TreeScope_Subtree,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_HelpTextPropertyId, UIA_IsEnabledPropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId, UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_NamePropertyId,
    UIA_SelectionItemIsSelectedPropertyId, UIA_ToggleToggleStatePropertyId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId, UIA_PROPERTY_ID,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForSystem, SetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, GetLastInputInfo, ToUnicodeEx, HKL,
    LASTINPUTINFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetGUIThreadInfo, GetMessageW, GetSystemMetrics, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, PostThreadMessageW, SetWindowsHookExW, SystemParametersInfoW,
    TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, GUITHREADINFO, HC_ACTION,
    HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED,
    MOUSEWHEEL_ROUTING_HYBRID, MOUSEWHEEL_ROUTING_MOUSE_POS, MSG, MSLLHOOKSTRUCT,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SPI_GETMOUSEWHEELROUTING, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_QUIT,
};

use crate::event::{Button, KeyData, Modifiers, Origin, RawInput, RawKind, WindowRef};
use crate::keys;
use crate::platform::{Display, InputHandle, InputSink, Platform, TreeSnapshot, WindowInfo};
use crate::tree::{self, Node};

/// `dwExtraInfo` on the mouse input the driver sends with `SendInput`
/// (trycua/cua#8618), so its own clicks are told apart.
pub const DRIVER_INPUT_TAG: usize = 0x6375_6164;

const WM_KEYDOWN: u32 = 0x0100;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MBUTTONDOWN: u32 = 0x0207;
const WM_MBUTTONUP: u32 = 0x0208;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_XBUTTONDOWN: u32 = 0x020B;
const WM_XBUTTONUP: u32 = 0x020C;
const WM_MOUSEHWHEEL: u32 = 0x020E;

/// Decode a low-level mouse message (from trycua/cua#8618, with the wheel
/// delta kept). `mouse_data` is `MSLLHOOKSTRUCT::mouseData`.
pub fn mouse_kind(message: u32, mouse_data: u32) -> Option<RawKind> {
    let x_button = || match mouse_data >> 16 {
        2 => Button::X2,
        _ => Button::X1,
    };
    let delta = i32::from((mouse_data >> 16) as u16 as i16);
    Some(match message {
        WM_MOUSEMOVE => RawKind::MouseMove,
        WM_LBUTTONDOWN => RawKind::MouseDown(Button::Left),
        WM_LBUTTONUP => RawKind::MouseUp(Button::Left),
        WM_RBUTTONDOWN => RawKind::MouseDown(Button::Right),
        WM_RBUTTONUP => RawKind::MouseUp(Button::Right),
        WM_MBUTTONDOWN => RawKind::MouseDown(Button::Middle),
        WM_MBUTTONUP => RawKind::MouseUp(Button::Middle),
        WM_XBUTTONDOWN => RawKind::MouseDown(x_button()),
        WM_XBUTTONUP => RawKind::MouseUp(x_button()),
        WM_MOUSEWHEEL => RawKind::Wheel {
            delta,
            horizontal: false,
        },
        WM_MOUSEHWHEEL => RawKind::Wheel {
            delta,
            horizontal: true,
        },
        _ => return None,
    })
}

pub fn origin(injected: bool, extra_info: usize) -> Origin {
    match (injected, extra_info) {
        (false, _) => Origin::Hardware,
        (true, DRIVER_INPUT_TAG) => Origin::Driver,
        (true, _) => Origin::Injected,
    }
}

/// Per-monitor DPI awareness for one thread, so its coordinates are physical
/// pixels like the video's (as `platform_windows::dpi` does for the driver).
fn use_physical_pixels_on_this_thread() -> Result<(), String> {
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.0.is_null() {
        return Err(format!(
            "SetThreadDpiAwarenessContext failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

// ── Hooks ────────────────────────────────────────────────────────────────

static SINK: Mutex<Option<InputSink>> = Mutex::new(None);
/// The OS time (`GetTickCount` clock) of the last input a hook saw.
static LAST_HOOK_TICK: AtomicU32 = AtomicU32::new(0);
/// The last `GetLastInputInfo` time already reported as missed.
static LAST_REPORTED_MISS: AtomicU32 = AtomicU32::new(0);

/// Build and hand off one input under a single short lock. The lock is
/// only contended for the moment the listener starts or stops.
fn emit(build: impl FnOnce(u64) -> RawInput) {
    if let Ok(guard) = SINK.lock() {
        if let Some(sink) = guard.as_ref() {
            sink.send(build(sink.now_us()));
        }
    }
}

/// How long the hook callbacks take, excluding passing the input on.
static HOOK_CALLS: AtomicU64 = AtomicU64::new(0);
static HOOK_TOTAL_NS: AtomicU64 = AtomicU64::new(0);
static HOOK_MAX_NS: AtomicU64 = AtomicU64::new(0);
static HOOK_OVER_1MS: AtomicU64 = AtomicU64::new(0);

fn time_hook(started: std::time::Instant) {
    let ns = started.elapsed().as_nanos() as u64;
    HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    HOOK_TOTAL_NS.fetch_add(ns, Ordering::Relaxed);
    HOOK_MAX_NS.fetch_max(ns, Ordering::Relaxed);
    if ns > 1_000_000 {
        HOOK_OVER_1MS.fetch_add(1, Ordering::Relaxed);
    }
}

fn owner(hwnd: HWND) -> Option<WindowRef> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    Some(WindowRef {
        hwnd: hwnd.0 as u64,
        pid,
    })
}

fn wheel_routing() -> u32 {
    let mut routing = MOUSEWHEEL_ROUTING_MOUSE_POS;
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEWHEELROUTING,
            0,
            Some(&mut routing as *mut u32 as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    routing
}

fn is_store_app_window(hwnd: HWND) -> bool {
    let mut class = [0u16; 64];
    let length = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
    matches!(
        String::from_utf16_lossy(&class[..length]).as_str(),
        "ApplicationFrameWindow" | "Windows.UI.Core.CoreWindow"
    )
}

/// The top-level window mouse input goes to (trycua/cua#8618): the one
/// holding mouse capture, as during a drag; else the one under the
/// pointer, except a wheel that Windows routes to the focused window.
fn mouse_target(kind: RawKind, point: POINT) -> HWND {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(0, &mut info) }.is_ok() && !info.hwndCapture.0.is_null() {
        return unsafe { GetAncestor(info.hwndCapture, GA_ROOT) };
    }
    let under = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
    if !matches!(kind, RawKind::Wheel { .. }) {
        return under;
    }
    match wheel_routing() {
        MOUSEWHEEL_ROUTING_MOUSE_POS => under,
        MOUSEWHEEL_ROUTING_HYBRID if is_store_app_window(under) => under,
        _ => unsafe { GetForegroundWindow() },
    }
}

fn key_down_now(vk: u16) -> bool {
    (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000) != 0
}

fn modifiers_now() -> Modifiers {
    let lctrl = key_down_now(keys::VK_LCONTROL);
    let ralt = key_down_now(keys::VK_RMENU);
    Modifiers {
        ctrl: key_down_now(keys::VK_CONTROL),
        alt: key_down_now(keys::VK_MENU),
        shift: key_down_now(keys::VK_SHIFT),
        meta: key_down_now(keys::VK_LWIN) || key_down_now(keys::VK_RWIN),
        altgr: lctrl && ralt,
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let started = std::time::Instant::now();
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if let Some(kind) = mouse_kind(wparam.0 as u32, info.mouseData) {
            LAST_HOOK_TICK.store(info.time, Ordering::Relaxed);
            // No window lookup here: `WindowFromPoint` can wait on the app
            // under the pointer, and the whole desktop's mouse waits with
            // it. The grouping thread fills in the window for presses and
            // wheel turns; moves need none.
            emit(|t_us| RawInput {
                t_us,
                os_time_ms: info.time,
                kind,
                x: info.pt.x,
                y: info.pt.y,
                origin: origin(info.flags & LLMHF_INJECTED != 0, info.dwExtraInfo),
                window: None,
            });
        }
        time_hook(started);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let started = std::time::Instant::now();
    if code == HC_ACTION as i32 {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let down = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
            WM_KEYUP | WM_SYSKEYUP => Some(false),
            _ => None,
        };
        if let Some(down) = down {
            LAST_HOOK_TICK.store(info.time, Ordering::Relaxed);
            // These read state Windows keeps locally; none waits on an app.
            let foreground = unsafe { GetForegroundWindow() };
            let thread = unsafe { GetWindowThreadProcessId(foreground, None) };
            let data = KeyData {
                vk: info.vkCode as u16,
                scan: info.scanCode as u16,
                extended: info.flags.contains(LLKHF_EXTENDED),
                modifiers: modifiers_now(),
                caps_lock: unsafe { GetKeyState(i32::from(keys::VK_CAPITAL)) } & 1 != 0,
                layout: unsafe { GetKeyboardLayout(thread) }.0 as u64,
            };
            let window = owner(foreground);
            emit(|t_us| RawInput {
                t_us,
                os_time_ms: info.time,
                kind: if down {
                    RawKind::KeyDown(data)
                } else {
                    RawKind::KeyUp(data)
                },
                x: 0,
                y: 0,
                origin: origin(info.flags.contains(LLKHF_INJECTED), info.dwExtraInfo),
                window,
            });
        }
        time_hook(started);
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct Hooks {
    thread_id: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl InputHandle for Hooks {
    fn stop(mut self: Box<Self>) {
        self.shutdown();
    }
}

impl Hooks {
    fn shutdown(&mut self) {
        if self.thread_id != 0 {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
            self.thread_id = 0;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Ok(mut sink) = SINK.lock() {
            *sink = None;
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn start_hooks(sink: InputSink) -> anyhow::Result<Box<dyn InputHandle>> {
    *SINK
        .lock()
        .map_err(|_| anyhow::anyhow!("listener state poisoned"))? = Some(sink);
    LAST_HOOK_TICK.store(unsafe { GetTickCount() }, Ordering::Relaxed);
    let (ready, started) = mpsc::channel::<Result<u32, String>>();
    let thread = std::thread::Builder::new()
        .name("cua-recorder-hooks".into())
        .spawn(move || {
            if let Err(error) = use_physical_pixels_on_this_thread() {
                let _ = ready.send(Err(error));
                return;
            }
            let module = unsafe { GetModuleHandleW(None) }
                .ok()
                .map(|m| HINSTANCE(m.0));
            let mouse: HHOOK =
                match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0) } {
                    Ok(hook) => hook,
                    Err(error) => {
                        let _ = ready.send(Err(format!("WH_MOUSE_LL: {error}")));
                        return;
                    }
                };
            let keyboard = match unsafe {
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0)
            } {
                Ok(hook) => hook,
                Err(error) => {
                    let _ = unsafe { UnhookWindowsHookEx(mouse) };
                    let _ = ready.send(Err(format!("WH_KEYBOARD_LL: {error}")));
                    return;
                }
            };
            let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));
            // Low-level hooks are called through this thread's message loop.
            let mut msg = MSG::default();
            unsafe {
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(mouse);
                let _ = UnhookWindowsHookEx(keyboard);
            }
        })?;
    let thread_id = started
        .recv()
        .map_err(|_| anyhow::anyhow!("the hook thread ended before installing the hooks"))?
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(Box::new(Hooks {
        thread_id,
        thread: Some(thread),
    }))
}

// ── Processes and windows ────────────────────────────────────────────────

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn token_elevated(process: HANDLE) -> Option<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
    let token = OwnedHandle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    }
    .ok()?;
    Some(elevation.TokenIsElevated != 0)
}

/// The executable's file name, and whether it runs elevated. A process
/// that can be opened but whose token cannot be read from here almost
/// always runs at a higher integrity level, so it counts as elevated.
fn process_info(pid: u32) -> (Option<String>, Option<bool>) {
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return (None, None);
    };
    let process = OwnedHandle(process);
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let name = unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .ok()
    .map(|_| String::from_utf16_lossy(&buf[..len as usize]))
    .and_then(|path| path.rsplit(['\\', '/']).next().map(str::to_owned));
    let elevated = token_elevated(process.0).or(Some(true));
    (name, elevated)
}

fn window_text(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n]))
}

fn class_name(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n]))
}

fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    let window = owner(hwnd)?;
    let (process, elevated) = process_info(window.pid);
    let mut rect = RECT::default();
    let rect = unsafe { GetWindowRect(hwnd, &mut rect) }
        .ok()
        .map(|_| [rect.left, rect.top, rect.right, rect.bottom]);
    Some(WindowInfo {
        window,
        process,
        title: window_text(hwnd),
        class: class_name(hwnd),
        elevated,
        rect,
    })
}

// ── UI Automation (worker thread only) ──────────────────────────────────

thread_local! {
    static UIA: std::cell::RefCell<Option<IUIAutomation>> = const { std::cell::RefCell::new(None) };
}

fn uia() -> Result<IUIAutomation, String> {
    UIA.with(|cell| {
        if let Some(uia) = cell.borrow().as_ref() {
            return Ok(uia.clone());
        }
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| format!("UI Automation unavailable: {e}"))?;
        // Give up on an app that does not answer, instead of the default
        // tens of seconds, so one hung app cannot stall the recording.
        if let Ok(uia2) = uia.cast::<IUIAutomation2>() {
            let _ = unsafe { uia2.SetConnectionTimeout(1000) };
            let _ = unsafe { uia2.SetTransactionTimeout(1500) };
        }
        *cell.borrow_mut() = Some(uia.clone());
        Ok(uia)
    })
}

fn bstr(value: windows::core::Result<BSTR>) -> Option<String> {
    value.ok().map(|s| s.to_string()).filter(|s| !s.is_empty())
}

fn element_json(e: &IUIAutomationElement, keep_text: bool, with_value: bool) -> serde_json::Value {
    unsafe {
        let control_type =
            tree::control_type_name(e.CurrentControlType().map(|c| c.0).unwrap_or(0));
        let is_password = e.CurrentIsPassword().ok().map(|b| b.as_bool());
        let rect = e
            .CurrentBoundingRectangle()
            .ok()
            .map(|r| [r.left, r.top, r.right, r.bottom]);
        let value = (with_value && tree::keep_value(control_type, is_password, keep_text))
            .then(|| {
                e.GetCurrentPattern(UIA_ValuePatternId)
                    .and_then(|p| p.cast::<IUIAutomationValuePattern>())
                    .and_then(|p| p.CurrentValue())
                    .ok()
                    .map(|v| v.to_string())
            })
            .flatten();
        json!({
            "control_type": control_type,
            "name": bstr(e.CurrentName()),
            "automation_id": bstr(e.CurrentAutomationId()),
            "class_name": bstr(e.CurrentClassName()),
            "framework_id": bstr(e.CurrentFrameworkId()),
            "rect": rect,
            "enabled": e.CurrentIsEnabled().ok().map(|b| b.as_bool()),
            "has_focus": e.CurrentHasKeyboardFocus().ok().map(|b| b.as_bool()),
            "is_password": is_password,
            "value": value,
            "pid": e.CurrentProcessId().ok(),
            "hwnd": e.CurrentNativeWindowHandle().ok().map(|h| h.0 as u64).filter(|h| *h != 0),
        })
    }
}

fn element_at(x: i32, y: i32, keep_text: bool) -> Result<String, String> {
    let uia = uia()?;
    unsafe {
        let hit = uia
            .ElementFromPoint(POINT { x, y })
            .map_err(|e| format!("ElementFromPoint: {e}"))?;
        let mut ancestors = Vec::new();
        if let Ok(walker) = uia.ControlViewWalker() {
            let mut current = hit.clone();
            while ancestors.len() < 8 {
                let Ok(parent) = walker.GetParentElement(&current) else {
                    break;
                };
                ancestors.push(element_json(&parent, keep_text, false));
                current = parent;
            }
        }
        let root = GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT);
        Ok(json!({
            "element": element_json(&hit, keep_text, true),
            "ancestors": ancestors,
            "window": owner(root),
        })
        .to_string())
    }
}

fn focused_is_password() -> Option<bool> {
    let uia = uia().ok()?;
    unsafe {
        uia.GetFocusedElement()
            .ok()?
            .CurrentIsPassword()
            .ok()
            .map(|b| b.as_bool())
    }
}

/// Properties read for every node of a tree, in one cross-process request
/// per window where the app allows it.
const TREE_PROPERTIES: [UIA_PROPERTY_ID; 13] = [
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_HelpTextPropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_IsOffscreenPropertyId,
    UIA_ValueValuePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_IsInvokePatternAvailablePropertyId,
    UIA_IsExpandCollapsePatternAvailablePropertyId,
];

const TREE_MAX_NODES: usize = 5000;
const TREE_MAX_DEPTH: usize = 25;
const TREE_BUDGET: std::time::Duration = std::time::Duration::from_millis(2000);

struct Walk {
    nodes: Vec<Node>,
    deadline: std::time::Instant,
    complete: bool,
    /// The whole subtree came in one request, so children are cached.
    cached_subtree: bool,
    request: windows::Win32::UI::Accessibility::IUIAutomationCacheRequest,
}

fn cached_string(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<String> {
    let v = unsafe { e.GetCachedPropertyValue(id) }.ok()?;
    BSTR::try_from(&v)
        .ok()
        .map(|b| b.to_string())
        .filter(|s| !s.is_empty())
}

fn cached_bool(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<bool> {
    let v = unsafe { e.GetCachedPropertyValue(id) }.ok()?;
    bool::try_from(&v).ok()
}

fn walk_node(walk: &mut Walk, e: &IUIAutomationElement, depth: usize, parent: Option<usize>) {
    if walk.nodes.len() >= TREE_MAX_NODES || std::time::Instant::now() > walk.deadline {
        walk.complete = false;
        return;
    }
    let index = walk.nodes.len();
    let control_type = unsafe { e.CachedControlType() }.map(|c| c.0).unwrap_or(0);
    let rect = unsafe { e.CachedBoundingRectangle() }
        .ok()
        .filter(|r| r.right > r.left && r.bottom > r.top)
        .map(|r| [r.left, r.top, r.right, r.bottom]);
    let toggled = unsafe { e.GetCachedPropertyValue(UIA_ToggleToggleStatePropertyId) }
        .ok()
        .and_then(|v| i32::try_from(&v).ok())
        .map(|state| state == 1);
    let mut actions = Vec::new();
    if cached_bool(e, UIA_IsInvokePatternAvailablePropertyId) == Some(true) {
        actions.push("invoke".to_owned());
    }
    if toggled.is_some() {
        actions.push("toggle".to_owned());
    }
    if cached_bool(e, UIA_IsExpandCollapsePatternAvailablePropertyId) == Some(true) {
        actions.push("expand".to_owned());
    }
    walk.nodes.push(Node {
        element_index: Some(index),
        parent_element_index: parent,
        depth,
        control_type: tree::control_type_name(control_type).to_owned(),
        name: cached_string(e, UIA_NamePropertyId),
        value: cached_string(e, UIA_ValueValuePropertyId),
        automation_id: cached_string(e, UIA_AutomationIdPropertyId),
        help_text: cached_string(e, UIA_HelpTextPropertyId),
        actions,
        enabled: cached_bool(e, UIA_IsEnabledPropertyId),
        selected: cached_bool(e, UIA_SelectionItemIsSelectedPropertyId).or(toggled),
        is_password: cached_bool(e, UIA_IsPasswordPropertyId),
        rect,
        in_web_content: false,
    });
    if depth + 1 > TREE_MAX_DEPTH {
        walk.complete = false;
        return;
    }
    // A subtree fetched in one request carries its children; otherwise ask
    // for each node's children, one request per node.
    let children = if walk.cached_subtree {
        unsafe { e.GetCachedChildren() }
    } else {
        unsafe { e.BuildUpdatedCache(&walk.request) }.and_then(|c| unsafe { c.GetCachedChildren() })
    };
    let Ok(children) = children else {
        return;
    };
    let count = unsafe { children.Length() }.unwrap_or(0);
    for i in 0..count {
        if let Ok(child) = unsafe { children.GetElement(i) } {
            walk_node(walk, &child, depth + 1, Some(index));
        }
    }
}

/// A window's control-view tree, read with UI Automation caching, bounded to
/// 5000 nodes, depth 25 and two seconds. Shaped like the driver's tree.
fn window_tree(window: WindowRef, keep_text: bool) -> Result<TreeSnapshot, String> {
    let uia = uia()?;
    let started = std::time::Instant::now();
    unsafe {
        let root = uia
            .ElementFromHandle(HWND(window.hwnd as *mut _))
            .map_err(|e| format!("ElementFromHandle: {e}"))?;
        let request = uia.CreateCacheRequest().map_err(|e| e.to_string())?;
        for id in TREE_PROPERTIES {
            let _ = request.AddProperty(id);
        }
        if let Ok(condition) = uia.ControlViewCondition() {
            let _ = request.SetTreeFilter(&condition);
        }
        let _ = request.SetTreeScope(TreeScope_Subtree);
        let (top, cached_subtree) = match root.BuildUpdatedCache(&request) {
            Ok(top) => (top, true),
            Err(_) => {
                // Too big or too slow in one go: node by node instead.
                let _ = request.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0));
                (
                    root.BuildUpdatedCache(&request)
                        .map_err(|e| format!("BuildUpdatedCache: {e}"))?,
                    false,
                )
            }
        };
        let mut walk = Walk {
            nodes: Vec::new(),
            deadline: started + TREE_BUDGET,
            complete: true,
            cached_subtree,
            request,
        };
        walk_node(&mut walk, &top, 0, None);
        let info = window_info(HWND(window.hwnd as *mut _));
        let complete = walk.complete;
        Ok(TreeSnapshot {
            json: tree::tree_json(
                walk.nodes,
                complete,
                keep_text,
                serde_json::to_value(info).unwrap_or_default(),
            ),
            complete,
        })
    }
}

// ── Screen ───────────────────────────────────────────────────────────────

unsafe extern "system" fn monitor_proc(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> windows::core::BOOL {
    let list = unsafe { &mut *(data.0 as *mut Vec<serde_json::Value>) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let (mut dx, mut dy) = (0u32, 0u32);
        let dpi = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }
            .ok()
            .map(|_| dx);
        let r = info.rcMonitor;
        list.push(json!({
            "rect": [r.left, r.top, r.right, r.bottom],
            "primary": info.dwFlags & 1 != 0,
            "dpi": dpi,
        }));
    }
    true.into()
}

// ── Displays ──

/// Every monitor attached to the desktop, by DXGI adapter and output index,
/// as ffmpeg's `d3d11va` device and `ddagrab` count them.
fn displays() -> Vec<Display> {
    let mut found = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return found;
    };
    for adapter_index in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        for output_index in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let primary = unsafe { GetMonitorInfoW(desc.Monitor, &mut info) }.as_bool()
                && info.dwFlags & 1 != 0;
            found.push(Display {
                adapter: adapter_index,
                output: output_index,
                rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                primary,
            });
        }
    }
    found
}

// ── Platform ─────────────────────────────────────────────────────────────

pub struct WindowsPlatform;

impl WindowsPlatform {
    pub fn new() -> Self {
        // Physical pixels everywhere, as the driver's own manifest declares.
        let _ = unsafe {
            windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            )
        };
        Self
    }
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl Platform for WindowsPlatform {
    fn start_input(&self, sink: InputSink) -> anyhow::Result<Box<dyn InputHandle>> {
        start_hooks(sink)
    }

    fn element_at(&self, x: i32, y: i32, keep_text: bool) -> Result<String, String> {
        element_at(x, y, keep_text)
    }

    fn window_tree(&self, window: WindowRef, keep_text: bool) -> Result<TreeSnapshot, String> {
        window_tree(window, keep_text)
    }

    fn focused_is_password(&self) -> Option<bool> {
        focused_is_password()
    }

    fn foreground(&self) -> Option<WindowInfo> {
        window_info(unsafe { GetForegroundWindow() })
    }

    fn self_elevated(&self) -> bool {
        token_elevated(unsafe { GetCurrentProcess() }) == Some(true)
    }

    fn screen_json(&self) -> Option<String> {
        let mut monitors: Vec<serde_json::Value> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(monitor_proc),
                LPARAM(&mut monitors as *mut _ as isize),
            );
        }
        let virtual_screen = unsafe {
            [
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ]
        };
        Some(
            json!({
                "virtual_screen": {"x": virtual_screen[0], "y": virtual_screen[1], "width": virtual_screen[2], "height": virtual_screen[3]},
                "monitors": monitors,
                "system_dpi": unsafe { GetDpiForSystem() },
                "coordinates": "physical pixels (per-monitor DPI aware v2)",
            })
            .to_string(),
        )
    }

    fn char_for(&self, key: &KeyData) -> Option<char> {
        let mut state = [0u8; 256];
        if key.modifiers.shift {
            state[keys::VK_SHIFT as usize] = 0x80;
        }
        if key.modifiers.altgr {
            state[keys::VK_CONTROL as usize] = 0x80;
            state[keys::VK_MENU as usize] = 0x80;
        }
        if key.caps_lock {
            state[keys::VK_CAPITAL as usize] = 0x01;
        }
        let mut buf = [0u16; 8];
        // Flag 4: leave the kernel's dead-key state alone.
        let n = unsafe {
            ToUnicodeEx(
                u32::from(key.vk),
                u32::from(key.scan),
                &state,
                &mut buf,
                4,
                Some(HKL(key.layout as *mut _)),
            )
        };
        if n == 1 {
            char::from_u32(u32::from(buf[0])).filter(|c| !c.is_control())
        } else {
            None
        }
    }

    fn resolve_window(&self, input: &mut RawInput) {
        input.window = owner(mouse_target(
            input.kind,
            POINT {
                x: input.x,
                y: input.y,
            },
        ));
    }

    fn listener_stats(&self) -> Option<serde_json::Value> {
        let calls = HOOK_CALLS.load(Ordering::Relaxed);
        Some(json!({
            "callbacks": calls,
            "mean_us": HOOK_TOTAL_NS.load(Ordering::Relaxed) as f64 / calls.max(1) as f64 / 1000.0,
            "max_us": HOOK_MAX_NS.load(Ordering::Relaxed) as f64 / 1000.0,
            "over_1ms": HOOK_OVER_1MS.load(Ordering::Relaxed),
        }))
    }

    fn displays(&self) -> Vec<Display> {
        displays()
    }

    fn process_cpu_seconds(&self, pid: u32) -> Option<f64> {
        let process = OwnedHandle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?,
        );
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        let ticks =
            |t: FILETIME| (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) as f64;
        Some((ticks(kernel) + ticks(user)) / 1e7)
    }

    fn init_worker_thread(&self) {
        let _ = use_physical_pixels_on_this_thread();
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    }

    fn input_missed_since_last_check(&self, _last_hook_us: Option<u64>) -> bool {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
            return false;
        }
        let hook = LAST_HOOK_TICK.load(Ordering::Relaxed);
        let now = unsafe { GetTickCount() };
        // Input the hooks never saw, older than two seconds so a callback
        // still running is not mistaken for a lost hook.
        let missed =
            info.dwTime.wrapping_sub(hook) as i32 > 0 && now.wrapping_sub(info.dwTime) > 2000;
        if !missed || LAST_REPORTED_MISS.load(Ordering::Relaxed) == info.dwTime {
            return false;
        }
        // Input into an elevated window or on the secure desktop never
        // reaches the hooks of a recorder that is not elevated; those are
        // stored as their own gaps, not as a lost listener.
        let foreground = self.foreground();
        let blocked = match foreground {
            None => true,
            Some(info) => info.elevated == Some(true) && !self.self_elevated(),
        };
        LAST_REPORTED_MISS.store(info.dwTime, Ordering::Relaxed);
        !blocked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_messages_decode_with_wheel_delta() {
        assert_eq!(
            mouse_kind(WM_LBUTTONDOWN, 0),
            Some(RawKind::MouseDown(Button::Left))
        );
        assert_eq!(
            mouse_kind(WM_XBUTTONUP, 2 << 16),
            Some(RawKind::MouseUp(Button::X2))
        );
        assert_eq!(
            mouse_kind(WM_MOUSEWHEEL, (-120i16 as u16 as u32) << 16),
            Some(RawKind::Wheel {
                delta: -120,
                horizontal: false
            })
        );
        assert_eq!(mouse_kind(WM_KEYDOWN, 0), None);
    }

    #[test]
    fn only_tagged_injected_input_is_the_drivers() {
        assert_eq!(origin(false, DRIVER_INPUT_TAG), Origin::Hardware);
        assert_eq!(origin(true, DRIVER_INPUT_TAG), Origin::Driver);
        assert_eq!(origin(true, 0), Origin::Injected);
    }
}
