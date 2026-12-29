//! Shared TTS playback controller for local SAPI and streamed MiMo speech.
//!
//! Safety & architecture guarantees:
//! - Zero external Cargo crates and zero shell/PowerShell execution.
//! - Dedicated single background worker thread initializes COM (MTA) and cleanly releases
//!   every COM interface + calls `CoUninitialize()` on `shutdown()`.
//! - ALWAYS passes `SPF_IS_NOT_XML`; never enables XML or SSML parsing.
//! - Sanitizes code blocks, URLs, file paths, secrets/tokens, HTML/XML tags, and Markdown.
//! - Half-duplex mic coordination: pauses microphone before speaking (<=600ms confirmation),
//!   waits an echo tail (350ms default) after speaking, and reopens ONLY if `user_intent_epoch`
//!   is unchanged, not system-paused, and not shutting down.
#![allow(dead_code)]

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::json::Json;
use crate::voice::{TtsPausePlan, VoiceController, VoiceTtsConfig};
use crate::win32::{
    com_release, from_wide, to_wide, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, BOOL, CLSCTX_ALL, COINIT_MULTITHREADED, DWORD, GUID, HRESULT, S_FALSE, S_OK,
};

// Verified against Windows SDK 10.0.26100.0\um\sapi.h
const CLSID_SP_VOICE: GUID = GUID {
    Data1: 0x96749377,
    Data2: 0x3391,
    Data3: 0x11D2,
    Data4: [0x9E, 0xE3, 0x00, 0xC0, 0x4F, 0x79, 0x73, 0x96],
};
const IID_ISP_VOICE: GUID = GUID {
    Data1: 0x6C44DF74,
    Data2: 0x72B9,
    Data3: 0x4992,
    Data4: [0xA1, 0xEC, 0xEF, 0x99, 0x6E, 0x04, 0x22, 0xD4],
};
const CLSID_SP_OBJECT_TOKEN_CATEGORY: GUID = GUID {
    Data1: 0xA910187F,
    Data2: 0x0C7A,
    Data3: 0x45AC,
    Data4: [0x92, 0xCC, 0x59, 0xED, 0xAF, 0xB7, 0x7B, 0x53],
};
const IID_ISP_OBJECT_TOKEN_CATEGORY: GUID = GUID {
    Data1: 0x2D3D3845,
    Data2: 0x39AF,
    Data3: 0x4850,
    Data4: [0xBB, 0xF9, 0x40, 0xB4, 0x97, 0x80, 0x01, 0x1D],
};
const SPCAT_VOICES: &str = "HKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Speech\\Voices";
const RPC_E_CHANGED_MODE: HRESULT = 0x80010106u32 as i32;

// SAPI SPEAKFLAGS
const SPF_ASYNC: DWORD = 1;
const SPF_PURGEBEFORESPEAK: DWORD = 2;
const SPF_IS_NOT_XML: DWORD = 16;

// Verified 0-based vtable offsets from sapi.h
const VTBL_ISPVOICE_SET_VOICE: usize = 18;
const VTBL_ISPVOICE_SPEAK: usize = 20;
const VTBL_ISPVOICE_SET_RATE: usize = 28;
const VTBL_ISPVOICE_SET_VOLUME: usize = 30;
const VTBL_ISPVOICE_WAIT_UNTIL_DONE: usize = 32;

const VTBL_CAT_SET_ID: usize = 15;
const VTBL_CAT_ENUM_TOKENS: usize = 18;

const VTBL_ENUM_ITEM: usize = 7;
const VTBL_ENUM_GET_COUNT: usize = 8;

const VTBL_TOKEN_GET_STRING_VALUE: usize = 6;

const MAX_TTS_CHARS: usize = 260;
const DEFAULT_MIC_PAUSE_TIMEOUT: Duration = Duration::from_millis(600);
const DEFAULT_ECHO_TAIL: Duration = Duration::from_millis(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LangKind {
    Zh,
    En,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsStopStatus {
    ConfirmedSilent,
    CancelTimeout,
    BackendError(String),
}

impl TtsStopStatus {
    pub fn as_str(&self) -> &str {
        match self {
            TtsStopStatus::ConfirmedSilent => "confirmed_silent",
            TtsStopStatus::CancelTimeout => "cancel_timeout",
            TtsStopStatus::BackendError(_) => "backend_error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TtsSpeakResult {
    pub completed: bool,
    pub cancelled: bool,
    pub stop_status: TtsStopStatus,
    pub first_response_ms: u64,
    pub total_ms: u64,
}

pub trait TtsBackend: Send + 'static {
    /// Initializes backend on the dedicated TTS worker thread.
    fn init(&mut self) -> Result<(), String> {
        Ok(())
    }

    /// Speaks sanitized language-segmented text. Returns when finished or cancelled.
    fn speak_segments(
        &mut self,
        segments: &[(LangKind, String)],
        rate: i32,
        volume: u32,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TtsSpeakResult, String>;

    /// Keep the sanitized sentence intact for cloud synthesis. Record when
    /// playback begins separately from network and microphone waiting time.
    fn speak_narration(
        &mut self,
        text: &str,
        cue: &Narration,
        rate: i32,
        volume: u32,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TtsSpeakResult, String> {
        let _ = cue.first_audio.set(Instant::now());
        self.speak_segments(&split_language_segments(text), rate, volume, is_cancelled)
    }

    /// Releases backend resources on worker thread exit.
    fn teardown(&mut self) {}
}

pub trait HalfDuplexVoice: Send + Sync + 'static {
    /// Atomically checks mic state, claims `tts_active`, disables `desired_listening`,
    /// and waits for `Closed` (<= `max_wait`). Returns `Ok(None)` if disallowed while listening.
    fn acquire_tts_playback_permit(
        &self,
        allow_while_listening: bool,
        max_wait: Duration,
    ) -> Result<Option<TtsPausePlan>, String>;
    /// Atomically arms post-TTS echo guard and releases `tts_active`.
    fn release_tts_playback_permit(&self, echo_guard: Duration);
    fn resume_mic_after_tts(&self, expected_intent_epoch: u64) -> bool;
    fn current_user_intent_epoch(&self) -> u64;
}

impl HalfDuplexVoice for Arc<VoiceController> {
    fn acquire_tts_playback_permit(
        &self,
        allow_while_listening: bool,
        max_wait: Duration,
    ) -> Result<Option<TtsPausePlan>, String> {
        VoiceController::acquire_tts_playback_permit(self, allow_while_listening, max_wait)
    }

    fn release_tts_playback_permit(&self, echo_guard: Duration) {
        VoiceController::release_tts_playback_permit(self, echo_guard);
    }

    fn resume_mic_after_tts(&self, expected_intent_epoch: u64) -> bool {
        VoiceController::resume_mic_after_tts(self, expected_intent_epoch)
    }

    fn current_user_intent_epoch(&self) -> u64 {
        VoiceController::current_user_intent_epoch(self)
    }
}

/// Safe RAII wrapper for a raw COM interface pointer owned exclusively by the TTS worker thread.
struct ComPtr(*mut c_void);

// SAFETY: ComPtr instances are created, used, and released exclusively on the single
// dedicated TTS worker thread (which initializes COM in MTA mode).
unsafe impl Send for ComPtr {}

impl ComPtr {
    fn new(p: *mut c_void) -> Option<Self> {
        if p.is_null() { None } else { Some(Self(p)) }
    }
    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for ComPtr {
    fn drop(&mut self) {
        unsafe { com_release(self.0) };
        self.0 = ptr::null_mut();
    }
}

struct SapiVoiceInfo {
    all_names: Vec<String>,
    zh_name: Option<String>,
    en_name: Option<String>,
}

pub struct SapiTtsBackend {
    com_owned: bool,
    voice: Option<ComPtr>,
    zh_token: Option<ComPtr>,
    en_token: Option<ComPtr>,
    info: SapiVoiceInfo,
}

impl SapiTtsBackend {
    pub fn new() -> Self {
        Self {
            com_owned: false,
            voice: None,
            zh_token: None,
            en_token: None,
            info: SapiVoiceInfo {
                all_names: Vec::new(),
                zh_name: None,
                en_name: None,
            },
        }
    }

    fn voice_info(&self) -> &SapiVoiceInfo {
        &self.info
    }

    unsafe fn vtbl_fn(obj: *mut c_void, index: usize) -> *const c_void {
        let vtbl = *(obj as *const *const *const c_void);
        *vtbl.add(index)
    }

    unsafe fn sp_token_name(token: *mut c_void) -> Option<String> {
        let get_str: extern "system" fn(*mut c_void, *const u16, *mut *mut u16) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(token, VTBL_TOKEN_GET_STRING_VALUE));
        let mut out: *mut u16 = ptr::null_mut();
        let hr = get_str(token, ptr::null(), &mut out);
        if hr < 0 || out.is_null() {
            return None;
        }
        let mut len = 0usize;
        while *out.add(len) != 0 && len < 512 {
            len += 1;
        }
        let s = from_wide(std::slice::from_raw_parts(out, len));
        CoTaskMemFree(out as *mut c_void);
        let trimmed = s.trim().to_string();
        if trimmed.is_empty() { None } else { Some(trimmed) }
    }

    unsafe fn find_tokens(req_attribs: Option<&str>) -> Vec<(ComPtr, String)> {
        let mut cat_raw: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SP_OBJECT_TOKEN_CATEGORY,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_ISP_OBJECT_TOKEN_CATEGORY,
            &mut cat_raw,
        );
        let Some(cat) = ComPtr::new(cat_raw) else {
            let _ = hr;
            return Vec::new();
        };
        let set_id: extern "system" fn(*mut c_void, *const u16, BOOL) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(cat.as_ptr(), VTBL_CAT_SET_ID));
        let w_cat = to_wide(SPCAT_VOICES);
        if set_id(cat.as_ptr(), w_cat.as_ptr(), 0) < 0 {
            return Vec::new();
        }
        let enum_tokens: extern "system" fn(
            *mut c_void,
            *const u16,
            *const u16,
            *mut *mut c_void,
        ) -> HRESULT = std::mem::transmute(Self::vtbl_fn(cat.as_ptr(), VTBL_CAT_ENUM_TOKENS));
        let req_w = req_attribs.map(to_wide);
        let req_ptr = req_w.as_ref().map(|v| v.as_ptr()).unwrap_or(ptr::null());
        let mut enum_raw: *mut c_void = ptr::null_mut();
        if enum_tokens(cat.as_ptr(), req_ptr, ptr::null(), &mut enum_raw) < 0 {
            return Vec::new();
        }
        let Some(enum_obj) = ComPtr::new(enum_raw) else {
            return Vec::new();
        };
        let get_count: extern "system" fn(*mut c_void, *mut u32) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(enum_obj.as_ptr(), VTBL_ENUM_GET_COUNT));
        let item_fn: extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(enum_obj.as_ptr(), VTBL_ENUM_ITEM));
        let mut count: u32 = 0;
        if get_count(enum_obj.as_ptr(), &mut count) < 0 {
            return Vec::new();
        }
        let mut res = Vec::new();
        for i in 0..count {
            let mut tok_raw: *mut c_void = ptr::null_mut();
            if item_fn(enum_obj.as_ptr(), i, &mut tok_raw) >= 0 {
                if let Some(tok) = ComPtr::new(tok_raw) {
                    let name = Self::sp_token_name(tok.as_ptr()).unwrap_or_default();
                    res.push((tok, name));
                }
            }
        }
        res
    }

    unsafe fn set_voice_token(voice: *mut c_void, token: *mut c_void) -> HRESULT {
        let f: extern "system" fn(*mut c_void, *mut c_void) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(voice, VTBL_ISPVOICE_SET_VOICE));
        f(voice, token)
    }

    unsafe fn set_rate(voice: *mut c_void, rate: i32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, i32) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(voice, VTBL_ISPVOICE_SET_RATE));
        f(voice, rate.clamp(-10, 10))
    }

    unsafe fn set_volume(voice: *mut c_void, volume: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u16) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(voice, VTBL_ISPVOICE_SET_VOLUME));
        f(voice, volume.min(100) as u16)
    }

    unsafe fn speak_raw(voice: *mut c_void, text: &str, flags: DWORD) -> HRESULT {
        let f: extern "system" fn(*mut c_void, *const u16, DWORD, *mut u32) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(voice, VTBL_ISPVOICE_SPEAK));
        let w = to_wide(text);
        let mut stream_no: u32 = 0;
        // Security invariant: never allow XML/SSML parsing even if caller forgot.
        let safe_flags = flags | SPF_IS_NOT_XML;
        f(voice, w.as_ptr(), safe_flags, &mut stream_no)
    }

    unsafe fn wait_until_done(voice: *mut c_void, timeout_ms: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT =
            std::mem::transmute(Self::vtbl_fn(voice, VTBL_ISPVOICE_WAIT_UNTIL_DONE));
        f(voice, timeout_ms)
    }

    unsafe fn purge_and_wait(voice: *mut c_void) -> TtsStopStatus {
        let hr_purge = Self::speak_raw(voice, "", SPF_ASYNC | SPF_PURGEBEFORESPEAK | SPF_IS_NOT_XML);
        if hr_purge < 0 {
            return TtsStopStatus::BackendError(format!("purge_failed: 0x{:08X}", hr_purge as u32));
        }
        let hr_wait = Self::wait_until_done(voice, 250);
        if hr_wait == S_OK {
            TtsStopStatus::ConfirmedSilent
        } else if hr_wait == S_FALSE {
            TtsStopStatus::CancelTimeout
        } else if hr_wait < 0 {
            TtsStopStatus::BackendError(format!("wait_failed: 0x{:08X}", hr_wait as u32))
        } else {
            TtsStopStatus::CancelTimeout
        }
    }
}

impl TtsBackend for SapiTtsBackend {
    fn init(&mut self) -> Result<(), String> {
        unsafe {
            let hr = CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED);
            if hr == S_OK || hr == S_FALSE {
                self.com_owned = true;
            } else if hr != RPC_E_CHANGED_MODE {
                return Err(format!("CoInitializeEx 失败: 0x{:08X}", hr as u32));
            }

            let mut voice_raw: *mut c_void = ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_SP_VOICE,
                ptr::null_mut(),
                CLSCTX_ALL,
                &IID_ISP_VOICE,
                &mut voice_raw,
            );
            if hr < 0 || voice_raw.is_null() {
                if self.com_owned {
                    CoUninitialize();
                    self.com_owned = false;
                }
                return Err(format!("创建 ISpVoice 失败: 0x{:08X}", hr as u32));
            }
            self.voice = ComPtr::new(voice_raw);

            let all = Self::find_tokens(None);
            self.info.all_names = all.into_iter().map(|(_, n)| n).collect();

            if let Some((tok, name)) = Self::find_tokens(Some("Language=804")).into_iter().next() {
                self.info.zh_name = Some(name);
                self.zh_token = Some(tok);
            }
            if let Some((tok, name)) = Self::find_tokens(Some("Language=409")).into_iter().next() {
                self.info.en_name = Some(name);
                self.en_token = Some(tok);
            }
        }
        Ok(())
    }

    fn speak_segments(
        &mut self,
        segments: &[(LangKind, String)],
        rate: i32,
        volume: u32,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TtsSpeakResult, String> {
        let Some(voice) = self.voice.as_ref() else {
            return Err("ISpVoice 未初始化".into());
        };
        let t0 = Instant::now();
        let mut first_response_ms = 0u64;
        let mut cancelled = false;
        let mut stop_status = TtsStopStatus::ConfirmedSilent;

        unsafe {
            let _ = Self::set_rate(voice.as_ptr(), rate);
            let _ = Self::set_volume(voice.as_ptr(), volume);

            for (idx, (lang, text)) in segments.iter().enumerate() {
                if is_cancelled() {
                    stop_status = Self::purge_and_wait(voice.as_ptr());
                    cancelled = true;
                    break;
                }
                match lang {
                    LangKind::Zh => {
                        if let Some(tok) = self.zh_token.as_ref() {
                            let _ = Self::set_voice_token(voice.as_ptr(), tok.as_ptr());
                        }
                    }
                    LangKind::En => {
                        if let Some(tok) = self.en_token.as_ref() {
                            let _ = Self::set_voice_token(voice.as_ptr(), tok.as_ptr());
                        }
                    }
                }
                let hr = Self::speak_raw(voice.as_ptr(), text, SPF_ASYNC | SPF_IS_NOT_XML);
                if idx == 0 {
                    first_response_ms = t0.elapsed().as_millis() as u64;
                }
                if hr < 0 {
                    return Err(format!("ISpVoice::Speak 失败: 0x{:08X}", hr as u32));
                }

                // Poll WaitUntilDone(20) so cancellation responds within ~20ms.
                loop {
                    if is_cancelled() {
                        stop_status = Self::purge_and_wait(voice.as_ptr());
                        cancelled = true;
                        break;
                    }
                    let whr = Self::wait_until_done(voice.as_ptr(), 20);
                    if whr == S_OK {
                        break;
                    }
                    if whr < 0 {
                        return Err(format!("ISpVoice::WaitUntilDone 失败: 0x{:08X}", whr as u32));
                    }
                    // S_FALSE (timeout) -> loop and re-check cancel flag.
                }
                if cancelled {
                    break;
                }
            }
        }

        Ok(TtsSpeakResult {
            completed: !cancelled && stop_status == TtsStopStatus::ConfirmedSilent,
            cancelled,
            stop_status,
            first_response_ms,
            total_ms: t0.elapsed().as_millis() as u64,
        })
    }

    fn teardown(&mut self) {
        if let Some(voice) = self.voice.as_ref() {
            unsafe {
                Self::purge_and_wait(voice.as_ptr());
            }
        }
        self.zh_token = None;
        self.en_token = None;
        self.voice = None;
        if self.com_owned {
            unsafe { CoUninitialize() };
            self.com_owned = false;
        }
    }
}

/// Removes fenced/inline code, URLs, paths, secrets/keys, XML/SSML tags, Markdown, and control chars.
/// Caps output at 260 Unicode scalar values.
pub fn sanitize_for_tts(raw: &str) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }

    // 1. Strip fenced code blocks ```...```
    let mut no_fence = String::with_capacity(raw.len());
    let mut in_fence = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i] == '`' && chars[i + 1] == '`' && chars[i + 2] == '`' {
            in_fence = !in_fence;
            no_fence.push(' ');
            i += 3;
            continue;
        }
        if !in_fence {
            no_fence.push(chars[i]);
        }
        i += 1;
    }

    // 2. Strip inline code `...`
    let mut no_code = String::with_capacity(no_fence.len());
    let mut in_inline = false;
    for ch in no_fence.chars() {
        if ch == '`' {
            in_inline = !in_inline;
            no_code.push(' ');
            continue;
        }
        if !in_inline {
            no_code.push(ch);
        }
    }

    // 3. Strip <...> XML/HTML/SSML tags and any stray angle brackets.
    let mut no_tags = String::with_capacity(no_code.len());
    let mut in_tag = false;
    for ch in no_code.chars() {
        if ch == '<' {
            in_tag = true;
            no_tags.push(' ');
        } else if ch == '>' {
            in_tag = false;
            no_tags.push(' ');
        } else if !in_tag {
            no_tags.push(ch);
        }
    }

    // 4. Token-level scrub for URLs, paths, API keys, JWTs, Bearer tokens, key=value secrets.
    let mut kept_tokens = Vec::new();
    let mut skip_next_secret = false;
    for raw_tok in no_tags.split_whitespace() {
        if skip_next_secret {
            skip_next_secret = false;
            continue;
        }
        let tok_trim = raw_tok.trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '，' | '；')
        });
        let low = tok_trim.to_ascii_lowercase();
        if low == "bearer" {
            skip_next_secret = true;
            continue;
        }
        if is_secret_kv_token(&low) {
            continue;
        }
        if is_url_or_path(tok_trim) || is_secret_value(tok_trim) {
            continue;
        }
        kept_tokens.push(raw_tok);
    }

    // 5. Strip Markdown formatting and control chars.
    let joined = kept_tokens.join(" ");
    let mut cleaned = String::with_capacity(joined.len());
    for ch in joined.chars() {
        if ch.is_control() {
            cleaned.push(' ');
        } else if matches!(ch, '#' | '*' | '_' | '~' | '|' | '<' | '>' | '`') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.chars().any(|c| c.is_alphanumeric() || is_cjk(c)) {
        return None;
    }

    let char_count = collapsed.chars().count();
    if char_count <= MAX_TTS_CHARS {
        return Some(collapsed);
    }

    // Truncate cleanly at 260 chars, preferring a sentence boundary past 160 chars if present.
    let prefix: String = collapsed.chars().take(MAX_TTS_CHARS).collect();
    if let Some((byte_idx, _)) = prefix
        .char_indices()
        .enumerate()
        .filter(|(ci, (_, ch))| {
            *ci >= 160 && matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';')
        })
        .last()
        .map(|(_, pair)| pair)
    {
        let cut = prefix[..byte_idx].trim();
        if !cut.is_empty() {
            return Some(cut.to_string());
        }
    }
    Some(prefix.trim().to_string())
}

fn is_url_or_path(tok: &str) -> bool {
    let low = tok.to_ascii_lowercase();
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("www.") {
        return true;
    }
    // Windows absolute path e.g. D:\foo\bar or C:/foo/bar
    let bytes = tok.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    // UNC path
    if tok.starts_with("\\\\") {
        return true;
    }
    // Unix path with at least 2 slashes
    if tok.starts_with('/') && tok.matches('/').count() >= 2 {
        return true;
    }
    false
}

fn is_secret_kv_token(low: &str) -> bool {
    for prefix in [
        "api_key=",
        "api_key:",
        "apikey=",
        "apikey:",
        "api-key=",
        "api-key:",
        "token=",
        "token:",
        "access_token=",
        "secret=",
        "secret:",
        "password=",
        "password:",
        "passwd=",
        "passwd:",
        "authorization=",
        "authorization:",
    ] {
        if low.starts_with(prefix) && low.len() > prefix.len() {
            return true;
        }
    }
    false
}

fn is_secret_value(tok: &str) -> bool {
    if tok.starts_with("sk-") && tok.len() >= 10 {
        return true;
    }
    if (tok.starts_with("ghp_")
        || tok.starts_with("gho_")
        || tok.starts_with("ghu_")
        || tok.starts_with("ghs_")
        || tok.starts_with("ghr_"))
        && tok.len() >= 12
    {
        return true;
    }
    if tok.starts_with("AKIA") && tok.len() >= 12 {
        return true;
    }
    if tok.starts_with("AIza") && tok.len() >= 12 {
        return true;
    }
    if tok.starts_with("eyJ") && tok.matches('.').count() >= 2 && tok.len() >= 20 {
        return true;
    }
    // Long opaque hex token (>=32 hex chars)
    if tok.len() >= 32 && tok.chars().all(|c| c.is_ascii_hexdigit()) {
        return true;
    }
    // Long mixed-case+digit token with no spaces (likely secret/key)
    if tok.len() >= 32
        && tok.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '='))
        && tok.chars().any(|c| c.is_ascii_uppercase())
        && tok.chars().any(|c| c.is_ascii_lowercase())
        && tok.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3000..=0x303F
            | 0xFF00..=0xFFEF
    )
}

/// Splits sanitized text into contiguous Chinese and English segments for proper SAPI voice selection.
pub fn split_language_segments(clean: &str) -> Vec<(LangKind, String)> {
    let mut segments: Vec<(LangKind, String)> = Vec::new();
    let mut cur_lang: Option<LangKind> = None;
    let mut cur_buf = String::new();

    for ch in clean.chars() {
        let ch_lang = if is_cjk(ch) {
            Some(LangKind::Zh)
        } else if ch.is_ascii_alphabetic() {
            Some(LangKind::En)
        } else {
            None
        };

        match (cur_lang, ch_lang) {
            (None, Some(l)) => {
                cur_lang = Some(l);
                cur_buf.push(ch);
            }
            (None, None) => {
                cur_buf.push(ch);
            }
            (Some(cl), Some(nl)) if cl != nl => {
                let flushed = cur_buf.trim().to_string();
                if !flushed.is_empty() {
                    segments.push((cl, flushed));
                }
                cur_buf.clear();
                cur_lang = Some(nl);
                cur_buf.push(ch);
            }
            (Some(_), _) => {
                cur_buf.push(ch);
            }
        }
    }

    let tail = cur_buf.trim().to_string();
    if !tail.is_empty() {
        segments.push((cur_lang.unwrap_or(LangKind::Zh), tail));
    }
    segments
}

/// A receipt follows one utterance through the existing half-duplex worker.
/// Dropping a rejected, superseded or cancelled job disconnects its receiver.
pub(crate) struct SpeechReceipt {
    generation: u64,
    done: std::sync::mpsc::Receiver<bool>,
    first_audio: Arc<OnceLock<Instant>>,
}

impl SpeechReceipt {
    pub(crate) fn first_audio(&self) -> Option<Instant> {
        self.first_audio.get().copied()
    }

    pub(crate) fn poll(&self, ctrl: &TtsController) -> Option<bool> {
        if ctrl.cancel_gen.load(Ordering::SeqCst) != self.generation {
            return Some(false);
        }
        match self.done.try_recv() {
            Ok(ok) => Some(ok),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(_) => Some(false),
        }
    }

    pub(crate) fn stop(&self, ctrl: &TtsController) {
        // Do not cancel a newer voice reply or a manual read-aloud.
        let (lock, cv) = &*ctrl.queue;
        let mut st = lock.lock().unwrap();
        if ctrl.cancel_gen.compare_exchange(self.generation, self.generation + 1,
            Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            st.pending = None;
            cv.notify_one();
        }
    }
}

pub struct Narration {
    done: std::sync::mpsc::Sender<bool>,
    pub(crate) first_audio: Arc<OnceLock<Instant>>,
    pub(crate) voice: &'static str,
}

struct SpeakJob {
    narration: Option<Narration>,
    raw_text: String,
    cancel_gen: u64,
    rate: i32,
    volume: u32,
    allow_while_listening: bool,
}

struct QueueState {
    pending: Option<SpeakJob>,
    stop: bool,
}

pub struct TtsController {
    config: Arc<Mutex<VoiceTtsConfig>>,
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    cancel_gen: Arc<AtomicU64>,
    shutting_down: Arc<AtomicBool>,
    speaking: Arc<AtomicBool>,
    speaking_cv: Arc<(Mutex<bool>, Condvar)>,
    last_stop_status: Arc<Mutex<TtsStopStatus>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl TtsController {
    pub fn new_sapi(
        cfg: VoiceTtsConfig,
        voice: Option<Arc<dyn HalfDuplexVoice>>,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Arc<Self> {
        Self::with_backend(
            cfg,
            SapiTtsBackend::new(),
            voice,
            on_state,
            DEFAULT_MIC_PAUSE_TIMEOUT,
            DEFAULT_ECHO_TAIL,
        )
    }

    pub fn new_hybrid(
        cfg: VoiceTtsConfig,
        voice: Option<Arc<dyn HalfDuplexVoice>>,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Arc<Self> {
        let shared_cfg = Arc::new(Mutex::new(cfg));
        let backend = crate::tts_mimo::HybridTtsBackend::new(Arc::clone(&shared_cfg));
        Self::with_backend_shared_cfg(
            shared_cfg,
            backend,
            voice,
            on_state,
            DEFAULT_MIC_PAUSE_TIMEOUT,
            DEFAULT_ECHO_TAIL,
        )
    }

    pub fn with_backend<B: TtsBackend>(
        cfg: VoiceTtsConfig,
        backend: B,
        voice: Option<Arc<dyn HalfDuplexVoice>>,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
        mic_pause_timeout: Duration,
        echo_tail: Duration,
    ) -> Arc<Self> {
        Self::with_backend_shared_cfg(
            Arc::new(Mutex::new(cfg)),
            backend,
            voice,
            on_state,
            mic_pause_timeout,
            echo_tail,
        )
    }

    fn with_backend_shared_cfg<B: TtsBackend>(
        shared_cfg: Arc<Mutex<VoiceTtsConfig>>,
        mut backend: B,
        voice: Option<Arc<dyn HalfDuplexVoice>>,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
        mic_pause_timeout: Duration,
        echo_tail: Duration,
    ) -> Arc<Self> {
        let queue = Arc::new((
            Mutex::new(QueueState {
                pending: None,
                stop: false,
            }),
            Condvar::new(),
        ));
        let cancel_gen = Arc::new(AtomicU64::new(0));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let speaking = Arc::new(AtomicBool::new(false));
        let speaking_cv = Arc::new((Mutex::new(false), Condvar::new()));
        let last_stop_status = Arc::new(Mutex::new(TtsStopStatus::ConfirmedSilent));

        let q_w = Arc::clone(&queue);
        let cg_w = Arc::clone(&cancel_gen);
        let sd_w = Arc::clone(&shutting_down);
        let sp_w = Arc::clone(&speaking);
        let scv_w = Arc::clone(&speaking_cv);
        let lss_w = Arc::clone(&last_stop_status);

        let jh = thread::spawn(move || {
            let init_ok = backend.init().is_ok();
            loop {
                let job = {
                    let (lock, cv) = &*q_w;
                    let mut st = lock.lock().unwrap();
                    while st.pending.is_none() && !st.stop {
                        st = cv.wait(st).unwrap();
                    }
                    if st.stop {
                        break;
                    }
                    st.pending.take()
                };
                let Some(job) = job else { continue };
                if !init_ok || sd_w.load(Ordering::SeqCst) || cg_w.load(Ordering::SeqCst) != job.cancel_gen {
                    continue;
                }
                let Some(clean) = sanitize_for_tts(&job.raw_text) else {
                    continue;
                };
                if clean.trim().is_empty() {
                    continue;
                }

                // Atomically acquire exclusive TTS playback permit (mutually exclusive with open-mic).
                let resume_epoch: Option<u64> = if let Some(v) = voice.as_ref() {
                    match v.acquire_tts_playback_permit(job.allow_while_listening, mic_pause_timeout) {
                        Ok(Some(plan)) => {
                            if plan.should_resume { Some(plan.user_intent_epoch) } else { None }
                        }
                        Ok(None) | Err(_) => continue,
                    }
                } else {
                    None
                };

                if sd_w.load(Ordering::SeqCst) || cg_w.load(Ordering::SeqCst) != job.cancel_gen {
                    if let Some(v) = voice.as_ref() {
                        v.release_tts_playback_permit(Duration::ZERO);
                        if let Some(ep) = resume_epoch {
                            if !sd_w.load(Ordering::SeqCst) {
                                let _ = v.resume_mic_after_tts(ep);
                            }
                        }
                    }
                    continue;
                }

                {
                    let (lk, _) = &*scv_w;
                    *lk.lock().unwrap() = true;
                }
                sp_w.store(true, Ordering::SeqCst);
                on_state(true);

                let cg_check = Arc::clone(&cg_w);
                let sd_check = Arc::clone(&sd_w);
                let my_cg = job.cancel_gen;
                let mut completed = false;
                let cancelled = || {
                    sd_check.load(Ordering::SeqCst) || cg_check.load(Ordering::SeqCst) != my_cg
                };
                let result = if let Some(cue) = &job.narration {
                    backend.speak_narration(&clean, cue, job.rate, job.volume, &cancelled)
                } else {
                    backend.speak_segments(&split_language_segments(&clean), job.rate, job.volume, &cancelled)
                };
                let stop_status = match result {
                    Ok(res) => {
                        completed = res.completed && !res.cancelled;
                        res.stop_status
                    }
                    Err(e) => TtsStopStatus::BackendError(e),
                };

                let was_cancelled = cg_w.load(Ordering::SeqCst) != my_cg;
                let confirmed_silent = stop_status == TtsStopStatus::ConfirmedSilent;

                // Record stop status and atomically arm echo guard + release tts_active BEFORE
                // clearing speaking/notifying waiters so zero gap exists for rapid clicks.
                *lss_w.lock().unwrap() = stop_status.clone();
                if let Some(v) = voice.as_ref() {
                    let guard_dur = if confirmed_silent {
                        if was_cancelled {
                            echo_tail.min(Duration::from_millis(150))
                        } else {
                            echo_tail
                        }
                    } else {
                        echo_tail.max(Duration::from_millis(600))
                    };
                    v.release_tts_playback_permit(guard_dur);
                }

                sp_w.store(false, Ordering::SeqCst);
                {
                    let (lk, cv) = &*scv_w;
                    *lk.lock().unwrap() = false;
                    cv.notify_all();
                }
                on_state(false);
                if let Some(cue) = job.narration {
                    let _ = cue.done.send(completed && !was_cancelled && confirmed_silent);
                }

                // NEVER auto-resume if silence was not confirmed (CancelTimeout / BackendError)
                // or if user intent changed during playback.
                let epoch_unchanged = match (resume_epoch, voice.as_ref()) {
                    (Some(ep), Some(v)) => v.current_user_intent_epoch() == ep,
                    _ => false,
                };
                if confirmed_silent && epoch_unchanged && !sd_w.load(Ordering::SeqCst) {
                    if !was_cancelled && !echo_tail.is_zero() {
                        let t_tail = Instant::now();
                        while t_tail.elapsed() < echo_tail {
                            if sd_w.load(Ordering::SeqCst) {
                                break;
                            }
                            let rem = echo_tail.saturating_sub(t_tail.elapsed());
                            thread::sleep(rem.min(Duration::from_millis(10)));
                        }
                    }
                    if let (Some(ep), Some(v)) = (resume_epoch, voice.as_ref()) {
                        if !sd_w.load(Ordering::SeqCst) {
                            let _ = v.resume_mic_after_tts(ep);
                        }
                    }
                }
            }
            backend.teardown();
        });

        Arc::new(Self {
            config: shared_cfg,
            queue,
            cancel_gen,
            shutting_down,
            speaking,
            speaking_cv,
            last_stop_status,
            handle: Mutex::new(Some(jh)),
        })
    }

    pub fn config(&self) -> VoiceTtsConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn set_config(&self, cfg: VoiceTtsConfig) {
        *self.config.lock().unwrap() = cfg;
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(Ordering::SeqCst)
    }

    pub fn last_stop_status(&self) -> TtsStopStatus {
        self.last_stop_status.lock().unwrap().clone()
    }

    /// Queues text for playback (latest-wins, cancelling any active speech first).
    pub fn speak(&self, raw_text: String) {
        self.enqueue(raw_text, None);
    }

    pub(crate) fn narrate(&self, text: String, voice: &'static str) -> Option<SpeechReceipt> {
        let (done, rx) = std::sync::mpsc::channel();
        let first_audio = Arc::new(OnceLock::new());
        let cue = Narration { done, first_audio: Arc::clone(&first_audio), voice };
        let generation = self.enqueue(text, Some(cue))?;
        Some(SpeechReceipt { generation, done: rx, first_audio })
    }

    fn enqueue(&self, raw_text: String, narration: Option<Narration>) -> Option<u64> {
        let cfg = self.config();
        let (lock, cv) = &*self.queue;
        let mut st = lock.lock().unwrap();
        if st.stop || self.shutting_down.load(Ordering::SeqCst) || (narration.is_some() && !cfg.enabled) {
            return None;
        }
        let cg = self.cancel_gen.fetch_add(1, Ordering::SeqCst) + 1;
        st.pending = Some(SpeakJob {
            narration,
            raw_text,
            cancel_gen: cg,
            rate: cfg.rate,
            volume: cfg.volume,
            allow_while_listening: cfg.allow_while_listening,
        });
        cv.notify_one();
        Some(cg)
    }

    /// Immediately cancels queued or active speech (interrupts SAPI within ~20ms).
    pub fn cancel(&self) {
        self.cancel_gen.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*self.queue;
        let mut st = lock.lock().unwrap();
        st.pending = None;
        cv.notify_one();
    }

    /// Cancels playback and blocks until the backend finishes stopping or `timeout` elapses.
    pub fn cancel_and_wait(&self, timeout: Duration) -> TtsStopStatus {
        self.cancel();
        let deadline = Instant::now() + timeout;
        let (lk, cv) = &*self.speaking_cv;
        let mut sp = lk.lock().unwrap();
        while *sp {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return TtsStopStatus::CancelTimeout;
            }
            let (next, _) = cv.wait_timeout(sp, rem).unwrap();
            sp = next;
        }
        self.last_stop_status()
    }

    /// Idempotent shutdown: cancels playback, signals worker exit, and joins cleanly.
    pub fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel_gen.fetch_add(1, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.queue;
            let mut st = lock.lock().unwrap();
            st.pending = None;
            st.stop = true;
            cv.notify_all();
        }
        if let Some(jh) = self.handle.lock().unwrap().take() {
            let _ = jh.join();
        }
    }
}

/// Silent (`volume = 0`) real SAPI COM verification probe for acceptance testing.
pub fn run_diag_tts_probe() -> Result<String, String> {
    let mut backend = SapiTtsBackend::new();
    backend.init()?;

    let voices_all = backend.voice_info().all_names.clone();
    let zh_voice = backend.voice_info().zh_name.clone().unwrap_or_default();
    let en_voice = backend.voice_info().en_name.clone().unwrap_or_default();

    let samples = [
        // 5 Chinese
        "已完成当前任务",
        "已打开浏览器标签页",
        "操作已执行成功",
        "请确认下一步指令",
        "桌面控制已暂停",
        // 5 English
        "Task completed successfully",
        "Opening the requested window",
        "Voice playback is ready",
        "Emergency stop activated",
        "All checks passed",
        // 5 Mixed ZH/EN
        "已打开 Edge 浏览器",
        "已切换到 Chrome 标签页",
        "正在执行 Storyboard 渲染任务",
        "Qwen 模型已就绪",
        "已完成 DeskPilot 构建测试",
    ];

    let mut first_ms_list = Vec::new();
    let mut total_ms_list = Vec::new();
    for s in samples {
        let clean = sanitize_for_tts(s).ok_or_else(|| format!("sanitize returned None for {}", s))?;
        let segs = split_language_segments(&clean);
        let res = backend.speak_segments(&segs, 0, 0, &|| false)?;
        if !res.completed {
            backend.teardown();
            return Err(format!("probe phrase did not complete: {}", s));
        }
        first_ms_list.push(res.first_response_ms);
        total_ms_list.push(res.total_ms);
    }

    // Mid-sentence cancel latency probe (real SAPI at volume=0)
    let long_text = "这是一段用于测试静音中断延迟的较长中文播报句子，确保系统可以在短时间内立即清空语音队列并且不会留下任何残留输出。";
    let long_segs = split_language_segments(long_text);
    let cancel_t0 = Instant::now();
    let cancel_after = Duration::from_millis(250);
    let cancel_fired_at: std::cell::OnceCell<Instant> = std::cell::OnceCell::new();
    let cancel_res = backend.speak_segments(&long_segs, 0, 0, &|| {
        if cancel_t0.elapsed() >= cancel_after {
            let _ = cancel_fired_at.set(Instant::now());
            true
        } else {
            false
        }
    })?;
    let cancel_latency_ms = cancel_fired_at
        .get()
        .map(|t| t.elapsed().as_millis() as u64)
        .unwrap_or(0);

    backend.teardown();

    // 20 consecutive half-duplex no-self-submit cycles via TtsController + real SapiTtsBackend (volume=0)
    struct ProbeVoice {
        mic_open: AtomicBool,
        speaking_flag: Arc<AtomicBool>,
        overlap_count: AtomicU64,
        epoch: AtomicU64,
    }
    impl HalfDuplexVoice for ProbeVoice {
        fn acquire_tts_playback_permit(
            &self,
            allow_while_listening: bool,
            _max_wait: Duration,
        ) -> Result<Option<TtsPausePlan>, String> {
            let open = self.mic_open.load(Ordering::SeqCst);
            if open && !allow_while_listening {
                return Ok(None);
            }
            let was = self.mic_open.swap(false, Ordering::SeqCst);
            Ok(Some(TtsPausePlan {
                waited_closed: was,
                should_resume: was,
                user_intent_epoch: self.epoch.load(Ordering::SeqCst),
            }))
        }
        fn release_tts_playback_permit(&self, _echo_guard: Duration) {}
        fn resume_mic_after_tts(&self, expected_intent_epoch: u64) -> bool {
            if self.speaking_flag.load(Ordering::SeqCst) {
                self.overlap_count.fetch_add(1, Ordering::SeqCst);
            }
            if self.epoch.load(Ordering::SeqCst) == expected_intent_epoch {
                self.mic_open.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        }
        fn current_user_intent_epoch(&self) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    let sp_obs = Arc::new(AtomicBool::new(false));
    let sp_obs_cb = Arc::clone(&sp_obs);
    let done_cycles = Arc::new(AtomicU64::new(0));
    let done_cycles_cb = Arc::clone(&done_cycles);
    let pv = Arc::new(ProbeVoice {
        mic_open: AtomicBool::new(true),
        speaking_flag: Arc::clone(&sp_obs),
        overlap_count: AtomicU64::new(0),
        epoch: AtomicU64::new(1),
    });
    let pv_cb = Arc::clone(&pv);
    let pv_wait = Arc::clone(&pv);
    let ctrl = TtsController::with_backend(
        VoiceTtsConfig {
            enabled: true,
            backend: "sapi".into(),
            mode: "on_demand".into(),
            rate: 10,
            volume: 0,
            allow_while_listening: true,
            ..VoiceTtsConfig::default()
        },
        SapiTtsBackend::new(),
        Some(Arc::clone(&pv) as Arc<dyn HalfDuplexVoice>),
        Arc::new(move |is_sp| {
            sp_obs_cb.store(is_sp, Ordering::SeqCst);
            if is_sp && pv_cb.mic_open.load(Ordering::SeqCst) {
                pv_cb.overlap_count.fetch_add(1, Ordering::SeqCst);
            }
            if !is_sp {
                done_cycles_cb.fetch_add(1, Ordering::SeqCst);
            }
        }),
        Duration::from_millis(600),
        Duration::from_millis(30),
    );

    for i in 0..20 {
        let target_done = (i as u64) + 1;
        let txt = if i % 2 == 0 {
            "已完成"
        } else {
            "Done"
        };
        ctrl.speak(txt.to_string());
        let deadline = Instant::now() + Duration::from_secs(5);
        while (done_cycles.load(Ordering::SeqCst) < target_done
            || !pv_wait.mic_open.load(Ordering::SeqCst))
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
    ctrl.shutdown();

    let overlaps = pv.overlap_count.load(Ordering::SeqCst);
    let completed_cycles = done_cycles.load(Ordering::SeqCst);
    let first_max = first_ms_list.iter().copied().max().unwrap_or(0);
    let first_avg = if first_ms_list.is_empty() {
        0
    } else {
        first_ms_list.iter().sum::<u64>() / first_ms_list.len() as u64
    };
    let total_max = total_ms_list.iter().copied().max().unwrap_or(0);

    let out = Json::obj(vec![
        ("ok", Json::Bool(cancel_res.cancelled && cancel_res.stop_status == TtsStopStatus::ConfirmedSilent && overlaps == 0 && completed_cycles == 20)),
        ("volume", Json::Num(0.0)),
        ("voices", Json::Arr(voices_all.into_iter().map(Json::Str).collect())),
        ("zh_voice", Json::Str(zh_voice)),
        ("en_voice", Json::Str(en_voice)),
        ("phrases_tested", Json::Num(samples.len() as f64)),
        ("first_response_avg_ms", Json::Num(first_avg as f64)),
        ("first_response_max_ms", Json::Num(first_max as f64)),
        ("phrase_total_max_ms", Json::Num(total_max as f64)),
        ("cancel_triggered", Json::Bool(cancel_res.cancelled)),
        ("cancel_stop_status", Json::Str(cancel_res.stop_status.as_str().into())),
        ("cancel_to_silence_ms", Json::Num(cancel_latency_ms as f64)),
        ("half_duplex_cycles", Json::Num(completed_cycles as f64)),
        ("half_duplex_overlaps", Json::Num(overlaps as f64)),
    ]);
    Ok(out.to_string_compact())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend {
        step_ms: u64,
        steps: usize,
        spoken: Arc<Mutex<Vec<String>>>,
        teardown_called: Arc<AtomicBool>,
        active_now: Arc<AtomicBool>,
        mic_open_check: Option<Arc<AtomicBool>>,
        overlap_count: Arc<AtomicU64>,
    }

    impl TtsBackend for FakeBackend {
        fn speak_segments(
            &mut self,
            segments: &[(LangKind, String)],
            _rate: i32,
            _volume: u32,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<TtsSpeakResult, String> {
            let t0 = Instant::now();
            self.active_now.store(true, Ordering::SeqCst);
            let joined = segments
                .iter()
                .map(|(_, s)| s.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            self.spoken.lock().unwrap().push(joined);

            let mut cancelled = false;
            for _ in 0..self.steps {
                if let Some(mc) = self.mic_open_check.as_ref() {
                    if mc.load(Ordering::SeqCst) {
                        self.overlap_count.fetch_add(1, Ordering::SeqCst);
                    }
                }
                if is_cancelled() {
                    cancelled = true;
                    break;
                }
                thread::sleep(Duration::from_millis(self.step_ms));
            }
            self.active_now.store(false, Ordering::SeqCst);
            Ok(TtsSpeakResult {
                completed: !cancelled,
                cancelled,
                stop_status: TtsStopStatus::ConfirmedSilent,
                first_response_ms: 1,
                total_ms: t0.elapsed().as_millis() as u64,
            })
        }

        fn teardown(&mut self) {
            self.teardown_called.store(true, Ordering::SeqCst);
        }
    }

    struct FakeVoice {
        mic_open: Arc<AtomicBool>,
        epoch: AtomicU64,
        pause_calls: AtomicU64,
        resume_calls: AtomicU64,
    }

    impl HalfDuplexVoice for FakeVoice {
        fn acquire_tts_playback_permit(
            &self,
            allow_while_listening: bool,
            _max_wait: Duration,
        ) -> Result<Option<TtsPausePlan>, String> {
            let open = self.mic_open.load(Ordering::SeqCst);
            if open && !allow_while_listening {
                return Ok(None);
            }
            let was = self.mic_open.swap(false, Ordering::SeqCst);
            if was {
                self.pause_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Some(TtsPausePlan {
                waited_closed: was,
                should_resume: was,
                user_intent_epoch: self.epoch.load(Ordering::SeqCst),
            }))
        }
        fn release_tts_playback_permit(&self, _echo_guard: Duration) {}
        fn resume_mic_after_tts(&self, expected_intent_epoch: u64) -> bool {
            if self.epoch.load(Ordering::SeqCst) != expected_intent_epoch {
                return false;
            }
            self.resume_calls.fetch_add(1, Ordering::SeqCst);
            self.mic_open.store(true, Ordering::SeqCst);
            true
        }
        fn current_user_intent_epoch(&self) -> u64 {
            self.epoch.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn narration_receipt_does_not_interrupt_newer_speech() {
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeBackend {
            step_ms: 5, steps: 8, spoken: spoken.clone(),
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now: Arc::new(AtomicBool::new(false)),
            mic_open_check: None, overlap_count: Arc::new(AtomicU64::new(0)),
        };
        let ctrl = TtsController::with_backend(VoiceTtsConfig::default(), backend,
            None, Arc::new(|_| {}), Duration::from_millis(200), Duration::ZERO);
        assert!(ctrl.narrate("静音".into(), "茉莉").is_none());
        ctrl.set_config(VoiceTtsConfig { enabled: true, ..Default::default() });
        let old = ctrl.narrate("先画三角形".into(), "茉莉").unwrap();
        let new = ctrl.narrate("现在画出频谱".into(), "茉莉").unwrap();
        old.stop(&ctrl);
        assert_eq!(old.poll(&ctrl), Some(false));
        let until = Instant::now()+Duration::from_secs(2);
        let ok = loop {
            if let Some(res) = new.poll(&ctrl) { break res; }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        };
        assert!(ok);
        assert!(new.first_audio().is_some());
        assert!(spoken.lock().unwrap().last().unwrap().contains("频谱"));
        let stop = ctrl.narrate("暂停".into(), "茉莉").unwrap();
        stop.stop(&ctrl);
        assert_eq!(stop.poll(&ctrl), Some(false));
        ctrl.shutdown();
    }

    #[test]
    fn tts_no_self_submit() {
        let mic_open = Arc::new(AtomicBool::new(true));
        let overlap = Arc::new(AtomicU64::new(0));
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let active_now = Arc::new(AtomicBool::new(false));
        let voice = Arc::new(FakeVoice {
            mic_open: Arc::clone(&mic_open),
            epoch: AtomicU64::new(1),
            pause_calls: AtomicU64::new(0),
            resume_calls: AtomicU64::new(0),
        });
        let backend = FakeBackend {
            step_ms: 2,
            steps: 3,
            spoken: Arc::clone(&spoken),
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now,
            mic_open_check: Some(Arc::clone(&mic_open)),
            overlap_count: Arc::clone(&overlap),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            Some(Arc::clone(&voice) as Arc<dyn HalfDuplexVoice>),
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(5),
        );

        for i in 0..20 {
            ctrl.speak(format!("已完成第 {} 次测试", i + 1));
            let deadline = Instant::now() + Duration::from_secs(2);
            while (spoken.lock().unwrap().len() <= i || !mic_open.load(Ordering::SeqCst))
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(2));
            }
        }
        ctrl.shutdown();
        assert_eq!(spoken.lock().unwrap().len(), 20);
        assert_eq!(overlap.load(Ordering::SeqCst), 0);
        assert_eq!(voice.pause_calls.load(Ordering::SeqCst), 20);
        assert_eq!(voice.resume_calls.load(Ordering::SeqCst), 20);
    }

    #[test]
    fn tts_cancel_mid_sentence() {
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let active_now = Arc::new(AtomicBool::new(false));
        let backend = FakeBackend {
            step_ms: 10,
            steps: 100, // ~1s if not cancelled
            spoken,
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now: Arc::clone(&active_now),
            mic_open_check: None,
            overlap_count: Arc::new(AtomicU64::new(0)),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            None,
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(0),
        );
        ctrl.speak("这是一段比较长的测试文本，用来验证中途取消。".into());
        let wait_start = Instant::now();
        while !active_now.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(active_now.load(Ordering::SeqCst));

        let c0 = Instant::now();
        ctrl.cancel();
        while ctrl.is_speaking() && c0.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(2));
        }
        let elapsed = c0.elapsed();
        ctrl.shutdown();
        assert!(elapsed < Duration::from_millis(150), "cancel took {:?}", elapsed);
    }

    #[test]
    fn tts_no_reopen_after_mute() {
        let mic_open = Arc::new(AtomicBool::new(true));
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let active_now = Arc::new(AtomicBool::new(false));
        let voice = Arc::new(FakeVoice {
            mic_open: Arc::clone(&mic_open),
            epoch: AtomicU64::new(10),
            pause_calls: AtomicU64::new(0),
            resume_calls: AtomicU64::new(0),
        });
        let backend = FakeBackend {
            step_ms: 5,
            steps: 20, // ~100ms
            spoken: Arc::clone(&spoken),
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now: Arc::clone(&active_now),
            mic_open_check: Some(Arc::clone(&mic_open)),
            overlap_count: Arc::new(AtomicU64::new(0)),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            Some(Arc::clone(&voice) as Arc<dyn HalfDuplexVoice>),
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(5),
        );
        ctrl.speak("测试静音后不重开".into());
        while !active_now.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        // User mutes / switches / stops during playback -> bumps user_intent_epoch!
        voice.epoch.fetch_add(1, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(1);
        while ctrl.is_speaking() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(40));
        assert!(!mic_open.load(Ordering::SeqCst));
        assert_eq!(voice.resume_calls.load(Ordering::SeqCst), 0);

        // Also test allow_while_listening = false: refuses to speak or touch mic.
        mic_open.store(true, Ordering::SeqCst);
        let mut cfg = ctrl.config();
        cfg.allow_while_listening = false;
        ctrl.set_config(cfg);
        let before_len = spoken.lock().unwrap().len();
        let before_pause = voice.pause_calls.load(Ordering::SeqCst);
        ctrl.speak("不应播报".into());
        thread::sleep(Duration::from_millis(40));
        ctrl.shutdown();
        assert_eq!(spoken.lock().unwrap().len(), before_len);
        assert_eq!(voice.pause_calls.load(Ordering::SeqCst), before_pause);
        assert!(mic_open.load(Ordering::SeqCst));
    }

    #[test]
    fn tts_no_private_output() {
        let raw = r#"已完成。<voice name="evil">注入</voice> ```rm -rf /``` `secret` https://example.com/a?b=1 D:\Examples\Demo /etc/passwd/file sk-1234567890abcdef token=abc123 Bearer eyJhbGciOiJIUzI1NiJ9.aaaa.bbbb"#;
        let clean = sanitize_for_tts(raw).unwrap();
        assert!(!clean.contains("voice"));
        assert!(!clean.contains('<'));
        assert!(!clean.contains('>'));
        assert!(!clean.contains("rm -rf"));
        assert!(!clean.contains("secret"));
        assert!(!clean.contains("https://"));
        assert!(!clean.contains("D:\\"));
        assert!(!clean.contains("/etc/passwd"));
        assert!(!clean.contains("sk-"));
        assert!(!clean.contains("token="));
        assert!(!clean.contains("eyJ"));
        assert!(clean.contains("已完成"));

        // Long string capped at 260 chars
        let long = "测试内容。".repeat(120);
        let capped = sanitize_for_tts(&long).unwrap();
        assert!(capped.chars().count() <= 260);

        // Language segmentation
        let segs = split_language_segments("已打开 Edge 浏览器");
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].0, LangKind::Zh);
        assert_eq!(segs[1].0, LangKind::En);
        assert_eq!(segs[2].0, LangKind::Zh);
    }

    #[test]
    fn tts_shutdown_joins_cleanly() {
        let teardown = Arc::new(AtomicBool::new(false));
        let backend = FakeBackend {
            step_ms: 5,
            steps: 50,
            spoken: Arc::new(Mutex::new(Vec::new())),
            teardown_called: Arc::clone(&teardown),
            active_now: Arc::new(AtomicBool::new(false)),
            mic_open_check: None,
            overlap_count: Arc::new(AtomicU64::new(0)),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            None,
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(0),
        );
        ctrl.speak("退出测试".into());
        thread::sleep(Duration::from_millis(15));
        ctrl.shutdown();
        ctrl.shutdown(); // idempotent
        assert!(teardown.load(Ordering::SeqCst));
        assert!(!ctrl.is_speaking());
    }

    #[test]
    fn tts_barge_in_waits_for_silence_before_open_mic() {
        let mic_open = Arc::new(AtomicBool::new(false));
        let overlap = Arc::new(AtomicU64::new(0));
        let active_now = Arc::new(AtomicBool::new(false));
        let voice = Arc::new(FakeVoice {
            mic_open: Arc::clone(&mic_open),
            epoch: AtomicU64::new(1),
            pause_calls: AtomicU64::new(0),
            resume_calls: AtomicU64::new(0),
        });
        let backend = FakeBackend {
            step_ms: 10,
            steps: 80, // ~800ms if not cancelled
            spoken: Arc::new(Mutex::new(Vec::new())),
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now: Arc::clone(&active_now),
            mic_open_check: Some(Arc::clone(&mic_open)),
            overlap_count: Arc::clone(&overlap),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            Some(Arc::clone(&voice) as Arc<dyn HalfDuplexVoice>),
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(20),
        );
        ctrl.speak("正在播报的长句子，测试点击开麦打断时不会出现回声重叠。".into());
        while !active_now.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }

        // Barge-in flow matching ui.rs: bump epoch, wait for silence, then open mic iff epoch unchanged.
        let click_ep = voice.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let silenced = ctrl.cancel_and_wait(Duration::from_millis(400));
        assert_eq!(silenced, TtsStopStatus::ConfirmedSilent);
        assert!(!ctrl.is_speaking());
        if voice.epoch.load(Ordering::SeqCst) == click_ep {
            mic_open.store(true, Ordering::SeqCst);
        }
        assert!(mic_open.load(Ordering::SeqCst));
        assert_eq!(overlap.load(Ordering::SeqCst), 0);

        // If a newer user intent changes epoch during wait, mic must NOT reopen.
        mic_open.store(false, Ordering::SeqCst);
        ctrl.speak("另一句正在播报的测试句子。".into());
        while !active_now.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        let stale_ep = voice.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = voice.epoch.fetch_add(1, Ordering::SeqCst); // newer mute/stop arrives
        assert_eq!(ctrl.cancel_and_wait(Duration::from_millis(400)), TtsStopStatus::ConfirmedSilent);
        if voice.epoch.load(Ordering::SeqCst) == stale_ep {
            mic_open.store(true, Ordering::SeqCst);
        }
        assert!(!mic_open.load(Ordering::SeqCst));
        ctrl.shutdown();
    }

    #[test]
    fn tts_explicit_mute_closing_then_speak_stays_muted() {
        let _pause = crate::input::isolated_pause_state();
        use crate::voice::{MicState, ModelState};
        let dir = std::env::temp_dir().join(format!("dp_tts_mute_{}", std::process::id()));
        let vc = VoiceController::new(dir.clone(), dir, Arc::new(|_| {}), Arc::new(|| 0));
        // Seed a listening state directly without spawning Python worker.
        vc.handle_protocol_line(0, ""); // noop sanity
        let snap0 = vc.snapshot_for_tts();
        assert!(!snap0.need_wait_for_closed);
        assert!(!snap0.should_resume);

        // Manually inject gen/session via helper protocol sequence after setting state via test path:
        let active_now = Arc::new(AtomicBool::new(false));
        let spoken = Arc::new(Mutex::new(Vec::new()));
        let backend = FakeBackend {
            step_ms: 5,
            steps: 6,
            spoken: Arc::clone(&spoken),
            teardown_called: Arc::new(AtomicBool::new(false)),
            active_now: Arc::clone(&active_now),
            mic_open_check: None,
            overlap_count: Arc::new(AtomicU64::new(0)),
        };
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            backend,
            Some(Arc::new(Arc::clone(&vc)) as Arc<dyn HalfDuplexVoice>),
            Arc::new(|_| {}),
            Duration::from_millis(500),
            Duration::from_millis(20),
        );

        // Simulate user actively muting -> mic enters Closing with desired_listening = false.
        vc.set_listening(false);
        // Set realistic Closing state for the real VoiceController
        vc.force_test_mic_state(1, 2, ModelState::Ready, MicState::Closing, false);
        let snap_closing = vc.snapshot_for_tts();
        assert!(snap_closing.need_wait_for_closed);
        assert!(!snap_closing.should_resume, "Closing MUST NOT grant auto-resume");

        // User clicks speak while mic is still Closing.
        ctrl.speak("测试主动关麦后播报结束不重开".into());
        // Mic confirms Closed 40ms later.
        let vc_close = Arc::clone(&vc);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            vc_close.handle_protocol_line(1, r#"{"v":2,"kind":"mic","generation":1,"session":2,"state":"closed"}"#);
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while spoken.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        while ctrl.is_speaking() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(80));
        assert_eq!(spoken.lock().unwrap().len(), 1);
        assert_eq!(vc.mic_state(), MicState::Closed);
        assert!(!vc.wants_or_is_listening(), "mic MUST stay muted after TTS ends");
        ctrl.shutdown();
        vc.shutdown();
    }

    #[test]
    fn tts_backend_error_forbids_auto_resume() {
        struct ErrorBackend;
        impl TtsBackend for ErrorBackend {
            fn speak_segments(
                &mut self,
                _segments: &[(LangKind, String)],
                _rate: i32,
                _volume: u32,
                _is_cancelled: &dyn Fn() -> bool,
            ) -> Result<TtsSpeakResult, String> {
                Err("com_fail".into())
            }
        }
        let mic_open = Arc::new(AtomicBool::new(true));
        let voice = Arc::new(FakeVoice {
            mic_open: Arc::clone(&mic_open),
            epoch: AtomicU64::new(1),
            pause_calls: AtomicU64::new(0),
            resume_calls: AtomicU64::new(0),
        });
        let done = Arc::new(AtomicBool::new(false));
        let done_cb = Arc::clone(&done);
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            ErrorBackend,
            Some(Arc::clone(&voice) as Arc<dyn HalfDuplexVoice>),
            Arc::new(move |sp| {
                if !sp {
                    done_cb.store(true, Ordering::SeqCst);
                }
            }),
            Duration::from_millis(200),
            Duration::from_millis(20),
        );
        ctrl.speak("触发后端错误".into());
        let deadline = Instant::now() + Duration::from_secs(1);
        while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(ctrl.last_stop_status(), TtsStopStatus::BackendError(_)));
        assert_eq!(voice.resume_calls.load(Ordering::SeqCst), 0);
        assert!(!mic_open.load(Ordering::SeqCst));
        ctrl.shutdown();
    }

    #[test]
    fn tts_cancel_timeout_forbids_auto_resume() {
        struct TimeoutBackend {
            active: Arc<AtomicBool>,
        }
        impl TtsBackend for TimeoutBackend {
            fn speak_segments(
                &mut self,
                _segments: &[(LangKind, String)],
                _rate: i32,
                _volume: u32,
                is_cancelled: &dyn Fn() -> bool,
            ) -> Result<TtsSpeakResult, String> {
                self.active.store(true, Ordering::SeqCst);
                while !is_cancelled() {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(TtsSpeakResult {
                    completed: false,
                    cancelled: true,
                    stop_status: TtsStopStatus::CancelTimeout,
                    first_response_ms: 1,
                    total_ms: 10,
                })
            }
        }
        let mic_open = Arc::new(AtomicBool::new(true));
        let active = Arc::new(AtomicBool::new(false));
        let voice = Arc::new(FakeVoice {
            mic_open: Arc::clone(&mic_open),
            epoch: AtomicU64::new(1),
            pause_calls: AtomicU64::new(0),
            resume_calls: AtomicU64::new(0),
        });
        let ctrl = TtsController::with_backend(
            VoiceTtsConfig::default(),
            TimeoutBackend { active: Arc::clone(&active) },
            Some(Arc::clone(&voice) as Arc<dyn HalfDuplexVoice>),
            Arc::new(|_| {}),
            Duration::from_millis(200),
            Duration::from_millis(20),
        );
        ctrl.speak("测试取消超时".into());
        while !active.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        let status = ctrl.cancel_and_wait(Duration::from_millis(400));
        assert_eq!(status, TtsStopStatus::CancelTimeout);
        assert_eq!(voice.resume_calls.load(Ordering::SeqCst), 0);
        assert!(!mic_open.load(Ordering::SeqCst));
        ctrl.shutdown();
    }

    #[test]
    fn tts_rapid_clicks_cannot_bypass_echo_guard() {
        let _pause = crate::input::isolated_pause_state();
        use crate::voice::{MicState, ModelState};
        let dir = std::env::temp_dir().join(format!("dp_tts_guard_{}", std::process::id()));
        let vc = VoiceController::new(dir.clone(), dir, Arc::new(|_| {}), Arc::new(|| 0));
        let open_sent = Arc::new(AtomicU64::new(0));
        let open_sent_sink = Arc::clone(&open_sent);
        vc.attach_mock_worker_for_test(Arc::new(move |_gen, msg| {
            if msg.get("kind").and_then(|v| v.as_str()) == Some("listen")
                && msg.get("enabled").and_then(|v| v.as_bool()) == Some(true)
            {
                open_sent_sink.fetch_add(1, Ordering::SeqCst);
            }
        }));
        vc.force_test_mic_state(1, 0, ModelState::Ready, MicState::Closed, false);

        // Case 1 & 2: During echo guard, rapid clicks MUST send 0 open-mic commands;
        // once the guard expires (without cancel), open-mic MUST genuinely proceed.
        vc.release_tts_playback_permit(Duration::from_millis(160));
        for _ in 0..5 {
            vc.set_listening(true);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(open_sent.load(Ordering::SeqCst), 0, "opened during echo guard!");
        assert_eq!(vc.mic_state(), MicState::Closed);

        // Wait past echo guard expiry -> pending open-mic executes via real send_open_mic_if_desired path.
        let deadline = Instant::now() + Duration::from_millis(500);
        while open_sent.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(open_sent.load(Ordering::SeqCst), 1, "expected mic to open AFTER echo guard");

        // Case 3: Reset back to closed, arm guard, click open, then cancel BEFORE expiry -> stays closed!
        vc.set_listening(false);
        vc.handle_protocol_line(1, r#"{"v":2,"kind":"mic","generation":1,"session":0,"state":"closed"}"#);
        let baseline = open_sent.load(Ordering::SeqCst);
        vc.release_tts_playback_permit(Duration::from_millis(180));
        vc.set_listening(true);
        thread::sleep(Duration::from_millis(25));
        assert_eq!(open_sent.load(Ordering::SeqCst), baseline);
        vc.set_listening(false);
        thread::sleep(Duration::from_millis(220));
        assert_eq!(open_sent.load(Ordering::SeqCst), baseline, "cancelled open fired after echo guard!");
        assert_eq!(vc.mic_state(), MicState::Closed);
        assert!(!vc.wants_or_is_listening());
        vc.shutdown();
    }

    #[test]
    fn tts_echo_guard_reverse_check_opens_immediately_when_disabled() {
        let _pause = crate::input::isolated_pause_state();
        use crate::voice::{MicState, ModelState};
        let dir = std::env::temp_dir().join(format!("dp_tts_noguard_{}", std::process::id()));
        let vc = VoiceController::new(dir.clone(), dir, Arc::new(|_| {}), Arc::new(|| 0));
        let open_sent = Arc::new(AtomicU64::new(0));
        let open_sent_sink = Arc::clone(&open_sent);
        vc.attach_mock_worker_for_test(Arc::new(move |_gen, msg| {
            if msg.get("kind").and_then(|v| v.as_str()) == Some("listen")
                && msg.get("enabled").and_then(|v| v.as_bool()) == Some(true)
            {
                open_sent_sink.fetch_add(1, Ordering::SeqCst);
            }
        }));
        vc.force_test_mic_state(1, 0, ModelState::Ready, MicState::Closed, false);
        // Guard disabled (Duration::ZERO): proves the guard test would immediately fail without echo_guard.
        vc.release_tts_playback_permit(Duration::ZERO);
        let t0 = Instant::now();
        vc.set_listening(true);
        while open_sent.load(Ordering::SeqCst) == 0 && t0.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(open_sent.load(Ordering::SeqCst), 1);
        vc.shutdown();
    }

    #[test]
    fn tts_permit_and_open_mic_are_mutually_exclusive() {
        let _pause = crate::input::isolated_pause_state();
        use crate::voice::{MicState, ModelState};
        let dir = std::env::temp_dir().join(format!("dp_tts_mutex_{}", std::process::id()));
        let vc = VoiceController::new(dir.clone(), dir, Arc::new(|_| {}), Arc::new(|| 0));
        vc.force_test_mic_state(1, 0, ModelState::Ready, MicState::Closed, false);
        let plan = vc
            .acquire_tts_playback_permit(true, Duration::from_millis(200))
            .unwrap()
            .expect("expected permit");
        assert!(!plan.should_resume);
        assert!(vc.acquire_tts_playback_permit(true, Duration::ZERO).unwrap().is_none());
        // While TTS permit is held, set_listening(true) must be rejected immediately.
        vc.set_listening(true);
        assert!(!vc.wants_or_is_listening());
        assert_eq!(vc.mic_state(), MicState::Closed);
        vc.release_tts_playback_permit(Duration::ZERO);
        vc.shutdown();
    }
}
