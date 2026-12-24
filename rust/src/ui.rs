//! Native Win32 Win11 dark rounded floating pill HUD + WS_EX_NOACTIVATE reply bubble + Settings dialog + Voice input.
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

const PILL_W: i32 = 522;
const PILL_H: i32 = 46;
const TIMER_X: i32 = 330;
const TIMER_Y: i32 = 7;
const TIMER_W: i32 = 56;
const TIMER_H: i32 = 32;
const MIC_X: i32 = 392;
const MIC_Y: i32 = 7;
const MIC_W: i32 = 34;
const MIC_H: i32 = 32;
const SET_X: i32 = 432;
const SET_Y: i32 = 7;
const SET_W: i32 = 34;
const SET_H: i32 = 32;
const BTN_X: i32 = 474;
const BTN_Y: i32 = 7;
const BTN_W: i32 = 38;
const BTN_H: i32 = 32;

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
const FOLLOW_CODEX_LABEL: &str = "(跟随 Codex)";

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
    Status { state: String, text: String },
    Bubble { text: String, kind: String },
    VoiceState { active: bool, text: String },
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

/// Update task timer state on a UI status event.
/// Returns `false` if an intermediate `"ready"`/`"done"` status arrived while the bridge turn is
/// still running (e.g. from `daemon_cb` after a single screenshot/click RPC), so the caller keeps
/// the running indicator and timer intact.
const DEFAULT_EDIT_CUE: &str = "输入指令… (Enter 发送，右键菜单/双击圆点设置)";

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
    match state {
        "running" => rgb(147, 197, 253),
        "listening" => rgb(253, 164, 175),
        "waiting" | "paused" => rgb(253, 224, 71),
        "error" => rgb(252, 165, 165),
        _ => rgb(130, 145, 168),
    }
}

unsafe fn apply_edit_cue(edit_hwnd: HWND, _cue: &str) {
    if !edit_hwnd.is_null() {
        // Custom-painted in edit_subclass_proc(WM_PAINT) so it works without ComCtl32 v6 manifest.
        InvalidateRect(edit_hwnd, ptr::null(), TRUE);
    }
}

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
    pub mic_hover: bool,
    pub set_hover: bool,
    pub voice_active: bool,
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
    pub input_brush: isize,
    pub font_ui: isize,
    pub font_bold: isize,
    pub font_small: isize,
    pub font_sym: isize,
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
    match state {
        "running" => rgb(59, 130, 246),
        "listening" => rgb(244, 63, 94),
        "waiting" => rgb(245, 158, 11),
        "paused" => rgb(100, 116, 139),
        "error" => rgb(239, 68, 68),
        _ => rgb(38, 48, 66),
    }
}

fn orb_color_for(state: &str) -> COLORREF {
    match state {
        "running" => rgb(59, 130, 246),
        "listening" => rgb(244, 63, 94),
        "waiting" => rgb(245, 158, 11),
        "paused" => rgb(148, 163, 184),
        "error" => rgb(239, 68, 68),
        _ => rgb(16, 185, 129),
    }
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

unsafe fn style_win11_dark(hwnd: HWND, border_color: COLORREF) {
    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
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

unsafe fn make_font_face(px: i32, weight: i32, face: &str) -> HFONT {
    let face = to_wide(face);
    CreateFontW(
        -px,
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
    let bw = PILL_W;
    let text_w = if show_speak_btn { bw - 70 } else { bw - 44 };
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

    let extra_h = if kind == "review" { 36 } else { 0 };
    let bh = (calc.bottom + 30 + extra_h).clamp(48 + extra_h, BUBBLE_MAX_HEIGHT + extra_h);
    let viewport_h = (bh - 12 - if kind == "review" { 40 } else { 12 }).max(20);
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
    let by = (pr.top - bh - 10).max(12);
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
                        edit_cue_for_status(&st.status_state, &st.status_text),
                        edit_cue_color_for(&st.status_state),
                        st.font_ui as HFONT,
                    )
                };
                HideCaret(hwnd);
                let hdc = GetDC(hwnd);
                if !hdc.is_null() {
                    let mut rc = RECT::default();
                    GetClientRect(hwnd, &mut rc);
                    rc.left += 2;
                    let old_font = if !font_ui.is_null() {
                        SelectObject(hdc, font_ui)
                    } else {
                        ptr::null_mut()
                    };
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, cue_color);
                    let wide = to_wide(&cue_text);
                    DrawTextW(
                        hdc,
                        wide.as_ptr(),
                        (wide.len() - 1) as i32,
                        &mut rc,
                        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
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
    let s2 = to_wide("设置（模型与思考挡位）…");
    let s3 = to_wide(if is_paused() {
        "恢复键鼠控制"
    } else {
        "暂停键鼠控制 (F9)"
    });
    let s4 = to_wide("打开运行日志 (.run.log)");
    let s5 = to_wide("退出 DeskPilot");

    AppendMenuW(menu, MF_STRING, MENU_NEW_SESSION, s1.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_SETTINGS, s2.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_TOGGLE_PAUSE, s3.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
    let sv_06b = to_wide("语音模型：切换 Qwen3-ASR 0.6B");
    let sv_17b = to_wide("语音模型：切换 Qwen3-ASR 1.7B");
    let sv_retry = to_wide("语音模型：重试加载");
    let sv_unload = to_wide("语音模型：释放 / 卸载");
    AppendMenuW(menu, MF_STRING, MENU_VOICE_06B, sv_06b.as_ptr());
    AppendMenuW(menu, MF_STRING, MENU_VOICE_17B, sv_17b.as_ptr());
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
        MENU_NEW_SESSION => {
            clear_speakable_and_cancel_tts(hub);
            hub.bridge.reset_session();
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
                match upd {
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
                            apply_edit_cue(edit_hwnd, &cue);
                            InvalidateRect(hwnd, ptr::null(), FALSE);
                        }
                    }
                    UiUpdate::Bubble { text, kind } => {
                        {
                            let mut st = hub.state.lock().unwrap();
                            let changed = st.bubble_text != text || st.bubble_kind != kind;
                            let is_streaming = kind == "live" || kind == "partial";
                            st.bubble_text = text;
                            st.bubble_kind = kind;
                            if changed && !is_streaming {
                                st.bubble_scroll_y = 0.0;
                                st.bubble_scroll_hold_ticks = BUBBLE_SCROLL_HOLD_TICKS;
                                st.bubble_auto_scroll = true;
                            } else if is_streaming {
                                st.bubble_auto_scroll = false;
                            }
                        }
                        reposition_bubble(hub);
                    }
                    UiUpdate::VoiceState { active, text } => {
                        let (state_for_border, edit_hwnd, cue) = {
                            let mut st = hub.state.lock().unwrap();
                            st.voice_active = active;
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
                        set_border(hwnd, border_color_for(&state_for_border));
                        apply_edit_cue(edit_hwnd, &cue);
                        InvalidateRect(hwnd, ptr::null(), FALSE);
                    }
                    UiUpdate::ReviewFill { text, reason } => {
                        let edit_hwnd = {
                            let mut st = hub.state.lock().unwrap();
                            st.bubble_text = format!("待确认（{}）：{}", review_reason_zh(&reason), text);
                            st.bubble_kind = "review".into();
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
                            if cfg.enabled {
                                if cfg.mode == "auto" {
                                    t.speak(reply_text);
                                } else if cfg.mode == "short_feedback" {
                                    t.speak(short_feedback);
                                }
                            }
                        }
                        if !bubble_hwnd.is_null() && IsWindowVisible(bubble_hwnd) != 0 {
                            InvalidateRect(bubble_hwnd, ptr::null(), FALSE);
                        }
                    }
                }
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_FOCUS_TRACK {
                crate::input::note_foreground(GetForegroundWindow() as isize);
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
                    let timer_rc = RECT {
                        left: TIMER_X,
                        top: TIMER_Y,
                        right: TIMER_X + TIMER_W,
                        bottom: TIMER_Y + TIMER_H,
                    };
                    InvalidateRect(hwnd, &timer_rc, FALSE);
                }
            }
            0
        }
        WM_CTLCOLOREDIT => {
            let hdc = wparam as HDC;
            SetTextColor(hdc, rgb(241, 245, 249));
            SetBkColor(hdc, rgb(24, 30, 43));
            hub.state.lock().unwrap().input_brush as LRESULT
        }
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);

            let (
                state_str,
                btn_hover,
                mic_hover,
                set_hover,
                voice_active,
                task_started_at,
                last_task_elapsed,
                task_timer_outcome,
                bg_br,
                input_br,
                font_bold,
                font_small,
                font_sym,
            ) = {
                let st = hub.state.lock().unwrap();
                (
                    st.status_state.clone(),
                    st.btn_hover,
                    st.mic_hover,
                    st.set_hover,
                    st.voice_active,
                    st.task_started_at,
                    st.last_task_elapsed,
                    st.task_timer_outcome,
                    st.bg_brush as HBRUSH,
                    st.input_brush as HBRUSH,
                    st.font_bold as HFONT,
                    st.font_small as HFONT,
                    st.font_sym as HFONT,
                )
            };

            // Background
            FillRect(hdc, &rc, bg_br);

            // Input container rounded rect
            let null_pen = GetStockObject(NULL_PEN);
            let old_pen = SelectObject(hdc, null_pen);
            let old_br = SelectObject(hdc, input_br);
            RoundRect(hdc, 38, 7, 324, 39, 10, 10);
            SelectObject(hdc, old_br);

            // Status orb (left)
            let orb_br = CreateSolidBrush(orb_color_for(&state_str));
            SelectObject(hdc, orb_br);
            Ellipse(hdc, 14, 17, 26, 29);
            DeleteObject(orb_br);

            // Task timer capsule
            let (timer_label, timer_bg, timer_fg) = if let Some(started) = task_started_at {
                (
                    format_task_elapsed(started.elapsed()),
                    rgb(30, 58, 138),
                    rgb(191, 219, 254),
                )
            } else if let Some(elapsed) = last_task_elapsed {
                let (bg, fg) = match task_timer_outcome {
                    TaskTimerOutcome::Error => (rgb(69, 26, 30), rgb(252, 165, 165)),
                    TaskTimerOutcome::Stopped => (rgb(38, 46, 61), rgb(203, 213, 225)),
                    _ => (rgb(20, 48, 42), rgb(110, 231, 183)),
                };
                (format_task_elapsed(elapsed), bg, fg)
            } else {
                ("00:00".to_string(), rgb(24, 30, 43), rgb(100, 116, 139))
            };
            let timer_br = CreateSolidBrush(timer_bg);
            SelectObject(hdc, timer_br);
            RoundRect(
                hdc,
                TIMER_X,
                TIMER_Y,
                TIMER_X + TIMER_W,
                TIMER_Y + TIMER_H,
                10,
                10,
            );
            DeleteObject(timer_br);

            // Mic button
            let mic_bg = if voice_active {
                rgb(244, 63, 94)
            } else if mic_hover {
                rgb(51, 65, 85)
            } else {
                rgb(30, 41, 59)
            };
            let mic_br = CreateSolidBrush(mic_bg);
            SelectObject(hdc, mic_br);
            RoundRect(hdc, MIC_X, MIC_Y, MIC_X + MIC_W, MIC_Y + MIC_H, 10, 10);
            DeleteObject(mic_br);

            // Settings button
            let set_bg = if set_hover {
                rgb(51, 65, 85)
            } else {
                rgb(30, 41, 59)
            };
            let set_br = CreateSolidBrush(set_bg);
            SelectObject(hdc, set_br);
            RoundRect(hdc, SET_X, SET_Y, SET_X + SET_W, SET_Y + SET_H, 10, 10);
            DeleteObject(set_br);

            // Right Send/Stop button
            let running = hub.bridge.is_running();
            let btn_col = if running {
                if btn_hover { rgb(248, 113, 113) } else { rgb(239, 68, 68) }
            } else if btn_hover {
                rgb(96, 165, 250)
            } else {
                rgb(59, 130, 246)
            };
            let btn_br = CreateSolidBrush(btn_col);
            SelectObject(hdc, btn_br);
            RoundRect(hdc, BTN_X, BTN_Y, BTN_X + BTN_W, BTN_Y + BTN_H, 10, 10);
            DeleteObject(btn_br);
            SelectObject(hdc, old_pen);

            // Task timer text
            let old_font = SelectObject(hdc, font_small);
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, timer_fg);
            let mut trc = RECT {
                left: TIMER_X,
                top: TIMER_Y,
                right: TIMER_X + TIMER_W,
                bottom: TIMER_Y + TIMER_H,
            };
            let timer_w = to_wide(&timer_label);
            DrawTextW(
                hdc,
                timer_w.as_ptr(),
                (timer_w.len() - 1) as i32,
                &mut trc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            // Mic glyph
            SelectObject(hdc, font_sym);
            SetTextColor(hdc, rgb(255, 255, 255));
            let mut mrc = RECT {
                left: MIC_X,
                top: MIC_Y,
                right: MIC_X + MIC_W,
                bottom: MIC_Y + MIC_H,
            };
            let mic_glyph = to_wide("🎙");
            DrawTextW(
                hdc,
                mic_glyph.as_ptr(),
                (mic_glyph.len() - 1) as i32,
                &mut mrc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            // Settings glyph
            SetTextColor(hdc, rgb(226, 232, 240));
            let mut src = RECT {
                left: SET_X,
                top: SET_Y,
                right: SET_X + SET_W,
                bottom: SET_Y + SET_H,
            };
            let set_glyph = to_wide("⚙");
            DrawTextW(
                hdc,
                set_glyph.as_ptr(),
                (set_glyph.len() - 1) as i32,
                &mut src,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            // Send/Stop glyph
            SelectObject(hdc, font_bold);
            SetTextColor(hdc, rgb(255, 255, 255));
            let mut brc = RECT {
                left: BTN_X,
                top: BTN_Y,
                right: BTN_X + BTN_W,
                bottom: BTN_Y + BTN_H,
            };
            let glyph = to_wide(if running { "■" } else { "➤" });
            DrawTextW(
                hdc,
                glyph.as_ptr(),
                (glyph.len() - 1) as i32,
                &mut brc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_font);

            EndPaint(hwnd, &ps);
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if x >= MIC_X && x <= MIC_X + MIC_W && y >= MIC_Y && y <= MIC_Y + MIC_H {
                let (voice_opt, tts_opt) = {
                    let st = hub.state.lock().unwrap();
                    (st.voice.clone(), st.tts.clone())
                };
                if let Some(v) = voice_opt {
                    let want_open = !v.wants_or_is_listening() && v.mic_state() != MicState::Closing;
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
                    v.toggle();
                }
                InvalidateRect(hwnd, ptr::null(), FALSE);
                return 0;
            }
            if x >= SET_X && x <= SET_X + SET_W && y >= SET_Y && y <= SET_Y + SET_H {
                open_settings_window(hub);
                return 0;
            }
            if x >= BTN_X && x <= BTN_X + BTN_W && y >= BTN_Y && y <= BTN_Y + BTN_H {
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
            let (dragging, ox, oy, prev_btn, prev_mic, prev_set) = {
                let st = hub.state.lock().unwrap();
                (
                    st.dragging,
                    st.drag_offset_x,
                    st.drag_offset_y,
                    st.btn_hover,
                    st.mic_hover,
                    st.set_hover,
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
            let hover_btn = x >= BTN_X && x <= BTN_X + BTN_W && y >= BTN_Y && y <= BTN_Y + BTN_H;
            let hover_mic = x >= MIC_X && x <= MIC_X + MIC_W && y >= MIC_Y && y <= MIC_Y + MIC_H;
            let hover_set = x >= SET_X && x <= SET_X + SET_W && y >= SET_Y && y <= SET_Y + SET_H;
            if hover_btn != prev_btn || hover_mic != prev_mic || hover_set != prev_set {
                let mut st = hub.state.lock().unwrap();
                st.btn_hover = hover_btn;
                st.mic_hover = hover_mic;
                st.set_hover = hover_set;
                InvalidateRect(hwnd, ptr::null(), FALSE);
            }
            0
        }
        WM_LBUTTONUP => {
            let was = {
                let mut st = hub.state.lock().unwrap();
                let d = st.dragging;
                st.dragging = false;
                d
            };
            if was {
                ReleaseCapture();
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            if x < 38 {
                open_settings_window(hub);
            }
            0
        }
        WM_RBUTTONUP => {
            open_context_menu(hwnd, hub);
            0
        }
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            let mut wr = RECT::default();
            GetCursorPos(&mut pt);
            GetWindowRect(hwnd, &mut wr);
            let x = pt.x - wr.left;
            if x >= MIC_X {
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
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            GetClientRect(hwnd, &mut rc);

            let (
                text,
                kind,
                font_ui,
                font_small,
                font_sym,
                show_speak_btn,
                tts_speaking,
                scroll_y,
                max_scroll,
                content_h,
            ) = {
                let st = hub.state.lock().unwrap();
                let show_btn = st.bubble_kind == "done" && st.last_speakable_turn.is_some();
                (
                    st.bubble_text.clone(),
                    st.bubble_kind.clone(),
                    st.font_ui as HFONT,
                    st.font_small as HFONT,
                    st.font_sym as HFONT,
                    show_btn,
                    st.tts_speaking,
                    st.bubble_scroll_y,
                    st.bubble_max_scroll,
                    st.bubble_content_h,
                )
            };

            let card_br = CreateSolidBrush(rgb(21, 26, 36));
            FillRect(hdc, &rc, card_br);
            DeleteObject(card_br);

            SetBkMode(hdc, TRANSPARENT);
            let text_col = if kind == "error" {
                rgb(248, 113, 113)
            } else if kind == "review" {
                rgb(251, 191, 36)
            } else if kind == "partial" {
                rgb(148, 163, 184)
            } else {
                rgb(241, 245, 249)
            };
            SetTextColor(hdc, text_col);
            let old = SelectObject(hdc, font_ui);
            let is_review = kind == "review";
            let view_top = 12;
            let view_bottom = if is_review { rc.bottom - 40 } else { rc.bottom - 12 };
            let view_right = if show_speak_btn { rc.right - 56 } else { rc.right - 30 };
            let scroll_px = scroll_y.round() as i32;
            let saved_dc = SaveDC(hdc);
            IntersectClipRect(hdc, 14, view_top, view_right, view_bottom);
            let mut trc = RECT {
                left: 14,
                top: view_top - scroll_px,
                right: view_right,
                bottom: view_top - scroll_px + content_h.max(view_bottom - view_top) + 24,
            };
            let wt = to_wide(&text);
            DrawTextW(
                hdc,
                wt.as_ptr(),
                (wt.len() - 1) as i32,
                &mut trc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
            );
            RestoreDC(hdc, saved_dc);

            if max_scroll > 0 {
                let track_top = 28;
                let track_bottom = (view_bottom - 4).max(track_top + 16);
                let track_h = track_bottom - track_top;
                let track_rc = RECT {
                    left: rc.right - 10,
                    top: track_top,
                    right: rc.right - 7,
                    bottom: track_bottom,
                };
                let track_br = CreateSolidBrush(rgb(36, 45, 62));
                FillRect(hdc, &track_rc, track_br);
                DeleteObject(track_br);

                let total_h = (content_h.max(1)) as f32;
                let view_h = ((view_bottom - view_top).max(1)) as f32;
                let thumb_h = ((view_h / total_h) * (track_h as f32)).clamp(18.0, track_h as f32) as i32;
                let frac = (scroll_y / (max_scroll as f32)).clamp(0.0, 1.0);
                let thumb_top = track_top + (((track_h - thumb_h) as f32) * frac).round() as i32;
                let thumb_rc = RECT {
                    left: rc.right - 10,
                    top: thumb_top,
                    right: rc.right - 7,
                    bottom: thumb_top + thumb_h,
                };
                let thumb_br = CreateSolidBrush(rgb(56, 189, 248));
                FillRect(hdc, &thumb_rc, thumb_br);
                DeleteObject(thumb_br);
            }

            // Clickable confirm/cancel action bar for review bubbles
            if is_review {
                let send_rc = RECT {
                    left: rc.right - 134,
                    top: rc.bottom - 32,
                    right: rc.right - 74,
                    bottom: rc.bottom - 8,
                };
                let cancel_rc = RECT {
                    left: rc.right - 68,
                    top: rc.bottom - 32,
                    right: rc.right - 12,
                    bottom: rc.bottom - 8,
                };
                let send_br = CreateSolidBrush(rgb(16, 185, 129));
                FillRect(hdc, &send_rc, send_br);
                DeleteObject(send_br);
                let cancel_br = CreateSolidBrush(rgb(51, 65, 85));
                FillRect(hdc, &cancel_rc, cancel_br);
                DeleteObject(cancel_br);

                SelectObject(hdc, font_small);
                SetTextColor(hdc, rgb(255, 255, 255));
                let mut s_trc = send_rc;
                let s_lbl = to_wide("发送");
                DrawTextW(hdc, s_lbl.as_ptr(), (s_lbl.len() - 1) as i32, &mut s_trc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                SetTextColor(hdc, rgb(226, 232, 240));
                let mut c_trc = cancel_rc;
                let c_lbl = to_wide("取消");
                DrawTextW(hdc, c_lbl.as_ptr(), (c_lbl.len() - 1) as i32, &mut c_trc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

                SetTextColor(hdc, rgb(148, 163, 184));
                let mut hint_rc = RECT {
                    left: 14,
                    top: rc.bottom - 30,
                    right: rc.right - 142,
                    bottom: rc.bottom - 8,
                };
                let hint_lbl = to_wide("可点「发送」或按 Enter 发出");
                DrawTextW(hdc, hint_lbl.as_ptr(), (hint_lbl.len() - 1) as i32, &mut hint_rc, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            }

            // Optional speak/stop button on completed reply bubbles
            if show_speak_btn {
                SelectObject(hdc, font_sym);
                SetTextColor(hdc, if tts_speaking { rgb(251, 191, 36) } else { rgb(148, 163, 184) });
                let mut src = RECT {
                    left: rc.right - 52,
                    top: 4,
                    right: rc.right - 28,
                    bottom: 26,
                };
                let sp_glyph = to_wide(if tts_speaking { "⏹" } else { "🔊" });
                DrawTextW(
                    hdc,
                    sp_glyph.as_ptr(),
                    (sp_glyph.len() - 1) as i32,
                    &mut src,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }

            // Top-right close glyph
            SelectObject(hdc, font_small);
            SetTextColor(hdc, rgb(148, 163, 184));
            let mut crc = RECT {
                left: rc.right - 26,
                top: 6,
                right: rc.right - 6,
                bottom: 24,
            };
            let x_str = to_wide("×");
            DrawTextW(
                hdc,
                x_str.as_ptr(),
                1,
                &mut crc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old);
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
            if is_done && last_opt.is_some() && x >= rc.right - 52 && x <= rc.right - 28 && y >= 2 && y <= 28 {
                if let Some(t) = tts_opt {
                    if tts_speaking {
                        t.cancel();
                    } else if let Some((reply_text, _)) = last_opt {
                        t.speak(reply_text);
                    }
                }
                return 0;
            }
            if is_review && y >= rc.bottom - 34 && y <= rc.bottom - 6 {
                if x >= rc.right - 134 && x <= rc.right - 74 {
                    // Send button
                    submit_from_edit(hub);
                    ShowWindow(hwnd, SW_HIDE);
                    return 0;
                }
                if x >= rc.right - 68 && x <= rc.right - 12 {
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
                    let next = (prev - (delta as f32 / 120.0) * 36.0)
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
        hbrBackground: CreateSolidBrush(rgb(15, 18, 25)),
        lpszMenuName: ptr::null(),
        lpszClassName: cls.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    RegisterClassExW(&wc);

    let title = to_wide("DeskPilot 设置（Rust 原生引擎）");
    let mut work = RECT::default();
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
    let sw = 420;
    let sh = 426;
    let sx = work.left + (work.right - work.left - sw) / 2;
    let sy = work.top + (work.bottom - work.top - sh) / 2;

    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST,
        cls.as_ptr(),
        title.as_ptr(),
        WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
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
    style_win11_dark(hwnd, rgb(59, 130, 246));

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
            18, y, 100, 24, hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    };

    mk_label("供应商：", 20);
    let h_provider = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        120, 18, 265, 180, hwnd, SET_ID_PROVIDER as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_provider, WM_SETFONT, font as WPARAM, 1);
    let mut providers = vec![FOLLOW_CODEX_LABEL.to_string()];
    providers.extend(crate::codex_bridge::codex_configured_providers());
    let mut prov_idx: usize = 0;
    for (i, p) in providers.iter().enumerate() {
        let wp = to_wide(p);
        SendMessageW(h_provider, CB_ADDSTRING, 0, wp.as_ptr() as LPARAM);
        if !cfg.model_provider.trim().is_empty() && cfg.model_provider.eq_ignore_ascii_case(p) {
            prov_idx = i;
        }
    }
    SendMessageW(h_provider, CB_SETCURSEL, prov_idx, 0);

    mk_label("模型名称：", 60);
    let h_model = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWN | CBS_HASSTRINGS,
        120, 58, 265, 220, hwnd, SET_ID_MODEL as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_model, WM_SETFONT, font as WPARAM, 1);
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

    mk_label("思考挡位：", 100);
    let h_effort = CreateWindowExW(
        0, combo_cls.as_ptr(), ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        120, 98, 265, 180, hwnd, SET_ID_EFFORT as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_effort, WM_SETFONT, font as WPARAM, 1);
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

    mk_label("工作目录：", 140);
    let w_txt = to_wide(&cfg.workdir);
    let h_work = CreateWindowExW(
        0, edit_cls.as_ptr(), w_txt.as_ptr(),
        WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL,
        120, 138, 265, 26, hwnd, SET_ID_WORKDIR as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_work, WM_SETFONT, font as WPARAM, 1);

    let save_lbl = to_wide("保存并应用");
    let h_save = CreateWindowExW(
        0, btn_cls.as_ptr(), save_lbl.as_ptr(),
        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
        285, 195, 100, 32, hwnd, SET_ID_SAVE as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_save, WM_SETFONT, font as WPARAM, 1);

    let reset_lbl = to_wide("重置常驻会话");
    let h_reset = CreateWindowExW(
        0, btn_cls.as_ptr(), reset_lbl.as_ptr(),
        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
        160, 195, 115, 32, hwnd, SET_ID_RESET as HMENU, hinst, ptr::null_mut(),
    );
    SendMessageW(h_reset, WM_SETFONT, font as WPARAM, 1);

    let (v_prof, v_state_lbl) = {
        let st = hub.state.lock().unwrap();
        match &st.voice {
            Some(v) => (v.config().profile, format!("{:?}/{:?}", v.model_state(), v.mic_state())),
            None => ("未启用".into(), "-".into()),
        }
    };
    mk_label("语音模型：", 244);
    let vinfo = to_wide(&format!("{} ({})", v_prof, v_state_lbl));
    let h_vinfo = CreateWindowExW(
        0, static_cls.as_ptr(), vinfo.as_ptr(), WS_CHILD | WS_VISIBLE,
        120, 244, 265, 22, hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
    );
    SendMessageW(h_vinfo, WM_SETFONT, font as WPARAM, 1);

    for (id, x, w, label) in [
        (SET_ID_VOICE_06B, 18, 86, "0.6B"),
        (SET_ID_VOICE_17B, 112, 86, "1.7B"),
        (SET_ID_VOICE_RETRY, 206, 86, "重试加载"),
        (SET_ID_VOICE_UNLOAD, 300, 86, "释放模型"),
    ] {
        let wl = to_wide(label);
        let hb = CreateWindowExW(
            0, btn_cls.as_ptr(), wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
            x, 280, w, 30, hwnd, id as HMENU, hinst, ptr::null_mut(),
        );
        SendMessageW(hb, WM_SETFONT, font as WPARAM, 1);
    }

    let tts_cfg = current_tts_config(hub);
    let tts_sp = hub.state.lock().unwrap().tts_speaking;
    mk_label(if tts_cfg.backend == "mimo" { "云端播报：" } else { "本地播报：" }, 322);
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
        120, 322, 265, 22, hwnd, ptr::null_mut(), hinst, ptr::null_mut(),
    );
    SendMessageW(h_tinfo, WM_SETFONT, font as WPARAM, 1);

    let next_mode_lbl = match tts_cfg.mode.as_str() {
        "auto" => "切到短反馈",
        "short_feedback" => "切到点击朗读",
        _ => "切到实时播报",
    };
    for (id, x, w, label) in [
        (SET_ID_TTS_TOGGLE, 18, 118, if tts_cfg.enabled { "关闭播报" } else { "开启播报" }),
        (SET_ID_TTS_MODE, 146, 118, next_mode_lbl),
        (SET_ID_TTS_STOP, 274, 112, "停止朗读"),
    ] {
        let wl = to_wide(label);
        let hb = CreateWindowExW(
            0, btn_cls.as_ptr(), wl.as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON,
            x, 352, w, 30, hwnd, id as HMENU, hinst, ptr::null_mut(),
        );
        SendMessageW(hb, WM_SETFONT, font as WPARAM, 1);
    }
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
        WM_CTLCOLORSTATIC => {
            let hdc = wparam as HDC;
            SetTextColor(hdc, rgb(241, 245, 249));
            SetBkColor(hdc, rgb(15, 18, 25));
            hub.state.lock().unwrap().bg_brush as LRESULT
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if id == SET_ID_SAVE {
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
            if id == SET_ID_VOICE_06B || id == SET_ID_VOICE_17B || id == SET_ID_VOICE_RETRY || id == SET_ID_VOICE_UNLOAD {
                if let Some(v) = hub.state.lock().unwrap().voice.clone() {
                    match id {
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
            hub.state.lock().unwrap().settings_hwnd = 0;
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
    let bg_brush = unsafe { CreateSolidBrush(rgb(15, 18, 25)) as isize };
    let input_brush = unsafe { CreateSolidBrush(rgb(24, 30, 43)) as isize };
    let font_ui = unsafe { make_font(15, 400) as isize };
    let font_bold = unsafe { make_font(16, 700) as isize };
    let font_small = unsafe { make_font(14, 700) as isize };
    let font_sym = unsafe { make_font_face(16, 400, "Segoe UI Emoji") as isize };

    let on_bridge_event = Arc::new(move |ev: BridgeEvent| {
        if let Some(hub) = GLOBAL_UI.get() {
            match ev {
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
            VoiceEvent::Partial(text) => {
                let clean = text.trim();
                if !clean.is_empty() {
                    hub.push_update(UiUpdate::Bubble {
                        text: format!("🎙 [临时] {}", clean),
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
                // CRITICAL: dispatch off stdout reader thread so turn/steer RPC never blocks emergency stop.
                let b_submit = Arc::clone(&bridge_for_voice);
                let is_diag = is_diag_mode;
                std::thread::spawn(move || {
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
            mic_hover: false,
            set_hover: false,
            voice_active: false,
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
            input_brush,
            font_ui,
            font_bold,
            font_small,
            font_sym,
        }),
    });
    let _ = GLOBAL_UI.set(Arc::clone(&hub));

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
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(pill_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: ptr::null_mut(),
            hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
            hbrBackground: bg_brush as HBRUSH,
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
            hbrBackground: CreateSolidBrush(rgb(21, 26, 36)),
            lpszMenuName: ptr::null(),
            lpszClassName: bub_cls.as_ptr(),
            hIconSm: ptr::null_mut(),
        };
        RegisterClassExW(&bwc);

        // Position bottom-center of primary work area
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        let px = work.left + (work.right - work.left - PILL_W) / 2;
        let py = work.bottom - PILL_H - 18;

        let title = to_wide("DeskPilot");
        let pill_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            pill_cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE | WS_CLIPCHILDREN,
            px,
            py,
            PILL_W,
            PILL_H,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if pill_hwnd.is_null() {
            return Err("CreateWindowExW(pill) failed".into());
        }
        style_win11_dark(pill_hwnd, border_color_for("ready"));

        // Compact EDIT control inside pill
        let edit_cls = to_wide("EDIT");
        let empty = to_wide("");
        let edit_hwnd = CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            empty.as_ptr(),
            WS_CHILD | WS_VISIBLE | ES_LEFT | ES_AUTOHSCROLL,
            44,
            13,
            272,
            22,
            pill_hwnd,
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(edit_hwnd, WM_SETFONT, font_ui as WPARAM, 1);
        apply_edit_cue(edit_hwnd, DEFAULT_EDIT_CUE);
        let prev = SetWindowLongPtrW(edit_hwnd, GWLP_WNDPROC, edit_subclass_proc as isize);
        ORIG_EDIT_PROC = std::mem::transmute(prev);

        // Separate WS_EX_NOACTIVATE reply bubble above pill
        let bubble_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            bub_cls.as_ptr(),
            empty.as_ptr(),
            WS_POPUP,
            px,
            py - 70,
            PILL_W,
            60,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null_mut(),
        );
        if !bubble_hwnd.is_null() {
            style_win11_dark(bubble_hwnd, rgb(38, 48, 66));
        }

        {
            let mut st = hub.state.lock().unwrap();
            st.pill_hwnd = pill_hwnd as isize;
            st.edit_hwnd = edit_hwnd as isize;
            st.bubble_hwnd = bubble_hwnd as isize;
        }

        // Track the last external foreground window every 250ms so focus can be returned on submit
        SetTimer(pill_hwnd, TIMER_FOCUS_TRACK, 250, ptr::null());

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
        assert_eq!(edit_cue_color_for("running"), rgb(147, 197, 253));
        assert_eq!(edit_cue_color_for("ready"), rgb(130, 145, 168));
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
