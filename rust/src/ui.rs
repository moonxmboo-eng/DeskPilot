//! Native floating command palette, reply bubble and configuration windows.
mod skin;
mod timbre;
pub(crate) mod ink;
use skin::*;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::codex_bridge::{BridgeConfig, BridgeEvent, CodexBridge};
use crate::input::{is_paused, set_paused};
use crate::tts::{HalfDuplexVoice, TtsController, TtsStopStatus};
use crate::voice::{MicState, VoiceController, VoiceEvent, VoiceTtsConfig};
use crate::win32::*;

const WM_UI_WAKE: UINT = WM_APP + 1;
const TIMER_FOCUS_TRACK: usize = 1;
const TIMER_VOICE_ANIM: usize = 2;

// Logical dimensions. Keep the button hit areas in sync with their drawings.
const PILL_W: i32 = 524;
const PILL_H: i32 = 56;
const PEN_X: i32 = 270;
const TIMER_X: i32 = 310;
const TIMER_Y: i32 = 10;
const TIMER_W: i32 = 72;
const TIMER_H: i32 = 36;
const MIC_X: i32 = 392;
const MIC_Y: i32 = 10;
const MIC_W: i32 = 36;
const MIC_H: i32 = 36;
const SET_X: i32 = 432;
const SET_Y: i32 = 10;
const SET_W: i32 = 36;
const SET_H: i32 = 36;
const BTN_X: i32 = 476;
const BTN_Y: i32 = 8;
const BTN_W: i32 = 40;
const BTN_H: i32 = 40;
const TIMER_PILOT: usize = 4;

const MENU_NEW_SESSION: usize = 1001;
const MENU_SETTINGS: usize = 1002;
const MENU_TOGGLE_PAUSE: usize = 1003;
const MENU_OPEN_LOG: usize = 1004;
const MENU_EXIT: usize = 1005;
const MENU_VOICE_06B: usize = 1006;
const MENU_VOICE_17B: usize = 1007;
const MENU_VOICE_RETRY: usize = 1008;
const MENU_VOICE_UNLOAD: usize = 1009;
const MENU_TTS_SPEAK_LAST: usize = 1010;
const MENU_TTS_TOGGLE: usize = 1011;
const MENU_TTS_MODE: usize = 1012;
const MENU_RESUME_SESSION: usize = 1013;
const MENU_MANAGE_PROVIDERS: usize = 1014;
const MENU_VOICE_SV: usize = 1015;
const MENU_VOICE_PACE: usize = 1016;
const MENU_VOICE_ACTIVATION: usize = 1017;
const MENU_VOICE_FASTPATH: usize = 1018;
const MENU_INK: usize = 1019;
const MENU_CANVAS: usize = 1020;
const MENU_HIDE_INK: usize = 1021;
const MENU_INK_MODE: usize = 1022;
const MENU_INK_VOICE: usize = 1023;
const MENU_INK_REPLAY: usize = 1024;

const SET_ID_PROVIDER: usize = 2000;
const SET_ID_MODEL: usize = 2001;
const SET_ID_EFFORT: usize = 2002;
const SET_ID_WORKDIR: usize = 2003;
const SET_ID_SAVE: usize = 2004;
const SET_ID_RESET: usize = 2005;
const SET_ID_VOICE_06B: usize = 2006;
const SET_ID_VOICE_17B: usize = 2007;
const SET_ID_VOICE_RETRY: usize = 2008;
const SET_ID_VOICE_UNLOAD: usize = 2009;
const SET_ID_TTS_TOGGLE: usize = 2010;
const SET_ID_TTS_MODE: usize = 2011;
const SET_ID_TTS_STOP: usize = 2012;
const SET_ID_MANAGE_PROVIDERS: usize = 2013;
const SET_ID_VOICE_SV: usize = 2014;

const PROV_ID_EXISTING: usize = 2100;
const PROV_ID_ID: usize = 2101;
const PROV_ID_NAME: usize = 2102;
const PROV_ID_URL: usize = 2103;
const PROV_ID_WIRE: usize = 2104;
const PROV_ID_AUTH_MODE: usize = 2105;
const PROV_ID_AUTH_VAL: usize = 2106;
const PROV_ID_AUTH_LBL: usize = 2107;
const PROV_ID_STATUS: usize = 2108;
const PROV_ID_DELETE: usize = 2109;
const PROV_ID_CANCEL: usize = 2110;
const PROV_ID_SAVE: usize = 2111;

const FOLLOW_CODEX_LABEL: &str = "(跟随 Codex)";
const NEW_PROVIDER_LABEL: &str = "(新建供应商)";

static GLOBAL_UI: OnceLock<Arc<UiHub>> = OnceLock::new();
static mut ORIG_EDIT_PROC: WNDPROC = None;
static ALLOW_EXIT: AtomicBool = AtomicBool::new(false);

pub struct UiHub {
    pub app_dir: PathBuf,
    pub bridge: Arc<CodexBridge>,
    pub queue: Mutex<VecDeque<UiUpdate>>,
    pub state: Mutex<UiVisualState>,
}

pub enum UiUpdate {
    Ink(ink::Request),
    LessonStart { seq: u64, drawing: bool, instant: Option<bool>, voice: Option<bool> },
    LessonEnd { seq: u64, success: bool },
    Status { state: String, text: String },
    Bubble { text: String, kind: String },
    VoiceState { active: bool, text: String },
    VoiceLevel(f32),
    VoiceSettling { remaining_ms: u32 },
    VoiceContinued,
    ReviewFill { text: String, reason: String },
    TtsState { speaking: bool },
    TurnSpeakable { reply_text: String, short_feedback: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskTimerOutcome {
    Idle,
    Running,
    Done,
    Stopped,
    Error,
}

fn format_task_elapsed(elapsed: Duration) -> String {
    let total_secs = elapsed.as_secs();
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, mins, secs)
    } else {
        format!("{:02}:{:02}", mins, secs)
    }
}

const DEFAULT_EDIT_CUE: &str = "想让我做什么？";

fn edit_cue_for_status(state: &str, text: &str) -> String {
    let clean = text.trim();
    match state {
        "running" | "waiting" | "paused" | "error" | "listening" if !clean.is_empty() => {
            clean.to_string()
        }
        _ => DEFAULT_EDIT_CUE.to_string(),
    }
}

fn edit_cue_color_for(state: &str) -> COLORREF {
    color(match state {
        "running" => IRIS,
        "listening" => 0xB02C67,
        "waiting" => 0x985208,
        "error" => 0xBE244A,
        "paused" => 0x54586E,
        _ => MUTED,
    })
}

unsafe fn apply_edit_cue(edit_hwnd: HWND, _cue: &str) {
    if !edit_hwnd.is_null() {
        // Custom-painted in edit_subclass_proc(WM_PAINT) so it works without ComCtl32 v6 manifest.
        InvalidateRect(edit_hwnd, ptr::null(), TRUE);
    }
}

/// Keep the timer running across intermediate ready events from individual RPCs.
fn apply_task_timer_transition(
    started_at: &mut Option<Instant>,
    last_elapsed: &mut Option<Duration>,
    outcome: &mut TaskTimerOutcome,
    last_secs: &mut Option<u64>,
    state: &str,
    text: &str,
    bridge_running: bool,
    now: Instant,
) -> bool {
    if state == "running" {
        if started_at.is_none() {
            *started_at = Some(now);
            *last_elapsed = None;
            *last_secs = Some(0);
        }
        *outcome = TaskTimerOutcome::Running;
        return true;
    }
    if matches!(state, "ready" | "done") && bridge_running {
        if started_at.is_none() {
            *started_at = Some(now);
            *last_elapsed = None;
            *last_secs = Some(0);
        }
        *outcome = TaskTimerOutcome::Running;
        return false;
    }
    if matches!(state, "ready" | "done" | "error" | "paused") {
        if let Some(started) = started_at.take() {
            *last_elapsed = Some(now.saturating_duration_since(started));
            *last_secs = None;
            *outcome = if state == "error" {
                TaskTimerOutcome::Error
            } else if state == "paused"
                || text.contains("停止")
                || text.contains("中止")
                || text.contains("取消")
            {
                TaskTimerOutcome::Stopped
            } else {
                TaskTimerOutcome::Done
            };
        }
    }
    true
}

pub struct UiVisualState {
    pub pill_hwnd: isize,
    pub edit_hwnd: isize,
    pub bubble_hwnd: isize,
    pub settings_hwnd: isize,
    pub provider_mgr_hwnd: isize,
    pub status_state: String,
    pub status_text: String,
    pub bubble_text: String,
    pub bubble_kind: String,
    pub bubble_content_h: i32,
    pub bubble_max_scroll: i32,
    pub bubble_scroll_y: f32,
    pub bubble_auto_scroll: bool,
    pub bubble_scroll_hold_ticks: u32,
    pub dragging: bool,
    pub drag_offset_x: i32,
    pub drag_offset_y: i32,
    pub btn_hover: bool,
    pen_hover: bool,
    pub mic_hover: bool,
    pub set_hover: bool,
    pub voice_active: bool,
    pub voice_level_target: f32,
    pub voice_level_bars: [f32; 5],
    pub voice_settling_total_ms: u32,
    pub voice_settling_until: Option<Instant>,
    pub mic_ptt_held: bool,
    pub f6_ptt_held: bool,
    pub voice: Option<Arc<VoiceController>>,
    pub tts: Option<Arc<TtsController>>,
    pub tts_speaking: bool,
    pub last_speakable_turn: Option<(String, String)>,
    pub pending_review_text: Option<String>,
    pub task_started_at: Option<Instant>,
    pub last_task_elapsed: Option<Duration>,
    pub task_timer_outcome: TaskTimerOutcome,
    pub last_timer_secs: Option<u64>,
    pub bg_brush: isize,
    pub motion: bool,
    animation: Motion,
    pilot_hover: bool,
    edit_hover: bool,
    pub font_ui: isize,
    pub font_bold: isize,
    pub font_small: isize,
    pub font_timer: isize,
}

impl UiHub {
    pub fn push_update(&self, upd: UiUpdate) {
        self.queue.lock().unwrap().push_back(upd);
        let hwnd = self.state.lock().unwrap().pill_hwnd as HWND;
        if !hwnd.is_null() {
            unsafe {
                PostMessageW(hwnd, WM_UI_WAKE, 0, 0);
            }
        }
    }
}

fn border_color_for(state: &str) -> COLORREF {
    color(rim_for(state))
}

fn review_reason_zh(reason: &str) -> &'static str {
    match reason {
        "speaker_uncertain" => "声纹待确认",
        "speaker_model_missing" | "owner_voiceprint_missing" | "owner_voiceprint_invalid" => "声纹未就绪",
        "preview_conflict" => "识别有歧义",
        "max_length_18s" => "单句超长",
        "repetition_loop" => "重复内容",
        "gpu_unavailable" | "gpu_error" => "降级预览",
        _ => "需手动确认",
    }
}

unsafe fn style_window(hwnd: HWND, border_color: COLORREF, private: bool) {
    // Ordinary screenshots and recordings should include the command bar.
    // Configuration dialogs and the reply window keep their previous protection.
    if private {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
    let pref: INT = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &pref as *const INT as *const _,
        std::mem::size_of::<INT>() as DWORD,
    );
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border_color as *const COLORREF as *const _,
        std::mem::size_of::<COLORREF>() as DWORD,
    );
}

unsafe fn set_border(hwnd: HWND, border_color: COLORREF) {
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &border_color as *const COLORREF as *const _,
        std::mem::size_of::<COLORREF>() as DWORD,
    );
}

unsafe fn make_font_face(size: i32, weight: i32, face: &str) -> HFONT {
    let face = to_wide(face);
    CreateFontW(
        -px(size),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        1,
        0,
        0,
        5, // CLEARTYPE_QUALITY
        0,
        face.as_ptr(),
    )
}

unsafe fn make_font(px: i32, weight: i32) -> HFONT {
    make_font_face(px, weight, "Microsoft YaHei UI")
}

unsafe fn get_window_text_string(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    from_wide(&buf[..got.max(0) as usize])
}

unsafe fn restore_external_focus(_hub: &UiHub) {
    let _ = crate::input::restore_last_external();
}

const TIMER_BUBBLE_SCROLL: usize = 3;
const BUBBLE_MAX_HEIGHT: i32 = 164; // Compact Skydive-style rolling viewport (~5-6 lines)
const BUBBLE_SCROLL_HOLD_TICKS: u32 = 34; // ~1.0s hold at 30ms/tick before smooth upward scroll
const BUBBLE_SCROLL_PX_PER_TICK: f32 = 1.15;

fn step_bubble_auto_scroll(scroll_y: f32, max_scroll: i32, hold_ticks: u32) -> (f32, u32, bool) {
    if max_scroll <= 0 {
        return (0.0, 0, false);
    }
    if hold_ticks > 0 {
        return (scroll_y, hold_ticks - 1, true);
    }
    let max_f = max_scroll as f32;
    let next = (scroll_y + BUBBLE_SCROLL_PX_PER_TICK).min(max_f);
    (next, 0, next < max_f)
}

unsafe fn reposition_bubble(hub: &UiHub) {
    let (pill_hwnd, bubble_hwnd, text, kind, font, show_speak_btn) = {
        let st = hub.state.lock().unwrap();
        (
            st.pill_hwnd as HWND,
            st.bubble_hwnd as HWND,
            st.bubble_text.clone(),
            st.bubble_kind.clone(),
            st.font_ui as HFONT,
            st.bubble_kind == "done" && st.last_speakable_turn.is_some(),
        )
    };
    if pill_hwnd.is_null() || bubble_hwnd.is_null() || text.is_empty() {
        return;
    }
    let mut pr = RECT::default();
    if GetWindowRect(pill_hwnd, &mut pr) == 0 {
        return;
    }
    let bw = px(PILL_W);
    let view = bubble_view(bw, 0, kind == "review", show_speak_btn);
    let text_w = view.right - view.left;
    let hdc = GetDC(bubble_hwnd);
    let old = SelectObject(hdc, font);
    let mut calc = RECT {
        left: 0,
        top: 0,
        right: text_w,
        bottom: 0,
    };
    let wtext = to_wide(&text);
    DrawTextW(
        hdc,
        wtext.as_ptr(),
        (wtext.len() - 1) as i32,
        &mut calc,
        DT_LEFT | DT_WORDBREAK | DT_CALCRECT | DT_NOPREFIX,
    );
    SelectObject(hdc, old);
    ReleaseDC(bubble_hwnd, hdc);

    let extra_h = if kind == "review" { px(35) } else { 0 };
    // Round both margins independently, just as in bubble_view at fractional DPI.
    let bh = (calc.bottom + view.top - view.bottom)
        .clamp(px(52) + extra_h, px(BUBBLE_MAX_HEIGHT) + extra_h);
    let viewport_h = bh + view.bottom - view.top;
    let max_scroll = (calc.bottom - viewport_h).max(0);
    let is_streaming = kind == "live" || kind == "partial";
    let start_timer = {
        let mut st = hub.state.lock().unwrap();
        st.bubble_content_h = calc.bottom;
        st.bubble_max_scroll = max_scroll;
        if max_scroll == 0 {
            st.bubble_scroll_y = 0.0;
            st.bubble_auto_scroll = false;
            false
        } else if is_streaming {
            // Streaming live/partial reply: always follow the latest tail so earlier lines roll off the top
            st.bubble_scroll_y = max_scroll as f32;
            st.bubble_auto_scroll = false;
            false
        } else {
            st.bubble_scroll_y = st.bubble_scroll_y.clamp(0.0, max_scroll as f32);
            st.bubble_auto_scroll && st.bubble_scroll_y < max_scroll as f32
        }
    };
    if start_timer {
        SetTimer(bubble_hwnd, TIMER_BUBBLE_SCROLL, 30, ptr::null());
    } else {
        KillTimer(bubble_hwnd, TIMER_BUBBLE_SCROLL);
    }
    let bx = pr.left;
    let by = if pr.top >= bh + px(12) {
        pr.top - bh - px(8)
    } else {
        pr.bottom + px(8)
    };
    let mut old_rect = RECT::default();
    GetWindowRect(bubble_hwnd, &mut old_rect);
    if old_rect.bottom - old_rect.top != bh || old_rect.right - old_rect.left != bw {
        clip_corners(bubble_hwnd, bw, bh, 18);
    }
    SetWindowPos(
        bubble_hwnd,
        HWND_TOPMOST,
        bx,
        by,
        bw,
        bh,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    InvalidateRect(bubble_hwnd, ptr::null(), TRUE);
}

unsafe fn submit_from_edit(hub: &UiHub) {
    let (edit_hwnd, bubble_hwnd, was_review) = {
        let mut st = hub.state.lock().unwrap();
        let was_rev = st.bubble_kind == "review";
        st.pending_review_text = None;
        (st.edit_hwnd as HWND, st.bubble_hwnd as HWND, was_rev)
    };
    if edit_hwnd.is_null() {
        return;
    }
    let text = get_window_text_string(edit_hwnd).trim().to_string();
    if text.is_empty() {
        if hub.bridge.is_running() {
            hub.bridge.stop();
        }
        return;
    }
    let empty = to_wide("");
    SetWindowTextW(edit_hwnd, empty.as_ptr());
    if was_review && !bubble_hwnd.is_null() {
        ShowWindow(bubble_hwnd, SW_HIDE);
    }
    restore_external_focus(hub);
    hub.bridge.submit(text);
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_MOUSEMOVE || msg == WM_MOUSELEAVE {
        if let Some(hub) = GLOBAL_UI.get() {
            let hover = msg == WM_MOUSEMOVE;
            let mut st = hub.state.lock().unwrap();
            if hover != st.edit_hover {
                st.edit_hover = hover;
                let pill = st.pill_hwnd as HWND;
                drop(st);
                if hover {
                    track_leave(hwnd);
                }
                if !pill.is_null() {
                    update_motion(pill, hub);
                }
            }
        }
    }
    if msg == WM_KEYDOWN && wparam == 0x0D {
        // Enter -> submit without beep
        if let Some(hub) = GLOBAL_UI.get() {
            submit_from_edit(hub);
        }
        return 0;
    }
    if msg == WM_CHAR && wparam == 0x0D {
        return 0;
    }
    if msg == WM_KEYDOWN && wparam == 0x1B {
        // Esc inside edit -> hide bubble if visible
        if let Some(hub) = GLOBAL_UI.get() {
            let b = hub.state.lock().unwrap().bubble_hwnd as HWND;
            if !b.is_null() {
                ShowWindow(b, SW_HIDE);
            }
        }
        return 0;
    }
    if msg == WM_KEYDOWN && wparam == 0xBC && GetKeyState(0x11) < 0 {
        // Ctrl+, -> open settings
        if let Some(hub) = GLOBAL_UI.get() {
            open_settings_window(hub);
        }
        return 0;
    }
    if msg == WM_CONTEXTMENU {
        // Right-click anywhere in the edit box -> DeskPilot menu instead of the system edit menu
        if let Some(hub) = GLOBAL_UI.get() {
            let pill = hub.state.lock().unwrap().pill_hwnd as HWND;
            if !pill.is_null() {
                open_context_menu(pill, hub);
            }
        }
        return 0;
    }
    if msg == WM_PAINT {
        let ret = CallWindowProcW(ORIG_EDIT_PROC, hwnd, msg, wparam, lparam);
        if GetWindowTextLengthW(hwnd) == 0 {
            if let Some(hub) = GLOBAL_UI.get() {
                let (cue_text, cue_color, font_ui) = {
                    let st = hub.state.lock().unwrap();
                    (
                        if st.pen_hover {
                            if ink::visible() { "左键编辑，右键收起".into() } else { "屏幕标注和画图说明".into() }
                        } else {
                            edit_cue_for_status(&st.status_state, &st.status_text)
                        },
                        edit_cue_color_for(&st.status_state),
                        st.font_ui as HFONT,
                    )
                };
                HideCaret(hwnd);
                let hdc = GetDC(hwnd);
                if !hdc.is_null() {
                    let mut rc = RECT::default();
                    GetClientRect(hwnd, &mut rc);
                    rc.left += px(1);
                    let old_font = if !font_ui.is_null() {
                        SelectObject(hdc, font_ui)
                    } else {
                        ptr::null_mut()
                    };
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, cue_color);
                    let cue = if cue_text == DEFAULT_EDIT_CUE && GetFocus() == hwnd {
                        "Enter 发送，右键打开菜单"
                    } else {
                        &cue_text
                    };
                    let wide = to_wide(cue);
                    DrawTextW(
                        hdc,
                        wide.as_ptr(),
                        (wide.len() - 1) as i32,
                        &mut rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                    if !old_font.is_null() {
                        SelectObject(hdc, old_font);
                    }
                    ReleaseDC(hwnd, hdc);
                }
                ShowCaret(hwnd);
            }
        }
        return ret;
    }
    if msg == WM_SETFOCUS || msg == WM_KILLFOCUS {
        let ret = CallWindowProcW(ORIG_EDIT_PROC, hwnd, msg, wparam, lparam);
        InvalidateRect(hwnd, ptr::null(), TRUE);
        if let Some(hub) = GLOBAL_UI.get() {
            let pill = hub.state.lock().unwrap().pill_hwnd as HWND;
            if !pill.is_null() {
                update_motion(pill, hub);
            }
        }
        return ret;
    }
    CallWindowProcW(ORIG_EDIT_PROC, hwnd, msg, wparam, lparam)
}

fn apply_tts_config(hub: &UiHub, next: VoiceTtsConfig) {
    let (tts_opt, voice_opt) = {
        let st = hub.state.lock().unwrap();
        (st.tts.clone(), st.voice.clone())
    };
    if let Some(t) = tts_opt {
        if !next.enabled {
            t.cancel();
        }
        t.set_config(next.clone());
    }
    if let Some(v) = voice_opt {
        let _ = v.update_tts_config(next);
    }
}

fn current_tts_config(hub: &UiHub) -> VoiceTtsConfig {
    let st = hub.state.lock().unwrap();
    if let Some(t) = st.tts.as_ref() {
        return t.config();
    }
    if let Some(v) = st.voice.as_ref() {
        return v.tts_config();
    }
    VoiceTtsConfig::default()
}

fn clear_speakable_and_cancel_tts(hub: &UiHub) {
    let tts_opt = {
        let mut st = hub.state.lock().unwrap();
        st.last_speakable_turn = None;
        st.tts.clone()
    };
    if let Some(t) = tts_opt {
        t.cancel();
    }
}

unsafe fn open_context_menu(hwnd: HWND, hub: &UiHub) {
    let menu = CreatePopupMenu();
    let s1 = to_wide("新建会话 / 重置上下文");
    let s_resume = to_wide("恢复上次会话");
    let s2 = to_wide("设置（模型与思考挡位）…");
    let s3 = to_wide(if is_paused() {
        "恢复键鼠控制"
    } else {
        "暂停键鼠控制 (F9)"
    });
    let s4 = to_wide("打开运行日志 (.run.log)");
    let s5 = to_wide("退出 DeskPilot");

    let s_prov = to_wide("管理 / 添加模型供应商...");
    AppendMenuW(menu, MF_STRING, MENU_NEW_SESSION, s1.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_RESUME_SESSION, s_resume.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_INK, to_wide("屏幕标注…").as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_CANVAS, to_wide("画图说明…").as_ptr());
    let (mode, voice) = ink::preferences();
    AppendMenuW(menu, MF_STRING, MENU_INK_MODE, to_wide(mode).as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_INK_VOICE, to_wide(voice).as_ptr());
    if ink::visible() {
        AppendMenuW(menu, MF_STRING, MENU_INK_REPLAY, to_wide("从头逐笔重播").as_ptr());
    }
    AppendMenuW(menu, MF_STRING, MENU_HIDE_INK, to_wide("收起标注和画布").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_SETTINGS, s2.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_MANAGE_PROVIDERS, s_prov.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_TOGGLE_PAUSE, s3.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    let sv_fast = to_wide("语音模型：切换极速 SenseVoice (CPU)");
    let sv_06b = to_wide("语音模型：切换 Qwen3-ASR 0.6B (GPU)");
    let sv_17b = to_wide("语音模型：切换 Qwen3-ASR 1.7B (GPU)");
    let sv_retry = to_wide("语音模型：重试加载");
    let sv_unload = to_wide("语音模型：释放 / 卸载");
    let vcfg = hub.state.lock().unwrap().voice.as_ref().map(|v| v.config()).unwrap_or_default();
    let sv_pace = to_wide(if vcfg.pace == "relaxed" {
        "语音语速：宽松 620ms（切到极速 288ms）"
    } else {
        "语音语速：极速 288ms（切到宽松 620ms）"
    });
    let sv_act = to_wide(if vcfg.activation == "hold" {
        "开麦方式：按住说话 F6（切到点击开麦）"
    } else {
        "开麦方式：点击开麦（切到按住说话 F6）"
    });
    let sv_fp = to_wide(if vcfg.fast_commands {
        "高频指令快车道：开启（点击关闭）"
    } else {
        "高频指令快车道：关闭（点击开启）"
    });
    AppendMenuW(menu, MF_STRING, MENU_VOICE_SV, sv_fast.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_06B, sv_06b.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_17B, sv_17b.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_PACE, sv_pace.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_ACTIVATION, sv_act.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_FASTPATH, sv_fp.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_RETRY, sv_retry.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_UNLOAD, sv_unload.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    let (tts_speaking, has_last) = {
        let st = hub.state.lock().unwrap();
        (st.tts_speaking, st.last_speakable_turn.is_some())
    };
    let tts_cfg = current_tts_config(hub);
    let stts_read = to_wide(if tts_speaking {
        "停止朗读"
    } else if has_last {
        "朗读上次回复"
    } else {
        "朗读上次回复（暂无）"
    });
    let tts_kind_lbl = if tts_cfg.backend == "mimo" { "云端播报" } else { "本地播报" };
    let stts_toggle = to_wide(&if tts_cfg.enabled {
        format!("{}：开启（点击关闭）", tts_kind_lbl)
    } else {
        format!("{}：关闭（点击开启）", tts_kind_lbl)
    });
    let stts_mode = to_wide(match tts_cfg.mode.as_str() {
        "auto" => "播报模式：实时播报（切到短反馈）",
        "short_feedback" => "播报模式：短反馈（切到点击朗读）",
        _ => "播报模式：点击朗读（切到实时播报）",
    });
    AppendMenuW(menu, MF_STRING, MENU_TTS_SPEAK_LAST, stts_read.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_TTS_TOGGLE, stts_toggle.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_TTS_MODE, stts_mode.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    AppendMenuW(menu, MF_STRING, MENU_OPEN_LOG, s4.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_EXIT, s5.as_ptr());

    let mut pt = POINT::default();
    GetCursorPos(&mut pt);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        ptr::null(),
    ) as usize;
    DestroyMenu(menu);

    match cmd {
        MENU_INK => ink::edit(Some(false)),
        MENU_CANVAS => ink::edit(Some(true)),
        MENU_HIDE_INK => ink::hide(),
        MENU_INK_MODE => ink::cycle_mode(),
        MENU_INK_VOICE => ink::cycle_voice(),
        MENU_INK_REPLAY => ink::replay(),
        MENU_NEW_SESSION => {
            ink::hide();
            clear_speakable_and_cancel_tts(hub);
            hub.bridge.reset_session();
        }
        MENU_RESUME_SESSION => {
            clear_speakable_and_cancel_tts(hub);
            hub.bridge.resume_last_session(None);
        }
        MENU_TTS_SPEAK_LAST => {
            let (tts_opt, tts_speaking, last_opt) = {
                let st = hub.state.lock().unwrap();
                (st.tts.clone(), st.tts_speaking, st.last_speakable_turn.clone())
            };
            if let Some(t) = tts_opt {
                if tts_speaking {
                    t.cancel();
                } else if let Some((reply_text, _)) = last_opt {
                    t.speak(reply_text);
                }
            }
        }
        MENU_TTS_TOGGLE => {
            let mut next = current_tts_config(hub);
            next.enabled = !next.enabled;
            let on = next.enabled;
            let kind_lbl = if next.backend == "mimo" { "云端播报" } else { "本地播报" };
            apply_tts_config(hub, next);
            hub.push_update(UiUpdate::Status {
                state: "ready".into(),
                text: if on {
                    format!("{}已开启", kind_lbl)
                } else {
                    format!("{}已关闭", kind_lbl)
                },
            });
        }
        MENU_TTS_MODE => {
            let mut next = current_tts_config(hub);
            next.mode = match next.mode.as_str() {
                "auto" => "short_feedback".into(),
                "short_feedback" => "on_demand".into(),
                _ => "auto".into(),
            };
            let mode_lbl = match next.mode.as_str() {
                "auto" => "播报模式：实时播报",
                "short_feedback" => "播报模式：短反馈",
                _ => "播报模式：点击朗读",
            };
            apply_tts_config(hub, next);
            hub.push_update(UiUpdate::Status {
                state: "ready".into(),
                text: mode_lbl.into(),
            });
        }
        MENU_VOICE_SV => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                v.switch_model("sensevoice");
            }
        }
        MENU_VOICE_06B => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                v.switch_model("qwen-0.6b");
            }
        }
        MENU_VOICE_17B => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                v.switch_model("qwen-1.7b");
            }
        }
        MENU_VOICE_PACE => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                let next = if v.config().pace == "relaxed" { "fast" } else { "relaxed" };
                let _ = v.set_pace(next);
                hub.push_update(UiUpdate::Status {
                    state: "ready".into(),
                    text: if next == "relaxed" { "语音语速：宽松 (620ms)" } else { "语音语速：极速 (288ms)" }.into(),
                });
            }
        }
        MENU_VOICE_ACTIVATION => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                let next = if v.config().activation == "hold" { "tap" } else { "hold" };
                let _ = v.set_activation(next);
                hub.push_update(UiUpdate::Status {
                    state: "ready".into(),
                    text: if next == "hold" { "开麦方式：按住说话 (F6 / 按住麦克风)" } else { "开麦方式：点击开麦" }.into(),
                });
            }
        }
        MENU_VOICE_FASTPATH => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                let next = !v.config().fast_commands;
                let _ = v.set_fast_commands(next);
                hub.push_update(UiUpdate::Status {
                    state: "ready".into(),
                    text: if next { "高频指令快车道已开启" } else { "高频指令快车道已关闭" }.into(),
                });
            }
        }
        MENU_VOICE_RETRY => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                v.retry();
            }
        }
        MENU_VOICE_UNLOAD => {
            if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                v.unload();
            }
        }
        MENU_SETTINGS => open_settings_window(hub),
        MENU_MANAGE_PROVIDERS => open_provider_manager_window(hub, None),
        MENU_TOGGLE_PAUSE => {
            let next = !is_paused();
            set_paused(next);
            hub.push_update(UiUpdate::Status {
                state: if next { "paused" } else { "ready" }.into(),
                text: if next { "已暂停桌面控制" } else { "桌面控制已恢复" }.into(),
            });
        }
        MENU_OPEN_LOG => {
            let log_path = hub.app_dir.join(".run.log");
            let _ = std::process::Command::new("notepad.exe").arg(log_path).spawn();
        }
        MENU_EXIT => {
            ALLOW_EXIT.store(true, Ordering::SeqCst);
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        _ => {}
    }
}

unsafe extern "system" fn pill_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hub = match GLOBAL_UI.get() {
        Some(h) => h,
        None => return DefWindowProcW(hwnd, msg, wparam, lparam),
    };

    match msg {
        WM_UI_WAKE => {
            loop {
                let item = hub.queue.lock().unwrap().pop_front();
                let Some(upd) = item else { break };
                let upd = match &upd {
                    UiUpdate::Bubble { kind, .. } if kind == "done" => ink::defer_finish(upd),
                    UiUpdate::TurnSpeakable { .. } => ink::defer_finish(upd),
                    _ => Some(upd),
                };
                let Some(upd) = upd else { continue };
                match upd {
                    UiUpdate::Ink(req) => ink::receive(req),
                    UiUpdate::LessonStart { seq, drawing, instant, voice } => ink::begin(seq, drawing, instant, voice),
                    UiUpdate::LessonEnd { seq, success } => ink::end(seq, success),
                    UiUpdate::Status { state, text } => {
                        let bridge_running = hub.bridge.is_running();
                        let now = Instant::now();
                        let visual_update = {
                            let mut st = hub.state.lock().unwrap();
                            let ui = &mut *st;
                            let apply_visual = apply_task_timer_transition(
                                &mut ui.task_started_at,
                                &mut ui.last_task_elapsed,
                                &mut ui.task_timer_outcome,
                                &mut ui.last_timer_secs,
                                &state,
                                &text,
                                bridge_running,
                                now,
                            );
                            if apply_visual {
                                ui.status_state = state.clone();
                                ui.status_text = text;
                                let cue = edit_cue_for_status(&ui.status_state, &ui.status_text);
                                Some((state, ui.edit_hwnd as HWND, cue))
                            } else {
                                None
                            }
                        };
                        if let Some((st_name, edit_hwnd, cue)) = visual_update {
                            set_border(hwnd, border_color_for(&st_name));
                            update_motion(hwnd, hub);
                            apply_edit_cue(edit_hwnd, &cue);
                            InvalidateRect(hwnd, ptr::null(), FALSE);
                        }
                    }
                    UiUpdate::Bubble { text, kind } => {
                        let changed = {
                            let mut st = hub.state.lock().unwrap();
                            let changed = st.bubble_text != text || st.bubble_kind != kind;
                            let is_streaming = kind == "live" || kind == "partial";
                            if changed && (!is_streaming || st.bubble_kind != kind) {
                                st.animation.reveal();
                                if kind == "done" {
                                    st.animation.celebrate();
                                }
                            }
                            st.bubble_text = text;
                            st.bubble_kind = kind;
                            if changed && !is_streaming {
                                st.bubble_scroll_y = 0.0;
                                st.bubble_scroll_hold_ticks = BUBBLE_SCROLL_HOLD_TICKS;
                                st.bubble_auto_scroll = true;
                            } else if is_streaming {
                                st.bubble_auto_scroll = false;
                            }
                            changed
                        };
                        if changed {
                            reposition_bubble(hub);
                            update_motion(hwnd, hub);
                        }
                    }
                    UiUpdate::VoiceState { active, text } => {
                        let (state_for_border, edit_hwnd, cue) = {
                            let mut st = hub.state.lock().unwrap();
                            st.voice_active = active;
                            if !active {
                                st.voice_level_target = 0.0;
                                st.voice_level_bars = [0.0; 5];
                                st.voice_settling_until = None;
                            }
                            if !text.is_empty() && st.status_state != "running" {
                                st.status_state = if active { "listening".into() } else { "ready".into() };
                                st.status_text = text;
                            } else if !active && st.status_state == "listening" {
                                st.status_state = "ready".into();
                                st.status_text = "就绪".into();
                            }
                            let cue = edit_cue_for_status(&st.status_state, &st.status_text);
                            (st.status_state.clone(), st.edit_hwnd as HWND, cue)
                        };
                        if active {
                            SetTimer(hwnd, TIMER_VOICE_ANIM, 50, ptr::null());
                        } else {
                            KillTimer(hwnd, TIMER_VOICE_ANIM);
                        }
                        set_border(hwnd, border_color_for(&state_for_border));
                        update_motion(hwnd, hub);
                        apply_edit_cue(edit_hwnd, &cue);
                        InvalidateRect(hwnd, ptr::null(), FALSE);
                    }
                    UiUpdate::VoiceLevel(lvl) => {
                        let mut st = hub.state.lock().unwrap();
                        st.voice_level_target = lvl.clamp(0.0, 1.0);
                    }
                    UiUpdate::VoiceSettling { remaining_ms } => {
                        let mut st = hub.state.lock().unwrap();
                        let rem = remaining_ms.max(40);
                        st.voice_settling_total_ms = rem;
                        st.voice_settling_until = Some(Instant::now() + Duration::from_millis(rem as u64));
                    }
                    UiUpdate::VoiceContinued => {
                        let mut st = hub.state.lock().unwrap();
                        st.voice_settling_until = None;
                    }
                    UiUpdate::ReviewFill { text, reason } => {
                        let edit_hwnd = {
                            let mut st = hub.state.lock().unwrap();
                            st.bubble_text = format!("待确认（{}）：{}", review_reason_zh(&reason), text);
                            st.bubble_kind = "review".into();
                            st.animation.reveal();
                            st.bubble_scroll_y = 0.0;
                            st.bubble_scroll_hold_ticks = BUBBLE_SCROLL_HOLD_TICKS;
                            st.bubble_auto_scroll = true;
                            st.status_state = "waiting".into();
                            st.pending_review_text = Some(text.clone());
                            st.edit_hwnd as HWND
                        };
                        if !edit_hwnd.is_null() {
                            let wt = to_wide(&text);
                            SetWindowTextW(edit_hwnd, wt.as_ptr());
                        }
                        set_border(hwnd, border_color_for("waiting"));
                        update_motion(hwnd, hub);
                        reposition_bubble(hub);
                        InvalidateRect(hwnd, ptr::null(), FALSE);
                    }
                    UiUpdate::TtsState { speaking } => {
                        let bubble_hwnd = {
                            let mut st = hub.state.lock().unwrap();
                            st.tts_speaking = speaking;
                            st.bubble_hwnd as HWND
                        };
                        if !bubble_hwnd.is_null() && IsWindowVisible(bubble_hwnd) != 0 {
                            InvalidateRect(bubble_hwnd, ptr::null(), FALSE);
                        }
                    }
                    UiUpdate::TurnSpeakable {
                        reply_text,
                        short_feedback,
                    } => {
                        let (tts_opt, bubble_hwnd) = {
                            let mut st = hub.state.lock().unwrap();
                            st.last_speakable_turn = Some((reply_text.clone(), short_feedback.clone()));
                            (st.tts.clone(), st.bubble_hwnd as HWND)
                        };
                        if let Some(t) = tts_opt {
                            let cfg = t.config();
                            if cfg.enabled && !ink::owns_feedback() {
                                if cfg.mode == "auto" {
                                    t.speak(reply_text);
                                } else if cfg.mode == "short_feedback" {
                                    t.speak(short_feedback);
                                }
                            }
                        }
                        if !bubble_hwnd.is_null() && IsWindowVisible(bubble_hwnd) != 0 {
                            // The read-aloud control now reserves space on the right.
                            reposition_bubble(hub);
                        }
                    }
                }
            }
            0
        }
        WM_TIMER => {
            if wparam == ink::PLAY_TIMER {
                ink::tick();
            } else if wparam == TIMER_PILOT {
                update_motion(hwnd, hub);
            } else if wparam == TIMER_FOCUS_TRACK {
                crate::input::note_foreground(GetForegroundWindow() as isize);
                // Hold-to-Talk (PTT) polling for F6 (VK_F6 = 0x75) when activation == "hold"
                let ptt_action: Option<(Arc<VoiceController>, Option<Arc<TtsController>>, bool)> = {
                    let mut st = hub.state.lock().unwrap();
                    if let Some(v) = st.voice.clone() {
                        if v.config().activation == "hold" {
                            let down = (GetAsyncKeyState(0x75) as u16 & 0x8000) != 0;
                            if down && !st.f6_ptt_held {
                                st.f6_ptt_held = true;
                                Some((v, st.tts.clone(), true))
                            } else if !down && st.f6_ptt_held {
                                st.f6_ptt_held = false;
                                Some((v, None, false))
                            } else {
                                None
                            }
                        } else {
                            st.f6_ptt_held = false;
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some((v, tts_opt, pressed)) = ptt_action {
                    if pressed {
                        if let Some(t) = tts_opt.filter(|t| t.is_speaking()) {
                            t.cancel();
                        }
                        v.set_listening(true);
                    } else {
                        v.stop_and_flush_mic();
                    }
                    InvalidateRect(hwnd, ptr::null(), FALSE);
                }
                let need_repaint = {
                    let mut st = hub.state.lock().unwrap();
                    if let Some(started) = st.task_started_at {
                        let secs = started.elapsed().as_secs();
                        if st.last_timer_secs != Some(secs) {
                            st.last_timer_secs = Some(secs);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if need_repaint {
                    let timer_rc = area(TIMER_X, TIMER_Y, TIMER_W, TIMER_H);
                    InvalidateRect(hwnd, &timer_rc, FALSE);
                }
            } else if wparam == TIMER_VOICE_ANIM {
                let still_active = {
                    let mut st = hub.state.lock().unwrap();
                    if st.voice_active {
                        const WEIGHTS: [f32; 5] = [0.62, 0.88, 1.0, 0.84, 0.58];
                        let base = st.voice_level_target;
                        for i in 0..5 {
                            let target = (base * WEIGHTS[i]).clamp(0.06, 1.0);
                            let cur = st.voice_level_bars[i];
                            // Asymmetric damping: fast rise (+0.70), smooth decay (-0.38)
                            let next = if target > cur {
                                cur + (target - cur) * 0.70
                            } else {
                                cur + (target - cur) * 0.38
                            };
                            st.voice_level_bars[i] = next;
                        }
                        if let Some(until) = st.voice_settling_until {
                            if Instant::now() >= until {
                                st.voice_settling_until = None;
                            }
                        }
                        true
                    } else {
                        false
                    }
                };
                if still_active {
                    // The live level drives the waveform, rim and pilot together.
                    InvalidateRect(hwnd, ptr::null(), FALSE);
                } else {
                    KillTimer(hwnd, TIMER_VOICE_ANIM);
                }
            }
            0
        }
        WM_CTLCOLOREDIT => {
            let hdc = wparam as HDC;
            SetTextColor(hdc, color(INK));
            SetBkColor(hdc, color(PAPER));
            hub.state.lock().unwrap().bg_brush as LRESULT
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);
            paint_pill(hdc, hub, rc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if inside(area(PEN_X, 10, 36, 36), x, y) {
                ink::edit(None);
                return 0;
            }
            if inside(area(MIC_X, MIC_Y, MIC_W, MIC_H), x, y) {
                let (voice_opt, tts_opt) = {
                    let st = hub.state.lock().unwrap();
                    (st.voice.clone(), st.tts.clone())
                };
                if let Some(v) = voice_opt {
                    let is_hold = v.config().activation == "hold";
                    let want_open = is_hold || (!v.wants_or_is_listening() && v.mic_state() != MicState::Closing);
                    if is_hold {
                        hub.state.lock().unwrap().mic_ptt_held = true;
                        SetCapture(hwnd);
                    }
                    if want_open {
                        if let Some(t) = tts_opt.filter(|t| t.is_speaking()) {
                            // Barge-in: cancel TTS immediately, confirm silence, and let VoiceController
                            // enforce the global echo decay window across all open-mic entry points.
                            t.cancel();
                            let click_epoch = v.bump_user_intent_epoch();
                            std::thread::spawn(move || {
                                match t.cancel_and_wait(std::time::Duration::from_millis(600)) {
                                    TtsStopStatus::ConfirmedSilent => {
                                        let _ = v.set_listening_if_epoch(true, click_epoch);
                                    }
                                    TtsStopStatus::CancelTimeout | TtsStopStatus::BackendError(_) => {
                                        if let Some(h) = GLOBAL_UI.get() {
                                            h.push_update(UiUpdate::Status {
                                                state: "error".into(),
                                                text: "播报静音未确认，暂不自动开麦".into(),
                                            });
                                        }
                                    }
                                }
                            });
                            InvalidateRect(hwnd, ptr::null(), FALSE);
                            return 0;
                        }
                    }
                    if is_hold {
                        v.set_listening(true);
                    } else {
                        v.toggle();
                    }
                }
                InvalidateRect(hwnd, ptr::null(), FALSE);
                return 0;
            }
            if inside(area(SET_X, SET_Y, SET_W, SET_H), x, y) {
                open_settings_window(hub);
                return 0;
            }
            if inside(area(BTN_X, BTN_Y, BTN_W, BTN_H), x, y) {
                if hub.bridge.is_running() {
                    if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                        t.cancel();
                    }
                    hub.bridge.stop();
                } else {
                    submit_from_edit(hub);
                }
                InvalidateRect(hwnd, ptr::null(), FALSE);
                return 0;
            }
            // Start dragging pill
            let mut pt = POINT::default();
            let mut wr = RECT::default();
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut wr);
            {
                let mut st = hub.state.lock().unwrap();
                st.dragging = true;
                st.drag_offset_x = pt.x - wr.left;
                st.drag_offset_y = pt.y - wr.top;
            }
            SetCapture(hwnd);
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let (dragging, ox, oy, prev_btn, prev_mic, prev_set, prev_pilot, prev_pen) = {
                let st = hub.state.lock().unwrap();
                (
                    st.dragging,
                    st.drag_offset_x,
                    st.drag_offset_y,
                    st.btn_hover,
                    st.mic_hover,
                    st.set_hover,
                    st.pilot_hover,
                    st.pen_hover,
                )
            };
            if dragging {
                let mut pt = POINT::default();
                GetCursorPos(&mut pt);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    pt.x - ox,
                    pt.y - oy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER,
                );
                let b_vis = {
                    let b = hub.state.lock().unwrap().bubble_hwnd as HWND;
                    !b.is_null() && IsWindowVisible(b) != 0
                };
                if b_vis {
                    reposition_bubble(hub);
                }
                return 0;
            }
            let hover_btn = inside(area(BTN_X, BTN_Y, BTN_W, BTN_H), x, y);
            let hover_mic = inside(area(MIC_X, MIC_Y, MIC_W, MIC_H), x, y);
            let hover_set = inside(area(SET_X, SET_Y, SET_W, SET_H), x, y);
            let hover_pilot = x < px(58);
            let hover_pen = inside(area(PEN_X, 10, 36, 36), x, y);
            if hover_pen != prev_pen || hover_btn != prev_btn || hover_mic != prev_mic || hover_set != prev_set || hover_pilot != prev_pilot {
                track_leave(hwnd);
                let mut st = hub.state.lock().unwrap();
                st.btn_hover = hover_btn;
                st.mic_hover = hover_mic;
                st.set_hover = hover_set;
                st.pilot_hover = hover_pilot;
                st.pen_hover = hover_pen;
                let edit = st.edit_hwnd as HWND;
                drop(st);
                if hover_pen != prev_pen && !edit.is_null() {
                    InvalidateRect(edit, ptr::null(), TRUE);
                }
                update_motion(hwnd, hub);
            }
            0
        }
        WM_MOUSELEAVE => {
            let mut st = hub.state.lock().unwrap();
            st.btn_hover = false;
            st.mic_hover = false;
            st.set_hover = false;
            st.pilot_hover = false;
            let edit = st.edit_hwnd as HWND;
            let left_pen = st.pen_hover;
            st.pen_hover = false;
            drop(st);
            if left_pen && !edit.is_null() {
                InvalidateRect(edit, ptr::null(), TRUE);
            }
            update_motion(hwnd, hub);
            0
        }
        WM_LBUTTONUP => {
            let (was_drag, ptt_voice) = {
                let mut st = hub.state.lock().unwrap();
                let d = st.dragging;
                st.dragging = false;
                let ptt = if st.mic_ptt_held {
                    st.mic_ptt_held = false;
                    st.voice.clone()
                } else {
                    None
                };
                (d, ptt)
            };
            if was_drag || ptt_voice.is_some() {
                ReleaseCapture();
            }
            if let Some(v) = ptt_voice {
                v.stop_and_flush_mic();
                InvalidateRect(hwnd, ptr::null(), FALSE);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            if x < px(56) {
                open_settings_window(hub);
            }
            0
        }
        WM_RBUTTONUP => {
            if ink::visible() && inside(area(PEN_X, 10, 36, 36), lparam as i16 as i32, (lparam >> 16) as i16 as i32) {
                ink::hide();
                return 0;
            }
            open_context_menu(hwnd, hub);
            0
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let mut wr = RECT::default();
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut wr);
            let x = pt.x - wr.left;
            if x >= px(MIC_X) || (px(PEN_X)..px(PEN_X + 36)).contains(&x) {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
            } else {
                SetCursor(LoadCursorW(ptr::null_mut(), IDC_ARROW));
            }
            1
        }
        WM_SYSCOMMAND => {
            // Block Alt+F4 / SC_CLOSE; only the context-menu "退出 DeskPilot" may exit.
            if (wparam & 0xFFF0) == SC_CLOSE {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            if !ALLOW_EXIT.load(Ordering::SeqCst) {
                return 0;
            }
            shutdown_all(hub, &hub.app_dir);
            DestroyWindow(hwnd);
            0
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                shutdown_all(hub, &hub.app_dir);
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn bubble_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hub = match GLOBAL_UI.get() {
        Some(h) => h,
        None => return DefWindowProcW(hwnd, msg, wparam, lparam),
    };
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);
            paint_bubble(hdc, hub, rc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);
            let (is_done, is_review, tts_opt, tts_speaking, last_opt, edit_hwnd) = {
                let st = hub.state.lock().unwrap();
                (
                    st.bubble_kind == "done",
                    st.bubble_kind == "review",
                    st.tts.clone(),
                    st.tts_speaking,
                    st.last_speakable_turn.clone(),
                    st.edit_hwnd as HWND,
                )
            };
            if is_done && last_opt.is_some() && inside(speak_area(rc), x, y) {
                if let Some(t) = tts_opt {
                    if tts_speaking {
                        t.cancel();
                    } else if let Some((reply_text, _)) = last_opt {
                        t.speak(reply_text);
                    }
                }
                return 0;
            }
            if is_review {
                let (send, cancel) = review_buttons(rc);
                if inside(send, x, y) {
                    // Send button
                    submit_from_edit(hub);
                    ShowWindow(hwnd, SW_HIDE);
                    return 0;
                }
                if inside(cancel, x, y) {
                    // Cancel button
                    hub.state.lock().unwrap().pending_review_text = None;
                    if !edit_hwnd.is_null() {
                        let empty = to_wide("");
                        SetWindowTextW(edit_hwnd, empty.as_ptr());
                    }
                    KillTimer(hwnd, TIMER_BUBBLE_SCROLL);
                    ShowWindow(hwnd, SW_HIDE);
                    return 0;
                }
            }
            KillTimer(hwnd, TIMER_BUBBLE_SCROLL);
            ShowWindow(hwnd, SW_HIDE);
            0
        }
        WM_TIMER => {
            if wparam == TIMER_BUBBLE_SCROLL {
                let (repaint, keep_going) = {
                    let mut st = hub.state.lock().unwrap();
                    if !st.bubble_auto_scroll || st.bubble_max_scroll <= 0 {
                        (false, false)
                    } else {
                        let prev_y = st.bubble_scroll_y;
                        let (next_y, next_hold, still_running) = step_bubble_auto_scroll(
                            st.bubble_scroll_y,
                            st.bubble_max_scroll,
                            st.bubble_scroll_hold_ticks,
                        );
                        st.bubble_scroll_y = next_y;
                        st.bubble_scroll_hold_ticks = next_hold;
                        st.bubble_auto_scroll = still_running;
                        ((next_y - prev_y).abs() > 0.05, still_running)
                    }
                };
                if !keep_going {
                    KillTimer(hwnd, TIMER_BUBBLE_SCROLL);
                }
                if repaint {
                    InvalidateRect(hwnd, ptr::null(), FALSE);
                }
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) as i16) as i32;
            let changed = {
                let mut st = hub.state.lock().unwrap();
                if st.bubble_max_scroll > 0 {
                    st.bubble_auto_scroll = false;
                    let prev = st.bubble_scroll_y;
                    let next = (prev - (delta as f32 / 120.0) * px(36) as f32)
                        .clamp(0.0, st.bubble_max_scroll as f32);
                    st.bubble_scroll_y = next;
                    (next - prev).abs() > 0.05
                } else {
                    false
                }
            };
            KillTimer(hwnd, TIMER_BUBBLE_SCROLL);
            if changed {
                InvalidateRect(hwnd, ptr::null(), FALSE);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn open_settings_window(hub: &UiHub) {
    let existing = hub.state.lock().unwrap().settings_hwnd as HWND;
    if !existing.is_null() && IsWindowVisible(existing) != 0 {
        SetFocus(existing);
        return;
    }

    let hinst = GetModuleHandleW(ptr::null());
    let cls = to_wide("DeskPilotSettingsClass");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(settings_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    RegisterClassExW(&wc);

    let title = to_wide("DeskPilot 设置");
    let mut work = RECT::default();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
    let (sw, sh) = dialog_size(488, 558);
    let sx = work.left + (work.right - work.left - sw) / 2;
    let sy = work.top + (work.bottom - work.top - sh) / 2;

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        cls.as_ptr(),
        title.as_ptr(),
        WS_CAPTION | WS_SYSMENU | WS_VISIBLE | WS_CLIPCHILDREN,
        sx,
        sy,
        sw,
        sh,
        ptr::null_mut(),
        ptr::null_mut(),
        hinst,
        ptr::null_mut(),
    );
    if hwnd.is_null() {
        return;
    }
    hub.state.lock().unwrap().settings_hwnd = hwnd as isize;
    style_window(hwnd, color(LINE), true);

    let cfg = hub.bridge.config();
    let font = hub.state.lock().unwrap().font_ui as HFONT;
    let static_cls = to_wide("STATIC");
    let edit_cls = to_wide("EDIT");
    let combo_cls = to_wide("COMBOBOX");
    let btn_cls = to_wide("BUTTON");

    let mk_label = |text: &str, y: i32| {
        let w = to_wide(text);
        let h = CreateWindowExW(
            0, static_cls.as_ptr(), w.as_ptr(), WS_CHILD | WS_VISIBLE,
            px(24), px(y), px(98), px(23), hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    };

    mk_label("供应商", 66);
    let h_provider = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124), px(62), px(250), px(180), hwnd, SET_ID_PROVIDER as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_provider, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_provider, font);
    populate_settings_provider_combo(h_provider, &cfg.model_provider);

    let mgr_lbl = to_wide("管理");
    let h_mgr_prov = CreateWindowExW(
        0, btn_cls.as_ptr(), mgr_lbl.as_ptr(),
        WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
        px(382), px(59), px(82), px(32), hwnd, SET_ID_MANAGE_PROVIDERS as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_mgr_prov, WM_SETFONT, font as WPARAM, 1);

    mk_label("模型名称", 108);
    let h_model = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWN | CBS_HASSTRINGS,
        px(124), px(104), px(340), px(220), hwnd, SET_ID_MODEL as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_model, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_model, font);
    let mut models = vec![FOLLOW_CODEX_LABEL.to_string()];
    models.extend(hub.bridge.available_models());
    let mut model_idx: Option<usize> = if cfg.model.trim().is_empty() { Some(0) } else { None };
    for (i, m) in models.iter().enumerate() {
        let wm = to_wide(m);
        SendMessageW(h_model, CB_ADDSTRING, 0, wm.as_ptr() as LPARAM);
        if !cfg.model.trim().is_empty() && cfg.model.eq_ignore_ascii_case(m) {
            model_idx = Some(i);
        }
    }
    if let Some(idx) = model_idx {
        SendMessageW(h_model, CB_SETCURSEL, idx, 0);
    } else {
        let wm = to_wide(&cfg.model);
        SetWindowTextW(h_model, wm.as_ptr());
    }

    mk_label("思考档位", 150);
    let h_effort = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124), px(146), px(340), px(180), hwnd, SET_ID_EFFORT as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_effort, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_effort, font);
    let efforts = ["auto", "low", "medium", "high", "xhigh", "max", "ultra"];
    let mut sel_idx: usize = 0;
    for (i, e) in efforts.iter().enumerate() {
        let we = to_wide(e);
        SendMessageW(h_effort, CB_ADDSTRING, 0, we.as_ptr() as LPARAM);
        if cfg.reasoning_effort.eq_ignore_ascii_case(e) {
            sel_idx = i;
        }
    }
    SendMessageW(h_effort, CB_SETCURSEL, sel_idx, 0);

    mk_label("工作目录", 193);
    let w_txt = to_wide(&cfg.workdir);
    let h_work = CreateWindowExW(
        0, edit_cls.as_ptr(), w_txt.as_ptr(),
        WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL,
        px(133), px(193), px(322), px(22), hwnd, SET_ID_WORKDIR as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_work, WM_SETFONT, font as WPARAM, 1);

    let save_lbl = to_wide("保存并应用");
    let h_save = CreateWindowExW(
        0, btn_cls.as_ptr(), save_lbl.as_ptr(),
        WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
        px(346), px(508), px(118), px(34), hwnd, SET_ID_SAVE as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_save, WM_SETFONT, font as WPARAM, 1);

    let reset_lbl = to_wide("重置常驻会话");
    let h_reset = CreateWindowExW(
        0, btn_cls.as_ptr(), reset_lbl.as_ptr(),
        WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
        px(24), px(508), px(128), px(34), hwnd, SET_ID_RESET as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_reset, WM_SETFONT, font as WPARAM, 1);

    let (v_prof, v_state_lbl) = {
        let st = hub.state.lock().unwrap();
        match &st.voice {
            Some(v) => (v.active_profile(), format!("{:?}/{:?}", v.model_state(), v.mic_state())),
            None => ("未启用".into(), "-".into()),
        }
    };
    mk_label("语音模型", 293);
    let vinfo = to_wide(&format!("{} ({})", v_prof, v_state_lbl));
    let h_vinfo = CreateWindowExW(
        0, static_cls.as_ptr(), vinfo.as_ptr(), WS_CHILD | WS_VISIBLE,
        px(124), px(293), px(340), px(23), hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
    );
    SendMessageW(h_vinfo, WM_SETFONT, font as WPARAM, 1);

    for (id, x, w, label) in [
        (SET_ID_VOICE_SV, 24, 82, "极速 SV"),
        (SET_ID_VOICE_06B, 114, 66, "0.6B"),
        (SET_ID_VOICE_17B, 188, 66, "1.7B"),
        (SET_ID_VOICE_RETRY, 262, 97, "重试加载"),
        (SET_ID_VOICE_UNLOAD, 367, 97, "释放模型"),
    ] {
        let wl = to_wide(label);
        let hb = CreateWindowExW(
            0, btn_cls.as_ptr(), wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
            px(x), px(322), px(w), px(32), hwnd, id as HMENU, hinst, ptr::null_mut(),
        );
        SendMessageW(hb, WM_SETFONT, font as WPARAM, 1);
    }

    let tts_cfg = current_tts_config(hub);
    let tts_sp = hub.state.lock().unwrap().tts_speaking;
    mk_label(if tts_cfg.backend == "mimo" { "云端播报" } else { "本地播报" }, 375);
    let mode_zh = match tts_cfg.mode.as_str() {
        "auto" => "实时播报",
        "short_feedback" => "短反馈",
        _ => "点击朗读",
    };
    let tts_status = format!(
        "{} · {} · {}{}",
        if tts_cfg.backend == "mimo" { "MiMo" } else { "SAPI" },
        if tts_cfg.enabled { "已开启" } else { "已关闭" },
        mode_zh,
        if tts_sp { " (朗读中)" } else { "" }
    );
    let tinfo = to_wide(&tts_status);
    let h_tinfo = CreateWindowExW(
        0, static_cls.as_ptr(), tinfo.as_ptr(), WS_CHILD | WS_VISIBLE,
        px(124), px(375), px(340), px(23), hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
    );
    SendMessageW(h_tinfo, WM_SETFONT, font as WPARAM, 1);

    let next_mode_lbl = match tts_cfg.mode.as_str() {
        "auto" => "切到短反馈",
        "short_feedback" => "切到点击朗读",
        _ => "切到实时播报",
    };
    for (id, x, w, label) in [
        (SET_ID_TTS_TOGGLE, 24, 136, if tts_cfg.enabled { "关闭播报" } else { "开启播报" }),
        (SET_ID_TTS_MODE, 168, 152, next_mode_lbl),
        (SET_ID_TTS_STOP, 328, 136, "停止朗读"),
    ] {
        let wl = to_wide(label);
        let hb = CreateWindowExW(
            0, btn_cls.as_ptr(), wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
            px(x), px(404), px(w), px(32), hwnd, id as HMENU, hinst, ptr::null_mut(),
        );
        SendMessageW(hb, WM_SETFONT, font as WPARAM, 1);
    }
    mk_label("讲解音色", 454);
    timbre::controls(hwnd, hinst, font, &tts_cfg);
}

unsafe extern "system" fn settings_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hub = match GLOBAL_UI.get() {
        Some(h) => h,
        None => return DefWindowProcW(hwnd, msg, wparam, lparam),
    };
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => dialog_paint(hwnd, hub, false),
        WM_TIMER if wparam == timbre::TIMER => {
            timbre::poll(hwnd, hub);
            0
        }
        WM_DRAWITEM => paint_button(hub, lparam),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = wparam as HDC;
            SetTextColor(hdc, color(INK));
            SetBkColor(hdc, color(PAPER));
            hub.state.lock().unwrap().bg_brush as LRESULT
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if timbre::command(hwnd, hub, id, wparam >> 16) {
                return 0;
            }
            if id == SET_ID_MANAGE_PROVIDERS {
                let h_provider = GetDlgItem(hwnd, SET_ID_PROVIDER as i32);
                let mut current_sel: Option<String> = None;
                if !h_provider.is_null() {
                    let sel = SendMessageW(h_provider, CB_GETCURSEL, 0, 0);
                    if sel >= 0 {
                        let len = SendMessageW(h_provider, CB_GETLBTEXTLEN, sel as WPARAM, 0);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            SendMessageW(h_provider, CB_GETLBTEXT, sel as WPARAM, buf.as_mut_ptr() as LPARAM);
                            let val = from_wide(&buf);
                            if val != FOLLOW_CODEX_LABEL && !val.trim().is_empty() {
                                current_sel = Some(val);
                            }
                        }
                    }
                }
                open_provider_manager_window(hub, current_sel.as_deref());
                return 0;
            }
            if id == SET_ID_SAVE {
                if !timbre::apply(hwnd, hub) {
                    return 0;
                }
                let mut cfg = hub.bridge.config();
                let h_provider = GetDlgItem(hwnd, SET_ID_PROVIDER as i32);
                let h_model = GetDlgItem(hwnd, SET_ID_MODEL as i32);
                let h_effort = GetDlgItem(hwnd, SET_ID_EFFORT as i32);
                let h_work = GetDlgItem(hwnd, SET_ID_WORKDIR as i32);
                if !h_provider.is_null() {
                    let sel = SendMessageW(h_provider, CB_GETCURSEL, 0, 0);
                    if sel >= 0 {
                        let len = SendMessageW(h_provider, CB_GETLBTEXTLEN, sel as WPARAM, 0);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            SendMessageW(h_provider, CB_GETLBTEXT, sel as WPARAM, buf.as_mut_ptr() as LPARAM);
                            let val = from_wide(&buf);
                            cfg.model_provider = if val == FOLLOW_CODEX_LABEL { String::new() } else { val };
                        }
                    }
                }
                if !h_model.is_null() {
                    let val = get_window_text_string(h_model).trim().to_string();
                    cfg.model = if val == FOLLOW_CODEX_LABEL { String::new() } else { val };
                }
                if !h_work.is_null() {
                    cfg.workdir = get_window_text_string(h_work).trim().to_string();
                }
                if !h_effort.is_null() {
                    let sel = SendMessageW(h_effort, CB_GETCURSEL, 0, 0);
                    if sel >= 0 {
                        let len = SendMessageW(h_effort, CB_GETLBTEXTLEN, sel as WPARAM, 0);
                        if len > 0 {
                            let mut buf = vec![0u16; (len + 1) as usize];
                            SendMessageW(h_effort, CB_GETLBTEXT, sel as WPARAM, buf.as_mut_ptr() as LPARAM);
                            cfg.reasoning_effort = from_wide(&buf);
                        }
                    }
                }
                hub.bridge.update_config(cfg);
                DestroyWindow(hwnd);
                return 0;
            }
            if id == SET_ID_RESET {
                clear_speakable_and_cancel_tts(hub);
                hub.bridge.reset_session();
                DestroyWindow(hwnd);
                return 0;
            }
            if id == SET_ID_TTS_TOGGLE || id == SET_ID_TTS_MODE || id == SET_ID_TTS_STOP {
                match id {
                    SET_ID_TTS_TOGGLE => {
                        let mut next = current_tts_config(hub);
                        next.enabled = !next.enabled;
                        apply_tts_config(hub, next);
                    }
                    SET_ID_TTS_MODE => {
                        let mut next = current_tts_config(hub);
                        next.mode = match next.mode.as_str() {
                            "auto" => "short_feedback".into(),
                            "short_feedback" => "on_demand".into(),
                            _ => "auto".into(),
                        };
                        apply_tts_config(hub, next);
                    }
                    SET_ID_TTS_STOP => {
                        if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                            t.cancel();
                        }
                    }
                    _ => {}
                }
                DestroyWindow(hwnd);
                return 0;
            }
            if id == SET_ID_VOICE_SV || id == SET_ID_VOICE_06B || id == SET_ID_VOICE_17B || id == SET_ID_VOICE_RETRY || id == SET_ID_VOICE_UNLOAD {
                if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                    match id {
                        SET_ID_VOICE_SV => v.switch_model("sensevoice"),
                        SET_ID_VOICE_06B => v.switch_model("qwen-0.6b"),
                        SET_ID_VOICE_17B => v.switch_model("qwen-1.7b"),
                        SET_ID_VOICE_RETRY => v.retry(),
                        SET_ID_VOICE_UNLOAD => v.unload(),
                        _ => {}
                    }
                }
                DestroyWindow(hwnd);
                return 0;
            }
            0
        }
        WM_DESTROY => {
            timbre::stop(hwnd, hub);
            hub.state.lock().unwrap().settings_hwnd = 0;
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn populate_settings_provider_combo(h_provider: HWND, selected: &str) {
    if h_provider.is_null() {
        return;
    }
    SendMessageW(h_provider, CB_RESETCONTENT, 0, 0);
    let mut providers = vec![FOLLOW_CODEX_LABEL.to_string()];
    providers.extend(crate::codex_bridge::codex_configured_providers());
    let mut prov_idx: usize = 0;
    for (i, p) in providers.iter().enumerate() {
        let wp = to_wide(p);
        SendMessageW(h_provider, CB_ADDSTRING, 0, wp.as_ptr() as LPARAM);
        if !selected.trim().is_empty() && selected.trim().eq_ignore_ascii_case(p) {
            prov_idx = i;
        }
    }
    SendMessageW(h_provider, CB_SETCURSEL, prov_idx, 0);
}

unsafe fn refresh_settings_provider_combo(hub: &UiHub, select_provider: Option<&str>) {
    let settings_hwnd = hub.state.lock().unwrap().settings_hwnd as HWND;
    if settings_hwnd.is_null() || IsWindow(settings_hwnd) == 0 {
        return;
    }
    let h_provider = GetDlgItem(settings_hwnd, SET_ID_PROVIDER as i32);
    if h_provider.is_null() {
        return;
    }
    let target = match select_provider {
        Some(s) => s.to_string(),
        None => hub.bridge.config().model_provider,
    };
    populate_settings_provider_combo(h_provider, &target);
}

unsafe fn combo_selected_text(h_combo: HWND) -> Option<String> {
    if h_combo.is_null() {
        return None;
    }
    let sel = SendMessageW(h_combo, CB_GETCURSEL, 0, 0);
    if sel < 0 {
        return None;
    }
    let len = SendMessageW(h_combo, CB_GETLBTEXTLEN, sel as WPARAM, 0);
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    SendMessageW(h_combo, CB_GETLBTEXT, sel as WPARAM, buf.as_mut_ptr() as LPARAM);
    Some(from_wide(&buf))
}

unsafe fn set_ctrl_text(hwnd: HWND, id: usize, text: &str) {
    let h = GetDlgItem(hwnd, id as i32);
    if !h.is_null() {
        let w = to_wide(text);
        SetWindowTextW(h, w.as_ptr());
    }
}

unsafe fn sync_provider_auth_controls(hwnd: HWND) {
    let h_mode = GetDlgItem(hwnd, PROV_ID_AUTH_MODE as i32);
    let h_val = GetDlgItem(hwnd, PROV_ID_AUTH_VAL as i32);
    if h_mode.is_null() || h_val.is_null() {
        return;
    }
    let mode_idx = SendMessageW(h_mode, CB_GETCURSEL, 0, 0);
    match mode_idx {
        0 => {
            set_ctrl_text(hwnd, PROV_ID_AUTH_LBL, "API Key");
            EnableWindow(h_val, TRUE);
        }
        1 => {
            set_ctrl_text(hwnd, PROV_ID_AUTH_LBL, "环境变量名");
            EnableWindow(h_val, TRUE);
        }
        _ => {
            set_ctrl_text(hwnd, PROV_ID_AUTH_LBL, "认证值");
            set_ctrl_text(hwnd, PROV_ID_AUTH_VAL, "");
            EnableWindow(h_val, FALSE);
        }
    }
}

unsafe fn fill_provider_form(hwnd: HWND, provider_id: Option<&str>) {
    let h_wire = GetDlgItem(hwnd, PROV_ID_WIRE as i32);
    let h_auth = GetDlgItem(hwnd, PROV_ID_AUTH_MODE as i32);
    if let Some(pid) = provider_id {
        if let Some(spec) = crate::codex_bridge::read_codex_provider(pid) {
            set_ctrl_text(hwnd, PROV_ID_ID, &spec.id);
            set_ctrl_text(hwnd, PROV_ID_NAME, &spec.name);
            set_ctrl_text(hwnd, PROV_ID_URL, &spec.base_url);
            if !h_wire.is_null() {
                let wire_idx = if spec.wire_api.eq_ignore_ascii_case("chat") { 1 } else { 0 };
                SendMessageW(h_wire, CB_SETCURSEL, wire_idx, 0);
            }
            if !h_auth.is_null() {
                if !spec.bearer_token.trim().is_empty() {
                    SendMessageW(h_auth, CB_SETCURSEL, 0, 0);
                    sync_provider_auth_controls(hwnd);
                    set_ctrl_text(hwnd, PROV_ID_AUTH_VAL, &spec.bearer_token);
                } else if !spec.env_key.trim().is_empty() {
                    SendMessageW(h_auth, CB_SETCURSEL, 1, 0);
                    sync_provider_auth_controls(hwnd);
                    set_ctrl_text(hwnd, PROV_ID_AUTH_VAL, &spec.env_key);
                } else {
                    SendMessageW(h_auth, CB_SETCURSEL, 2, 0);
                    sync_provider_auth_controls(hwnd);
                }
            }
            set_ctrl_text(hwnd, PROV_ID_STATUS, &format!("正在编辑 [model_providers.{}]", spec.id));
            return;
        }
    }
    set_ctrl_text(hwnd, PROV_ID_ID, "");
    set_ctrl_text(hwnd, PROV_ID_NAME, "");
    set_ctrl_text(hwnd, PROV_ID_URL, "https://");
    if !h_wire.is_null() {
        SendMessageW(h_wire, CB_SETCURSEL, 0, 0);
    }
    if !h_auth.is_null() {
        SendMessageW(h_auth, CB_SETCURSEL, 0, 0);
    }
    sync_provider_auth_controls(hwnd);
    set_ctrl_text(hwnd, PROV_ID_AUTH_VAL, "");
    set_ctrl_text(hwnd, PROV_ID_STATUS, "填写后点击“保存并选中”，自动写入 ~/.codex/config.toml");
}

unsafe fn populate_existing_providers_combo(hwnd: HWND, select_id: Option<&str>) {
    let h_existing = GetDlgItem(hwnd, PROV_ID_EXISTING as i32);
    if h_existing.is_null() {
        return;
    }
    SendMessageW(h_existing, CB_RESETCONTENT, 0, 0);
    let w_new = to_wide(NEW_PROVIDER_LABEL);
    SendMessageW(h_existing, CB_ADDSTRING, 0, w_new.as_ptr() as LPARAM);
    let custom = crate::codex_bridge::codex_custom_providers();
    let mut sel_idx: usize = 0;
    for (i, p) in custom.iter().enumerate() {
        let wp = to_wide(p);
        SendMessageW(h_existing, CB_ADDSTRING, 0, wp.as_ptr() as LPARAM);
        if let Some(target) = select_id {
            if target.eq_ignore_ascii_case(p) {
                sel_idx = i + 1;
            }
        }
    }
    SendMessageW(h_existing, CB_SETCURSEL, sel_idx, 0);
    if sel_idx == 0 {
        fill_provider_form(hwnd, None);
    } else {
        fill_provider_form(hwnd, custom.get(sel_idx - 1).map(|s| s.as_str()));
    }
}

unsafe fn open_provider_manager_window(hub: &UiHub, preselect: Option<&str>) {
    let existing = hub.state.lock().unwrap().provider_mgr_hwnd as HWND;
    if !existing.is_null() && IsWindow(existing) != 0 {
        populate_existing_providers_combo(existing, preselect);
        SetForegroundWindow(existing);
        return;
    }
    let hinst = GetModuleHandleW(ptr::null());
    let cls = to_wide("DeskPilotProviderMgrWnd");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(provider_mgr_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
        hbrBackground: ptr::null_mut(),
        lpszMenuName: ptr::null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    RegisterClassExW(&wc);

    let title = to_wide("供应商管理");
    let mut work = RECT::default();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
    let (sw, sh) = dialog_size(528, 472);
    let sx = work.left + (work.right - work.left - sw) / 2;
    let sy = work.top + (work.bottom - work.top - sh) / 2;

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        cls.as_ptr(),
        title.as_ptr(),
        WS_CAPTION | WS_SYSMENU | WS_VISIBLE | WS_CLIPCHILDREN,
        sx,
        sy,
        sw,
        sh,
        ptr::null_mut(),
        ptr::null_mut(),
        hinst,
        ptr::null_mut(),
    );
    if hwnd.is_null() {
        return;
    }
    hub.state.lock().unwrap().provider_mgr_hwnd = hwnd as isize;
    style_window(hwnd, color(LINE), true);

    let font = hub.state.lock().unwrap().font_ui as HFONT;
    let static_cls = to_wide("STATIC");
    let edit_cls = to_wide("EDIT");
    let combo_cls = to_wide("COMBOBOX");
    let btn_cls = to_wide("BUTTON");

    let mk_label = |text: &str, y: i32, id: usize| {
        let w = to_wide(text);
        let h = CreateWindowExW(
            0,
            static_cls.as_ptr(),
            w.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            px(24),
            px(y),
            px(98),
            px(23),
            hwnd,
            id as HMENU,
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    };

    mk_label("已有供应商", 66, 0);
    let h_existing = CreateWindowExW(
        0,
        combo_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124),
        px(62),
        px(380),
        px(200),
        hwnd,
        PROV_ID_EXISTING as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_existing, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_existing, font);

    mk_label("供应商 ID", 108, 0);
    let h_id = CreateWindowExW(
        0,
        edit_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
        px(133),
        px(109),
        px(362),
        px(22),
        hwnd,
        PROV_ID_ID as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_id, WM_SETFONT, font as WPARAM, 1);

    mk_label("显示名称", 150, 0);
    let h_name = CreateWindowExW(
        0,
        edit_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
        px(133),
        px(151),
        px(362),
        px(22),
        hwnd,
        PROV_ID_NAME as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_name, WM_SETFONT, font as WPARAM, 1);

    mk_label("Base URL", 192, 0);
    let h_url = CreateWindowExW(
        0,
        edit_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
        px(133),
        px(193),
        px(362),
        px(22),
        hwnd,
        PROV_ID_URL as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_url, WM_SETFONT, font as WPARAM, 1);

    mk_label("接口协议", 234, 0);
    let h_wire = CreateWindowExW(
        0,
        combo_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124),
        px(230),
        px(380),
        px(140),
        hwnd,
        PROV_ID_WIRE as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_wire, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_wire, font);
    for w_opt in ["responses (OpenAI Responses API)", "chat (Chat Completions)"] {
        let ww = to_wide(w_opt);
        SendMessageW(h_wire, CB_ADDSTRING, 0, ww.as_ptr() as LPARAM);
    }

    mk_label("认证方式", 276, 0);
    let h_auth = CreateWindowExW(
        0,
        combo_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124),
        px(272),
        px(380),
        px(140),
        hwnd,
        PROV_ID_AUTH_MODE as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_auth, WM_SETFONT, font as WPARAM, 1);
    style_combo(h_auth, font);
    for a_opt in [
        "直接填写 API Key (experimental_bearer_token)",
        "系统环境变量名 (env_key)",
        "无需密钥 (本地服务)",
    ] {
        let wa = to_wide(a_opt);
        SendMessageW(h_auth, CB_ADDSTRING, 0, wa.as_ptr() as LPARAM);
    }

    mk_label("API Key", 318, PROV_ID_AUTH_LBL);
    let h_val = CreateWindowExW(
        0,
        edit_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL,
        px(133),
        px(319),
        px(362),
        px(22),
        hwnd,
        PROV_ID_AUTH_VAL as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_val, WM_SETFONT, font as WPARAM, 1);

    let h_status = CreateWindowExW(
        0,
        static_cls.as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE,
        px(24),
        px(360),
        px(480),
        px(40),
        hwnd,
        PROV_ID_STATUS as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(h_status, WM_SETFONT, font as WPARAM, 1);

    for (id, x, w, label) in [
        (PROV_ID_DELETE, 24, 106, "删除当前"),
        (PROV_ID_CANCEL, 290, 82, "取消"),
        (PROV_ID_SAVE, 380, 124, "保存并选中"),
    ] {
        let wl = to_wide(label);
        let hb = CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_OWNERDRAW,
            px(x),
            px(422),
            px(w),
            px(34),
            hwnd,
            id as HMENU,
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(hb, WM_SETFONT, font as WPARAM, 1);
    }

    populate_existing_providers_combo(hwnd, preselect);
}

unsafe extern "system" fn provider_mgr_wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let hub = match GLOBAL_UI.get() {
        Some(h) => h,
        None => return DefWindowProcW(hwnd, msg, wparam, lparam),
    };
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => dialog_paint(hwnd, hub, true),
        WM_DRAWITEM => paint_button(hub, lparam),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = wparam as HDC;
            let status = lparam as HWND == GetDlgItem(hwnd, PROV_ID_STATUS as i32);
            SetTextColor(hdc, color(if status { IRIS } else { INK }));
            SetBkColor(hdc, color(PAPER));
            hub.state.lock().unwrap().bg_brush as LRESULT
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            let code = (wparam >> 16) & 0xFFFF;
            if id == PROV_ID_EXISTING && code == CBN_SELCHANGE {
                let h_existing = GetDlgItem(hwnd, PROV_ID_EXISTING as i32);
                if let Some(sel) = combo_selected_text(h_existing) {
                    if sel == NEW_PROVIDER_LABEL {
                        fill_provider_form(hwnd, None);
                    } else {
                        fill_provider_form(hwnd, Some(&sel));
                    }
                }
                return 0;
            }
            if id == PROV_ID_AUTH_MODE && code == CBN_SELCHANGE {
                sync_provider_auth_controls(hwnd);
                return 0;
            }
            if id == PROV_ID_CANCEL {
                DestroyWindow(hwnd);
                return 0;
            }
            if id == PROV_ID_DELETE {
                let id_txt = get_window_text_string(GetDlgItem(hwnd, PROV_ID_ID as i32))
                    .trim()
                    .to_string();
                if id_txt.is_empty() {
                    set_ctrl_text(hwnd, PROV_ID_STATUS, "请先选择要删除的已有供应商");
                    return 0;
                }
                match crate::codex_bridge::delete_codex_provider(&id_txt) {
                    Ok(true) => {
                        let mut cfg = hub.bridge.config();
                        if cfg.model_provider.eq_ignore_ascii_case(&id_txt) {
                            cfg.model_provider.clear();
                            hub.bridge.update_config(cfg);
                        }
                        refresh_settings_provider_combo(hub, None);
                        populate_existing_providers_combo(hwnd, None);
                        set_ctrl_text(hwnd, PROV_ID_STATUS, &format!("已删除供应商 {}", id_txt));
                    }
                    Ok(false) => {
                        set_ctrl_text(
                            hwnd,
                            PROV_ID_STATUS,
                            &format!("config.toml 中未找到 [model_providers.{}]", id_txt),
                        );
                    }
                    Err(err) => {
                        set_ctrl_text(hwnd, PROV_ID_STATUS, &format!("删除失败：{}", err));
                    }
                }
                return 0;
            }
            if id == PROV_ID_SAVE {
                let raw_id = get_window_text_string(GetDlgItem(hwnd, PROV_ID_ID as i32));
                let raw_name = get_window_text_string(GetDlgItem(hwnd, PROV_ID_NAME as i32));
                let raw_url = get_window_text_string(GetDlgItem(hwnd, PROV_ID_URL as i32));
                let wire_idx = SendMessageW(GetDlgItem(hwnd, PROV_ID_WIRE as i32), CB_GETCURSEL, 0, 0);
                let wire_api = if wire_idx == 1 { "chat" } else { "responses" }.to_string();
                let auth_idx = SendMessageW(GetDlgItem(hwnd, PROV_ID_AUTH_MODE as i32), CB_GETCURSEL, 0, 0);
                let auth_val = get_window_text_string(GetDlgItem(hwnd, PROV_ID_AUTH_VAL as i32))
                    .trim()
                    .to_string();
                if auth_idx == 0 && auth_val.is_empty() {
                    set_ctrl_text(hwnd, PROV_ID_STATUS, "请填写 API Key，或将认证方式切换为“无需密钥”");
                    return 0;
                }
                if auth_idx == 1 && auth_val.is_empty() {
                    set_ctrl_text(hwnd, PROV_ID_STATUS, "请填写系统环境变量名（如 DEEPSEEK_API_KEY）");
                    return 0;
                }
                let spec = crate::codex_bridge::CodexProviderSpec {
                    id: raw_id.trim().to_string(),
                    name: raw_name.trim().to_string(),
                    base_url: raw_url.trim().to_string(),
                    wire_api,
                    bearer_token: if auth_idx == 0 { auth_val.clone() } else { String::new() },
                    env_key: if auth_idx == 1 { auth_val } else { String::new() },
                };
                match crate::codex_bridge::save_codex_provider(&spec) {
                    Ok(()) => {
                        let settings_open = {
                            let h = hub.state.lock().unwrap().settings_hwnd as HWND;
                            !h.is_null() && IsWindow(h) != 0
                        };
                        if settings_open {
                            refresh_settings_provider_combo(hub, Some(&spec.id));
                        } else {
                            let mut cfg = hub.bridge.config();
                            cfg.model_provider = spec.id.clone();
                            hub.bridge.update_config(cfg);
                        }
                        hub.push_update(UiUpdate::Bubble {
                            text: format!(
                                "已保存供应商 {}（{}）{}",
                                spec.id,
                                spec.base_url,
                                if settings_open {
                                    "，请在设置窗口点击“保存并应用”切换"
                                } else {
                                    "，已自动切换生效"
                                }
                            ),
                            kind: "done".into(),
                        });
                        DestroyWindow(hwnd);
                    }
                    Err(err) => {
                        set_ctrl_text(hwnd, PROV_ID_STATUS, &format!("保存失败：{}", err));
                    }
                }
                return 0;
            }
            0
        }
        WM_DESTROY => {
            hub.state.lock().unwrap().provider_mgr_hwnd = 0;
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[link(name = "user32")]
extern "system" {
    fn GetDlgItem(hDlg: HWND, nIDDlgItem: INT) -> HWND;
}

fn shutdown_all(hub: &UiHub, app_dir: &PathBuf) {
    let (tts, voice) = {
        let st = hub.state.lock().unwrap();
        (st.tts.clone(), st.voice.clone())
    };
    if let Some(t) = tts {
        t.shutdown();
    }
    if let Some(v) = voice {
        v.shutdown();
    }
    hub.bridge.shutdown();
    crate::input::release_all_modifiers();
    crate::daemon::cleanup_daemon_state(app_dir);
}

pub fn run_ui_loop(
    app_dir: PathBuf,
    resource_root: PathBuf,
    diag_recorder: Option<PathBuf>,
    cfg: BridgeConfig,
) -> Result<(), String> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(-4);
    }

    let queue = Mutex::new(VecDeque::new());
    let bg_brush = unsafe { CreateSolidBrush(color(PAPER)) as isize };
    let font_ui = unsafe { make_font(15, 400) as isize };
    let font_bold = unsafe { make_font(17, 700) as isize };
    let font_small = unsafe { make_font(14, 400) as isize };
    let font_timer = unsafe { make_font_face(14, 600, "Segoe UI") as isize };

    let on_bridge_event = Arc::new(move |ev: BridgeEvent| {
        if let Some(hub) = GLOBAL_UI.get() {
            match ev {
                BridgeEvent::LessonStart { seq, drawing, instant, voice } => {
                    hub.push_update(UiUpdate::LessonStart { seq, drawing, instant, voice });
                }
                BridgeEvent::LessonEnd { seq, success } => {
                    hub.push_update(UiUpdate::LessonEnd { seq, success });
                }
                BridgeEvent::Status { state, text } => {
                    hub.push_update(UiUpdate::Status { state, text });
                }
                BridgeEvent::Bubble { text, kind } => {
                    hub.push_update(UiUpdate::Bubble { text, kind });
                }
                BridgeEvent::TurnSucceeded {
                    reply_text,
                    short_feedback,
                    ..
                } => {
                    hub.push_update(UiUpdate::TurnSpeakable {
                        reply_text,
                        short_feedback,
                    });
                }
                BridgeEvent::Log(_) => {}
            }
        }
    });

    let bridge = CodexBridge::new(app_dir.clone(), cfg, on_bridge_event);
    if let Some(ref rec_path) = diag_recorder {
        bridge.set_diag_recorder(Some(rec_path.clone()));
    }

    // Persistent v2 voice input (CPU X-ASR + Silero VAD + CAM++ + Qwen3-ASR GPU)
    let bridge_for_voice = Arc::clone(&bridge);
    let is_diag_mode = diag_recorder.is_some();
    let bridge_for_epoch = Arc::clone(&bridge);
    let on_voice_event = Arc::new(move |ev: VoiceEvent| {
        let Some(hub) = GLOBAL_UI.get() else { return };
        match ev {
            VoiceEvent::State { active, text, .. } => {
                hub.push_update(UiUpdate::VoiceState { active, text });
            }
            VoiceEvent::SpeechStart => {
                if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                    t.cancel();
                }
                let show_listening = {
                    let st = hub.state.lock().unwrap();
                    st.bubble_kind != "partial" || st.bubble_text.trim().is_empty()
                };
                if show_listening {
                    hub.push_update(UiUpdate::Bubble {
                        text: "正在聆听…".into(),
                        kind: "partial".into(),
                    });
                }
            }
            VoiceEvent::Level(lvl) => {
                hub.push_update(UiUpdate::VoiceLevel(lvl));
            }
            VoiceEvent::Settling { remaining_ms } => {
                hub.push_update(UiUpdate::VoiceSettling { remaining_ms });
            }
            VoiceEvent::Continued => {
                hub.push_update(UiUpdate::VoiceContinued);
            }
            VoiceEvent::Partial(text) => {
                let clean = text.trim();
                if !clean.is_empty() {
                    if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                        t.cancel();
                    }
                    hub.push_update(UiUpdate::Bubble {
                        text: clean.to_string(),
                        kind: "partial".into(),
                    });
                }
            }
            VoiceEvent::Review { text, reason } => {
                hub.push_update(UiUpdate::ReviewFill { text, reason });
            }
            VoiceEvent::Blocked { reason } => {
                hub.push_update(UiUpdate::Bubble {
                    text: format!("声纹未通过（{}），已拦截", reason),
                    kind: "error".into(),
                });
            }
            VoiceEvent::Final { text, ticket } => {
                let clean = text.trim().to_string();
                if clean.is_empty() {
                    return;
                }
                if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                    t.cancel();
                }
                let fast_enabled = hub
                    .state
                    .lock()
                    .unwrap()
                    .voice
                    .as_ref()
                    .map(|v| v.config().fast_commands)
                    .unwrap_or(true);
                hub.push_update(UiUpdate::Bubble {
                    text: clean.to_string(),
                    kind: "partial".into(),
                });
                // CRITICAL: dispatch off stdout reader thread so turn/steer RPC never blocks emergency stop.
                let b_submit = Arc::clone(&bridge_for_voice);
                let is_diag = is_diag_mode;
                std::thread::spawn(move || {
                    if fast_enabled && !is_diag && !b_submit.is_running() {
                        if let Some(res) = crate::voice_fastpath::try_execute(&clean) {
                            if let Some(h) = GLOBAL_UI.get() {
                                match res {
                                    Ok(label) => h.push_update(UiUpdate::Bubble {
                                        text: format!("⚡ 已执行：{}", label),
                                        kind: "done".into(),
                                    }),
                                    Err(err) => h.push_update(UiUpdate::Bubble {
                                        text: format!("快车道未执行：{}", err),
                                        kind: "error".into(),
                                    }),
                                }
                            }
                            return;
                        }
                    }
                    if !is_diag {
                        if let Some(h) = GLOBAL_UI.get() {
                            unsafe {
                                restore_external_focus(h);
                            }
                        }
                    }
                    let _ = b_submit.submit_voice(clean, ticket);
                });
            }
            VoiceEvent::StopWord(text) => {
                if let Some(t) = hub.state.lock().unwrap().tts.clone() {
                    t.cancel();
                }
                bridge_for_voice.stop();
                set_paused(true);
                if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                    v.reset_session();
                }
                hub.push_update(UiUpdate::Status {
                    state: "paused".into(),
                    text: format!("语音急停：{}", text.trim()),
                });
            }
            VoiceEvent::Error(text) => {
                hub.push_update(UiUpdate::Bubble {
                    text: format!("语音错误：{}", text),
                    kind: "error".into(),
                });
            }
        }
    });
    let voice = VoiceController::new(
        app_dir.clone(),
        resource_root.clone(),
        on_voice_event,
        Arc::new(move || bridge_for_epoch.cancel_epoch()),
    );
    let tts_cfg = voice.tts_config();
    let tts = TtsController::new_hybrid(
        tts_cfg,
        Some(Arc::new(Arc::clone(&voice)) as Arc<dyn HalfDuplexVoice>),
        Arc::new(|speaking| {
            if let Some(h) = GLOBAL_UI.get() {
                h.push_update(UiUpdate::TtsState { speaking });
            }
        }),
    );

    let hub = Arc::new(UiHub {
        app_dir: app_dir.clone(),
        bridge: Arc::clone(&bridge),
        queue,
        state: Mutex::new(UiVisualState {
            pill_hwnd: 0,
            edit_hwnd: 0,
            bubble_hwnd: 0,
            settings_hwnd: 0,
            provider_mgr_hwnd: 0,
            status_state: "ready".into(),
            status_text: "就绪".into(),
            bubble_text: String::new(),
            bubble_kind: "live".into(),
            bubble_content_h: 0,
            bubble_max_scroll: 0,
            bubble_scroll_y: 0.0,
            bubble_auto_scroll: false,
            bubble_scroll_hold_ticks: 0,
            dragging: false,
            drag_offset_x: 0,
            drag_offset_y: 0,
            btn_hover: false,
            pen_hover: false,
            mic_hover: false,
            set_hover: false,
            voice_active: false,
            voice_level_target: 0.0,
            voice_level_bars: [0.0; 5],
            voice_settling_total_ms: 0,
            voice_settling_until: None,
            mic_ptt_held: false,
            f6_ptt_held: false,
            voice: Some(voice),
            tts: Some(tts),
            tts_speaking: false,
            last_speakable_turn: None,
            pending_review_text: None,
            task_started_at: None,
            last_task_elapsed: None,
            task_timer_outcome: TaskTimerOutcome::Idle,
            last_timer_secs: None,
            bg_brush,
            motion: motion_allowed(),
            animation: Motion::new(),
            pilot_hover: false,
            edit_hover: false,
            font_ui,
            font_bold,
            font_small,
            font_timer,
        }),
    });
    let _ = GLOBAL_UI.set(Arc::clone(&hub));
    timbre::init(&hub);

    // Start local HTTP RPC daemon
    let daemon_cb = Arc::new(|state: &str, text: &str| {
        if let Some(h) = GLOBAL_UI.get() {
            if state == "ready" && h.bridge.is_running() {
                return;
            }
            h.push_update(UiUpdate::Status {
                state: state.to_string(),
                text: text.to_string(),
            });
        }
    });
    let daemon_state = Arc::new(crate::daemon::DaemonState::new(app_dir.clone(), daemon_cb));
    let _port = crate::daemon::start_daemon_server(daemon_state)?;

    // Global F9 / Double-Esc emergency pause hook
    let bridge_for_hook = Arc::clone(&bridge);
    crate::input::start_emergency_hook(Arc::new(move || {
        if let Some(h) = GLOBAL_UI.get() {
            if let Some(t) = h.state.lock().unwrap().tts.clone() {
                t.cancel();
            }
        }
        bridge_for_hook.stop();
        if let Some(h) = GLOBAL_UI.get() {
            let reason_text = match crate::input::last_pause_reason() {
                crate::input::PauseReason::UserMouseHandoff => {
                    "已让出鼠标控制 (检测到手动接管)"
                }
                _ => "紧急暂停 (F9/双击Esc)",
            };
            h.push_update(UiUpdate::Status {
                state: "paused".into(),
                text: reason_text.into(),
            });
        }
    }));

    // Pre-warm persistent codex app-server + node_repl immediately in background (skipped in diag mode)
    if diag_recorder.is_none() {
        bridge.warmup();
    }

    unsafe {
        let hinst = GetModuleHandleW(ptr::null());

        // Register Pill class
        let pill_cls = to_wide("DeskPilotPillClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS | 0x00020000, // CS_DROPSHADOW
            lpfnWndProc: Some(pill_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: pill_cls.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        RegisterClassExW(&wc);

        // Register Bubble class
        let bub_cls = to_wide("DeskPilotBubbleClass");
        let bwc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(bubble_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: bub_cls.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        RegisterClassExW(&bwc);

        // Position bottom-center of primary work area
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        let left = work.left + (work.right - work.left - px(PILL_W)) / 2;
        let py = work.bottom - px(PILL_H + 18);

        let title = to_wide("DeskPilot");
        let pill_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            pill_cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
            left,
            py,
            px(PILL_W),
            px(PILL_H),
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if pill_hwnd.is_null() {
            return Err("CreateWindowExW(pill) failed".into());
        }
        style_window(pill_hwnd, border_color_for("ready"), false);
        clip_corners(pill_hwnd, px(PILL_W), px(PILL_H), PILL_H / 2);

        // Compact EDIT control inside pill
        let edit_cls = to_wide("EDIT");
        let empty = to_wide("");
        let edit_hwnd = CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | ES_LEFT | ES_AUTOHSCROLL,
            px(64),
            px(18),
            px(PEN_X - 68),
            px(21),
            pill_hwnd,
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(edit_hwnd, WM_SETFONT, font_ui as WPARAM, 1);
        apply_edit_cue(edit_hwnd, DEFAULT_EDIT_CUE);
        let prev = SetWindowLongPtrW(edit_hwnd, GWLP_WNDPROC, edit_subclass_proc as *const () as isize);
        ORIG_EDIT_PROC = std::mem::transmute(prev);

        // Separate WS_EX_NOACTIVATE reply bubble above pill
        let bubble_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            bub_cls.as_ptr(),
            empty.as_ptr(),
            WS_POPUP,
            left,
            py - px(70),
            px(PILL_W),
            px(60),
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if !bubble_hwnd.is_null() {
            style_window(bubble_hwnd, color(LINE), true);
            clip_corners(bubble_hwnd, px(PILL_W), px(60), 18);
        }

        {
            let mut st = hub.state.lock().unwrap();
            st.pill_hwnd = pill_hwnd as isize;
            st.edit_hwnd = edit_hwnd as isize;
            st.bubble_hwnd = bubble_hwnd as isize;
        }

        // Track the last external foreground window every 250ms so focus can be returned on submit
        SetTimer(pill_hwnd, TIMER_FOCUS_TRACK, 250, ptr::null());

        update_motion(pill_hwnd, &hub);
        ShowWindow(pill_hwnd, SW_SHOW);
        UpdateWindow(pill_hwnd);

        // Prewarm persistent voice worker in background (strictly mic_on_start = false).
        if let Some(v) = hub.state.lock().unwrap().voice.clone() {
            if let Some(err) = v.take_startup_error() {
                hub.push_update(UiUpdate::Bubble {
                    text: format!("语音配置错误：{}", err),
                    kind: "error".into(),
                });
            }
            v.prewarm();
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    shutdown_all(&hub, &app_dir);
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_targets_are_separate_and_inside_the_pill() {
        let mic = area(MIC_X, MIC_Y, MIC_W, MIC_H);
        let settings = area(SET_X, SET_Y, SET_W, SET_H);
        let submit = area(BTN_X, BTN_Y, BTN_W, BTN_H);
        assert!(px(PEN_X + 36) < px(TIMER_X));
        assert!(mic.left > px(TIMER_X + TIMER_W));
        assert!(mic.right < settings.left && settings.right < submit.left);
        assert!(submit.right < px(PILL_W) && submit.bottom < px(PILL_H));
        assert!(inside(submit, px(BTN_X + BTN_W / 2), px(PILL_H / 2)));
        assert!(!inside(submit, settings.right, px(PILL_H / 2)));
    }

    #[test]
    fn bubble_text_never_covers_review_or_playback_actions() {
        let rc = area(0, 0, PILL_W, 110);
        let review = bubble_view(rc.right, rc.bottom, true, false);
        let (send, cancel) = review_buttons(rc);
        assert!(review.bottom < send.top && send.right < cancel.left);
        assert!(cancel.right < rc.right && cancel.bottom < rc.bottom);
        let reply = bubble_view(rc.right, rc.bottom, false, true);
        assert!(reply.right < speak_area(rc).left);
    }

    #[test]
    fn format_task_elapsed_formats_mm_ss_and_hh_mm_ss() {
        assert_eq!(format_task_elapsed(Duration::from_secs(0)), "00:00");
        assert_eq!(format_task_elapsed(Duration::from_secs(5)), "00:05");
        assert_eq!(format_task_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(format_task_elapsed(Duration::from_secs(657)), "10:57");
        assert_eq!(format_task_elapsed(Duration::from_secs(3661)), "1:01:01");
    }

    #[test]
    fn task_timer_ignores_intermediate_ready_while_bridge_running() {
        let t0 = Instant::now();
        let mut started_at = None;
        let mut last_elapsed = None;
        let mut outcome = TaskTimerOutcome::Idle;
        let mut last_secs = None;

        // 1. Task starts
        assert!(apply_task_timer_transition(
            &mut started_at,
            &mut last_elapsed,
            &mut outcome,
            &mut last_secs,
            "running",
            "正在执行…",
            true,
            t0,
        ));
        assert_eq!(started_at, Some(t0));
        assert_eq!(outcome, TaskTimerOutcome::Running);

        // 2. Daemon completes a single screenshot/click RPC and sends "ready" while bridge is still running
        let t1 = t0 + Duration::from_secs(5);
        assert!(!apply_task_timer_transition(
            &mut started_at,
            &mut last_elapsed,
            &mut outcome,
            &mut last_secs,
            "ready",
            "已截屏 (1366×768)",
            true,
            t1,
        ));
        assert_eq!(started_at, Some(t0));
        assert_eq!(last_elapsed, None);
        assert_eq!(outcome, TaskTimerOutcome::Running);

        // 3. Bridge turn finishes and sends final "ready" with bridge_running = false
        let t2 = t0 + Duration::from_secs(42);
        assert!(apply_task_timer_transition(
            &mut started_at,
            &mut last_elapsed,
            &mut outcome,
            &mut last_secs,
            "ready",
            "就绪",
            false,
            t2,
        ));
        assert_eq!(started_at, None);
        assert_eq!(last_elapsed, Some(Duration::from_secs(42)));
        assert_eq!(outcome, TaskTimerOutcome::Done);
    }

    #[test]
    fn edit_cue_for_status_shows_live_phase_while_running_and_restores_default_when_ready() {
        assert_eq!(edit_cue_for_status("running", "🧠 模型思考中…"), "🧠 模型思考中…");
        assert_eq!(edit_cue_for_status("running", "⚡ CUA / js"), "⚡ CUA / js");
        assert_eq!(edit_cue_for_status("running", "⏳ 等待模型下一步…"), "⏳ 等待模型下一步…");
        assert_eq!(edit_cue_for_status("ready", "就绪"), DEFAULT_EDIT_CUE);
        assert_eq!(edit_cue_for_status("done", ""), DEFAULT_EDIT_CUE);
        assert_eq!(edit_cue_for_status("paused", "已暂停桌面控制"), "已暂停桌面控制");
        assert_eq!(edit_cue_color_for("running"), color(IRIS));
        assert_eq!(edit_cue_color_for("ready"), color(MUTED));
    }

    #[test]
    fn bubble_auto_scroll_holds_then_advances_smoothly_to_bottom() {
        assert_eq!(step_bubble_auto_scroll(0.0, 0, 10), (0.0, 0, false));
        assert_eq!(step_bubble_auto_scroll(0.0, 120, 2), (0.0, 1, true));
        assert_eq!(step_bubble_auto_scroll(0.0, 120, 1), (0.0, 0, true));
        let (y1, h1, run1) = step_bubble_auto_scroll(0.0, 120, 0);
        assert!(y1 > 0.0 && y1 < 120.0 && h1 == 0 && run1);
        let (y_end, h_end, run_end) = step_bubble_auto_scroll(119.5, 120, 0);
        assert_eq!(y_end, 120.0);
        assert_eq!(h_end, 0);
        assert!(!run_end);
    }
}
