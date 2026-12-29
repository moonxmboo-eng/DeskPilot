//! Lesson-only MiMo voice picker. No model changes and no credentials in the preference.
use super::*;
use crate::tts::SpeechReceipt;
use std::cell::{Cell, RefCell};

const COMBO: usize = 2015;
const PREVIEW: usize = 2016;
pub(super) const APPLY: usize = 2017;
pub(super) const TIMER: usize = 85;
const FILE: &str = "lesson-voice.txt";
const VOICES: &[(&str, &str)] = &[
    ("茉莉", "茉莉  ·  中文女声"),
    ("冰糖", "冰糖  ·  中文女声"),
    ("苏打", "苏打  ·  中文男声"),
    ("白桦", "白桦  ·  中文男声"),
    ("Mia", "Mia  ·  英文女声"),
    ("Chloe", "Chloe  ·  英文女声"),
    ("Milo", "Milo  ·  英文男声"),
    ("Dean", "Dean  ·  英文男声"),
    ("follow", "跟随普通播报"),
];

thread_local! {
    static CURRENT: Cell<usize> = const { Cell::new(0) };
    static SAMPLE: RefCell<Option<SpeechReceipt>> = const { RefCell::new(None) };
}
fn initial_index(saved: &str, configured: &str) -> usize {
    VOICES
        .iter()
        .position(|(id, _)| *id == saved.trim())
        .unwrap_or_else(|| {
            if matches!(configured.trim(), "" | "mimo_default") {
                0
            } else {
                VOICES.len() - 1
            }
        })
}
pub(super) fn init(hub: &UiHub) {
    let path = hub.app_dir.join(FILE);
    let saved = if path.metadata().is_ok_and(|m| m.len() <= 64) {
        std::fs::read_to_string(path).unwrap_or_default()
    } else {
        String::new()
    };
    CURRENT.set(initial_index(&saved, &current_tts_config(hub).voice));
}
pub(super) fn selected() -> &'static str {
    VOICES[CURRENT.get()].0
}
fn supported(cfg: &VoiceTtsConfig) -> bool {
    cfg.backend == "mimo" && matches!(cfg.model.trim(), "" | "mimo-v2.5-tts")
}
pub(super) unsafe fn controls(hwnd: HWND, hinst: HINSTANCE, font: HFONT, cfg: &VoiceTtsConfig) {
    let supported = supported(cfg);
    let combo = CreateWindowExW(
        0,
        to_wide("COMBOBOX").as_ptr(),
        ptr::null(),
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST | CBS_HASSTRINGS,
        px(124),
        px(450),
        px(176),
        px(290),
        hwnd,
        COMBO as HMENU,
        hinst,
        ptr::null_mut(),
    );
    SendMessageW(combo, WM_SETFONT, font as WPARAM, 1);
    style_combo(combo, font);
    if supported {
        for (_, label) in VOICES {
            SendMessageW(combo, CB_ADDSTRING, 0, to_wide(label).as_ptr() as LPARAM);
        }
        SendMessageW(combo, CB_SETCURSEL, CURRENT.get(), 0);
    } else {
        SendMessageW(
            combo,
            CB_ADDSTRING,
            0,
            to_wide("需 MiMo 2.5 云端播报").as_ptr() as LPARAM,
        );
        SendMessageW(combo, CB_SETCURSEL, 0, 0);
        EnableWindow(combo, FALSE);
    }
    for (id, x, label) in [(PREVIEW, 308, "试听"), (APPLY, 390, "已应用")] {
        let h = CreateWindowExW(
            0,
            to_wide("BUTTON").as_ptr(),
            to_wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | BS_OWNERDRAW,
            px(x),
            px(447),
            px(74),
            px(32),
            hwnd,
            id as HMENU,
            hinst,
            ptr::null_mut(),
        );
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
        if id == APPLY || !supported || !cfg.enabled {
            EnableWindow(h, FALSE);
        }
    }
}
unsafe fn index(hwnd: HWND) -> Option<usize> {
    let h = GetDlgItem(hwnd, COMBO as i32);
    if h.is_null() {
        return None;
    }
    let n = SendMessageW(h, CB_GETCURSEL, 0, 0) as usize;
    (n < VOICES.len()).then_some(n)
}
unsafe fn label(hwnd: HWND, id: usize, text: &str) {
    SetWindowTextW(GetDlgItem(hwnd, id as i32), to_wide(text).as_ptr());
}
unsafe fn refresh(hwnd: HWND) {
    let changed = index(hwnd).is_some_and(|i| i != CURRENT.get());
    label(hwnd, APPLY, if changed { "应用" } else { "已应用" });
    EnableWindow(
        GetDlgItem(hwnd, APPLY as i32),
        if changed { TRUE } else { FALSE },
    );
}
pub(super) unsafe fn apply(hwnd: HWND, hub: &UiHub) -> bool {
    if !supported(&current_tts_config(hub)) {
        return true;
    }
    let Some(i) = index(hwnd) else { return true };
    if i == CURRENT.get() {
        return true;
    }
    let path = hub.app_dir.join(FILE);
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = std::fs::write(&tmp, VOICES[i].0).and_then(|_| std::fs::rename(tmp, path));
    if result.is_err() {
        label(hwnd, APPLY, "保存失败");
        return false;
    }
    CURRENT.set(i);
    refresh(hwnd);
    true
}
fn controller(hub: &UiHub) -> Option<Arc<TtsController>> {
    hub.state.lock().unwrap().tts.clone()
}
pub(super) unsafe fn stop(hwnd: HWND, hub: &UiHub) {
    KillTimer(hwnd, TIMER);
    if let Some(cue) = SAMPLE.take() {
        if let Some(t) = controller(hub) {
            cue.stop(&t);
        }
    }
}
pub(super) unsafe fn poll(hwnd: HWND, hub: &UiHub) {
    let status = SAMPLE.with_borrow(|cell| match (cell, controller(hub)) {
        (Some(cue), Some(t)) => cue.poll(&t),
        // If another reply was speaking, restore the preview button when it ends.
        (None, Some(t)) if t.is_speaking() => None,
        (None, _) => Some(true),
        _ => Some(false),
    });
    if let Some(ok) = status {
        KillTimer(hwnd, TIMER);
        SAMPLE.take();
        label(hwnd, PREVIEW, if ok { "试听" } else { "重试" });
    }
}
pub(super) unsafe fn command(hwnd: HWND, hub: &UiHub, id: usize, code: usize) -> bool {
    match id {
        COMBO if code == CBN_SELCHANGE => {
            stop(hwnd, hub);
            label(hwnd, PREVIEW, "试听");
            refresh(hwnd);
        }
        APPLY => {
            apply(hwnd, hub);
        }
        PREVIEW => {
            if SAMPLE.with_borrow(|s| s.is_some()) {
                stop(hwnd, hub);
                label(hwnd, PREVIEW, "试听");
                return true;
            }
            let Some(i) = index(hwnd) else { return true };
            let Some(t) = controller(hub) else {
                return true;
            };
            let cfg = t.config();
            if !supported(&cfg) || !cfg.enabled {
                return true;
            }
            if t.is_speaking() {
                if SetTimer(hwnd, TIMER, 150, ptr::null()) != 0 {
                    label(hwnd, PREVIEW, "播报中");
                }
                return true;
            }
            let voice = VOICES[i].0;
            let effective = if voice == "follow" {
                cfg.voice.as_str()
            } else {
                voice
            };
            let line = if matches!(effective, "Mia" | "Chloe" | "Milo" | "Dean") {
                "Look at the peak. The two sides are mirror images."
            } else {
                "先看中间这个峰。你看，左右两边正好是对称的。"
            };
            if let Some(sample) = t.narrate(line.into(), voice) {
                SAMPLE.set(Some(sample));
                label(hwnd, PREVIEW, "停止");
                if SetTimer(hwnd, TIMER, 100, ptr::null()) == 0 {
                    stop(hwnd, hub);
                    label(hwnd, PREVIEW, "重试");
                }
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lesson_picker_resolves_presets_and_preserves_custom_voices() {
        assert_eq!(VOICES[initial_index("", "mimo_default")].0, "茉莉");
        assert_eq!(VOICES[initial_index("unknown", "custom")].0, "follow");
        for (i, (id, _)) in VOICES.iter().enumerate() {
            assert_eq!(initial_index(id, "mimo_default"), i);
        }
        assert!(!supported(&VoiceTtsConfig::default()));
    }
}
