//! Xiaomi MiMo-V2.5-TTS cloud streaming backend using pure Rust WinHTTP + WinMM waveOut FFI.
//!
//! Architecture guarantees:
//! - Zero external Cargo crates: native Windows WinHTTP (TLS 1.3 + system proxy) & WinMM waveOut.
//! - True real-time streaming: parses OpenAI-compatible SSE chunks (`choices[0].delta.audio.data`),
//!   base64-decodes 24kHz 16-bit PCM16LE mono audio, and feeds `waveOutWrite` immediately as chunks arrive.
//! - Instant cancellation: aborts HTTP stream and calls `waveOutReset` within ~10-20ms, guaranteeing
//!   `TtsStopStatus::ConfirmedSilent` for half-duplex mic safety.
//! - Ordinary replies retain optional SAPI fallback. Cloud diagram cues fall back to captions.
#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{self, Json};
use crate::tts::{LangKind, SapiTtsBackend, TtsBackend, TtsSpeakResult, TtsStopStatus};
use crate::voice::VoiceTtsConfig;
use crate::win32::{to_wide, BOOL, DWORD};

// ============================================================================
// WinHTTP FFI
// ============================================================================

type HINTERNET = *mut c_void;

const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: DWORD = 0;
const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: DWORD = 4;
const WINHTTP_FLAG_SECURE: DWORD = 0x0080_0000;
const WINHTTP_QUERY_STATUS_CODE: DWORD = 19;
const WINHTTP_QUERY_FLAG_NUMBER: DWORD = 0x2000_0000;

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        pszAgentW: *const u16,
        dwAccessType: DWORD,
        pszProxyW: *const u16,
        pszProxyBypassW: *const u16,
        dwFlags: DWORD,
    ) -> HINTERNET;
    fn WinHttpSetTimeouts(
        hInternet: HINTERNET,
        nResolveTimeout: i32,
        nConnectTimeout: i32,
        nSendTimeout: i32,
        nReceiveTimeout: i32,
    ) -> BOOL;
    fn WinHttpConnect(
        hSession: HINTERNET,
        pswzServerName: *const u16,
        nServerPort: u16,
        dwReserved: DWORD,
    ) -> HINTERNET;
    fn WinHttpOpenRequest(
        hConnect: HINTERNET,
        pwszVerb: *const u16,
        pwszObjectName: *const u16,
        pwszVersion: *const u16,
        pwszReferrer: *const u16,
        ppwszAcceptTypes: *const *const u16,
        dwFlags: DWORD,
    ) -> HINTERNET;
    fn WinHttpSendRequest(
        hRequest: HINTERNET,
        lpszHeaders: *const u16,
        dwHeadersLength: DWORD,
        lpOptional: *const c_void,
        dwOptionalLength: DWORD,
        dwTotalLength: DWORD,
        dwContext: usize,
    ) -> BOOL;
    fn WinHttpReceiveResponse(hRequest: HINTERNET, lpReserved: *mut c_void) -> BOOL;
    fn WinHttpQueryHeaders(
        hRequest: HINTERNET,
        dwInfoLevel: DWORD,
        pwszName: *const u16,
        lpBuffer: *mut c_void,
        lpdwBufferLength: *mut DWORD,
        lpdwIndex: *mut DWORD,
    ) -> BOOL;
    fn WinHttpQueryDataAvailable(hRequest: HINTERNET, lpdwNumberOfBytesAvailable: *mut DWORD) -> BOOL;
    fn WinHttpReadData(
        hRequest: HINTERNET,
        lpBuffer: *mut c_void,
        dwNumberOfBytesToRead: DWORD,
        lpdwNumberOfBytesRead: *mut DWORD,
    ) -> BOOL;
    fn WinHttpCloseHandle(hInternet: HINTERNET) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLastError() -> DWORD;
}

struct WinHttpHandle(HINTERNET);

impl WinHttpHandle {
    fn new(h: HINTERNET) -> Option<Self> {
        if h.is_null() { None } else { Some(Self(h)) }
    }
    fn raw(&self) -> HINTERNET {
        self.0
    }
}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

// ============================================================================
// WinMM waveOut FFI (24kHz PCM16LE mono real-time streaming playback)
// ============================================================================

type HWAVEOUT = *mut c_void;
type MMRESULT = u32;

const MMSYSERR_NOERROR: MMRESULT = 0;
const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const WAVE_FORMAT_PCM: u16 = 1;
const CALLBACK_NULL: DWORD = 0;
const WHDR_DONE: DWORD = 0x0000_0001;

const MIMO_SAMPLE_RATE: u32 = 24_000;
const MIMO_CHANNELS: u16 = 1;
const MIMO_BITS_PER_SAMPLE: u16 = 16;

#[repr(C)]
struct WAVEFORMATEX {
    wFormatTag: u16,
    nChannels: u16,
    nSamplesPerSec: u32,
    nAvgBytesPerSec: u32,
    nBlockAlign: u16,
    wBitsPerSample: u16,
    cbSize: u16,
}

#[repr(C)]
struct WAVEHDR {
    lpData: *mut u8,
    dwBufferLength: u32,
    dwBytesRecorded: u32,
    dwUser: usize,
    dwFlags: u32,
    dwLoops: u32,
    lpNext: *mut WAVEHDR,
    reserved: usize,
}

#[link(name = "winmm")]
extern "system" {
    fn waveOutOpen(
        phwo: *mut HWAVEOUT,
        uDeviceID: u32,
        pwfx: *const WAVEFORMATEX,
        dwCallback: usize,
        dwInstance: usize,
        fdwOpen: DWORD,
    ) -> MMRESULT;
    fn waveOutPrepareHeader(hwo: HWAVEOUT, pwh: *mut WAVEHDR, cbwh: u32) -> MMRESULT;
    fn waveOutWrite(hwo: HWAVEOUT, pwh: *mut WAVEHDR, cbwh: u32) -> MMRESULT;
    fn waveOutUnprepareHeader(hwo: HWAVEOUT, pwh: *mut WAVEHDR, cbwh: u32) -> MMRESULT;
    fn waveOutReset(hwo: HWAVEOUT) -> MMRESULT;
    fn waveOutClose(hwo: HWAVEOUT) -> MMRESULT;
}

struct WaveChunk {
    hdr: Box<WAVEHDR>,
    _pcm: Vec<u8>,
}

struct WaveOutPlayer {
    hwo: HWAVEOUT,
    in_flight: VecDeque<WaveChunk>,
    reset_done: bool,
}

impl WaveOutPlayer {
    fn open_24k_mono_pcm16() -> Result<Self, String> {
        let block_align = MIMO_CHANNELS * (MIMO_BITS_PER_SAMPLE / 8);
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM,
            nChannels: MIMO_CHANNELS,
            nSamplesPerSec: MIMO_SAMPLE_RATE,
            nAvgBytesPerSec: MIMO_SAMPLE_RATE * (block_align as u32),
            nBlockAlign: block_align,
            wBitsPerSample: MIMO_BITS_PER_SAMPLE,
            cbSize: 0,
        };
        let mut hwo: HWAVEOUT = ptr::null_mut();
        let mr = unsafe { waveOutOpen(&mut hwo, WAVE_MAPPER, &wfx, 0, 0, CALLBACK_NULL) };
        if mr != MMSYSERR_NOERROR || hwo.is_null() {
            return Err(format!("waveOutOpen failed: mmresult={}", mr));
        }
        Ok(Self {
            hwo,
            in_flight: VecDeque::new(),
            reset_done: false,
        })
    }

    fn reclaim_finished(&mut self) {
        while let Some(front) = self.in_flight.front() {
            if (front.hdr.dwFlags & WHDR_DONE) == 0 {
                break;
            }
            if let Some(mut chunk) = self.in_flight.pop_front() {
                unsafe {
                    let _ = waveOutUnprepareHeader(
                        self.hwo,
                        chunk.hdr.as_mut(),
                        size_of::<WAVEHDR>() as u32,
                    );
                }
            }
        }
    }

    fn write_pcm(&mut self, mut pcm: Vec<u8>, volume: u32) -> Result<(), String> {
        if pcm.len() < 2 {
            return Ok(());
        }
        if pcm.len() % 2 != 0 {
            pcm.pop();
        }
        scale_pcm16_volume(&mut pcm, volume);
        self.reclaim_finished();

        let ptr_data = pcm.as_mut_ptr();
        let len_bytes = pcm.len() as u32;
        let mut hdr = Box::new(WAVEHDR {
            lpData: ptr_data,
            dwBufferLength: len_bytes,
            dwBytesRecorded: 0,
            dwUser: 0,
            dwFlags: 0,
            dwLoops: 0,
            lpNext: ptr::null_mut(),
            reserved: 0,
        });

        let mr_prep = unsafe {
            waveOutPrepareHeader(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32)
        };
        if mr_prep != MMSYSERR_NOERROR {
            return Err(format!("waveOutPrepareHeader failed: mmresult={}", mr_prep));
        }

        let mr_write = unsafe { waveOutWrite(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32) };
        if mr_write != MMSYSERR_NOERROR {
            unsafe {
                let _ = waveOutUnprepareHeader(self.hwo, hdr.as_mut(), size_of::<WAVEHDR>() as u32);
            }
            return Err(format!("waveOutWrite failed: mmresult={}", mr_write));
        }

        self.in_flight.push_back(WaveChunk { hdr, _pcm: pcm });
        Ok(())
    }

    fn abort_and_silence(&mut self) {
        if !self.hwo.is_null() && !self.reset_done {
            unsafe {
                let _ = waveOutReset(self.hwo);
            }
            self.reset_done = true;
        }
        while let Some(mut chunk) = self.in_flight.pop_front() {
            unsafe {
                let _ = waveOutUnprepareHeader(
                    self.hwo,
                    chunk.hdr.as_mut(),
                    size_of::<WAVEHDR>() as u32,
                );
            }
        }
    }

    /// Waits for all queued audio buffers to finish playing, or stops immediately if `is_cancelled()`.
    /// Returns `true` if cancelled mid-playback, `false` if drained to natural completion.
    fn drain_or_cancel(&mut self, is_cancelled: &dyn Fn() -> bool) -> bool {
        loop {
            if is_cancelled() {
                self.abort_and_silence();
                return true;
            }
            self.reclaim_finished();
            if self.in_flight.is_empty() {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for WaveOutPlayer {
    fn drop(&mut self) {
        self.abort_and_silence();
        if !self.hwo.is_null() {
            unsafe {
                let _ = waveOutClose(self.hwo);
            }
            self.hwo = ptr::null_mut();
        }
    }
}

// ============================================================================
// Pure Rust helpers: PCM scaling, Base64 decode, URL parse, SSE parser
// ============================================================================

pub fn scale_pcm16_volume(pcm: &mut [u8], volume: u32) {
    let vol = volume.min(100) as i32;
    if vol == 100 {
        return;
    }
    if vol == 0 {
        pcm.fill(0);
        return;
    }
    for pair in pcm.chunks_exact_mut(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as i32;
        let scaled = ((s * vol) / 100).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let out = scaled.to_le_bytes();
        pair[0] = out[0];
        pair[1] = out[1];
    }
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return Err(format!("invalid base64 byte: {}", b)),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_chat_completions_url(base_url: &str) -> Result<ParsedUrl, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let (https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL scheme: {}", base_url));
    };

    let (host_port, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if host_port.is_empty() {
        return Err(format!("missing host in URL: {}", base_url));
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p_str)) if !h.is_empty() => {
            let p = p_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port in URL: {}", base_url))?;
            (h.to_string(), p)
        }
        _ => (host_port.to_string(), if https { 443 } else { 80 }),
    };

    let path = if base_path.ends_with("/chat/completions") {
        base_path.to_string()
    } else if base_path.is_empty() {
        "/v1/chat/completions".to_string()
    } else {
        format!("{}/chat/completions", base_path.trim_end_matches('/'))
    };

    Ok(ParsedUrl {
        https,
        host,
        port,
        path,
    })
}

pub fn build_mimo_request_body(text: &str, cfg: &VoiceTtsConfig) -> String {
    let mut messages = Vec::new();
    let style = cfg.style.trim();
    if !style.is_empty() {
        messages.push(Json::obj(vec![
            ("role", Json::Str("user".into())),
            ("content", Json::Str(style.to_string())),
        ]));
    }
    messages.push(Json::obj(vec![
        ("role", Json::Str("assistant".into())),
        ("content", Json::Str(text.to_string())),
    ]));

    let mut audio_fields = vec![("format", Json::Str("pcm16".into()))];
    let voice = cfg.voice.trim();
    if !voice.is_empty() {
        audio_fields.push(("voice", Json::Str(voice.to_string())));
    }

    let model = if cfg.model.trim().is_empty() {
        "mimo-v2.5-tts"
    } else {
        cfg.model.trim()
    };

    Json::obj(vec![
        ("model", Json::Str(model.to_string())),
        ("messages", Json::Arr(messages)),
        ("audio", Json::obj(audio_fields)),
        ("stream", Json::Bool(true)),
    ])
    .to_string_compact()
}

/// Incremental SSE parser for OpenAI-compatible MiMo audio chunks (`pcm16` base64).
/// Preserves 2-byte PCM16LE sample alignment across arbitrary chunk boundaries.
pub struct SseAudioParser {
    line_buf: Vec<u8>,
    odd_byte: Option<u8>,
    pub done: bool,
}

impl SseAudioParser {
    pub fn new() -> Self {
        Self {
            line_buf: Vec::with_capacity(4096),
            odd_byte: None,
            done: false,
        }
    }

    /// Feeds raw HTTP response bytes and returns decoded, 2-byte aligned PCM16LE chunks.
    pub fn push_bytes(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        let mut out_chunks = Vec::new();
        self.line_buf.extend_from_slice(data);

        while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.line_buf.drain(..=pos).collect();
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            if let Ok(s) = std::str::from_utf8(&line) {
                if let Some(pcm) = self.process_line(s) {
                    out_chunks.push(pcm);
                }
            }
        }
        out_chunks
    }

    /// Flushes any trailing line without newline at EOF.
    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out_chunks = Vec::new();
        if !self.line_buf.is_empty() {
            let mut line = std::mem::take(&mut self.line_buf);
            while matches!(line.last(), Some(b'\n' | b'\r')) {
                line.pop();
            }
            if let Ok(s) = std::str::from_utf8(&line) {
                if let Some(pcm) = self.process_line(s) {
                    out_chunks.push(pcm);
                }
            }
        }
        out_chunks
    }

    fn process_line(&mut self, raw_line: &str) -> Option<Vec<u8>> {
        let line = raw_line.trim();
        let payload = line.strip_prefix("data:")?.trim();
        if payload.is_empty() {
            return None;
        }
        if payload == "[DONE]" {
            self.done = true;
            return None;
        }
        let val = json::parse(payload).ok()?;
        let choices = val.get("choices")?.as_arr()?;
        let first = choices.first()?;
        let audio_b64 = first
            .get("delta")
            .and_then(|d| d.get("audio"))
            .and_then(|a| a.get("data"))
            .and_then(|s| s.as_str())
            .or_else(|| {
                first
                    .get("message")
                    .and_then(|m| m.get("audio"))
                    .and_then(|a| a.get("data"))
                    .and_then(|s| s.as_str())
            })?;
        if audio_b64.is_empty() {
            return None;
        }
        let decoded = base64_decode(audio_b64).ok()?;
        if decoded.is_empty() {
            return None;
        }
        let mut aligned = Vec::with_capacity(decoded.len() + 1);
        if let Some(prev) = self.odd_byte.take() {
            aligned.push(prev);
        }
        aligned.extend_from_slice(&decoded);
        if aligned.len() % 2 != 0 {
            self.odd_byte = aligned.pop();
        }
        if aligned.is_empty() {
            None
        } else {
            Some(aligned)
        }
    }
}

// ============================================================================
// MiMo Cloud Streaming Execution
// ============================================================================

fn resolve_api_key(cfg: &VoiceTtsConfig) -> Option<String> {
    let k = cfg.api_key.trim();
    if !k.is_empty() {
        return Some(k.to_string());
    }
    if let Ok(env_k) = std::env::var("MIMO_API_KEY") {
        let ek = env_k.trim();
        if !ek.is_empty() {
            return Some(ek.to_string());
        }
    }
    None
}

pub fn speak_mimo_streaming(
    text: &str,
    cfg: &VoiceTtsConfig,
    volume: u32,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<TtsSpeakResult, String> {
    stream_to_player(text, cfg, volume, &OnceLock::new(), is_cancelled)
}

fn stream_to_player(
    text: &str,
    cfg: &VoiceTtsConfig,
    volume: u32,
    first_audio: &OnceLock<Instant>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<TtsSpeakResult, String> {
    let t0 = Instant::now();
    if is_cancelled() {
        return Ok(TtsSpeakResult {
            completed: false,
            cancelled: true,
            stop_status: TtsStopStatus::ConfirmedSilent,
            first_response_ms: 0,
            total_ms: 0,
        });
    }

    let api_key = resolve_api_key(cfg).ok_or_else(|| "mimo api_key missing".to_string())?;
    let parsed = parse_chat_completions_url(&cfg.base_url)?;
    let body_str = build_mimo_request_body(text, cfg);
    let body_bytes = body_str.as_bytes();

    let agent_w = to_wide("DeskPilot-MiMo-TTS/1.0");
    let session = unsafe {
        let h = WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        );
        if !h.is_null() {
            WinHttpHandle::new(h)
        } else {
            WinHttpHandle::new(WinHttpOpen(
                agent_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            ))
        }
    }
    .ok_or_else(|| format!("WinHttpOpen failed: err={}", unsafe { GetLastError() }))?;

    unsafe {
        let _ = WinHttpSetTimeouts(session.raw(), 5000, 5000, 10000, 15000);
    }

    let host_w = to_wide(&parsed.host);
    let connect = WinHttpHandle::new(unsafe {
        WinHttpConnect(session.raw(), host_w.as_ptr(), parsed.port, 0)
    })
    .ok_or_else(|| format!("WinHttpConnect failed: err={}", unsafe { GetLastError() }))?;

    let verb_w = to_wide("POST");
    let path_w = to_wide(&parsed.path);
    let flags = if parsed.https { WINHTTP_FLAG_SECURE } else { 0 };
    let request = WinHttpHandle::new(unsafe {
        WinHttpOpenRequest(
            connect.raw(),
            verb_w.as_ptr(),
            path_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            flags,
        )
    })
    .ok_or_else(|| format!("WinHttpOpenRequest failed: err={}", unsafe { GetLastError() }))?;

    if is_cancelled() {
        return Ok(TtsSpeakResult {
            completed: false,
            cancelled: true,
            stop_status: TtsStopStatus::ConfirmedSilent,
            first_response_ms: 0,
            total_ms: t0.elapsed().as_millis() as u64,
        });
    }

    let headers_str = format!(
        "Content-Type: application/json\r\nAccept: text/event-stream\r\nAuthorization: Bearer {}\r\n",
        api_key
    );
    let headers_w = to_wide(&headers_str);
    let headers_len = (headers_w.len().saturating_sub(1)) as DWORD;

    let sent = unsafe {
        WinHttpSendRequest(
            request.raw(),
            headers_w.as_ptr(),
            headers_len,
            body_bytes.as_ptr() as *const c_void,
            body_bytes.len() as DWORD,
            body_bytes.len() as DWORD,
            0,
        )
    };
    if sent == 0 {
        return Err(format!("WinHttpSendRequest failed: err={}", unsafe { GetLastError() }));
    }

    let recv = unsafe { WinHttpReceiveResponse(request.raw(), ptr::null_mut()) };
    if recv == 0 {
        return Err(format!("WinHttpReceiveResponse failed: err={}", unsafe { GetLastError() }));
    }

    let mut status_code: DWORD = 0;
    let mut status_len: DWORD = size_of::<DWORD>() as DWORD;
    let mut header_idx: DWORD = 0;
    let qok = unsafe {
        WinHttpQueryHeaders(
            request.raw(),
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&mut status_code as *mut DWORD) as *mut c_void,
            &mut status_len,
            &mut header_idx,
        )
    };
    if qok == 0 || status_code != 200 {
        // Do not include service responses that may echo request data.
        return Err(format!("MiMo HTTP {}", status_code));
    }

    let mut parser = SseAudioParser::new();
    let mut player: Option<WaveOutPlayer> = None;
    let mut first_response_ms: Option<u64> = None;
    let mut total_pcm_bytes: usize = 0;
    let mut read_buf = vec![0u8; 8192];

    loop {
        if is_cancelled() {
            if let Some(p) = player.as_mut() {
                p.abort_and_silence();
            }
            return Ok(TtsSpeakResult {
                completed: false,
                cancelled: true,
                stop_status: TtsStopStatus::ConfirmedSilent,
                first_response_ms: first_response_ms.unwrap_or(0),
                total_ms: t0.elapsed().as_millis() as u64,
            });
        }

        let mut avail: DWORD = 0;
        let ok_avail = unsafe { WinHttpQueryDataAvailable(request.raw(), &mut avail) };
        if ok_avail == 0 {
            return Err(format!(
                "WinHttpQueryDataAvailable failed: err={}",
                unsafe { GetLastError() }
            ));
        }
        if avail == 0 {
            break;
        }

        let to_read = (avail as usize).min(read_buf.len()) as DWORD;
        let mut bytes_read: DWORD = 0;
        let ok_read = unsafe {
            WinHttpReadData(
                request.raw(),
                read_buf.as_mut_ptr() as *mut c_void,
                to_read,
                &mut bytes_read,
            )
        };
        if ok_read == 0 {
            return Err(format!("WinHttpReadData failed: err={}", unsafe { GetLastError() }));
        }
        if bytes_read == 0 {
            break;
        }

        let chunks = parser.push_bytes(&read_buf[..bytes_read as usize]);
        for pcm in chunks {
            if is_cancelled() {
                if let Some(p) = player.as_mut() {
                    p.abort_and_silence();
                }
                return Ok(TtsSpeakResult {
                    completed: false,
                    cancelled: true,
                    stop_status: TtsStopStatus::ConfirmedSilent,
                    first_response_ms: first_response_ms.unwrap_or(0),
                    total_ms: t0.elapsed().as_millis() as u64,
                });
            }
            if player.is_none() {
                player = Some(WaveOutPlayer::open_24k_mono_pcm16()?);
            }
            total_pcm_bytes += pcm.len();
            if let Some(p) = player.as_mut() {
                p.write_pcm(pcm, volume)?;
                if first_response_ms.is_none() {
                    let _ = first_audio.set(Instant::now());
                    first_response_ms = Some(t0.elapsed().as_millis() as u64);
                }
            }
        }

        if parser.done {
            break;
        }
    }

    for pcm in parser.finish() {
        if is_cancelled() {
            if let Some(p) = player.as_mut() {
                p.abort_and_silence();
            }
            return Ok(TtsSpeakResult {
                completed: false,
                cancelled: true,
                stop_status: TtsStopStatus::ConfirmedSilent,
                first_response_ms: first_response_ms.unwrap_or(0),
                total_ms: t0.elapsed().as_millis() as u64,
            });
        }
        if player.is_none() {
            player = Some(WaveOutPlayer::open_24k_mono_pcm16()?);
        }
        total_pcm_bytes += pcm.len();
        if let Some(p) = player.as_mut() {
            p.write_pcm(pcm, volume)?;
            if first_response_ms.is_none() {
                let _ = first_audio.set(Instant::now());
                first_response_ms = Some(t0.elapsed().as_millis() as u64);
            }
        }
    }

    // Drop HTTP handles before waiting on remaining audio drain.
    drop(request);
    drop(connect);
    drop(session);

    if total_pcm_bytes == 0 {
        return Err("MiMo returned zero audio bytes".to_string());
    }

    let cancelled = if let Some(mut p) = player {
        p.drain_or_cancel(is_cancelled)
    } else {
        false
    };

    Ok(TtsSpeakResult {
        completed: !cancelled,
        cancelled,
        stop_status: TtsStopStatus::ConfirmedSilent,
        first_response_ms: first_response_ms.unwrap_or(0),
        total_ms: t0.elapsed().as_millis() as u64,
    })
}

// ============================================================================
// Hybrid Backend: MiMo Cloud Streaming + Seamless Local SAPI Fallback
// ============================================================================

pub struct HybridTtsBackend {
    shared_cfg: Arc<Mutex<VoiceTtsConfig>>,
    sapi: SapiTtsBackend,
    sapi_ready: bool,
}

impl HybridTtsBackend {
    pub fn new(shared_cfg: Arc<Mutex<VoiceTtsConfig>>) -> Self {
        Self {
            shared_cfg,
            sapi: SapiTtsBackend::new(),
            sapi_ready: false,
        }
    }
}

// Only change the per-cue copy, leaving ordinary replies and user styles intact.
fn lesson_config(mut cfg: VoiceTtsConfig, voice: &str) -> VoiceTtsConfig {
    if cfg.backend == "mimo" && matches!(cfg.model.trim(), "" | "mimo-v2.5-tts") {
        if voice != "follow" {
            cfg.voice = voice.into();
        }
        if cfg.style.trim().is_empty() {
            cfg.style = "像坐在学生身边，边画图边一对一讲题。用自然、温暖的语气，语速适中，轻松连贯，重点词稍加重音，转折处短暂停顿，避免播音腔和逐字念稿。".into();
        }
    }
    cfg
}

impl TtsBackend for HybridTtsBackend {
    fn init(&mut self) -> Result<(), String> {
        // Initialize local SAPI eagerly so fallback is instant if ever needed.
        // Do not fail whole TTS worker if SAPI init fails while cloud MiMo is configured.
        self.sapi_ready = self.sapi.init().is_ok();
        Ok(())
    }

    fn speak_segments(
        &mut self,
        segments: &[(LangKind, String)],
        rate: i32,
        volume: u32,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TtsSpeakResult, String> {
        let cfg = self.shared_cfg.lock().unwrap().clone();
        if cfg.backend == "mimo" {
            let full_text = segments
                .iter()
                .map(|(_, s)| s.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            match speak_mimo_streaming(&full_text, &cfg, volume, is_cancelled) {
                Ok(res) => return Ok(res),
                Err(err) => {
                    eprintln!("[TTS][MiMo] cloud streaming failed: {}", err);
                    if !cfg.fallback_sapi || is_cancelled() {
                        return Err(err);
                    }
                    if !self.sapi_ready {
                        self.sapi_ready = self.sapi.init().is_ok();
                    }
                    if !self.sapi_ready {
                        return Err(err);
                    }
                }
            }
        }
        if !self.sapi_ready {
            self.sapi.init()?;
            self.sapi_ready = true;
        }
        self.sapi.speak_segments(segments, rate, volume, is_cancelled)
    }

    fn speak_narration(
        &mut self,
        text: &str,
        cue: &crate::tts::Narration,
        rate: i32,
        volume: u32,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TtsSpeakResult, String> {
        let cfg = lesson_config(self.shared_cfg.lock().unwrap().clone(), cue.voice);
        if cfg.backend != "mimo" {
            if !self.sapi_ready {
                self.sapi.init()?;
                self.sapi_ready = true;
            }
            return self.sapi.speak_narration(text, cue, rate, volume, is_cancelled);
        }
        let start = Instant::now();
        match stream_to_player(text, &cfg, volume, &cue.first_audio, is_cancelled) {
            // Before a successful waveOutWrite no samples can be playing.
            // Release the microphone permit normally, but report a failed cue
            // so the lesson switches to captions without changing voice.
            Err(_) if cue.first_audio.get().is_none() => Ok(TtsSpeakResult {
                completed: false,
                cancelled: is_cancelled(),
                stop_status: TtsStopStatus::ConfirmedSilent,
                first_response_ms: 0,
                total_ms: start.elapsed().as_millis() as u64,
            }),
            result => result,
        }
    }

    fn teardown(&mut self) {
        if self.sapi_ready {
            self.sapi.teardown();
            self.sapi_ready = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_decode_standard_and_padded() {
        assert_eq!(base64_decode("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(base64_decode("AAEC/w==").unwrap(), vec![0x00, 0x01, 0x02, 0xFF]);
        assert_eq!(base64_decode("  SGVs\nbG8= ").unwrap(), b"Hello");
        assert!(base64_decode("!!!").is_err());
    }

    #[test]
    fn parse_mimo_urls() {
        let u1 = parse_chat_completions_url("https://example.com/v1").unwrap();
        assert!(u1.https);
        assert_eq!(u1.host, "example.com");
        assert_eq!(u1.port, 443);
        assert_eq!(u1.path, "/v1/chat/completions");

        let u2 = parse_chat_completions_url("https://example.com/v1/chat/completions").unwrap();
        assert_eq!(u2.path, "/v1/chat/completions");

        let u3 = parse_chat_completions_url("http://example.com:8080/v1/").unwrap();
        assert!(!u3.https);
        assert_eq!(u3.host, "example.com");
        assert_eq!(u3.port, 8080);
        assert_eq!(u3.path, "/v1/chat/completions");
    }

    #[test]
    fn build_mimo_request_payload_matches_spec() {
        let mut cfg = VoiceTtsConfig::default();
        cfg.backend = "mimo".into();
        cfg.model = "mimo-v2.5-tts".into();
        cfg.voice = "mimo_default".into();
        cfg.style = "自然清晰的桌面助手播报".into();
        let raw = build_mimo_request_body("已打开浏览器", &cfg);
        let parsed = json::parse(&raw).unwrap();
        assert_eq!(parsed.get("model").and_then(|v| v.as_str()), Some("mimo-v2.5-tts"));
        assert_eq!(parsed.get("stream").and_then(|v| v.as_bool()), Some(true));
        let audio = parsed.get("audio").unwrap();
        assert_eq!(audio.get("format").and_then(|v| v.as_str()), Some("pcm16"));
        assert_eq!(audio.get("voice").and_then(|v| v.as_str()), Some("mimo_default"));
        let msgs = parsed.get("messages").and_then(|v| v.as_arr()).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].get("role").and_then(|v| v.as_str()), Some("user"));
        assert_eq!(msgs[1].get("role").and_then(|v| v.as_str()), Some("assistant"));
        assert_eq!(msgs[1].get("content").and_then(|v| v.as_str()), Some("已打开浏览器"));
    }

    #[test]
    fn lesson_preset_only_changes_narration() {
        let base = VoiceTtsConfig { backend: "mimo".into(), ..Default::default() };
        let active = lesson_config(base.clone(), "茉莉");
        let raw = build_mimo_request_body("先看这里。", &active);
        assert!(raw.contains("茉莉") && raw.contains("一对一讲题"));
        assert!(raw.contains("\"stream\":true") && raw.contains("pcm16"));
        assert_eq!(base.voice, "mimo_default");
        assert!(base.style.is_empty());
        let custom = VoiceTtsConfig { voice: "白桦".into(), style: "平静".into(), ..base };
        assert_eq!(lesson_config(custom.clone(), "follow"), custom);
        assert_eq!(lesson_config(custom.clone(), "苏打").style, "平静");
        let local = VoiceTtsConfig::default();
        assert_eq!(lesson_config(local.clone(), "茉莉"), local);
        let other = VoiceTtsConfig { model: "other".into(), ..custom };
        assert_eq!(lesson_config(other.clone(), "茉莉"), other);
    }

    #[test]
    fn sse_audio_parser_handles_partial_lines_and_odd_byte_alignment() {
        // 3 bytes: [0x01, 0x02, 0x03] -> base64 "AQID"
        // 3 bytes: [0x04, 0x05, 0x06] -> base64 "BAUG"
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"audio\":{\"data\":\"AQID\"}}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"audio\":{\"data\":\"BAUG\"}}}]}\n",
            "data: [DONE]\n\n"
        );
        let mut parser = SseAudioParser::new();
        let mut all = Vec::new();
        // Feed 7 bytes at a time to stress partial UTF-8 / line boundaries.
        for chunk in sse.as_bytes().chunks(7) {
            for pcm in parser.push_bytes(chunk) {
                assert_eq!(pcm.len() % 2, 0, "every emitted PCM16 chunk must be 2-byte aligned");
                all.extend_from_slice(&pcm);
            }
        }
        for pcm in parser.finish() {
            assert_eq!(pcm.len() % 2, 0);
            all.extend_from_slice(&pcm);
        }
        assert!(parser.done);
        assert_eq!(all, vec![0x01, 0x02, 0x03, 0x04, 0x05, 0x06]);
    }

    #[test]
    fn scale_pcm16_volume_behaves_correctly() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&1000i16.to_le_bytes());
        buf.extend_from_slice(&(-1000i16).to_le_bytes());
        scale_pcm16_volume(&mut buf, 50);
        assert_eq!(i16::from_le_bytes([buf[0], buf[1]]), 500);
        assert_eq!(i16::from_le_bytes([buf[2], buf[3]]), -500);

        scale_pcm16_volume(&mut buf, 0);
        assert_eq!(buf, vec![0, 0, 0, 0]);
    }
}
