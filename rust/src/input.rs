//! Native Win32 SendInput executor, IME-proof clipboard paste, physical-input handoff,
//! cursor-restore session guard, AI click-ripple overlay, and global F9 / Double-Esc hook.
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::capture::{primary_screen_bounds, virtual_screen_bounds};
use crate::json::Json;
use crate::win32::*;

const INJECT_MARKER: usize = 0x4450_5253; // "DPRS"

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    Manual,
    EmergencyKey,
    UserMouseHandoff,
}

static HOOK_PAUSED: AtomicBool = AtomicBool::new(false);
static PAUSE_EPOCH: AtomicU64 = AtomicU64::new(0);
static LAST_PAUSE_REASON: AtomicU8 = AtomicU8::new(0);
static HOOK_READY: AtomicBool = AtomicBool::new(false);
static LAST_EXTERNAL_HWND: AtomicIsize = AtomicIsize::new(0);
static ENUM_PICK: AtomicIsize = AtomicIsize::new(0);
static AGENT_ACTING: AtomicBool = AtomicBool::new(false);
static LAST_USER_MOUSE_MS: AtomicU64 = AtomicU64::new(0);
static AI_HELD_MOUSE_BUTTONS: AtomicU32 = AtomicU32::new(0);
static SESSION_DEPTH: AtomicUsize = AtomicUsize::new(0);
static SESSION_STATE: Mutex<SessionCursorState> = Mutex::new(SessionCursorState::new());

const AI_BTN_LEFT: u32 = 1 << 0;
const AI_BTN_RIGHT: u32 = 1 << 1;
const AI_BTN_MIDDLE: u32 = 1 << 2;

const PAUSE_MESSAGE: UINT = WM_APP + 0x145;
const OVERLAY_PULSE_MESSAGE: UINT = WM_APP + 0x146;

#[derive(Clone, Copy, Debug)]
struct SessionCursorState {
    saved_cursor: Option<POINT>,
    had_pointer: bool,
    restore_on_drop: bool,
}

impl SessionCursorState {
    const fn new() -> Self {
        Self {
            saved_cursor: None,
            had_pointer: false,
            restore_on_drop: false,
        }
    }
}

pub fn is_paused() -> bool {
    HOOK_PAUSED.load(Ordering::Acquire)
}

pub fn pause_epoch() -> u64 {
    PAUSE_EPOCH.load(Ordering::SeqCst)
}

pub fn last_pause_reason() -> PauseReason {
    match LAST_PAUSE_REASON.load(Ordering::Acquire) {
        1 => PauseReason::EmergencyKey,
        2 => PauseReason::UserMouseHandoff,
        _ => PauseReason::Manual,
    }
}

pub fn set_paused(val: bool) {
    if val {
        LAST_PAUSE_REASON.store(0, Ordering::Release);
        PAUSE_EPOCH.fetch_add(1, Ordering::SeqCst);
    } else {
        LAST_PAUSE_REASON.store(0, Ordering::Release);
    }
    HOOK_PAUSED.store(val, Ordering::Release);
}

// Tests using the real process-wide pause flag must include their background work
// in the same scope. Never reset the monotonic pause epoch.
#[cfg(test)]
pub(crate) fn isolated_pause_state() -> impl Drop {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct Scope { _guard: std::sync::MutexGuard<'static, ()> }
    impl Drop for Scope {
        fn drop(&mut self) {
            set_paused(false);
        }
    }
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    set_paused(false);
    Scope { _guard: guard }
}

unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if n > 0 {
        from_wide(&buf[..n as usize])
    } else {
        String::new()
    }
}

fn skip_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "ApplicationManager_ImmersiveShellWindow"
            | "Windows.UI.Core.CoreWindow"
            | "ForegroundStaging"
            | "MultitaskingViewFrame"
    )
}

unsafe fn window_process_id(hwnd: HWND) -> DWORD {
    let mut pid: DWORD = 0;
    if !hwnd.is_null() {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    pid
}

pub unsafe fn is_own_window(hwnd: HWND) -> bool {
    !hwnd.is_null() && window_process_id(hwnd) == std::process::id()
}

/// Remember the last external foreground window (called from the UI focus timer).
pub fn note_foreground(hwnd_raw: isize) {
    let hwnd = hwnd_raw as HWND;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        if is_own_window(hwnd) {
            return;
        }
        if skip_class(&class_name(hwnd)) {
            return;
        }
        LAST_EXTERNAL_HWND.store(hwnd_raw, Ordering::Relaxed);
    }
}

unsafe extern "system" fn enum_pick_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    if IsWindowVisible(hwnd) == 0 || is_own_window(hwnd) {
        return 1;
    }
    if skip_class(&class_name(hwnd)) {
        return 1;
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if ex & WS_EX_TOOLWINDOW != 0 {
        return 1;
    }
    if GetWindowTextLengthW(hwnd) <= 0 {
        return 1;
    }
    ENUM_PICK.store(hwnd as isize, Ordering::Relaxed);
    0
}

/// Z-order fallback: the first visible, titled, non-tool top-level window (the app right behind us).
unsafe fn pick_fallback_foreground() -> HWND {
    ENUM_PICK.store(0, Ordering::Relaxed);
    let _ = EnumWindows(Some(enum_pick_proc), 0);
    ENUM_PICK.load(Ordering::Relaxed) as HWND
}

/// Switch the foreground window back to the last external window (or a Z-order fallback)
/// when DeskPilot itself still owns the foreground. Returns true when the foreground is external.
pub unsafe fn restore_last_external() -> bool {
    if !is_own_window(GetForegroundWindow()) {
        return true;
    }
    let mut target = LAST_EXTERNAL_HWND.load(Ordering::Relaxed) as HWND;
    if target.is_null() || IsWindow(target) == 0 || is_own_window(target) {
        target = pick_fallback_foreground();
    }
    if !target.is_null() {
        LAST_EXTERNAL_HWND.store(target as isize, Ordering::Relaxed);
        let _ = SetForegroundWindow(target);
        thread::sleep(Duration::from_millis(20));
        if !is_own_window(GetForegroundWindow()) {
            return true;
        }
    }
    let fb = pick_fallback_foreground();
    if !fb.is_null() && fb != target {
        let _ = SetForegroundWindow(fb);
        thread::sleep(Duration::from_millis(20));
        if !is_own_window(GetForegroundWindow()) {
            LAST_EXTERNAL_HWND.store(fb as isize, Ordering::Relaxed);
            return true;
        }
    }
    false
}

#[derive(Default)]
struct EscapeState {
    down: bool,
    last: Option<DWORD>,
}

impl EscapeState {
    fn press(&mut self, down: bool, time: DWORD) -> bool {
        let first_down = down && !self.down;
        self.down = down;
        if !first_down {
            return false;
        }
        if self.last.is_some_and(|t| time.wrapping_sub(t) <= 450) {
            self.last = None;
            return true;
        }
        self.last = Some(time);
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandoffDecision {
    Ignore,
    UserActive,
    Takeover,
}

#[derive(Default)]
struct MouseHandoffTracker {
    active_anchor: Option<(i32, i32, DWORD)>,
    idle_last: Option<(i32, i32)>,
}

impl MouseHandoffTracker {
    const TAKEOVER_DIST_SQ: i64 = 32 * 32;
    const IDLE_MOVE_DIST_SQ: i64 = 8 * 8;
    const ANCHOR_WINDOW_MS: DWORD = 350;

    fn on_physical_event(
        &mut self,
        msg: UINT,
        x: i32,
        y: i32,
        time: DWORD,
        agent_acting: bool,
        over_own_window: bool,
    ) -> HandoffDecision {
        if over_own_window {
            self.active_anchor = None;
            return HandoffDecision::Ignore;
        }
        if matches!(
            msg,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_MOUSEWHEEL
        ) {
            self.active_anchor = None;
            self.idle_last = Some((x, y));
            return if agent_acting {
                HandoffDecision::Takeover
            } else {
                HandoffDecision::UserActive
            };
        }
        if msg == WM_MOUSEMOVE {
            if agent_acting {
                match self.active_anchor {
                    Some((ax, ay, at)) if time.wrapping_sub(at) <= Self::ANCHOR_WINDOW_MS => {
                        let dx = (x - ax) as i64;
                        let dy = (y - ay) as i64;
                        if dx * dx + dy * dy >= Self::TAKEOVER_DIST_SQ {
                            self.active_anchor = None;
                            self.idle_last = Some((x, y));
                            return HandoffDecision::Takeover;
                        }
                        return HandoffDecision::UserActive;
                    }
                    _ => {
                        self.active_anchor = Some((x, y, time));
                        return HandoffDecision::UserActive;
                    }
                }
            } else {
                self.active_anchor = None;
                let moved = match self.idle_last {
                    Some((lx, ly)) => {
                        let dx = (x - lx) as i64;
                        let dy = (y - ly) as i64;
                        dx * dx + dy * dy >= Self::IDLE_MOVE_DIST_SQ
                    }
                    None => true,
                };
                if moved {
                    self.idle_last = Some((x, y));
                    return HandoffDecision::UserActive;
                }
            }
        }
        HandoffDecision::Ignore
    }
}

thread_local! {
    static ESCAPE: RefCell<EscapeState> = RefCell::new(EscapeState::default());
    static MOUSE_HANDOFF: RefCell<MouseHandoffTracker> = RefCell::new(MouseHandoffTracker::default());
}

unsafe fn is_point_over_own_window(pt: POINT) -> bool {
    let w = WindowFromPoint(pt);
    if w.is_null() {
        return false;
    }
    let root = GetAncestor(w, GA_ROOT);
    is_own_window(if root.is_null() { w } else { root })
}

unsafe extern "system" fn ll_keyboard_proc(code: INT, msg: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(data as *const KBDLLHOOKSTRUCT);
        if kb.dwExtraInfo != INJECT_MARKER && kb.flags & LLKHF_INJECTED == 0 {
            let down = matches!(msg as UINT, WM_KEYDOWN | WM_SYSKEYDOWN);
            let stop = (down && kb.vkCode == 0x78)
                || (kb.vkCode == 0x1B && ESCAPE.with(|s| s.borrow_mut().press(down, kb.time)));
            if stop {
                LAST_PAUSE_REASON.store(1, Ordering::Release);
                PAUSE_EPOCH.fetch_add(1, Ordering::SeqCst);
                if !HOOK_PAUSED.swap(true, Ordering::AcqRel) {
                    PostThreadMessageW(GetCurrentThreadId(), PAUSE_MESSAGE, 0, 0);
                }
            }
        }
    }
    CallNextHookEx(ptr::null_mut(), code, msg, data)
}

unsafe extern "system" fn ll_mouse_proc(code: INT, msg: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 {
        let ms = &*(data as *const MSLLHOOKSTRUCT);
        if ms.dwExtraInfo != INJECT_MARKER && (ms.flags & LLMHF_INJECTED) == 0 {
            let acting = AGENT_ACTING.load(Ordering::Acquire);
            let over_own = is_point_over_own_window(ms.pt);
            let decision = MOUSE_HANDOFF.with(|t| {
                t.borrow_mut().on_physical_event(
                    msg as UINT,
                    ms.pt.x,
                    ms.pt.y,
                    ms.time,
                    acting,
                    over_own,
                )
            });
            match decision {
                HandoffDecision::Ignore => {}
                HandoffDecision::UserActive => {
                    LAST_USER_MOUSE_MS.store(qpc_ms() as u64, Ordering::Relaxed);
                }
                HandoffDecision::Takeover => {
                    LAST_USER_MOUSE_MS.store(qpc_ms() as u64, Ordering::Relaxed);
                    LAST_PAUSE_REASON.store(2, Ordering::Release);
                    PAUSE_EPOCH.fetch_add(1, Ordering::SeqCst);
                    if !HOOK_PAUSED.swap(true, Ordering::AcqRel) {
                        PostThreadMessageW(GetCurrentThreadId(), PAUSE_MESSAGE, 0, 0);
                    }
                }
            }
        }
    }
    CallNextHookEx(ptr::null_mut(), code, msg, data)
}

pub fn start_emergency_hook(on_pause: Arc<dyn Fn() + Send + Sync>) {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || unsafe {
        let module = GetModuleHandleW(ptr::null());
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), module, 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(ll_mouse_proc), module, 0);
        let ready = !keyboard.is_null();
        HOOK_READY.store(ready, Ordering::Release);
        let _ = tx.send(());
        if ready {
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                if msg.message == PAUSE_MESSAGE {
                    release_all_modifiers();
                    let notify = Arc::clone(&on_pause);
                    thread::spawn(move || notify());
                } else {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        HOOK_READY.store(false, Ordering::Release);
        set_paused(true);
        if !mouse.is_null() {
            UnhookWindowsHookEx(mouse);
        }
        if !keyboard.is_null() {
            UnhookWindowsHookEx(keyboard);
        }
    });
    let _ = rx.recv_timeout(Duration::from_secs(2));
}

fn mouse_input(flags: DWORD, dx: LONG, dy: LONG, data: DWORD) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        u: INPUT_UNION {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MARKER,
            },
        },
    }
}

fn key_input(vk: WORD, up: bool, unicode_unit: WORD) -> INPUT {
    let mut flags: DWORD = if vk == 0 {
        KEYEVENTF_UNICODE
    } else if matches!(vk, 33..=40 | 45 | 46 | 91 | 92) {
        KEYEVENTF_EXTENDEDKEY
    } else {
        0
    };
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    let scan = if vk == 0 {
        unicode_unit
    } else if unicode_unit != 0 {
        unicode_unit
    } else {
        unsafe { (MapVirtualKeyW(vk as UINT, 0) & 0xFFFF) as WORD }
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        u: INPUT_UNION {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: INJECT_MARKER,
            },
        },
    }
}

fn vk_for_name(name: &str) -> Option<WORD> {
    if name.len() == 1 {
        let ch = name.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            return Some(ch as WORD);
        }
    }
    match name {
        "ctrl" | "control" => Some(0x11),
        "shift" => Some(0x10),
        "alt" => Some(0x12),
        "win" | "meta" | "super" => Some(0x5B),
        "enter" | "return" => Some(0x0D),
        "tab" => Some(0x09),
        "space" => Some(0x20),
        "esc" | "escape" => Some(0x1B),
        "backspace" | "bksp" => Some(0x08),
        "delete" | "del" => Some(0x2E),
        "insert" | "ins" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "left" => Some(0x25),
        "up" => Some(0x26),
        "right" => Some(0x27),
        "down" => Some(0x28),
        "f1" => Some(0x70),
        "f2" => Some(0x71),
        "f3" => Some(0x72),
        "f4" => Some(0x73),
        "f5" => Some(0x74),
        "f6" => Some(0x75),
        "f7" => Some(0x76),
        "f8" => Some(0x77),
        "f9" => Some(0x78),
        "f10" => Some(0x79),
        "f11" => Some(0x7A),
        "f12" => Some(0x7B),
        "numpad0" | "kp_0" | "kp0" | "num0" | "num_0" => Some(0x60),
        "numpad1" | "kp_1" | "kp1" | "num1" | "num_1" => Some(0x61),
        "numpad2" | "kp_2" | "kp2" | "num2" | "num_2" => Some(0x62),
        "numpad3" | "kp_3" | "kp3" | "num3" | "num_3" => Some(0x63),
        "numpad4" | "kp_4" | "kp4" | "num4" | "num_4" => Some(0x64),
        "numpad5" | "kp_5" | "kp5" | "num5" | "num_5" => Some(0x65),
        "numpad6" | "kp_6" | "kp6" | "num6" | "num_6" => Some(0x66),
        "numpad7" | "kp_7" | "kp7" | "num7" | "num_7" => Some(0x67),
        "numpad8" | "kp_8" | "kp8" | "num8" | "num_8" => Some(0x68),
        "numpad9" | "kp_9" | "kp9" | "num9" | "num_9" => Some(0x69),
        "numpad*" | "numpadmultiply" | "kp_multiply" | "num*" => Some(0x6A),
        "numpad+" | "numpadadd" | "kp_add" | "num+" => Some(0x6B),
        "numpad-" | "numpadsubtract" | "kp_subtract" | "num-" => Some(0x6D),
        "numpad." | "numpaddecimal" | "kp_decimal" | "num." | "numpad_period" | "kp_period" => Some(0x6E),
        "numpad/" | "numpaddivide" | "kp_divide" | "num/" => Some(0x6F),
        "-" | "minus" => Some(0xBD),
        "=" | "equal" => Some(0xBB),
        "." | "period" => Some(0xBE),
        "," | "comma" => Some(0xBC),
        "/" | "slash" => Some(0xBF),
        ";" | "semicolon" => Some(0xBA),
        "'" | "quote" => Some(0xDE),
        "[" | "bracketleft" => Some(0xDB),
        "]" | "bracketright" => Some(0xDD),
        "\\" | "backslash" => Some(0xDC),
        "`" | "grave" => Some(0xC0),
        _ => None,
    }
}

fn parse_chord(keys: &Json) -> Result<Vec<WORD>, String> {
    let mut codes = Vec::new();
    let mut add = |name: &str| -> Result<(), String> {
        let name = name.trim().to_ascii_lowercase();
        let vk = vk_for_name(&name).ok_or_else(|| format!("Unsupported key: {name:?}"))?;
        if codes.contains(&vk) {
            return Err("Duplicate key in chord".into());
        }
        if codes
            .last()
            .is_some_and(|&v| !matches!(v, 0x10..=0x12 | 0x5B))
        {
            return Err(
                "Only modifiers may precede the main key; use separate actions for a sequence"
                    .into(),
            );
        }
        codes.push(vk);
        Ok(())
    };
    match keys {
        Json::Str(s) => {
            for name in s.split('+') {
                add(name)?;
            }
        }
        Json::Arr(parts) if !parts.is_empty() => {
            for part in parts {
                add(part.as_str().ok_or("Each key must be a string")?)?;
            }
        }
        _ => return Err("Expected 'ctrl+l' or ['ctrl','l']".into()),
    }
    Ok(codes)
}

enum Action<'a> {
    Key(Vec<WORD>),
    Text(&'a str),
    Wait(f64),
    Pointer(&'static str, f64, f64, Pointer),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragButton {
    Left,
    Right,
    Middle,
}

enum Pointer {
    Move,
    Click { right: bool, double: bool },
    Scroll(i32),
    Drag(f64, f64, DragButton),
}

fn coordinate(value: Option<&Json>, field: &str) -> Result<f64, String> {
    value
        .and_then(Json::as_f64)
        .filter(|v| (0.0..=1000.0).contains(v))
        .ok_or_else(|| format!("{field} must be a number in 0..1000"))
}

fn parse_action(action: &Json) -> Result<Action<'_>, String> {
    let kind = ["kind", "action", "type", "op"]
        .into_iter()
        .find_map(|k| action.get(k))
        .and_then(Json::as_str)
        .ok_or("Action missing 'kind'")?
        .trim()
        .to_ascii_lowercase();
    let (label, op) = match kind.as_str() {
        "key" | "keys" | "press" | "hotkey" => {
            let keys = action
                .get("keys")
                .or_else(|| action.get("key"))
                .ok_or("key action missing 'keys'")?;
            return Ok(Action::Key(parse_chord(keys)?));
        }
        "type" | "input" | "write" => {
            let text = action
                .get("text")
                .and_then(Json::as_str)
                .ok_or("type action requires 'text'")?;
            if text.contains('\0') {
                return Err("Text cannot contain NUL".into());
            }
            return Ok(Action::Text(text));
        }
        "wait" | "sleep" => {
            let seconds = match action.get("seconds").or_else(|| action.get("duration")) {
                None => 0.3,
                Some(s) => s
                    .as_f64()
                    .filter(|v| (0.0..=5.0).contains(v))
                    .ok_or("wait.seconds must be 0..5 seconds")?,
            };
            return Ok(Action::Wait(seconds));
        }
        "move" => ("move", Pointer::Move),
        "click" => (
            "click",
            Pointer::Click {
                right: false,
                double: false,
            },
        ),
        "rclick" | "right_click" => (
            "right_click",
            Pointer::Click {
                right: true,
                double: false,
            },
        ),
        "dclick" | "double_click" => (
            "double_click",
            Pointer::Click {
                right: false,
                double: true,
            },
        ),
        "scroll" => {
            let delta = match action.get("delta") {
                None => -3,
                Some(d) => d
                    .as_f64()
                    .filter(|v| v.fract() == 0.0 && (-10.0..=10.0).contains(v))
                    .ok_or("scroll.delta must be an integer in -10..10")?
                    as i32,
            };
            ("scroll", Pointer::Scroll(delta))
        }
        "drag" => {
            let x2 = coordinate(action.get("x2").or_else(|| action.get("to_x")), "x2")?;
            let y2 = coordinate(action.get("y2").or_else(|| action.get("to_y")), "y2")?;
            let btn = match action
                .get("button")
                .and_then(Json::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("right") => DragButton::Right,
                Some("middle") | Some("mid") => DragButton::Middle,
                _ => DragButton::Left,
            };
            ("drag", Pointer::Drag(x2, y2, btn))
        }
        _ => return Err(format!("Unknown action kind: {kind}")),
    };
    Ok(Action::Pointer(
        label,
        coordinate(action.get("x"), "x")?,
        coordinate(action.get("y"), "y")?,
        op,
    ))
}

fn dispatch(events: &[INPUT]) -> usize {
    unsafe {
        SendInput(
            events.len() as UINT,
            events.as_ptr(),
            std::mem::size_of::<INPUT>() as INT,
        ) as usize
    }
}

fn release_inputs(events: &[INPUT]) -> Result<(), String> {
    let count = dispatch(events);
    if count < events.len() && dispatch(&events[count..]) != events.len() - count {
        set_paused(true);
        return Err("输入释放未确认，已暂停。请检查按键和鼠标按钮。".into());
    }
    Ok(())
}

fn pending_releases(len: usize, sent: usize, chord: bool) -> Option<std::ops::Range<usize>> {
    if sent == 0 || sent >= len {
        None
    } else if chord {
        Some(sent.max(len - sent)..len)
    } else if sent % 2 == 1 {
        Some(sent..sent + 1)
    } else {
        None
    }
}

// Each packet is a chord (downs followed by matching ups in reverse),
// a single mouse click, or Unicode down/up pairs. Never resend a prefix.
fn send_packet(events: &[INPUT], chord: bool) -> Result<(), String> {
    let sent = dispatch(events);
    if sent != events.len() {
        if let Some(release) = pending_releases(events.len(), sent, chord) {
            release_inputs(&events[release])?;
        }
        return Err(format!("SendInput incomplete ({sent}/{})", events.len()));
    }
    Ok(())
}

/// Safety guard: release any stuck modifier keys (Ctrl/Alt/Shift/Win) and any AI-held mouse buttons.
pub fn release_all_modifiers() {
    const MODS: [WORD; 11] = [
        0x11, 0xA2, 0xA3, // Ctrl, LCtrl, RCtrl
        0x12, 0xA4, 0xA5, // Alt, LAlt, RAlt
        0x10, 0xA0, 0xA1, // Shift, LShift, RShift
        0x5B, 0x5C,       // LWin, RWin
    ];
    let mut ups = Vec::new();
    unsafe {
        for &vk in &MODS {
            if (GetAsyncKeyState(vk as INT) as u16 & 0x8000) != 0 {
                ups.push(key_input(vk, true, 0));
            }
        }
    }
    let held_btns = AI_HELD_MOUSE_BUTTONS.swap(0, Ordering::AcqRel);
    if held_btns & AI_BTN_LEFT != 0 {
        ups.push(mouse_input(MOUSEEVENTF_LEFTUP, 0, 0, 0));
    }
    if held_btns & AI_BTN_RIGHT != 0 {
        ups.push(mouse_input(MOUSEEVENTF_RIGHTUP, 0, 0, 0));
    }
    if held_btns & AI_BTN_MIDDLE != 0 {
        ups.push(mouse_input(MOUSEEVENTF_MIDDLEUP, 0, 0, 0));
    }
    if !ups.is_empty() {
        let _ = dispatch(&ups);
    }
}

fn send_chord(codes: &[WORD]) -> Result<(), String> {
    if codes.is_empty() {
        return Ok(());
    }
    if codes.len() == 1 {
        let vk = codes[0];
        let down = send_packet(&[key_input(vk, false, 0)], false);
        if down.is_err() {
            release_all_modifiers();
            return down;
        }
        thread::sleep(Duration::from_millis(8));
        let up = release_inputs(&[key_input(vk, true, 0)]);
        if up.is_err() {
            release_all_modifiers();
        }
        return up;
    }
    // Hold modifiers briefly before main key so 3D/game/Electron apps reliably see modifier state.
    let (mods, main_slice) = codes.split_at(codes.len() - 1);
    let main_vk = main_slice[0];
    let mut mod_downs = Vec::with_capacity(mods.len());
    for &vk in mods {
        mod_downs.push(key_input(vk, false, 0));
    }
    let mut mod_ups = Vec::with_capacity(mods.len());
    for &vk in mods.iter().rev() {
        mod_ups.push(key_input(vk, true, 0));
    }
    if let Err(e) = send_packet(&mod_downs, false) {
        release_all_modifiers();
        return Err(e);
    }
    thread::sleep(Duration::from_millis(12));
    let main_res = (|| -> Result<(), String> {
        send_packet(&[key_input(main_vk, false, 0)], false)?;
        thread::sleep(Duration::from_millis(10));
        release_inputs(&[key_input(main_vk, true, 0)])
    })();
    thread::sleep(Duration::from_millis(8));
    let up_res = release_inputs(&mod_ups);
    if main_res.is_err() || up_res.is_err() {
        release_all_modifiers();
    }
    main_res.and(up_res)
}

/// Fast-path vertical scroll directly to the foreground external window (<5ms).
pub fn fastpath_scroll(delta: i32) -> Result<(), String> {
    if is_paused() {
        return Err("已暂停输入".into());
    }
    unsafe {
        restore_last_external();
    }
    send_packet(&[mouse_input(MOUSEEVENTF_WHEEL, 0, 0, delta as DWORD)], false)
}

/// Fast-path hotkey chord directly to the foreground external window (<5ms).
pub fn fastpath_hotkey(keys: &str) -> Result<(), String> {
    if is_paused() {
        return Err("已暂停输入".into());
    }
    let codes = parse_chord(&Json::Str(keys.to_string()))?;
    unsafe {
        restore_last_external();
    }
    send_chord(&codes)
}

// Keep a clipboard handle only while copying. Do not replace images, files
// or rich clipboard formats, or overwrite a clipboard changed by the user.
struct ClipboardOwner(HWND);
impl ClipboardOwner {
    fn new() -> Option<Self> {
        let class = to_wide("STATIC");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                (-3isize) as HWND,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null_mut(),
            )
        };
        if hwnd.is_null() {
            None
        } else {
            Some(Self(hwnd))
        }
    }
}
impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

struct Clipboard;
impl Clipboard {
    fn open(owner: &ClipboardOwner) -> Option<Self> {
        if unsafe { OpenClipboard(owner.0) } != 0 {
            Some(Self)
        } else {
            None
        }
    }
    fn plain_text(&self) -> Option<Vec<u16>> {
        unsafe {
            let mut format = EnumClipboardFormats(0);
            if format == 0 {
                return Some(Vec::new());
            }
            while format != 0 {
                if !matches!(format, 1 | 7 | CF_UNICODETEXT | 16) {
                    return None;
                }
                format = EnumClipboardFormats(format);
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let len = GlobalSize(handle) / 2;
            if len == 0 || len > 1_000_000 {
                return None;
            }
            let data = GlobalLock(handle) as *const u16;
            if data.is_null() {
                return None;
            }
            let wide = std::slice::from_raw_parts(data, len);
            let saved = wide
                .iter()
                .position(|c| *c == 0)
                .map(|n| wide[..=n].to_vec());
            GlobalUnlock(handle);
            saved
        }
    }
    fn replace(&self, wide: &[u16]) -> bool {
        unsafe {
            if wide.is_empty() {
                return EmptyClipboard() != 0;
            }
            let h = GlobalAlloc(GMEM_MOVEABLE, std::mem::size_of_val(wide));
            if h.is_null() {
                return false;
            }
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                GlobalFree(h);
                return false;
            }
            ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            GlobalUnlock(h);
            if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT, h).is_null() {
                GlobalFree(h);
                return false;
            }
            true
        }
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe {
            CloseClipboard();
        }
    }
}

fn paste_via_clipboard(text: &str) -> Result<bool, String> {
    let wide = to_wide(text);
    let Some(owner) = ClipboardOwner::new() else {
        return Ok(false);
    };
    let Some(cb) = Clipboard::open(&owner) else {
        return Ok(false);
    };
    let Some(saved) = cb.plain_text() else {
        return Ok(false);
    };
    if !cb.replace(&wide) {
        if unsafe { EnumClipboardFormats(0) } == 0 && !saved.is_empty() && !cb.replace(&saved) {
            return Err("无法恢复剪贴板，操作已停止。".into());
        }
        return Ok(false);
    }
    let seq = unsafe { GetClipboardSequenceNumber() };
    drop(cb);
    let result = send_chord(&[0x11, b'V' as WORD]).and_then(|_| {
        thread::sleep(Duration::from_millis(45));
        Ok(())
    });
    // Complete cleanup even if the user stopped this task.
    for _ in 0..5 {
        if let Some(cb) = Clipboard::open(&owner) {
            if unsafe { GetClipboardSequenceNumber() } != seq || cb.replace(&saved) {
                return result.map(|_| true);
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
    Err("粘贴可能已发生，剪贴板恢复失败。请勿自动重试。".into())
}

/// Map printable US-layout ASCII characters to physical Win32 (VK, needs_shift) pairs
/// so 3D/OpenGL viewports (e.g. Blender modal numeric input) receive real WM_KEYDOWN events.
fn ascii_to_vk(ch: char) -> Option<(WORD, bool)> {
    match ch {
        'a'..='z' => Some(((ch as u8).to_ascii_uppercase() as WORD, false)),
        'A'..='Z' => Some((ch as WORD, true)),
        '0'..='9' => Some((ch as WORD, false)),
        ' ' => Some((0x20, false)),
        '\n' | '\r' => Some((0x0D, false)),
        '\t' => Some((0x09, false)),
        '-' => Some((0xBD, false)),
        '_' => Some((0xBD, true)),
        '=' => Some((0xBB, false)),
        '+' => Some((0xBB, true)),
        '.' => Some((0xBE, false)),
        '>' => Some((0xBE, true)),
        ',' => Some((0xBC, false)),
        '<' => Some((0xBC, true)),
        '/' => Some((0xBF, false)),
        '?' => Some((0xBF, true)),
        ';' => Some((0xBA, false)),
        ':' => Some((0xBA, true)),
        '\'' => Some((0xDE, false)),
        '"' => Some((0xDE, true)),
        '[' => Some((0xDB, false)),
        '{' => Some((0xDB, true)),
        ']' => Some((0xDD, false)),
        '}' => Some((0xDD, true)),
        '\\' => Some((0xDC, false)),
        '|' => Some((0xDC, true)),
        '`' => Some((0xC0, false)),
        '~' => Some((0xC0, true)),
        '!' => Some((b'1' as WORD, true)),
        '@' => Some((b'2' as WORD, true)),
        '#' => Some((b'3' as WORD, true)),
        '$' => Some((b'4' as WORD, true)),
        '%' => Some((b'5' as WORD, true)),
        '^' => Some((b'6' as WORD, true)),
        '&' => Some((b'7' as WORD, true)),
        '*' => Some((b'8' as WORD, true)),
        '(' => Some((b'9' as WORD, true)),
        ')' => Some((b'0' as WORD, true)),
        _ => None,
    }
}

fn type_text(text: &str) -> Result<(), String> {
    // Only use clipboard paste for non-ASCII (e.g. Chinese/IME) or long text (>= 24 chars).
    // Short ASCII strings (like numeric modal inputs "0.25", "-1.5") use real physical VK codes.
    if (!text.is_ascii() || text.len() >= 24) && paste_via_clipboard(text)? {
        return Ok(());
    }
    for (idx, ch) in text.chars().enumerate() {
        if is_paused() {
            return Err("桌面控制已暂停，已中断文本输入。".into());
        }
        if let Some((vk, shift)) = ascii_to_vk(ch) {
            if shift {
                send_chord(&[0x10, vk])?;
            } else {
                send_chord(&[vk])?;
            }
            if idx + 1 < text.len() {
                thread::sleep(Duration::from_millis(8));
            }
        } else {
            let mut events = Vec::with_capacity(4);
            for &unit in ch.encode_utf16(&mut [0u16; 2]).iter() {
                events.push(key_input(0, false, unit));
                events.push(key_input(0, true, unit));
            }
            send_packet(&events, false)?;
        }
    }
    Ok(())
}

fn norm_to_screen(nx: f64, ny: f64) -> (i32, i32) {
    let pri = primary_screen_bounds();
    let px = pri.left + ((nx.clamp(0.0, 1000.0) * (pri.width - 1) as f64) / 1000.0).round() as i32;
    let py = pri.top + ((ny.clamp(0.0, 1000.0) * (pri.height - 1) as f64) / 1000.0).round() as i32;
    (px, py)
}

fn screen_to_abs(px: i32, py: i32) -> (i32, i32) {
    let v = virtual_screen_bounds();
    // SendInput maps [0,65536) to pixels. Aim at each pixel center.
    let ax = (((px - v.left) as f64 + 0.5) * 65536.0 / v.width as f64) as i32;
    let ay = (((py - v.top) as f64 + 0.5) * 65536.0 / v.height as f64) as i32;
    (ax.clamp(0, 65535), ay.clamp(0, 65535))
}

fn current_cursor_pos() -> Option<POINT> {
    let mut pt = POINT::default();
    unsafe {
        if GetPhysicalCursorPos(&mut pt) != 0 || GetCursorPos(&mut pt) != 0 {
            Some(pt)
        } else {
            None
        }
    }
}

fn user_mouse_button_held() -> bool {
    unsafe {
        ((GetAsyncKeyState(0x01) as u16 & 0x8000) != 0)
            || ((GetAsyncKeyState(0x02) as u16 & 0x8000) != 0)
            || ((GetAsyncKeyState(0x04) as u16 & 0x8000) != 0)
    }
}

/// Wait briefly (up to 500ms) if the user is literally mid-swipe or holding a physical button
/// so DeskPilot does not yank the cursor out of the user's hand.
fn yield_for_active_user_mouse() -> Result<(), String> {
    const MAX_WAIT_MS: u64 = 500;
    const RECENT_MS: u64 = 200;
    let start = qpc_ms() as u64;
    loop {
        if is_paused() {
            return Err(paused_error_message());
        }
        let now = qpc_ms() as u64;
        let last = LAST_USER_MOUSE_MS.load(Ordering::Relaxed);
        let recently_moved = last > 0 && now.saturating_sub(last) < RECENT_MS;
        if (!user_mouse_button_held() && !recently_moved) || now.saturating_sub(start) >= MAX_WAIT_MS {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn paused_error_message() -> String {
    match last_pause_reason() {
        PauseReason::UserMouseHandoff => {
            "检测到你手动移动/点击了鼠标，已自动让出控制并暂停。请确认后继续。".into()
        }
        _ => "桌面控制已暂停（F9 / 双击 Esc 急停）。请恢复控制后重新看屏。".into(),
    }
}

/// RAII guard for a single action or a `desktop_act_batch`.
/// - Marks `AGENT_ACTING = true` so `WH_MOUSE_LL` triggers instant takeover on physical mouse input.
/// - Saves the user's cursor once at the outermost session boundary and restores it on drop
///   (unless the last pointer action was an explicit `move`/hover or the user took over).
pub struct ActionSession {
    is_outer: bool,
}

impl ActionSession {
    pub fn begin() -> Result<Self, String> {
        if is_paused() {
            return Err(paused_error_message());
        }
        let prev = SESSION_DEPTH.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            if let Ok(mut st) = SESSION_STATE.lock() {
                st.saved_cursor = None;
                st.had_pointer = false;
                st.restore_on_drop = false;
            }
            AGENT_ACTING.store(true, Ordering::Release);
            Ok(Self { is_outer: true })
        } else {
            Ok(Self { is_outer: false })
        }
    }

    fn note_pointer_start(should_restore_after: bool) -> Result<(), String> {
        let need_save = SESSION_STATE
            .lock()
            .map(|st| st.saved_cursor.is_none())
            .unwrap_or(false);
        if need_save {
            // Temporarily pause AGENT_ACTING while cooperatively waiting for an in-progress user swipe
            AGENT_ACTING.store(false, Ordering::Release);
            let wait_res = yield_for_active_user_mouse();
            AGENT_ACTING.store(true, Ordering::Release);
            wait_res?;
            let pos = current_cursor_pos();
            if let Ok(mut st) = SESSION_STATE.lock() {
                st.saved_cursor = pos;
            }
        }
        if let Ok(mut st) = SESSION_STATE.lock() {
            st.had_pointer = true;
            st.restore_on_drop = should_restore_after;
        }
        Ok(())
    }
}

impl Drop for ActionSession {
    fn drop(&mut self) {
        if self.is_outer {
            let (saved, should_restore) = SESSION_STATE
                .lock()
                .map(|mut st| {
                    let out = (st.saved_cursor, st.had_pointer && st.restore_on_drop);
                    *st = SessionCursorState::new();
                    out
                })
                .unwrap_or((None, false));
            if should_restore && !is_paused() {
                if let Some(pt) = saved {
                    thread::sleep(Duration::from_millis(12));
                    if !is_paused() {
                        let (dx, dy) = screen_to_abs(pt.x, pt.y);
                        let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
                        let _ = dispatch(&[mouse_input(flags, dx, dy, 0)]);
                    }
                }
            }
            AGENT_ACTING.store(false, Ordering::Release);
        }
        SESSION_DEPTH.fetch_sub(1, Ordering::AcqRel);
    }
}

// --- Lightweight capture-excluded AI click-ripple overlay (UpdateLayeredWindow) ---

static OVERLAY_HWND: OnceLock<isize> = OnceLock::new();

const OVERLAY_SIZE: i32 = 136;
const OVERLAY_HOTSPOT: i32 = 48;
const OVERLAY_TIMER_ID: usize = 1;
const OVERLAY_RIPPLE_FRAMES: u32 = 22;
const OVERLAY_HOLD_FRAMES: u32 = 44;
const OVERLAY_TOTAL_FRAMES: u32 = 64;

#[derive(Default)]
struct OverlayState {
    cx: i32,
    cy: i32,
    frame: u32,
    accent_amber: bool,
    with_ripple: bool,
    active: bool,
}

thread_local! {
    static OVERLAY_STATE: RefCell<OverlayState> = RefCell::new(OverlayState::default());
}

/// Signed distance to a closed 2D polygon (negative inside, positive outside).
fn sdf_polygon(px: f32, py: f32, verts: &[(f32, f32)]) -> f32 {
    let n = verts.len();
    let mut min_d2 = f32::MAX;
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (ax, ay) = verts[i];
        let (bx, by) = verts[j];
        let ex = bx - ax;
        let ey = by - ay;
        let wx = px - ax;
        let wy = py - ay;
        let denom = ex * ex + ey * ey;
        let t = if denom > 1e-6 {
            ((wx * ex + wy * ey) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let dx = wx - ex * t;
        let dy = wy - ey * t;
        let d2 = dx * dx + dy * dy;
        if d2 < min_d2 {
            min_d2 = d2;
        }
        let cond = ((ay > py) != (by > py)) && (px < (bx - ax) * (py - ay) / (by - ay + 1e-6) + ax);
        if cond {
            inside = !inside;
        }
        j = i;
    }
    let d = min_d2.sqrt();
    if inside { -d } else { d }
}

/// Signed distance to a rounded rectangle centered at (cx, cy) with half-extents (hx, hy) and radius r.
fn sdf_round_rect(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

/// Crisp 5x7 pixel bitmap for "AI" inside the stylized AI cursor badge.
fn ai_badge_glyph_on(gx: i32, gy: i32) -> bool {
    // 'A' at gx 0..5, space at 5..7, 'I' at 7..10, gy 0..7
    const A_ROWS: [u8; 7] = [
        0b01110,
        0b10001,
        0b10001,
        0b11111,
        0b10001,
        0b10001,
        0b10001,
    ];
    const I_ROWS: [u8; 7] = [
        0b111,
        0b010,
        0b010,
        0b010,
        0b010,
        0b010,
        0b111,
    ];
    if !(0..7).contains(&gy) {
        return false;
    }
    if (0..5).contains(&gx) {
        (A_ROWS[gy as usize] >> (4 - gx)) & 1 != 0
    } else if (7..10).contains(&gx) {
        (I_ROWS[gy as usize] >> (9 - gx)) & 1 != 0
    } else {
        false
    }
}

/// Alpha-composite straight-alpha (sr, sg, sb, sa) over premultiplied (dr, dg, db, da).
#[inline]
fn blend_over(dst: &mut [f32; 4], sr: f32, sg: f32, sb: f32, sa: f32) {
    if sa <= 0.001 {
        return;
    }
    let inv = 1.0 - sa;
    dst[0] = sr * sa + dst[0] * inv;
    dst[1] = sg * sa + dst[1] * inv;
    dst[2] = sb * sa + dst[2] * inv;
    dst[3] = sa + dst[3] * inv;
}

unsafe fn render_overlay_frame(
    hwnd: HWND,
    cx: i32,
    cy: i32,
    frame: u32,
    accent_amber: bool,
    with_ripple: bool,
) {
    let size = OVERLAY_SIZE;
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as DWORD;
    bmi.bmiHeader.biWidth = size;
    bmi.bmiHeader.biHeight = -size; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let screen_dc = GetDC(ptr::null_mut());
    if screen_dc.is_null() {
        return;
    }
    let mem_dc = CreateCompatibleDC(screen_dc);
    let mut bits: *mut c_void = ptr::null_mut();
    let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    if !dib.is_null() && !bits.is_null() {
        let old = SelectObject(mem_dc, dib as HGDIOBJ);
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
        pixels.fill(0);

        // Smooth fade-out after hold window
        let cursor_alpha = if frame <= OVERLAY_HOLD_FRAMES {
            1.0_f32
        } else {
            let ft = (frame - OVERLAY_HOLD_FRAMES) as f32
                / (OVERLAY_TOTAL_FRAMES - OVERLAY_HOLD_FRAMES) as f32;
            (1.0 - ft).clamp(0.0, 1.0).powf(1.3)
        };

        let ripple_t = (frame as f32) / (OVERLAY_RIPPLE_FRAMES as f32);
        let ripple_active = with_ripple && frame < OVERLAY_RIPPLE_FRAMES;
        let ripple_fade = if ripple_active {
            (1.0 - ripple_t).powf(1.25)
        } else {
            0.0
        };
        // Scale cleanly for high-DPI screens (e.g. 2560x1600 @ 150% -> ~1.48x)
        let dpi_scale = ((primary_screen_bounds().height as f32) / 1080.0).clamp(1.0, 1.85);
        let ring_r = (8.0 + ripple_t * 32.0) * dpi_scale;
        let ring2_r = (4.0 + ripple_t * 19.0) * dpi_scale;
        let ring_w = 2.6 * dpi_scale;

        // Primary palette: electric cyan (#22D3EE) -> indigo (#6366F1); Right-click: amber (#FBBF24 -> #F97316)
        let (top_r, top_g, top_b) = if accent_amber {
            (251.0, 191.0, 36.0)
        } else {
            (34.0, 211.0, 238.0)
        };
        let (bot_r, bot_g, bot_b) = if accent_amber {
            (249.0, 115.0, 22.0)
        } else {
            (99.0, 102.0, 241.0)
        };

        // Bold, unmistakable DPI-scaled geometric AI delta/chevron pointer anchored at (0, 0)
        let pointer_verts: [(f32, f32); 4] = [
            (0.0, 0.0),
            (24.0 * dpi_scale, 17.5 * dpi_scale),
            (12.8 * dpi_scale, 19.6 * dpi_scale),
            (8.0 * dpi_scale, 30.0 * dpi_scale),
        ];

        // "AI" pill badge below-right of the pointer
        let pill_cx = 31.0 * dpi_scale;
        let pill_cy = 34.0 * dpi_scale;
        let pill_hx = 13.5 * dpi_scale;
        let pill_hy = 8.5 * dpi_scale;
        let pill_r = 7.0 * dpi_scale;
        let glyph_scale = dpi_scale * 1.15;
        let glyph_origin_x = pill_cx - 5.0 * glyph_scale;
        let glyph_origin_y = pill_cy - 3.5 * glyph_scale;

        let hot = OVERLAY_HOTSPOT as f32;
        let ptr_max_x = 34.0 * dpi_scale;
        let ptr_max_y = 38.0 * dpi_scale;

        for py in 0..size {
            let ly = (py as f32 + 0.5) - hot;
            for px in 0..size {
                let lx = (px as f32 + 0.5) - hot;
                let mut acc = [0.0_f32; 4];

                // 1. Expanding double-ring click/action ripple centered on tip (0, 0)
                if ripple_active {
                    let dist = (lx * lx + ly * ly).sqrt();
                    let ra1 = (1.0 - ((dist - ring_r).abs() / ring_w)).clamp(0.0, 1.0)
                        * ripple_fade
                        * 0.95;
                    let ra2 = (1.0 - ((dist - ring2_r).abs() / (ring_w * 0.7))).clamp(0.0, 1.0)
                        * ripple_fade
                        * 0.55;
                    let ra = ra1.max(ra2);
                    if ra > 0.004 {
                        blend_over(&mut acc, top_r, top_g, top_b, ra);
                    }
                }

                // 2. Stylized AI pointer silhouette + neon aura + bright white rim
                if cursor_alpha > 0.004
                    && lx >= -9.0 * dpi_scale
                    && lx <= ptr_max_x
                    && ly >= -9.0 * dpi_scale
                    && ly <= ptr_max_y
                {
                    let sd = sdf_polygon(lx, ly, &pointer_verts);
                    let glow_rad = 7.0 * dpi_scale;
                    if sd < glow_rad {
                        if sd > 0.0 {
                            let ga = (1.0 - sd / glow_rad).powf(2.0) * 0.50 * cursor_alpha;
                            blend_over(&mut acc, top_r, top_g, top_b, ga);
                        }
                        let rim_cov = (0.9 - sd).clamp(0.0, 1.0);
                        if rim_cov > 0.004 {
                            let inner_cov = (-1.8 * dpi_scale - sd).clamp(0.0, 1.0);
                            let grad_t = (ly / (30.0 * dpi_scale)).clamp(0.0, 1.0);
                            let fr = top_r + (bot_r - top_r) * grad_t;
                            let fg = top_g + (bot_g - top_g) * grad_t;
                            let fb = top_b + (bot_b - top_b) * grad_t;
                            let r = 255.0 * (1.0 - inner_cov) + fr * inner_cov;
                            let g = 255.0 * (1.0 - inner_cov) + fg * inner_cov;
                            let b = 255.0 * (1.0 - inner_cov) + fb * inner_cov;
                            blend_over(&mut acc, r, g, b, rim_cov * cursor_alpha);
                        }
                    }
                }

                // 3. Compact "AI" pill badge below-right of the pointer
                if cursor_alpha > 0.004
                    && lx >= pill_cx - pill_hx - 3.0
                    && lx <= pill_cx + pill_hx + 3.0
                    && ly >= pill_cy - pill_hy - 3.0
                    && ly <= pill_cy + pill_hy + 3.0
                {
                    let pd = sdf_round_rect(lx, ly, pill_cx, pill_cy, pill_hx, pill_hy, pill_r);
                    if pd < 2.2 {
                        let cov = (0.9 - pd).clamp(0.0, 1.0);
                        if cov > 0.004 {
                            let inner = (-1.4 * dpi_scale - pd).clamp(0.0, 1.0);
                            let br = top_r * (1.0 - inner) + 15.0 * inner;
                            let bg = top_g * (1.0 - inner) + 23.0 * inner;
                            let bb = top_b * (1.0 - inner) + 42.0 * inner;
                            blend_over(&mut acc, br, bg, bb, cov * 0.96 * cursor_alpha);
                        }
                        let gx = ((lx - glyph_origin_x) / glyph_scale).floor() as i32;
                        let gy = ((ly - glyph_origin_y) / glyph_scale).floor() as i32;
                        if ai_badge_glyph_on(gx, gy) {
                            blend_over(&mut acc, 240.0, 249.0, 255.0, cursor_alpha);
                        }
                    }
                }

                if acc[3] > 0.004 {
                    let a_u8 = (acc[3].clamp(0.0, 1.0) * 255.0).round() as u32;
                    let r_u8 = acc[0].clamp(0.0, 255.0).round() as u32;
                    let g_u8 = acc[1].clamp(0.0, 255.0).round() as u32;
                    let b_u8 = acc[2].clamp(0.0, 255.0).round() as u32;
                    pixels[(py * size + px) as usize] =
                        (a_u8 << 24) | (r_u8 << 16) | (g_u8 << 8) | b_u8;
                }
            }
        }

        let dst_pt = POINT {
            x: cx - OVERLAY_HOTSPOT,
            y: cy - OVERLAY_HOTSPOT,
        };
        let win_sz = SIZE { cx: size, cy: size };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            screen_dc,
            &dst_pt,
            &win_sz,
            mem_dc,
            &src_pt,
            0,
            &blend,
            ULW_ALPHA,
        );
        SelectObject(mem_dc, old);
        DeleteObject(dib as HGDIOBJ);
    }
    DeleteDC(mem_dc);
    ReleaseDC(ptr::null_mut(), screen_dc);
}

unsafe extern "system" fn overlay_wnd_proc(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == OVERLAY_PULSE_MESSAGE {
        let cx = (lparam & 0xFFFF) as i16 as i32;
        let cy = ((lparam >> 16) & 0xFFFF) as i16 as i32;
        let amber = (wparam & 1) != 0;
        let with_ripple = (wparam & 2) != 0;
        OVERLAY_STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.cx = cx;
            st.cy = cy;
            st.frame = 0;
            st.accent_amber = amber;
            st.with_ripple = with_ripple;
            st.active = true;
        });
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        render_overlay_frame(hwnd, cx, cy, 0, amber, with_ripple);
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(hwnd, OVERLAY_TIMER_ID, 16, ptr::null());
        return 0;
    }
    if msg == WM_TIMER && wparam == OVERLAY_TIMER_ID {
        let step = OVERLAY_STATE.with(|s| {
            let mut st = s.borrow_mut();
            if !st.active {
                return None;
            }
            st.frame += 1;
            if st.frame >= OVERLAY_TOTAL_FRAMES {
                st.active = false;
                None
            } else {
                Some((st.cx, st.cy, st.frame, st.accent_amber, st.with_ripple))
            }
        });
        match step {
            Some((cx, cy, frame, amber, with_ripple)) => {
                render_overlay_frame(hwnd, cx, cy, frame, amber, with_ripple);
            }
            None => {
                KillTimer(hwnd, OVERLAY_TIMER_ID);
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn ensure_overlay_hwnd() -> HWND {
    let raw = *OVERLAY_HWND.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        thread::spawn(move || unsafe {
            let _ = SetThreadDpiAwarenessContext(-4);
            let hinst = GetModuleHandleW(ptr::null());
            let cls = to_wide("DeskPilotAiCursorOverlay");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: cls.as_ptr(),
                hIconSm: ptr::null_mut(),
            };
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                cls.as_ptr(),
                ptr::null(),
                WS_POPUP,
                0,
                0,
                OVERLAY_SIZE,
                OVERLAY_SIZE,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null_mut(),
            );
            if !hwnd.is_null() {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let _ = tx.send(hwnd as isize);
            if hwnd.is_null() {
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        rx.recv_timeout(Duration::from_millis(800)).unwrap_or(0)
    });
    raw as HWND
}

fn show_ai_cursor(x: i32, y: i32, accent_amber: bool, with_ripple: bool) {
    #[cfg(not(test))]
    {
        let hwnd = ensure_overlay_hwnd();
        if !hwnd.is_null() {
            let packed = ((x as i16 as u16 as usize) | ((y as i16 as u16 as usize) << 16)) as LPARAM;
            let flags = (if accent_amber { 1 } else { 0 }) | (if with_ripple { 2 } else { 0 });
            unsafe {
                let _ = PostMessageW(hwnd, OVERLAY_PULSE_MESSAGE, flags, packed);
            }
        }
    }
    #[cfg(test)]
    {
        let _ = (x, y, accent_amber, with_ripple);
    }
}

fn show_ai_pointer_pulse(x: i32, y: i32, accent_amber: bool) {
    show_ai_cursor(x, y, accent_amber, true);
}

fn move_to(x: i32, y: i32) -> Result<(), String> {
    show_ai_cursor(x, y, false, false);
    let (dx, dy) = screen_to_abs(x, y);
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    send_packet(&[mouse_input(flags, dx, dy, 0)], false)?;
    thread::sleep(Duration::from_millis(8));
    Ok(())
}

fn pointer_action(x: i32, y: i32, op: Pointer) -> Result<(), String> {
    let should_restore = !matches!(op, Pointer::Move);
    ActionSession::note_pointer_start(should_restore)?;
    if is_paused() {
        return Err(paused_error_message());
    }
    move_to(x, y)?;
    match op {
        Pointer::Move => Ok(()),
        Pointer::Click { right, double } => {
            show_ai_pointer_pulse(x, y, right);
            let (down, up, btn_bit) = if right {
                (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, AI_BTN_RIGHT)
            } else {
                (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, AI_BTN_LEFT)
            };
            let click = [mouse_input(down, 0, 0, 0), mouse_input(up, 0, 0, 0)];
            AI_HELD_MOUSE_BUTTONS.fetch_or(btn_bit, Ordering::AcqRel);
            let res1 = send_packet(&click, false);
            AI_HELD_MOUSE_BUTTONS.fetch_and(!btn_bit, Ordering::AcqRel);
            res1?;
            if double {
                if is_paused() {
                    return Err(paused_error_message());
                }
                thread::sleep(Duration::from_millis(40));
                AI_HELD_MOUSE_BUTTONS.fetch_or(btn_bit, Ordering::AcqRel);
                let res2 = send_packet(&click, false);
                AI_HELD_MOUSE_BUTTONS.fetch_and(!btn_bit, Ordering::AcqRel);
                res2?;
            }
            Ok(())
        }
        Pointer::Scroll(delta) => {
            show_ai_pointer_pulse(x, y, false);
            send_packet(
                &[mouse_input(MOUSEEVENTF_WHEEL, 0, 0, (delta * 120) as DWORD)],
                false,
            )
        }
        Pointer::Drag(nx, ny, btn) => {
            show_ai_pointer_pulse(x, y, matches!(btn, DragButton::Right));
            let (down_flag, up_flag, btn_bit) = match btn {
                DragButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, AI_BTN_LEFT),
                DragButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, AI_BTN_RIGHT),
                DragButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, AI_BTN_MIDDLE),
            };
            let (x2, y2) = norm_to_screen(nx, ny);
            AI_HELD_MOUSE_BUTTONS.fetch_or(btn_bit, Ordering::AcqRel);
            send_packet(&[mouse_input(down_flag, 0, 0, 0)], false)?;
            let path = (1..=10).try_for_each(|i| {
                if is_paused() {
                    return Err(paused_error_message());
                }
                thread::sleep(Duration::from_millis(8));
                move_to(x + (x2 - x) * i / 10, y + (y2 - y) * i / 10)
            });
            // Always release even on pause or failed SendInput.
            let up_res = release_inputs(&[mouse_input(up_flag, 0, 0, 0)]);
            AI_HELD_MOUSE_BUTTONS.fetch_and(!btn_bit, Ordering::AcqRel);
            if path.is_ok() {
                show_ai_pointer_pulse(x2, y2, matches!(btn, DragButton::Right));
            }
            up_res.and(path)
        }
    }
}

pub fn execute_action(action: &Json) -> Result<Json, String> {
    if is_paused() {
        return Err(paused_error_message());
    }
    if !HOOK_READY.load(Ordering::Acquire) {
        return Err("紧急暂停钩子未就绪，已阻止桌面输入。".into());
    }
    let parsed = parse_action(action)?;
    // Never send input while DeskPilot's own HUD still owns the foreground: switch back first.
    if !matches!(&parsed, Action::Wait(_)) && unsafe { is_own_window(GetForegroundWindow()) } {
        if !unsafe { restore_last_external() } {
            return Err(
                "前台窗口仍是 DeskPilot 悬浮条，未能切回外部目标窗口；请先点击目标窗口后重新看屏。"
                    .into(),
            );
        }
    }
    let _session = ActionSession::begin()?;
    let mut result = Json::obj(vec![("ok", Json::Bool(true))]);
    let kind = match parsed {
        Action::Wait(seconds) => {
            thread::sleep(Duration::from_secs_f64(seconds));
            result.insert("seconds", Json::Num(seconds));
            "wait"
        }
        Action::Key(codes) => {
            send_chord(&codes)?;
            "key"
        }
        Action::Text(text) => {
            type_text(text)?;
            "type"
        }
        Action::Pointer(name, nx, ny, op) => {
            let (x, y) = norm_to_screen(nx, ny);
            pointer_action(x, y, op)?;
            name
        }
    };
    result.insert("kind", Json::Str(kind.into()));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn ascii_to_vk_maps_blender_numeric_and_text_keys() {
        assert_eq!(ascii_to_vk('0'), Some((b'0' as WORD, false)));
        assert_eq!(ascii_to_vk('5'), Some((b'5' as WORD, false)));
        assert_eq!(ascii_to_vk('.'), Some((0xBE, false)));
        assert_eq!(ascii_to_vk('-'), Some((0xBD, false)));
        assert_eq!(ascii_to_vk('a'), Some((b'A' as WORD, false)));
        assert_eq!(ascii_to_vk('A'), Some((b'A' as WORD, true)));
        assert_eq!(ascii_to_vk('中'), None);
    }

    #[test]
    fn parse_drag_supports_optional_button() {
        let def = json::parse(r#"{"kind":"drag","x":100,"y":200,"x2":300,"y2":400}"#).unwrap();
        assert!(matches!(
            parse_action(&def),
            Ok(Action::Pointer("drag", _, _, Pointer::Drag(_, _, DragButton::Left)))
        ));
        let mid = json::parse(r#"{"kind":"drag","x":100,"y":200,"x2":300,"y2":400,"button":"middle"}"#).unwrap();
        assert!(matches!(
            parse_action(&mid),
            Ok(Action::Pointer("drag", _, _, Pointer::Drag(_, _, DragButton::Middle)))
        ));
        let right = json::parse(r#"{"kind":"drag","x":100,"y":200,"x2":300,"y2":400,"button":"right"}"#).unwrap();
        assert!(matches!(
            parse_action(&right),
            Ok(Action::Pointer("drag", _, _, Pointer::Drag(_, _, DragButton::Right)))
        ));
    }

    #[test]
    fn vk_for_name_supports_numpad_aliases() {
        assert_eq!(vk_for_name("num0"), Some(0x60));
        assert_eq!(vk_for_name("num_7"), Some(0x67));
        assert_eq!(vk_for_name("kp3"), Some(0x63));
        assert_eq!(vk_for_name("num9"), Some(0x69));
        assert_eq!(vk_for_name("num."), Some(0x6E));
        assert_eq!(vk_for_name("num/"), Some(0x6F));
        assert_eq!(vk_for_name("num+"), Some(0x6B));
        assert_eq!(vk_for_name("num-"), Some(0x6D));
        assert_eq!(vk_for_name("num*"), Some(0x6A));
    }

    #[test]
    fn mouse_handoff_triggers_on_click_or_deliberate_move_only_when_acting() {
        let mut t = MouseHandoffTracker::default();
        // Idle movement never triggers takeover
        assert_eq!(
            t.on_physical_event(WM_MOUSEMOVE, 100, 100, 1000, false, false),
            HandoffDecision::UserActive
        );
        assert_eq!(
            t.on_physical_event(WM_LBUTTONDOWN, 100, 100, 1050, false, false),
            HandoffDecision::UserActive
        );
        // Clicking over DeskPilot's own HUD never triggers takeover even while acting
        assert_eq!(
            t.on_physical_event(WM_LBUTTONDOWN, 50, 50, 1100, true, true),
            HandoffDecision::Ignore
        );
        // Physical button click outside HUD while acting -> immediate takeover
        assert_eq!(
            t.on_physical_event(WM_LBUTTONDOWN, 400, 400, 1200, true, false),
            HandoffDecision::Takeover
        );
        // Small optical sensor jitter (< 32px) while acting does NOT false-trigger
        assert_eq!(
            t.on_physical_event(WM_MOUSEMOVE, 500, 500, 2000, true, false),
            HandoffDecision::UserActive
        );
        assert_eq!(
            t.on_physical_event(WM_MOUSEMOVE, 505, 504, 2050, true, false),
            HandoffDecision::UserActive
        );
        // Deliberate physical swipe (>= 32px within 350ms) -> immediate takeover
        assert_eq!(
            t.on_physical_event(WM_MOUSEMOVE, 540, 504, 2100, true, false),
            HandoffDecision::Takeover
        );
    }
}
