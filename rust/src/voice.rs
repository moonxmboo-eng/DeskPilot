//! Persistent v2 local voice controller (CPU voice_worker_v2.py <-> Qwen3-ASR GPU worker).
//!
//! Architecture & safety guarantees:
//! - Model residency state (`ModelState`) and microphone state (`MicState`) are strictly decoupled.
//! - Service prewarms asynchronously with `mic_on_start = false` (never opens the microphone).
//! - Single management thread owns the active worker generation, ProcessJob, and stdin writer.
//! - `assign_child` return value is strictly verified before sending `init`; failure kills the child.
//! - Old stdout reader EOF only notifies `WorkerExited(old_gen)` and can never kill a newer worker.
//! - Every protocol line is capped at 64 KiB, strictly validated for `v == 2`, monotonic `seq`, enums.
//! - Only a single verified `final` matching active `(generation, session, utt)` and speaker pass
//!   produces a `VoiceSubmitTicket`; `partial`, `review`, `blocked`, `cancelled`, and `error` never submit.
//! - Strips Agent API keys and Codex credentials from the child process environment.
#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{self, Json};
use crate::win32::ProcessJob;

const CREATE_NO_WINDOW: u32 = 0x08000000;
const PROTOCOL_VERSION: i64 = 2;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_CONFIG_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
    Unloaded,
    Loading,
    Ready,
    Degraded,
    Error,
    Unloading,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicState {
    Closed,
    Opening,
    Listening,
    Closing,
}

#[derive(Debug, Clone)]
pub struct VoiceVadConfig {
    pub threshold: f64,
    pub preroll_ms: i64,
    pub silence_ms: i64,
    pub tail_ms: i64,
}

impl Default for VoiceVadConfig {
    fn default() -> Self {
        Self {
            threshold: 0.50,
            preroll_ms: 384,
            silence_ms: 384,
            tail_ms: 128,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceTtsConfig {
    pub enabled: bool,
    pub backend: String,
    pub mode: String,
    pub rate: i32,
    pub volume: u32,
    pub allow_while_listening: bool,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub voice: String,
    pub style: String,
    pub fallback_sapi: bool,
}

impl Default for VoiceTtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: "sapi".into(),
            mode: "on_demand".into(),
            rate: 0,
            volume: 100,
            allow_while_listening: true,
            api_key: String::new(),
            base_url: "https://api.xiaomimimo.com/v1".into(),
            model: "mimo-v2.5-tts".into(),
            voice: "mimo_default".into(),
            style: String::new(),
            fallback_sapi: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceCloudAsrConfig {
    pub enabled: bool,
    pub mode: String,
    pub provider: String,
    pub api_key: String,
    pub ws_url: String,
    pub model: String,
    pub gpu_util_threshold: f64,
    pub vram_util_threshold: f64,
    pub cpu_util_threshold: f64,
    pub local_slow_ms: f64,
    pub timeout_sec: f64,
    pub fallback_local: bool,
}

impl Default for VoiceCloudAsrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "auto".into(),
            provider: "modelbest".into(),
            api_key: String::new(),
            ws_url: "wss://api.modelbest.cn/v1/realtime?model=MiniCPM-o-5.5&mode=audio".into(),
            model: "MiniCPM-o-5.5".into(),
            gpu_util_threshold: 70.0,
            vram_util_threshold: 80.0,
            cpu_util_threshold: 75.0,
            local_slow_ms: 1200.0,
            timeout_sec: 8.0,
            fallback_local: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VoiceConfig {
    pub schema: i64,
    pub preload: bool,
    pub profile: String,
    pub device: String,
    pub mic_on_start: bool,
    pub input_device: String,
    pub vad: VoiceVadConfig,
    pub asr_denoise: bool,
    pub speaker_policy: String,
    pub context_mode: String,
    pub log_text: bool,
    pub pace: String,
    pub activation: String,
    pub fast_commands: bool,
    pub tts: VoiceTtsConfig,
    pub cloud_asr: VoiceCloudAsrConfig,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            schema: 1,
            preload: true,
            profile: "qwen-0.6b".into(),
            device: "cuda:0".into(),
            mic_on_start: false,
            input_device: "wasapi-default".into(),
            vad: VoiceVadConfig::default(),
            asr_denoise: false,
            speaker_policy: "preserve_owner_lock".into(),
            context_mode: "off".into(),
            log_text: false,
            pace: "fast".into(),
            activation: "tap".into(),
            fast_commands: true,
            tts: VoiceTtsConfig::default(),
            cloud_asr: VoiceCloudAsrConfig::default(),
        }
    }
}

impl VoiceConfig {
    pub fn load(app_dir: &Path) -> Result<Self, String> {
        let path = app_dir.join("voice_config.json");
        if !path.is_file() {
            return Ok(Self::default());
        }
        let meta = fs::metadata(&path).map_err(|e| format!("voice_config.json 读取失败: {}", e))?;
        if meta.len() as usize > MAX_CONFIG_BYTES {
            return Err("voice_config.json 超过 64 KiB 上限".into());
        }
        let raw = fs::read_to_string(&path).map_err(|e| format!("voice_config.json 读取失败: {}", e))?;
        Self::parse_and_validate(&raw)
    }

    pub fn parse_and_validate(raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err("voice_config.json 超过 64 KiB 上限".into());
        }
        let val = json::parse(raw).map_err(|e| format!("voice_config.json 解析失败: {}", e))?;
        let mut cfg = Self::default();
        if let Json::Obj(entries) = &val {
            for (k, _) in entries {
                if !matches!(
                    k.as_str(),
                    "schema"
                        | "preload"
                        | "profile"
                        | "device"
                        | "mic_on_start"
                        | "input_device"
                        | "vad"
                        | "asr_denoise"
                        | "speaker_policy"
                        | "context_mode"
                        | "log_text"
                        | "pace"
                        | "activation"
                        | "fast_commands"
                        | "tts"
                        | "cloud_asr"
                ) {
                    return Err(format!("voice_config.json 包含未知字段: {}", k));
                }
            }
        } else {
            return Err("voice_config.json 根节点必须是对象".into());
        }

        if let Some(s) = val.get("schema") {
            let n = s.as_i64().ok_or("voice_config.json 字段 schema 必须是整数")?;
            if n != 1 {
                return Err(format!("voice_config.json 不支持的 schema 版本: {}", n));
            }
            cfg.schema = n;
        }
        if let Some(b) = val.get("preload") {
            cfg.preload = b.as_bool().ok_or("voice_config.json 字段 preload 必须是布尔值")?;
        }
        if let Some(p) = val.get("profile") {
            let s = p.as_str().ok_or("voice_config.json 字段 profile 必须是字符串")?;
            if !matches!(s, "sensevoice" | "qwen-0.6b" | "qwen-1.7b") {
                return Err(format!("voice_config.json 非法 profile: {} (仅允许 sensevoice / qwen-0.6b / qwen-1.7b)", s));
            }
            cfg.profile = s.to_string();
        }
        if let Some(d) = val.get("device") {
            let s = d.as_str().ok_or("voice_config.json 字段 device 必须是字符串")?;
            if s != "cpu" && !s.starts_with("cuda:") {
                return Err(format!("voice_config.json 非法 device: {} (仅允许 cpu / cuda:N)", s));
            }
            cfg.device = s.to_string();
        }
        if let Some(m) = val.get("mic_on_start") {
            let b = m.as_bool().ok_or("voice_config.json 字段 mic_on_start 必须是布尔值")?;
            if b {
                return Err("voice_config.json 字段 mic_on_start 首版固定必须为 false".into());
            }
            cfg.mic_on_start = false;
        }
        if let Some(d) = val.get("input_device") {
            cfg.input_device = d
                .as_str()
                .ok_or("voice_config.json 字段 input_device 必须是字符串")?
                .to_string();
        }
        if let Some(v) = val.get("vad") {
            if let Some(th) = v.get("threshold") {
                let n = th.as_f64().ok_or("voice_config.json 字段 vad.threshold 必须是数字")?;
                if !(0.05..=0.95).contains(&n) {
                    return Err(format!("voice_config.json 字段 vad.threshold 越界: {}", n));
                }
                cfg.vad.threshold = n;
            }
            if let Some(p) = v.get("preroll_ms") {
                let n = p.as_i64().ok_or("voice_config.json 字段 vad.preroll_ms 必须是整数")?;
                if !(0..=1000).contains(&n) {
                    return Err(format!("voice_config.json 字段 vad.preroll_ms 越界: {}", n));
                }
                cfg.vad.preroll_ms = n;
            }
            if let Some(s) = v.get("silence_ms") {
                let n = s.as_i64().ok_or("voice_config.json 字段 vad.silence_ms 必须是整数")?;
                if !(128..=2000).contains(&n) {
                    return Err(format!("voice_config.json 字段 vad.silence_ms 越界: {}", n));
                }
                cfg.vad.silence_ms = n;
            }
            if let Some(t) = v.get("tail_ms") {
                let n = t.as_i64().ok_or("voice_config.json 字段 vad.tail_ms 必须是整数")?;
                if !(0..=1000).contains(&n) {
                    return Err(format!("voice_config.json 字段 vad.tail_ms 越界: {}", n));
                }
                cfg.vad.tail_ms = n;
            }
        }
        if let Some(b) = val.get("asr_denoise") {
            cfg.asr_denoise = b.as_bool().ok_or("voice_config.json 字段 asr_denoise 必须是布尔值")?;
        }
        if let Some(sp) = val.get("speaker_policy") {
            let s = sp.as_str().ok_or("voice_config.json 字段 speaker_policy 必须是字符串")?;
            if s != "preserve_owner_lock" {
                return Err(format!(
                    "voice_config.json 非法 speaker_policy: {} (禁止回退到无声纹模式)",
                    s
                ));
            }
            cfg.speaker_policy = s.to_string();
        }
        if let Some(cm) = val.get("context_mode") {
            let s = cm.as_str().ok_or("voice_config.json 字段 context_mode 必须是字符串")?;
            if !matches!(s, "off" | "allowlist") {
                return Err(format!("voice_config.json 非法 context_mode: {}", s));
            }
            cfg.context_mode = s.to_string();
        }
        if let Some(b) = val.get("log_text") {
            cfg.log_text = b.as_bool().ok_or("voice_config.json 字段 log_text 必须是布尔值")?;
        }
        if let Some(p) = val.get("pace") {
            let s = p.as_str().ok_or("voice_config.json 字段 pace 必须是字符串")?;
            if !matches!(s, "fast" | "relaxed") {
                return Err(format!("voice_config.json 非法 pace: {} (仅允许 fast / relaxed)", s));
            }
            cfg.pace = s.to_string();
        }
        if let Some(a) = val.get("activation") {
            let s = a.as_str().ok_or("voice_config.json 字段 activation 必须是字符串")?;
            if !matches!(s, "tap" | "hold") {
                return Err(format!("voice_config.json 非法 activation: {} (仅允许 tap / hold)", s));
            }
            cfg.activation = s.to_string();
        }
        if let Some(fc) = val.get("fast_commands") {
            cfg.fast_commands = fc.as_bool().ok_or("voice_config.json 字段 fast_commands 必须是布尔值")?;
        }
        if let Some(tts) = val.get("tts") {
            let Json::Obj(entries) = tts else {
                return Err("voice_config.json 字段 tts 必须是对象".into());
            };
            for (k, _) in entries {
                if !matches!(
                    k.as_str(),
                    "enabled"
                        | "backend"
                        | "mode"
                        | "rate"
                        | "volume"
                        | "allow_while_listening"
                        | "api_key"
                        | "base_url"
                        | "model"
                        | "voice"
                        | "style"
                        | "fallback_sapi"
                ) {
                    return Err(format!("voice_config.json 字段 tts 包含未知字段: {}", k));
                }
            }
            if let Some(b) = tts.get("enabled") {
                cfg.tts.enabled = b.as_bool().ok_or("voice_config.json 字段 tts.enabled 必须是布尔值")?;
            }
            if let Some(be) = tts.get("backend") {
                let s = be.as_str().ok_or("voice_config.json 字段 tts.backend 必须是字符串")?;
                if !matches!(s, "sapi" | "mimo") {
                    return Err(format!("voice_config.json 非法 tts.backend: {} (仅允许 sapi / mimo)", s));
                }
                cfg.tts.backend = s.to_string();
            }
            if let Some(md) = tts.get("mode") {
                let s = md.as_str().ok_or("voice_config.json 字段 tts.mode 必须是字符串")?;
                if !matches!(s, "on_demand" | "short_feedback" | "auto") {
                    return Err(format!(
                        "voice_config.json 非法 tts.mode: {} (仅允许 on_demand / short_feedback / auto)",
                        s
                    ));
                }
                cfg.tts.mode = s.to_string();
            }
            if let Some(r) = tts.get("rate") {
                let n = r.as_i64().ok_or("voice_config.json 字段 tts.rate 必须是整数")?;
                if !(-10..=10).contains(&n) {
                    return Err(format!("voice_config.json 字段 tts.rate 越界: {} (允许 -10..=10)", n));
                }
                cfg.tts.rate = n as i32;
            }
            if let Some(vol) = tts.get("volume") {
                let n = vol.as_i64().ok_or("voice_config.json 字段 tts.volume 必须是整数")?;
                if !(0..=100).contains(&n) {
                    return Err(format!("voice_config.json 字段 tts.volume 越界: {} (允许 0..=100)", n));
                }
                cfg.tts.volume = n as u32;
            }
            if let Some(awl) = tts.get("allow_while_listening") {
                cfg.tts.allow_while_listening = awl
                    .as_bool()
                    .ok_or("voice_config.json 字段 tts.allow_while_listening 必须是布尔值")?;
            }
            if let Some(v) = tts.get("api_key") {
                cfg.tts.api_key = v
                    .as_str()
                    .ok_or("voice_config.json 字段 tts.api_key 必须是字符串")?
                    .trim()
                    .to_string();
            }
            if let Some(v) = tts.get("base_url") {
                let s = v
                    .as_str()
                    .ok_or("voice_config.json 字段 tts.base_url 必须是字符串")?
                    .trim();
                if !s.is_empty() {
                    if !(s.starts_with("https://") || s.starts_with("http://")) {
                        return Err(format!("voice_config.json 非法 tts.base_url: {}", s));
                    }
                    cfg.tts.base_url = s.to_string();
                }
            }
            if let Some(v) = tts.get("model") {
                let s = v
                    .as_str()
                    .ok_or("voice_config.json 字段 tts.model 必须是字符串")?
                    .trim();
                if !s.is_empty() {
                    cfg.tts.model = s.to_string();
                }
            }
            if let Some(v) = tts.get("voice") {
                cfg.tts.voice = v
                    .as_str()
                    .ok_or("voice_config.json 字段 tts.voice 必须是字符串")?
                    .trim()
                    .to_string();
            }
            if let Some(v) = tts.get("style") {
                cfg.tts.style = v
                    .as_str()
                    .ok_or("voice_config.json 字段 tts.style 必须是字符串")?
                    .trim()
                    .to_string();
            }
            if let Some(v) = tts.get("fallback_sapi") {
                cfg.tts.fallback_sapi = v
                    .as_bool()
                    .ok_or("voice_config.json 字段 tts.fallback_sapi 必须是布尔值")?;
            }
        }
        if let Some(ca) = val.get("cloud_asr") {
            let Json::Obj(entries) = ca else {
                return Err("voice_config.json 字段 cloud_asr 必须是对象".into());
            };
            for (k, _) in entries {
                if !matches!(
                    k.as_str(),
                    "enabled"
                        | "mode"
                        | "provider"
                        | "api_key"
                        | "ws_url"
                        | "model"
                        | "gpu_util_threshold"
                        | "vram_util_threshold"
                        | "cpu_util_threshold"
                        | "local_slow_ms"
                        | "timeout_sec"
                        | "fallback_local"
                ) {
                    return Err(format!("voice_config.json 字段 cloud_asr 包含未知字段: {}", k));
                }
            }
            if let Some(v) = ca.get("enabled") {
                cfg.cloud_asr.enabled = v.as_bool().ok_or("voice_config.json 字段 cloud_asr.enabled 必须是布尔值")?;
            }
            if let Some(v) = ca.get("mode") {
                let s = v.as_str().ok_or("voice_config.json 字段 cloud_asr.mode 必须是字符串")?;
                if !matches!(s, "auto" | "cloud" | "local") {
                    return Err(format!("voice_config.json 非法 cloud_asr.mode: {} (仅允许 auto / cloud / local)", s));
                }
                cfg.cloud_asr.mode = s.to_string();
            }
            if let Some(v) = ca.get("provider") {
                cfg.cloud_asr.provider = v.as_str().ok_or("voice_config.json 字段 cloud_asr.provider 必须是字符串")?.to_string();
            }
            if let Some(v) = ca.get("api_key") {
                cfg.cloud_asr.api_key = v.as_str().ok_or("voice_config.json 字段 cloud_asr.api_key 必须是字符串")?.trim().to_string();
            }
            if let Some(v) = ca.get("ws_url") {
                let s = v.as_str().ok_or("voice_config.json 字段 cloud_asr.ws_url 必须是字符串")?.trim();
                if !(s.starts_with("wss://") || s.starts_with("ws://")) {
                    return Err(format!("voice_config.json 非法 cloud_asr.ws_url: {}", s));
                }
                cfg.cloud_asr.ws_url = s.to_string();
            }
            if let Some(v) = ca.get("model") {
                cfg.cloud_asr.model = v.as_str().ok_or("voice_config.json 字段 cloud_asr.model 必须是字符串")?.trim().to_string();
            }
            if let Some(v) = ca.get("gpu_util_threshold") {
                let n = v.as_f64().ok_or("voice_config.json 字段 cloud_asr.gpu_util_threshold 必须是数字")?;
                if !(10.0..=100.0).contains(&n) {
                    return Err(format!("voice_config.json 字段 cloud_asr.gpu_util_threshold 越界: {}", n));
                }
                cfg.cloud_asr.gpu_util_threshold = n;
            }
            if let Some(v) = ca.get("vram_util_threshold") {
                let n = v.as_f64().ok_or("voice_config.json 字段 cloud_asr.vram_util_threshold 必须是数字")?;
                if !(10.0..=100.0).contains(&n) {
                    return Err(format!("voice_config.json 字段 cloud_asr.vram_util_threshold 越界: {}", n));
                }
                cfg.cloud_asr.vram_util_threshold = n;
            }
            if let Some(v) = ca.get("cpu_util_threshold") {
                let n = v.as_f64().ok_or("voice_config.json 字段 cloud_asr.cpu_util_threshold 必须是数字")?;
                if !(10.0..=100.0).contains(&n) {
                    return Err(format!("voice_config.json 字段 cloud_asr.cpu_util_threshold 越界: {}", n));
                }
                cfg.cloud_asr.cpu_util_threshold = n;
            }
            if let Some(v) = ca.get("local_slow_ms") {
                let n = v.as_f64().ok_or("voice_config.json 字段 cloud_asr.local_slow_ms 必须是数字")?;
                if !(200.0..=10000.0).contains(&n) {
                    return Err(format!("voice_config.json 字段 cloud_asr.local_slow_ms 越界: {}", n));
                }
                cfg.cloud_asr.local_slow_ms = n;
            }
            if let Some(v) = ca.get("timeout_sec") {
                let n = v.as_f64().ok_or("voice_config.json 字段 cloud_asr.timeout_sec 必须是数字")?;
                if !(2.0..=30.0).contains(&n) {
                    return Err(format!("voice_config.json 字段 cloud_asr.timeout_sec 越界: {}", n));
                }
                cfg.cloud_asr.timeout_sec = n;
            }
            if let Some(v) = ca.get("fallback_local") {
                cfg.cloud_asr.fallback_local = v.as_bool().ok_or("voice_config.json 字段 cloud_asr.fallback_local 必须是布尔值")?;
            }
        }
        Ok(cfg)
    }

    pub fn save_atomic(&self, app_dir: &Path) -> Result<(), String> {
        let mut tts_fields = vec![
            ("enabled", Json::Bool(self.tts.enabled)),
            ("backend", Json::Str(self.tts.backend.clone())),
            ("mode", Json::Str(self.tts.mode.clone())),
            ("rate", Json::Num(self.tts.rate as f64)),
            ("volume", Json::Num(self.tts.volume as f64)),
            ("allow_while_listening", Json::Bool(self.tts.allow_while_listening)),
        ];
        if self.tts.backend == "mimo" || !self.tts.api_key.is_empty() {
            tts_fields.push(("api_key", Json::Str(self.tts.api_key.clone())));
            tts_fields.push(("base_url", Json::Str(self.tts.base_url.clone())));
            tts_fields.push(("model", Json::Str(self.tts.model.clone())));
            tts_fields.push(("voice", Json::Str(self.tts.voice.clone())));
            tts_fields.push(("style", Json::Str(self.tts.style.clone())));
            tts_fields.push(("fallback_sapi", Json::Bool(self.tts.fallback_sapi)));
        }
        let mut root_fields = vec![
            ("schema", Json::Num(self.schema as f64)),
            ("preload", Json::Bool(self.preload)),
            ("profile", Json::Str(self.profile.clone())),
            ("device", Json::Str(self.device.clone())),
            ("mic_on_start", Json::Bool(false)),
            ("input_device", Json::Str(self.input_device.clone())),
            (
                "vad",
                Json::obj(vec![
                    ("threshold", Json::Num(self.vad.threshold)),
                    ("preroll_ms", Json::Num(self.vad.preroll_ms as f64)),
                    ("silence_ms", Json::Num(self.vad.silence_ms as f64)),
                    ("tail_ms", Json::Num(self.vad.tail_ms as f64)),
                ]),
            ),
            ("asr_denoise", Json::Bool(self.asr_denoise)),
            ("speaker_policy", Json::Str("preserve_owner_lock".into())),
            ("context_mode", Json::Str(self.context_mode.clone())),
            ("log_text", Json::Bool(self.log_text)),
            ("pace", Json::Str(self.pace.clone())),
            ("activation", Json::Str(self.activation.clone())),
            ("fast_commands", Json::Bool(self.fast_commands)),
            ("tts", Json::obj(tts_fields)),
        ];
        if self.cloud_asr.enabled || !self.cloud_asr.api_key.is_empty() {
            root_fields.push((
                "cloud_asr",
                Json::obj(vec![
                    ("enabled", Json::Bool(self.cloud_asr.enabled)),
                    ("mode", Json::Str(self.cloud_asr.mode.clone())),
                    ("provider", Json::Str(self.cloud_asr.provider.clone())),
                    ("api_key", Json::Str(self.cloud_asr.api_key.clone())),
                    ("ws_url", Json::Str(self.cloud_asr.ws_url.clone())),
                    ("model", Json::Str(self.cloud_asr.model.clone())),
                    ("gpu_util_threshold", Json::Num(self.cloud_asr.gpu_util_threshold)),
                    ("vram_util_threshold", Json::Num(self.cloud_asr.vram_util_threshold)),
                    ("cpu_util_threshold", Json::Num(self.cloud_asr.cpu_util_threshold)),
                    ("local_slow_ms", Json::Num(self.cloud_asr.local_slow_ms)),
                    ("timeout_sec", Json::Num(self.cloud_asr.timeout_sec)),
                    ("fallback_local", Json::Bool(self.cloud_asr.fallback_local)),
                ]),
            ));
        }
        let obj = Json::obj(root_fields);
        let path = app_dir.join("voice_config.json");
        let tmp = app_dir.join("voice_config.json.tmp");
        fs::write(&tmp, obj.to_string_pretty()).map_err(|e| format!("写入 voice_config.json.tmp 失败: {}", e))?;
        fs::rename(&tmp, &path).map_err(|e| format!("原子替换 voice_config.json 失败: {}", e))?;
        Ok(())
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsMicSnapshot {
    pub need_wait_for_closed: bool,
    pub should_resume: bool,
    pub user_intent_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsPausePlan {
    pub waited_closed: bool,
    pub should_resume: bool,
    pub user_intent_epoch: u64,
}

/// Optional per-utterance timing breakdown from voice_worker_v2.py + Rust receive IPC.
/// Uses Windows QPC monotonic clock (`time.perf_counter()` / `QueryPerformanceCounter`) across processes.
#[derive(Debug, Clone, Default)]
pub struct VoiceTimings {
    pub capture_qpc_ms: f64,
    pub endpoint_qpc_ms: f64,
    pub emit_qpc_ms: f64,
    pub rust_recv_qpc_ms: f64,
    pub vad_silence_cfg_ms: f64,
    pub vad_compute_ms: f64,
    pub vad_ms: f64,
    pub vad_silence_ms: f64,
    pub vad_endpoint_wait_estimated_ms: f64,
    pub denoise_ms: f64,
    pub speaker_ms: f64,
    pub queue_ms: f64,
    pub infer_ms: f64,
    pub ipc_ms: f64,
    pub worker_total_ms: f64,
    pub rust_ipc_ms: f64,
    pub after_speech_estimated_ms: f64,
}

/// Verified ticket proving a voice submission passed generation/session/utt/speaker/epoch checks.
#[derive(Debug, Clone)]
pub struct VoiceSubmitTicket {
    pub generation: u64,
    pub session: u64,
    pub utt: u64,
    pub source: String,
    pub speaker: String,
    pub cancel_epoch: u64,
    pub pause_epoch: u64,
    pub timings: Option<VoiceTimings>,
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    State {
        model_state: ModelState,
        mic_state: MicState,
        profile: String,
        device: String,
        active: bool,
        text: String,
    },
    SpeechStart,
    Level(f32),
    Settling {
        remaining_ms: u32,
    },
    Continued,
    Partial(String),
    Review {
        text: String,
        reason: String,
    },
    Blocked {
        reason: String,
    },
    Final {
        text: String,
        ticket: VoiceSubmitTicket,
    },
    StopWord(String),
    Error(String),
}

struct GateState {
    generation: u64,
    session: u64,
    flushing_session: Option<(u64, Instant)>,
    listen_epoch: u64,
    mic_state: MicState,
    model_state: ModelState,
    profile: String,
    pending_profile: Option<String>,
    device: String,
    desired_listening: bool,
    tts_active: bool,
    echo_guard_until: Option<Instant>,
    awaiting_session_reset: bool,
    speaker_ready: bool,
    submitted_utts: HashSet<(u64, u64, u64)>,
    stopped_utts: HashSet<(u64, u64, u64)>,
    last_seq: std::collections::HashMap<(u64, u64, u64), u64>,
    load_count: u64,
}

impl GateState {
    fn status_text(&self) -> String {
        let ready_tag = if self.profile == "sensevoice" { "极速就绪" } else { "GPU 就绪" };
        match (&self.model_state, &self.mic_state) {
            (ModelState::Unloaded, _) => format!("语音已卸载 · {}", self.profile),
            (ModelState::Unloading, _) => "正在释放语音模型…".into(),
            (ModelState::Loading, _) => format!("正在加载 {}…", self.profile),
            (ModelState::Error, _) => format!("语音故障 · {}", self.profile),
            (ModelState::Degraded, MicState::Listening) => format!("仅预览（可手动提交）· {}", self.profile),
            (ModelState::Degraded, _) => format!("仅预览·麦克风关闭 · {}", self.profile),
            (ModelState::Ready, MicState::Closed) => format!("{}·麦克风关闭 · {}", ready_tag, self.profile),
            (ModelState::Ready, MicState::Opening) => format!("正在打开麦克风… · {}", self.profile),
            (ModelState::Ready, MicState::Listening) => format!("正在聆听 · {} (说「停」急停)", self.profile),
            (ModelState::Ready, MicState::Closing) => format!("正在关闭麦克风… · {}", self.profile),
        }
    }
}

struct WorkerHandle {
    generation: u64,
    child: Child,
    job: ProcessJob,
    stdin: ChildStdin,
}

pub struct VoiceController {
    app_dir: PathBuf,
    resource_root: PathBuf,
    on_event: Arc<dyn Fn(VoiceEvent) + Send + Sync>,
    config: Mutex<VoiceConfig>,
    gate: Mutex<GateState>,
    worker: Mutex<Option<WorkerHandle>>,
    listen_send_lock: Mutex<()>,
    write_lock: Mutex<()>,
    next_gen: AtomicU64,
    next_req_id: AtomicU64,
    next_session: AtomicU64,
    user_intent_epoch: AtomicU64,
    cancel_epoch_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    shutting_down: AtomicBool,
    prewarm_started: AtomicBool,
    startup_error: Mutex<Option<String>>,
    mgr_tx: Mutex<Option<Sender<VoiceCmd>>>,
    #[cfg(test)]
    test_sink: Mutex<Option<Arc<dyn Fn(u64, Json) + Send + Sync>>>,
    #[cfg(test)]
    test_before_open_send_hook: Mutex<Option<Box<dyn FnOnce(u64) + Send>>>,
}

enum VoiceCmd {
    Prewarm,
    OpenMic,
    SwitchModel(String),
    Retry,
    Unload,
    Shutdown,
}

impl VoiceController {
    pub fn new(
        app_dir: PathBuf,
        resource_root: PathBuf,
        on_event: Arc<dyn Fn(VoiceEvent) + Send + Sync>,
        cancel_epoch_fn: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Arc<Self> {
        let (cfg, init_err) = match VoiceConfig::load(&app_dir) {
            Ok(c) => (c, None),
            Err(err) => (VoiceConfig::default(), Some(err)),
        };
        let profile = cfg.profile.clone();
        let device = cfg.device.clone();
        let (tx, rx) = mpsc::channel::<VoiceCmd>();
        let me = Arc::new(Self {
            app_dir,
            resource_root,
            on_event,
            config: Mutex::new(cfg),
            gate: Mutex::new(GateState {
                generation: 0,
                session: 0,
                flushing_session: None,
                listen_epoch: 0,
                mic_state: MicState::Closed,
                model_state: ModelState::Unloaded,
                profile,
                pending_profile: None,
                device,
                desired_listening: false,
                tts_active: false,
                echo_guard_until: None,
                awaiting_session_reset: false,
                speaker_ready: false,
                submitted_utts: HashSet::new(),
                stopped_utts: HashSet::new(),
                last_seq: std::collections::HashMap::new(),
                load_count: 0,
            }),
            worker: Mutex::new(None),
            listen_send_lock: Mutex::new(()),
            write_lock: Mutex::new(()),
            next_gen: AtomicU64::new(0),
            next_req_id: AtomicU64::new(0),
            next_session: AtomicU64::new(0),
            user_intent_epoch: AtomicU64::new(0),
            cancel_epoch_fn,
            shutting_down: AtomicBool::new(false),
            prewarm_started: AtomicBool::new(false),
            startup_error: Mutex::new(init_err),
            mgr_tx: Mutex::new(Some(tx)),
            #[cfg(test)]
            test_sink: Mutex::new(None),
            #[cfg(test)]
            test_before_open_send_hook: Mutex::new(None),
        });
        // Single management thread serializes all spawn/switch/retry/unload/shutdown transitions.
        let mgr_me = Arc::clone(&me);
        thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    VoiceCmd::Prewarm => {
                        let _ = mgr_me.ensure_worker_loaded();
                    }
                    VoiceCmd::OpenMic => {
                        if let Err(e) = mgr_me.ensure_worker_loaded() {
                            {
                                let mut g = mgr_me.gate.lock().unwrap();
                                g.desired_listening = false;
                                g.mic_state = MicState::Closed;
                            }
                            mgr_me.emit_state();
                            (mgr_me.on_event)(VoiceEvent::Error(e));
                            continue;
                        }
                        mgr_me.send_open_mic_if_desired();
                    }
                    VoiceCmd::SwitchModel(prof) => mgr_me.do_switch_model(prof),
                    VoiceCmd::Retry => {
                        mgr_me.terminate_worker_if_any(None);
                        let _ = mgr_me.ensure_worker_loaded();
                    }
                    VoiceCmd::Unload => {
                        mgr_me.send_shutdown_and_terminate(Duration::from_secs(2));
                        {
                            let mut g = mgr_me.gate.lock().unwrap();
                            g.model_state = ModelState::Unloaded;
                            g.mic_state = MicState::Closed;
                            g.pending_profile = None;
                        }
                        mgr_me.emit_state();
                    }
                    VoiceCmd::Shutdown => {
                        mgr_me.send_shutdown_and_terminate(Duration::from_secs(2));
                        let mut g = mgr_me.gate.lock().unwrap();
                        g.model_state = ModelState::Unloaded;
                        break;
                    }
                }
            }
        });
        me
    }

    pub fn take_startup_error(&self) -> Option<String> {
        self.startup_error.lock().unwrap().take()
    }

    fn enqueue(&self, cmd: VoiceCmd) {
        if let Some(tx) = self.mgr_tx.lock().unwrap().as_ref() {
            let _ = tx.send(cmd);
        }
    }

    pub fn config(&self) -> VoiceConfig {
        self.config.lock().unwrap().clone()
    }

    pub fn tts_config(&self) -> VoiceTtsConfig {
        self.config.lock().unwrap().tts.clone()
    }

    pub fn update_tts_config(&self, tts: VoiceTtsConfig) -> Result<(), String> {
        let mut cfg = self.config.lock().unwrap();
        cfg.tts = tts;
        cfg.save_atomic(&self.app_dir)
    }

    /// Hot-switch VAD speaking pace (`fast` 288ms / `relaxed` 620ms) without reloading ASR models.
    pub fn set_pace(&self, pace: &str) -> Result<(), String> {
        if !matches!(pace, "fast" | "relaxed") {
            return Err(format!("不支持的语速模式: {}", pace));
        }
        let (s_ms, p_ms, t_ms) = if pace == "relaxed" { (620, 384, 128) } else { (288, 320, 64) };
        {
            let mut cfg = self.config.lock().unwrap();
            cfg.pace = pace.to_string();
            cfg.vad.silence_ms = s_ms;
            cfg.vad.preroll_ms = p_ms;
            cfg.vad.tail_ms = t_ms;
            cfg.save_atomic(&self.app_dir)?;
        }
        let gen = self.gate.lock().unwrap().generation;
        if gen > 0 {
            let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
            let msg = Json::obj(vec![
                ("v", Json::Num(PROTOCOL_VERSION as f64)),
                ("kind", Json::Str("set_pace".into())),
                ("generation", Json::Num(gen as f64)),
                ("request_id", Json::Num(req_id as f64)),
                ("pace", Json::Str(pace.to_string())),
            ]);
            let _ = self.send_json_to_gen(gen, &msg);
        }
        Ok(())
    }

    pub fn set_activation(&self, activation: &str) -> Result<(), String> {
        if !matches!(activation, "tap" | "hold") {
            return Err(format!("不支持的唤醒方式: {}", activation));
        }
        let mut cfg = self.config.lock().unwrap();
        cfg.activation = activation.to_string();
        cfg.save_atomic(&self.app_dir)
    }

    pub fn set_fast_commands(&self, enabled: bool) -> Result<(), String> {
        let mut cfg = self.config.lock().unwrap();
        cfg.fast_commands = enabled;
        cfg.save_atomic(&self.app_dir)
    }

    /// Hold-to-Talk release: close mic while flushing any active speech utterance.
    pub fn stop_and_flush_mic(self: &Arc<Self>) {
        let (gen, old_sess, close_le) = {
            let mut g = self.gate.lock().unwrap();
            self.bump_user_intent_epoch();
            g.desired_listening = false;
            g.listen_epoch += 1;
            let s = g.session;
            g.session = 0;
            if s > 0 {
                g.flushing_session = Some((s, Instant::now() + Duration::from_secs(5)));
            }
            if matches!(g.mic_state, MicState::Opening | MicState::Listening) {
                g.mic_state = MicState::Closing;
            }
            (g.generation, s, g.listen_epoch)
        };
        self.emit_state();
        if gen > 0 && old_sess > 0 {
            let _ = self.send_listen_cmd_with_flush(gen, old_sess, false, close_le, true);
        }
    }

    #[cfg(test)]
    /// Strictly separates `need_wait_for_closed` from `should_resume`.
    /// `MicState::Closing` MUST wait for close confirmation but NEVER grants auto-resume permission.
    pub fn snapshot_for_tts(&self) -> TtsMicSnapshot {
        let g = self.gate.lock().unwrap();
        let epoch = self.user_intent_epoch.load(Ordering::SeqCst);
        let need_wait_for_closed = matches!(
            g.mic_state,
            MicState::Opening | MicState::Listening | MicState::Closing
        );
        let should_resume = g.desired_listening
            && !matches!(g.mic_state, MicState::Closing)
            && !self.shutting_down.load(Ordering::SeqCst)
            && !crate::input::is_paused();
        TtsMicSnapshot {
            need_wait_for_closed,
            should_resume,
            user_intent_epoch: epoch,
        }
    }

    /// Atomically acquires exclusive TTS playback permission under `gate` lock (mutually
    /// exclusive with open-mic). If mic is active/opening/closing, waits for `Closed` (<= `max_wait`);
    /// never grants resume permission if mic was already `Closing` or `desired_listening == false`.
    pub fn acquire_tts_playback_permit(
        &self,
        allow_while_listening: bool,
        max_wait: Duration,
    ) -> Result<Option<TtsPausePlan>, String> {
        let (gen, old_sess, epoch, need_wait, should_resume, send_stop, close_le) = {
            let mut g = self.gate.lock().unwrap();
            let ep = self.user_intent_epoch.load(Ordering::SeqCst);
            let need_wait = matches!(
                g.mic_state,
                MicState::Opening | MicState::Listening | MicState::Closing
            );
            let resume_ok = g.desired_listening
                && !matches!(g.mic_state, MicState::Closing)
                && !self.shutting_down.load(Ordering::SeqCst)
                && !crate::input::is_paused();
            if g.tts_active || self.shutting_down.load(Ordering::SeqCst)
                || (resume_ok && !allow_while_listening)
            {
                return Ok(None);
            }
            // Atomically claim TTS permit and clear desired_listening under the same lock
            // so no concurrent open-mic can slip in between check and tts_active=true.
            g.tts_active = true;
            g.desired_listening = false;
            // An existing close keeps its epoch while TTS waits for the acknowledgement.
            let send_stop = matches!(g.mic_state, MicState::Opening | MicState::Listening);
            let s = g.session;
            if send_stop {
                g.session = 0;
                g.mic_state = MicState::Closing;
                g.listen_epoch += 1;
            }
            (g.generation, s, ep, need_wait, resume_ok, send_stop, g.listen_epoch)
        };
        if send_stop {
            self.emit_state();
            if gen > 0 {
                let _ = self.send_listen_cmd(gen, old_sess, false, close_le);
            }
        }
        if need_wait {
            let deadline = Instant::now() + max_wait;
            while self.mic_state() != MicState::Closed {
                if Instant::now() >= deadline {
                    self.gate.lock().unwrap().tts_active = false;
                    return Err("mic_pause_timeout".into());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let final_resume = should_resume
            && self.user_intent_epoch.load(Ordering::SeqCst) == epoch
            && !self.shutting_down.load(Ordering::SeqCst)
            && !crate::input::is_paused();
        Ok(Some(TtsPausePlan {
            waited_closed: need_wait,
            should_resume: final_resume,
            user_intent_epoch: epoch,
        }))
    }

    /// Atomically sets the post-TTS echo guard deadline and releases `tts_active` under `gate`.
    pub fn release_tts_playback_permit(&self, echo_guard: Duration) {
        let mut g = self.gate.lock().unwrap();
        if !echo_guard.is_zero() {
            let target = Instant::now() + echo_guard;
            match g.echo_guard_until {
                Some(prev) if prev >= target => {}
                _ => g.echo_guard_until = Some(target),
            }
        }
        g.tts_active = false;
    }

    /// Reopens the microphone after half-duplex TTS playback ONLY if `user_intent_epoch`
    /// is unchanged, TTS is inactive, DeskPilot is not shutting down or system-paused,
    /// and the model is ready. Does NOT bump `user_intent_epoch`.
    pub fn resume_mic_after_tts(self: &Arc<Self>, expected_intent_epoch: u64) -> bool {
        if self.shutting_down.load(Ordering::SeqCst) || crate::input::is_paused() {
            return false;
        }
        {
            let mut g = self.gate.lock().unwrap();
            if self.user_intent_epoch.load(Ordering::SeqCst) != expected_intent_epoch {
                return false;
            }
            if self.shutting_down.load(Ordering::SeqCst)
                || crate::input::is_paused()
                || g.tts_active
            {
                return false;
            }
            if !matches!(g.model_state, ModelState::Ready | ModelState::Degraded)
                || g.mic_state != MicState::Closed
            {
                return false;
            }
            g.desired_listening = true;
        }
        self.enqueue(VoiceCmd::OpenMic);
        true
    }

    pub fn model_state(&self) -> ModelState {
        self.gate.lock().unwrap().model_state.clone()
    }

    pub fn mic_state(&self) -> MicState {
        self.gate.lock().unwrap().mic_state.clone()
    }

    pub fn active_profile(&self) -> String {
        self.gate.lock().unwrap().profile.clone()
    }

    pub fn is_active(&self) -> bool {
        let g = self.gate.lock().unwrap();
        matches!(g.mic_state, MicState::Opening | MicState::Listening)
    }

    pub fn is_listening(&self) -> bool {
        self.gate.lock().unwrap().mic_state == MicState::Listening
    }

    #[cfg(test)]
    pub(crate) fn force_test_mic_state(
        &self,
        gen: u64,
        sess: u64,
        model_state: ModelState,
        mic_state: MicState,
        desired_listening: bool,
    ) {
        let mut g = self.gate.lock().unwrap();
        g.generation = gen;
        g.session = sess;
        g.model_state = model_state;
        g.mic_state = mic_state;
        g.desired_listening = desired_listening;
    }

    #[cfg(test)]
    pub(crate) fn attach_mock_worker_for_test(
        &self,
        sink: Arc<dyn Fn(u64, Json) + Send + Sync>,
    ) {
        *self.test_sink.lock().unwrap() = Some(sink);
    }

    fn emit_state(&self) {
        let (model_state, mic_state, profile, device, text) = {
            let g = self.gate.lock().unwrap();
            (
                g.model_state.clone(),
                g.mic_state.clone(),
                g.profile.clone(),
                g.device.clone(),
                g.status_text(),
            )
        };
        let active = matches!(mic_state, MicState::Opening | MicState::Listening);
        (self.on_event)(VoiceEvent::State {
            model_state,
            mic_state,
            profile,
            device,
            active,
            text,
        });
    }

    /// Idempotent background prewarm. NEVER opens the microphone.
    pub fn prewarm(self: &Arc<Self>) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        if !self.config().preload {
            return;
        }
        if self.prewarm_started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.enqueue(VoiceCmd::Prewarm);
    }

    pub fn wants_or_is_listening(&self) -> bool {
        let g = self.gate.lock().unwrap();
        g.desired_listening || matches!(g.mic_state, MicState::Opening | MicState::Listening)
    }

    pub fn bump_user_intent_epoch(&self) -> u64 {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn current_user_intent_epoch(&self) -> u64 {
        self.user_intent_epoch.load(Ordering::SeqCst)
    }

    /// Atomically applies `set_listening` only if no newer user/error transition occurred.
    pub fn set_listening_if_epoch(self: &Arc<Self>, enabled: bool, expected_epoch: u64) -> bool {
        self.change_listening(enabled, Some(expected_epoch))
    }

    pub fn toggle(self: &Arc<Self>) {
        let (should_listen, is_closing) = {
            let g = self.gate.lock().unwrap();
            let active = g.desired_listening || matches!(g.mic_state, MicState::Opening | MicState::Listening);
            (!active, g.mic_state == MicState::Closing)
        };
        if should_listen && is_closing {
            (self.on_event)(VoiceEvent::Error("麦克风正在关闭，请稍后再开麦".into()));
            return;
        }
        self.set_listening(should_listen);
    }

    pub fn set_listening(self: &Arc<Self>, enabled: bool) {
        self.change_listening(enabled, None);
    }

    fn change_listening(self: &Arc<Self>, enabled: bool, expected: Option<u64>) -> bool {
        if !enabled {
            // Publish the mute and its intent epoch together. A TTS job must never
            // snapshot the new epoch while still seeing the old listening intent.
            let (gen, old_sess, close_le) = {
                let mut g = self.gate.lock().unwrap();
                if expected.is_some_and(|ep| ep != self.current_user_intent_epoch()) {
                    return false;
                }
                self.bump_user_intent_epoch();
                g.desired_listening = false;
                g.listen_epoch += 1;
                let s = g.session;
                g.session = 0;
                if matches!(g.mic_state, MicState::Opening | MicState::Listening) {
                    g.mic_state = MicState::Closing;
                }
                (g.generation, s, g.listen_epoch)
            };
            self.emit_state();
            if gen > 0 {
                let _ = self.send_listen_cmd(gen, old_sess, false, close_le);
                // 2s watchdog: if worker fails to confirm mic closed, terminate this generation.
                let me_wd = Arc::clone(self);
                thread::spawn(move || {
                    thread::sleep(Duration::from_secs(2));
                    let stuck = {
                        let g = me_wd.gate.lock().unwrap();
                        g.generation == gen && g.listen_epoch == close_le && g.mic_state == MicState::Closing
                    };
                    if stuck {
                        me_wd.terminate_worker_if_any(Some(gen));
                        let mut g = me_wd.gate.lock().unwrap();
                        if g.generation == gen {
                            g.mic_state = MicState::Closed;
                            g.model_state = ModelState::Unloaded;
                            drop(g);
                            me_wd.emit_state();
                        }
                    }
                });
            }
            return true;
        }

        let (blocked_reason, already_loading) = {
            let mut g = self.gate.lock().unwrap();
            if self.shutting_down.load(Ordering::SeqCst)
                || expected.is_some_and(|ep| ep != self.current_user_intent_epoch() || crate::input::is_paused())
            {
                return false;
            }
            if expected.is_none() {
                self.bump_user_intent_epoch();
            }
            if g.mic_state == MicState::Closing {
                g.desired_listening = false;
                (Some("麦克风正在关闭，请稍后再开麦"), false)
            } else if g.tts_active {
                g.desired_listening = false;
                (Some("本地播报尚未确认静音，暂不开麦"), false)
            } else {
                g.desired_listening = true;
                (None, g.model_state == ModelState::Loading)
            }
        };
        if let Some(msg) = blocked_reason {
            if expected.is_none() {
                (self.on_event)(VoiceEvent::Error(msg.into()));
            }
            return false;
        }
        if already_loading {
            self.emit_state();
        } else {
            self.enqueue(VoiceCmd::OpenMic);
        }
        true
    }

    pub fn switch_model(self: &Arc<Self>, profile: &str) {
        if !matches!(profile, "sensevoice" | "qwen-0.6b" | "qwen-1.7b") {
            (self.on_event)(VoiceEvent::Error(format!("不支持的模型规格：{}", profile)));
            return;
        }
        self.enqueue(VoiceCmd::SwitchModel(profile.to_string()));
    }

    fn do_switch_model(self: &Arc<Self>, prof: String) {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        let device = if prof == "sensevoice" {
            "cpu".to_string()
        } else {
            let cur = self.config.lock().unwrap().device.clone();
            if cur.starts_with("cuda:") { cur } else { "cuda:0".to_string() }
        };
        let gen = {
            let mut g = self.gate.lock().unwrap();
            g.desired_listening = false;
            g.listen_epoch += 1;
            g.session = 0;
            g.mic_state = MicState::Closed;
            g.pending_profile = Some(prof.clone());
            g.profile = prof.clone();
            g.model_state = ModelState::Loading;
            g.generation
        };
        self.emit_state();

        let has_worker = self.worker.lock().unwrap().is_some();
        if !has_worker {
            if let Err(e) = self.ensure_worker_loaded_with_profile(Some(prof)) {
                (self.on_event)(VoiceEvent::Error(e));
            }
            return;
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
        let msg = Json::obj(vec![
            ("v", Json::Num(PROTOCOL_VERSION as f64)),
            ("kind", Json::Str("switch_model".into())),
            ("generation", Json::Num(gen as f64)),
            ("request_id", Json::Num(req_id as f64)),
            ("profile", Json::Str(prof)),
            ("device", Json::Str(device)),
        ]);
        if let Err(e) = self.send_json_to_gen(gen, &msg) {
            (self.on_event)(VoiceEvent::Error(e));
        }
    }

    /// Issue `reset_session` when keeping mic open after emergency stop; blocks new finals until ack.
    pub fn reset_session(&self) {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        let (gen, new_sess) = {
            let mut g = self.gate.lock().unwrap();
            if g.generation == 0 || !matches!(g.mic_state, MicState::Listening | MicState::Opening) {
                return;
            }
            let mut s = self.next_session.fetch_add(1, Ordering::SeqCst) + 1;
            if s <= g.session {
                s = g.session + 1;
                self.next_session.store(s, Ordering::SeqCst);
            }
            g.session = s;
            g.awaiting_session_reset = true;
            (g.generation, s)
        };
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
        let msg = Json::obj(vec![
            ("v", Json::Num(PROTOCOL_VERSION as f64)),
            ("kind", Json::Str("reset_session".into())),
            ("generation", Json::Num(gen as f64)),
            ("request_id", Json::Num(req_id as f64)),
            ("session", Json::Num(new_sess as f64)),
        ]);
        let _ = self.send_json_to_gen(gen, &msg);
    }

    pub fn retry(self: &Arc<Self>) {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        self.enqueue(VoiceCmd::Retry);
    }

    pub fn unload(self: &Arc<Self>) {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        {
            let mut g = self.gate.lock().unwrap();
            g.desired_listening = false;
            g.listen_epoch += 1;
            g.session = 0;
            g.mic_state = MicState::Closed;
            g.model_state = ModelState::Unloading;
        }
        self.emit_state();
        self.enqueue(VoiceCmd::Unload);
    }

    /// Idempotent shutdown: blocks new submissions, mutes mic, sends shutdown (<= 2s),
    /// then terminates only this voice ProcessJob tree.
    pub fn shutdown(&self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        {
            let mut g = self.gate.lock().unwrap();
            g.desired_listening = false;
            g.listen_epoch += 1;
            g.session = 0;
            g.mic_state = MicState::Closed;
            g.model_state = ModelState::Unloading;
        }
        if let Some(tx) = self.mgr_tx.lock().unwrap().take() {
            let _ = tx.send(VoiceCmd::Shutdown);
        }
        self.send_shutdown_and_terminate(Duration::from_secs(2));
        let mut g = self.gate.lock().unwrap();
        g.model_state = ModelState::Unloaded;
    }

    /// Serializes ALL `listen` command writes (`listen_send_lock -> gate -> write_lock`).
    /// Any stale open command whose `cmd_listen_epoch < gate.listen_epoch` (or arrives while
    /// `tts_active` / `!desired_listening`) is deterministically dropped before reaching the worker.
    fn send_listen_cmd(&self, gen: u64, sess: u64, enabled: bool, cmd_listen_epoch: u64) -> Result<(), String> {
        self.send_listen_cmd_with_flush(gen, sess, enabled, cmd_listen_epoch, false)
    }

    fn send_listen_cmd_with_flush(&self, gen: u64, sess: u64, enabled: bool, cmd_listen_epoch: u64, flush: bool) -> Result<(), String> {
        let _ls = self.listen_send_lock.lock().unwrap();
        if enabled {
            let g = self.gate.lock().unwrap();
            if cmd_listen_epoch != g.listen_epoch
                || g.mic_state != MicState::Opening
                || !g.desired_listening
                || g.tts_active
                || g.generation != gen
                || g.session != sess
                || self.shutting_down.load(Ordering::SeqCst)
                || crate::input::is_paused()
            {
                return Ok(());
            }
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
        let mut fields = vec![
            ("v", Json::Num(PROTOCOL_VERSION as f64)),
            ("kind", Json::Str("listen".into())),
            ("generation", Json::Num(gen as f64)),
            ("request_id", Json::Num(req_id as f64)),
            ("session", Json::Num(sess as f64)),
            ("listen_epoch", Json::Num(cmd_listen_epoch as f64)),
            ("enabled", Json::Bool(enabled)),
        ];
        if flush {
            fields.push(("flush", Json::Bool(true)));
        }
        let msg = Json::obj(fields);
        #[cfg(test)]
        {
            let sink = self.test_sink.lock().unwrap().clone();
            if let Some(sink) = sink {
                sink(gen, msg);
                return Ok(());
            }
        }
        self.send_json_to_gen(gen, &msg)
    }

    fn send_open_mic_if_desired(&self) {
        let start_epoch = self.user_intent_epoch.load(Ordering::SeqCst);
        // Globally enforce post-TTS echo decay window across ALL open-mic entry points
        // so rapid clicks cannot bypass acoustic decay.
        loop {
            let (abort, rem) = {
                let mut g = self.gate.lock().unwrap();
                if g.tts_active {
                    if self.user_intent_epoch.load(Ordering::SeqCst) == start_epoch {
                        g.desired_listening = false;
                    }
                    (true, Duration::ZERO)
                } else if !g.desired_listening
                    || self.shutting_down.load(Ordering::SeqCst)
                    || crate::input::is_paused()
                    || self.user_intent_epoch.load(Ordering::SeqCst) != start_epoch
                {
                    (true, Duration::ZERO)
                } else {
                    let r = match g.echo_guard_until {
                        Some(until) => until.saturating_duration_since(Instant::now()),
                        None => Duration::ZERO,
                    };
                    (false, r)
                }
            };
            if abort {
                return;
            }
            if rem.is_zero() {
                break;
            }
            thread::sleep(rem.min(Duration::from_millis(10)));
        }
        let (gen, sess, cmd_le) = {
            let mut g = self.gate.lock().unwrap();
            let guard_rem = match g.echo_guard_until {
                Some(until) => until.saturating_duration_since(Instant::now()),
                None => Duration::ZERO,
            };
            if !g.desired_listening
                || self.shutting_down.load(Ordering::SeqCst)
                || crate::input::is_paused()
                || g.tts_active
                || !guard_rem.is_zero()
                || self.user_intent_epoch.load(Ordering::SeqCst) != start_epoch
            {
                return;
            }
            if !matches!(g.model_state, ModelState::Ready | ModelState::Degraded) {
                return;
            }
            if g.mic_state != MicState::Closed {
                return;
            }
            let mut s = self.next_session.fetch_add(1, Ordering::SeqCst) + 1;
            if s <= g.session {
                s = g.session + 1;
                self.next_session.store(s, Ordering::SeqCst);
            }
            g.listen_epoch += 1;
            g.session = s;
            g.flushing_session = None;
            g.mic_state = MicState::Opening;
            (g.generation, s, g.listen_epoch)
        };
        self.emit_state();
        #[cfg(test)]
        {
            let hook = self.test_before_open_send_hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(cmd_le);
            }
        }
        if let Err(err) = self.send_listen_cmd(gen, sess, true, cmd_le) {
            let mut g = self.gate.lock().unwrap();
            if g.generation == gen && g.listen_epoch == cmd_le && g.session == sess {
                g.desired_listening = false;
                g.session = 0;
                g.mic_state = MicState::Closed;
                drop(g);
                self.emit_state();
                (self.on_event)(VoiceEvent::Error(err));
            }
        }
    }

    fn send_shutdown_and_terminate(&self, wait_timeout: Duration) {
        let handle = self.worker.lock().unwrap().take();
        let Some(mut wh) = handle else { return };
        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
        let msg = Json::obj(vec![
            ("v", Json::Num(PROTOCOL_VERSION as f64)),
            ("kind", Json::Str("shutdown".into())),
            ("generation", Json::Num(wh.generation as f64)),
            ("request_id", Json::Num(req_id as f64)),
        ]);
        {
            let _wl = self.write_lock.lock().unwrap();
            let line = format!("{}\n", msg.to_string_compact());
            let _ = wh.stdin.write_all(line.as_bytes()).and_then(|_| wh.stdin.flush());
        }
        drop(wh.stdin);
        let t0 = Instant::now();
        while t0.elapsed() < wait_timeout {
            if let Ok(Some(_)) = wh.child.try_wait() {
                // Ensure any lingering grandchildren are terminated cleanly.
                wh.job.terminate();
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        wh.job.terminate();
        let _ = wh.child.kill();
        let _ = wh.child.wait();
    }

    fn ensure_worker_loaded(self: &Arc<Self>) -> Result<(), String> {
        self.ensure_worker_loaded_with_profile(None)
    }

    fn ensure_worker_loaded_with_profile(self: &Arc<Self>, override_profile: Option<String>) -> Result<(), String> {
        {
            let g = self.gate.lock().unwrap();
            #[cfg(test)]
            if self.test_sink.lock().unwrap().is_some()
                && matches!(g.model_state, ModelState::Ready | ModelState::Degraded)
            {
                return Ok(());
            }
            if matches!(g.model_state, ModelState::Ready | ModelState::Degraded)
                && self.worker.lock().unwrap().is_some()
            {
                return Ok(());
            }
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("DeskPilot 正在退出".into());
        }
        let mut cfg = self.config();
        if let Some(p) = override_profile {
            cfg.profile = p;
        }
        let py_bin = find_voice_python(&self.resource_root)
            .ok_or_else(|| "未找到 .venv-voice 或 .venv Python 环境".to_string())?;
        let worker_py = self.app_dir.join("voice_worker_v2.py");
        if !worker_py.is_file() {
            return Err("缺少 voice_worker_v2.py".into());
        }

        let gen = self.next_gen.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut g = self.gate.lock().unwrap();
            g.generation = gen;
            g.session = 0;
            g.listen_epoch = 0;
            g.model_state = ModelState::Loading;
            g.mic_state = MicState::Closed;
            g.profile = cfg.profile.clone();
            g.device = cfg.device.clone();
        }
        self.emit_state();

        let mut cmd = Command::new(&py_bin);
        cmd.arg("-B")
            .arg("-u")
            .arg(&worker_py)
            .arg("--resource-root")
            .arg(&self.resource_root)
            .current_dir(&self.app_dir)
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .env("HF_HUB_OFFLINE", "1")
            .env("TRANSFORMERS_OFFLINE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        strip_sensitive_env(&mut cmd);

        let mut child = cmd.spawn().map_err(|e| format!("启动 voice_worker 失败: {}", e))?;

        // Bind child to ProcessJob and STRICTLY verify assignment before sending `init`.
        let job = match ProcessJob::new_kill_on_close() {
            Some(j) => j,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                self.set_error_state();
                return Err("创建语音 ProcessJob 失败".into());
            }
        };
        if !job.assign_child(&child) {
            job.terminate();
            let _ = child.kill();
            let _ = child.wait();
            self.set_error_state();
            return Err("绑定语音子进程到 ProcessJob 失败".into());
        }

        let stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                self.set_error_state();
                return Err("无法接管语音进程 stdin".into());
            }
        };
        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                self.set_error_state();
                return Err("无法接管语音进程 stdout".into());
            }
        };
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut sink = Vec::with_capacity(256);
                while let Ok(n) = reader.read_until(b'\n', &mut sink) {
                    if n == 0 {
                        break;
                    }
                    sink.clear();
                }
            });
        }

        if self.shutting_down.load(Ordering::SeqCst) {
            job.terminate();
            let _ = child.kill();
            let _ = child.wait();
            return Err("DeskPilot 正在退出".into());
        }
        *self.worker.lock().unwrap() = Some(WorkerHandle {
            generation: gen,
            child,
            job,
            stdin,
        });

        // Start generation-scoped stdout reader thread.
        let me = Arc::clone(self);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_line_capped(&mut reader, MAX_LINE_BYTES) {
                    LineRead::Eof => break,
                    LineRead::TooLong => {
                        (me.on_event)(VoiceEvent::Error("语音协议消息超过 64 KiB，已丢弃".into()));
                        continue;
                    }
                    LineRead::Ok(line) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        me.handle_protocol_line(gen, trimmed);
                    }
                }
            }
            me.on_worker_eof(gen);
        });

        let req_id = self.next_req_id.fetch_add(1, Ordering::SeqCst) + 1;
        let init = Json::obj(vec![
            ("v", Json::Num(PROTOCOL_VERSION as f64)),
            ("kind", Json::Str("init".into())),
            ("generation", Json::Num(gen as f64)),
            ("request_id", Json::Num(req_id as f64)),
            ("profile", Json::Str(cfg.profile)),
            ("device", Json::Str(cfg.device)),
            ("input_device", Json::Str(cfg.input_device)),
            ("asr_denoise", Json::Bool(cfg.asr_denoise)),
            ("speaker_policy", Json::Str("preserve_owner_lock".into())),
            ("log_text", Json::Bool(cfg.log_text)),
            ("pace", Json::Str(cfg.pace)),
            (
                "vad",
                Json::obj(vec![
                    ("threshold", Json::Num(cfg.vad.threshold)),
                    ("preroll_ms", Json::Num(cfg.vad.preroll_ms as f64)),
                    ("silence_ms", Json::Num(cfg.vad.silence_ms as f64)),
                    ("tail_ms", Json::Num(cfg.vad.tail_ms as f64)),
                ]),
            ),
            (
                "cloud_asr",
                Json::obj(vec![
                    ("enabled", Json::Bool(cfg.cloud_asr.enabled)),
                    ("mode", Json::Str(cfg.cloud_asr.mode)),
                    ("provider", Json::Str(cfg.cloud_asr.provider)),
                    ("api_key", Json::Str(cfg.cloud_asr.api_key)),
                    ("ws_url", Json::Str(cfg.cloud_asr.ws_url)),
                    ("model", Json::Str(cfg.cloud_asr.model)),
                    ("gpu_util_threshold", Json::Num(cfg.cloud_asr.gpu_util_threshold)),
                    ("vram_util_threshold", Json::Num(cfg.cloud_asr.vram_util_threshold)),
                    ("cpu_util_threshold", Json::Num(cfg.cloud_asr.cpu_util_threshold)),
                    ("local_slow_ms", Json::Num(cfg.cloud_asr.local_slow_ms)),
                    ("timeout_sec", Json::Num(cfg.cloud_asr.timeout_sec)),
                    ("fallback_local", Json::Bool(cfg.cloud_asr.fallback_local)),
                ]),
            ),
        ]);
        self.send_json_to_gen(gen, &init)
    }

    fn set_error_state(&self) {
        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
        let mut g = self.gate.lock().unwrap();
        g.model_state = ModelState::Error;
        g.mic_state = MicState::Closed;
        g.desired_listening = false;
        drop(g);
        self.emit_state();
    }

    fn send_json_to_gen(&self, expected_gen: u64, obj: &Json) -> Result<(), String> {
        let _wl = self.write_lock.lock().unwrap();
        let mut w = self.worker.lock().unwrap();
        let Some(wh) = w.as_mut() else {
            return Err("语音进程未运行".into());
        };
        if wh.generation != expected_gen {
            return Err("语音进程代次已过期".into());
        }
        let line = format!("{}\n", obj.to_string_compact());
        wh.stdin
            .write_all(line.as_bytes())
            .and_then(|_| wh.stdin.flush())
            .map_err(|e| format!("写入语音进程 stdin 失败: {}", e))
    }

    /// Generation-checked cleanup: an old reader's EOF MUST NEVER kill or drop a newer worker.
    fn terminate_worker_if_any(&self, only_gen: Option<u64>) -> bool {
        let mut w = self.worker.lock().unwrap();
        if let Some(target_gen) = only_gen {
            match w.as_ref() {
                Some(wh) if wh.generation == target_gen => {}
                _ => return false,
            }
        }
        if let Some(mut wh) = w.take() {
            drop(w);
            wh.job.terminate();
            let _ = wh.child.kill();
            let _ = wh.child.wait();
            return true;
        }
        false
    }

    fn on_worker_eof(&self, reader_gen: u64) {
        if !self.terminate_worker_if_any(Some(reader_gen)) {
            // Stale reader from an older generation — ignore completely!
            return;
        }
        let should_notify = {
            let mut g = self.gate.lock().unwrap();
            if g.generation != reader_gen {
                false
            } else {
                self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
                g.session = 0;
                g.mic_state = MicState::Closed;
                g.desired_listening = false;
                if g.model_state != ModelState::Unloading {
                    g.model_state = ModelState::Unloaded;
                }
                true
            }
        };
        if should_notify && !self.shutting_down.load(Ordering::SeqCst) {
            self.emit_state();
        }
    }

    pub fn handle_protocol_line(&self, reader_gen: u64, line: &str) {
        let Ok(obj) = json::parse(line) else {
            (self.on_event)(VoiceEvent::Error("语音协议 JSON 解析失败".into()));
            return;
        };
        if obj.get("v").and_then(|v| v.as_i64()) != Some(PROTOCOL_VERSION) {
            (self.on_event)(VoiceEvent::Error("语音 worker 协议版本不兼容（需要 v=2）".into()));
            return;
        }
        let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) else {
            return;
        };
        let msg_gen = obj.get("generation").and_then(|v| v.as_i64()).unwrap_or(-1) as u64;
        if msg_gen != reader_gen {
            return;
        }

        // Strict active-generation check
        let active_gen = self.gate.lock().unwrap().generation;
        if reader_gen != active_gen {
            return;
        }

        match kind {
            "ready" => {
                let profile = obj.get("profile").and_then(|v| v.as_str()).unwrap_or("qwen-0.6b").to_string();
                let device = obj.get("device").and_then(|v| v.as_str()).unwrap_or("cuda:0").to_string();
                let load_count = obj.get("load_count").and_then(|v| v.as_i64()).unwrap_or(1) as u64;
                let spk_ready = obj.get("speaker_ready").and_then(|v| v.as_bool()).unwrap_or(false);
                let (stale_ready, persist_prof) = {
                    let mut g = self.gate.lock().unwrap();
                    if let Some(ref want) = g.pending_profile {
                        if want != &profile {
                            // An older init/switch finished before the queued switch_model(want).
                            // Keep waiting for the target profile's ready event instead of consuming pending_profile.
                            (true, None)
                        } else {
                            g.pending_profile = None;
                            g.model_state = ModelState::Ready;
                            g.mic_state = MicState::Closed;
                            g.profile = profile.clone();
                            g.device = device;
                            g.load_count = load_count;
                            g.speaker_ready = spk_ready;
                            (false, Some(profile))
                        }
                    } else {
                        g.model_state = ModelState::Ready;
                        g.mic_state = MicState::Closed;
                        g.profile = profile.clone();
                        g.device = device;
                        g.load_count = load_count;
                        g.speaker_ready = spk_ready;
                        (false, None)
                    }
                };
                if stale_ready {
                    return;
                }
                if let Some(p) = persist_prof {
                    let mut cfg = self.config.lock().unwrap();
                    cfg.profile = p;
                    let _ = cfg.save_atomic(&self.app_dir);
                }
                self.emit_state();
                let should_open = {
                    let g = self.gate.lock().unwrap();
                    g.desired_listening && !g.tts_active
                };
                if should_open {
                    self.enqueue(VoiceCmd::OpenMic);
                }
            }
            "model" => {
                let st = obj.get("state").and_then(|v| v.as_str()).unwrap_or("");
                {
                    let mut g = self.gate.lock().unwrap();
                    g.model_state = match st {
                        "loading" => ModelState::Loading,
                        "ready" => ModelState::Ready,
                        "degraded" => ModelState::Degraded,
                        "unloading" => ModelState::Unloading,
                        "unloaded" => ModelState::Unloaded,
                        _ => ModelState::Error,
                    };
                }
                self.emit_state();
            }
            "session_reset" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let mut g = self.gate.lock().unwrap();
                if sess == g.session {
                    g.awaiting_session_reset = false;
                }
            }
            "mic" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let st = obj.get("state").and_then(|v| v.as_str()).unwrap_or("closed");
                let msg_le = obj.get("listen_epoch").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                {
                    let mut g = self.gate.lock().unwrap();
                    if msg_le != 0 && msg_le != g.listen_epoch {
                        return;
                    }
                    if st == "listening"
                        && sess == g.session
                        && g.desired_listening
                        && !g.tts_active
                    {
                        g.mic_state = MicState::Listening;
                    } else if st == "closing" {
                        // Keep Closing so the 2s mute watchdog remains armed until a real `closed` arrives.
                        if sess == g.session || g.session == 0 || g.mic_state == MicState::Closing {
                            g.mic_state = MicState::Closing;
                        }
                    } else if st == "closed" {
                        if sess == g.session || g.session == 0 || g.mic_state == MicState::Closing {
                            g.mic_state = MicState::Closed;
                            if sess == g.session {
                                g.session = 0;
                            }
                        }
                    }
                }
                self.emit_state();
            }
            "stop" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let utt = obj.get("utt").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("停").to_string();
                let emit = {
                    let mut g = self.gate.lock().unwrap();
                    if sess == 0 || sess != g.session {
                        false
                    } else {
                        g.stopped_utts.insert((reader_gen, sess, utt))
                    }
                };
                if emit {
                    (self.on_event)(VoiceEvent::StopWord(text));
                }
            }
            "speech_start" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let ok = {
                    let g = self.gate.lock().unwrap();
                    sess != 0 && sess == g.session && g.mic_state == MicState::Listening
                };
                if ok {
                    (self.on_event)(VoiceEvent::SpeechStart);
                }
            }
            "level" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let lvl = obj.get("level").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
                let ok = {
                    let g = self.gate.lock().unwrap();
                    sess != 0 && sess == g.session && g.mic_state == MicState::Listening
                };
                if ok {
                    (self.on_event)(VoiceEvent::Level(lvl));
                }
            }
            "settling" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let rem = obj.get("remaining_ms").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, 5000) as u32;
                let ok = {
                    let g = self.gate.lock().unwrap();
                    sess != 0 && sess == g.session && g.mic_state == MicState::Listening
                };
                if ok {
                    (self.on_event)(VoiceEvent::Settling { remaining_ms: rem });
                }
            }
            "continued" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let ok = {
                    let g = self.gate.lock().unwrap();
                    sess != 0 && sess == g.session && g.mic_state == MicState::Listening
                };
                if ok {
                    (self.on_event)(VoiceEvent::Continued);
                }
            }
            "pace" => {}
            "partial" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let utt = obj.get("utt").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let seq = obj.get("seq").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let ok = {
                    let mut g = self.gate.lock().unwrap();
                    if sess == 0 || sess != g.session || g.mic_state != MicState::Listening {
                        false
                    } else {
                        let key = (reader_gen, sess, utt);
                        if g.stopped_utts.contains(&key) {
                            false
                        } else {
                            let prev = g.last_seq.get(&key).copied().unwrap_or(0);
                            if seq <= prev {
                                false
                            } else {
                                g.last_seq.insert(key, seq);
                                true
                            }
                        }
                    }
                };
                if ok && !text.is_empty() {
                    (self.on_event)(VoiceEvent::Partial(text));
                }
            }
            "final" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let utt = obj.get("utt").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let seq = obj.get("seq").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let speaker = obj.get("speaker").and_then(|v| v.as_str()).unwrap_or("");
                let source = obj.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let valid_source = matches!(source, "sensevoice" | "sensevoice(spec)" | "qwen-0.6b" | "qwen-1.7b")
                    || source.starts_with("MiniCPM-o-5.5")
                    || source.starts_with("cloud:");
                if text.is_empty() || speaker != "pass" || !valid_source {
                    return;
                }
                let epoch = (self.cancel_epoch_fn)();
                let p_epoch = crate::input::pause_epoch();
                let ticket = {
                    let mut g = self.gate.lock().unwrap();
                    let key = (reader_gen, sess, utt);
                    let live_ok = sess != 0
                        && sess == g.session
                        && g.mic_state == MicState::Listening
                        && g.desired_listening;
                    let flush_ok = sess != 0
                        && g.flushing_session
                            .is_some_and(|(fs, until)| fs == sess && Instant::now() <= until);
                    if (!live_ok && !flush_ok)
                        || g.awaiting_session_reset
                        || g.stopped_utts.contains(&key)
                        || g.submitted_utts.contains(&key)
                    {
                        None
                    } else {
                        let prev = g.last_seq.get(&key).copied().unwrap_or(0);
                        if seq <= prev {
                            None
                        } else {
                            if flush_ok {
                                g.flushing_session = None;
                            }
                            g.last_seq.insert(key, seq);
                            g.submitted_utts.insert(key);
                            let timings = obj.get("timings").map(|tm| {
                                let num = |k: &str| tm.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
                                let capture_qpc_ms = num("capture_qpc_ms");
                                let endpoint_qpc_ms = num("endpoint_qpc_ms");
                                let emit_qpc_ms = num("emit_qpc_ms");
                                let rust_recv_qpc_ms = crate::win32::qpc_ms();
                                let rust_ipc_ms = if emit_qpc_ms > 0.0 && rust_recv_qpc_ms >= emit_qpc_ms {
                                    rust_recv_qpc_ms - emit_qpc_ms
                                } else {
                                    0.0
                                };
                                let vad_silence_cfg_ms = {
                                    let v = num("vad_silence_cfg_ms");
                                    if v > 0.0 { v } else { num("vad_silence_ms") }
                                };
                                let vad_compute_ms = {
                                    let v = num("vad_compute_ms");
                                    if v > 0.0 { v } else { num("vad_ms") }
                                };
                                let vad_endpoint_wait_estimated_ms = num("vad_endpoint_wait_estimated_ms");
                                let worker_total_ms = num("worker_total_ms");
                                // capture_qpc_ms dates the callback containing the VAD trigger.
                                // The audio cursor estimates how far speech ended before that block.
                                // The QPC difference already includes processing, scheduling and IPC.
                                let post_capture_ms = if capture_qpc_ms > 0.0
                                    && capture_qpc_ms <= endpoint_qpc_ms
                                    && endpoint_qpc_ms <= emit_qpc_ms
                                    && emit_qpc_ms <= rust_recv_qpc_ms
                                {
                                    rust_recv_qpc_ms - capture_qpc_ms
                                } else {
                                    vad_compute_ms + worker_total_ms + rust_ipc_ms
                                };
                                let after_speech_estimated_ms = vad_endpoint_wait_estimated_ms + post_capture_ms;
                                VoiceTimings {
                                    capture_qpc_ms,
                                    endpoint_qpc_ms,
                                    emit_qpc_ms,
                                    rust_recv_qpc_ms,
                                    vad_silence_cfg_ms,
                                    vad_compute_ms,
                                    vad_ms: vad_compute_ms,
                                    vad_silence_ms: vad_silence_cfg_ms,
                                    vad_endpoint_wait_estimated_ms,
                                    denoise_ms: num("denoise_ms"),
                                    speaker_ms: num("speaker_ms"),
                                    queue_ms: num("queue_ms"),
                                    infer_ms: num("infer_ms"),
                                    ipc_ms: num("ipc_ms"),
                                    worker_total_ms,
                                    rust_ipc_ms,
                                    after_speech_estimated_ms,
                                }
                            });
                            Some(VoiceSubmitTicket {
                                generation: reader_gen,
                                session: sess,
                                utt,
                                source: source.to_string(),
                                speaker: speaker.to_string(),
                                cancel_epoch: epoch,
                                pause_epoch: p_epoch,
                                timings,
                            })
                        }
                    }
                };
                if let Some(t) = ticket {
                    (self.on_event)(VoiceEvent::Final { text, ticket: t });
                }
            }
            "review" => {
                let sess = obj.get("session").and_then(|v| v.as_i64()).filter(|&n| n >= 0).unwrap_or(0) as u64;
                let text = obj.get("text").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                let reason = obj.get("reason").and_then(|v| v.as_str()).unwrap_or("review").to_string();
                let ok = {
                    let g = self.gate.lock().unwrap();
                    sess != 0 && sess == g.session
                };
                if ok && !text.is_empty() {
                    (self.on_event)(VoiceEvent::Review { text, reason });
                }
            }
            "blocked" => {
                let reason = obj.get("reason").and_then(|v| v.as_str()).unwrap_or("speaker_mismatch").to_string();
                (self.on_event)(VoiceEvent::Blocked { reason });
            }
            "error" => {
                let st = obj.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let msg = obj.get("message").and_then(|v| v.as_str()).unwrap_or("语音错误").to_string();
                {
                    let mut g = self.gate.lock().unwrap();
                    g.pending_profile = None;
                    if st == "degraded" {
                        g.model_state = ModelState::Degraded;
                    } else if st == "error" {
                        self.user_intent_epoch.fetch_add(1, Ordering::SeqCst);
                        g.model_state = ModelState::Error;
                        g.desired_listening = false;
                        g.mic_state = MicState::Closed;
                    }
                }
                self.emit_state();
                (self.on_event)(VoiceEvent::Error(msg));
            }
            _ => {}
        }
    }
}

enum LineRead {
    Ok(String),
    TooLong,
    Eof,
}

fn read_line_capped<R: BufRead>(reader: &mut R, cap: usize) -> LineRead {
    let mut buf = Vec::with_capacity(256);
    let mut total = 0usize;
    let mut overflow = false;
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(_) => return LineRead::Eof,
        };
        if avail.is_empty() {
            if total == 0 {
                return LineRead::Eof;
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = &avail[..=pos];
            if !overflow && total + take.len() <= cap {
                buf.extend_from_slice(take);
            } else {
                overflow = true;
            }
            reader.consume(pos + 1);
            break;
        } else {
            let len = avail.len();
            if !overflow && total + len <= cap {
                buf.extend_from_slice(avail);
            } else {
                overflow = true;
            }
            total += len;
            reader.consume(len);
        }
    }
    if overflow {
        return LineRead::TooLong;
    }
    LineRead::Ok(String::from_utf8_lossy(&buf).to_string())
}

fn find_voice_python(resource_root: &Path) -> Option<PathBuf> {
    let candidates = [
        resource_root.join(".venv-voice").join("Scripts").join("python.exe"),
        resource_root.join(".venv").join("Scripts").join("python.exe"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

fn strip_sensitive_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        let up = k.to_ascii_uppercase();
        if up.starts_with("OPENAI_")
            || up.starts_with("DEEPSEEK_")
            || up.starts_with("ANTHROPIC_")
            || up.starts_with("GEMINI_")
            || up.starts_with("CODEX_")
            || up.starts_with("AZURE_OPENAI_")
            || matches!(up.as_str(), "HF_TOKEN" | "HUGGING_FACE_HUB_TOKEN" | "DASHSCOPE_API_KEY")
        {
            cmd.env_remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_controller(events: Arc<Mutex<Vec<VoiceEvent>>>) -> Arc<VoiceController> {
        let dir = std::env::temp_dir().join(format!("dp_vtest_{}", std::process::id()));
        let cb: Arc<dyn Fn(VoiceEvent) + Send + Sync> = Arc::new(move |ev| {
            events.lock().unwrap().push(ev);
        });
        VoiceController::new(dir.clone(), dir, cb, Arc::new(|| 7))
    }

    #[test]
    fn voice_old_eof_cannot_kill_new_worker() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 2;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 10;
        }
        // Stale EOF from generation 1 must NOT disturb generation 2!
        vc.on_worker_eof(1);
        assert_eq!(vc.model_state(), ModelState::Ready);
        assert_eq!(vc.mic_state(), MicState::Listening);
        assert_eq!(vc.gate.lock().unwrap().generation, 2);
        assert_eq!(vc.gate.lock().unwrap().session, 10);
    }

    #[test]
    fn voice_late_final_after_mute() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 3;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Closed;
            g.desired_listening = false;
            g.session = 0;
        }
        vc.handle_protocol_line(
            3,
            r#"{"v":2,"kind":"final","generation":3,"session":8,"utt":1,"seq":5,"text":"删除文件","speaker":"pass","source":"qwen-0.6b"}"#,
        );
        let evs = events.lock().unwrap();
        assert!(!evs.iter().any(|e| matches!(e, VoiceEvent::Final { .. })));
    }

    #[test]
    fn voice_duplicate_final() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 3;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 8;
        }
        let line = r#"{"v":2,"kind":"final","generation":3,"session":8,"utt":12,"seq":2,"text":"打开设置","speaker":"pass","source":"qwen-0.6b"}"#;
        vc.handle_protocol_line(3, line);
        vc.handle_protocol_line(3, line);
        vc.handle_protocol_line(
            3,
            r#"{"v":2,"kind":"final","generation":3,"session":8,"utt":12,"seq":3,"text":"打开设置","speaker":"pass","source":"qwen-0.6b"}"#,
        );
        let finals: Vec<_> = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, VoiceEvent::Final { .. }))
            .cloned()
            .collect();
        assert_eq!(finals.len(), 1);
    }

    #[test]
    fn voice_no_mic_on_prewarm() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 1;
            g.model_state = ModelState::Loading;
            g.mic_state = MicState::Closed;
            g.desired_listening = false;
        }
        vc.handle_protocol_line(
            1,
            r#"{"v":2,"kind":"ready","generation":1,"request_id":1,"profile":"qwen-0.6b","device":"cuda:0","mic":"closed","load_count":1}"#,
        );
        assert_eq!(vc.model_state(), ModelState::Ready);
        assert_eq!(vc.mic_state(), MicState::Closed);
        assert!(!vc.is_listening());
    }

    #[test]
    fn voice_rejects_bad_config_and_legacy_protocol() {
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"speaker_policy":"disabled"}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"mic_on_start":true}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"profile":"evil"}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"unknown":1}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"profile":"qwen-1.7b"}"#).is_ok());

        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        vc.gate.lock().unwrap().generation = 1;
        vc.handle_protocol_line(1, r#"{"kind":"final","text":"legacy"}"#);
        let evs = events.lock().unwrap();
        assert!(evs.iter().any(|e| matches!(e, VoiceEvent::Error(_))));
        assert!(!evs.iter().any(|e| matches!(e, VoiceEvent::Final { .. })));
    }

    #[test]
    fn voice_stop_resets_session_and_blocks_until_ack() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 4;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 1;
        }
        vc.reset_session();
        let new_sess = vc.gate.lock().unwrap().session;
        assert!(new_sess > 1);
        assert!(vc.gate.lock().unwrap().awaiting_session_reset);
        // Final arriving BEFORE session_reset ack must be dropped.
        let line = format!(
            r#"{{"v":2,"kind":"final","generation":4,"session":{},"utt":1,"seq":2,"text":"保存","speaker":"pass","source":"qwen-0.6b"}}"#,
            new_sess
        );
        vc.handle_protocol_line(4, &line);
        assert!(!events.lock().unwrap().iter().any(|e| matches!(e, VoiceEvent::Final { .. })));
        // After session_reset ack, subsequent finals are accepted again.
        let ack = format!(r#"{{"v":2,"kind":"session_reset","generation":4,"session":{}}}"#, new_sess);
        vc.handle_protocol_line(4, &ack);
        assert!(!vc.gate.lock().unwrap().awaiting_session_reset);
        vc.handle_protocol_line(4, &line);
        assert_eq!(
            events.lock().unwrap().iter().filter(|e| matches!(e, VoiceEvent::Final { .. })).count(),
            1
        );
    }

    #[test]
    fn voice_mute_timeout_kills_hung_generation() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 5;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 2;
        }
        vc.set_listening(false);
        assert_eq!(vc.mic_state(), MicState::Closing);
        assert_eq!(vc.gate.lock().unwrap().session, 0);
        // Wait past the 2s watchdog and confirm state transitions cleanly to Closed/Unloaded.
        thread::sleep(Duration::from_millis(2200));
        assert_eq!(vc.mic_state(), MicState::Closed);
    }

    #[test]
    fn voice_listen_while_loading_does_not_deadlock() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.model_state = ModelState::Loading;
            g.mic_state = MicState::Closed;
        }
        // Previously deadlocked by calling emit_state() while holding gate lock.
        vc.set_listening(true);
        assert!(vc.gate.lock().unwrap().desired_listening);
    }

    #[test]
    fn voice_stale_mic_closed_cannot_clobber_new_session() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 2;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 5;
        }
        // Delayed close from old session 4 must NOT flip session 5 back to Closed.
        vc.handle_protocol_line(
            2,
            r#"{"v":2,"kind":"mic","generation":2,"session":4,"state":"closed"}"#,
        );
        assert_eq!(vc.mic_state(), MicState::Listening);
        assert_eq!(vc.gate.lock().unwrap().session, 5);
    }

    #[test]
    fn voice_failed_switch_does_not_persist_profile() {
        let dir = std::env::temp_dir().join(format!("dp_vsw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let cb: Arc<dyn Fn(VoiceEvent) + Send + Sync> = Arc::new(move |ev| events.lock().unwrap().push(ev));
        let vc = VoiceController::new(dir.clone(), dir.clone(), cb, Arc::new(|| 0));
        vc.config().save_atomic(&dir).unwrap();
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 1;
            g.profile = "qwen-0.6b".into();
            g.pending_profile = Some("qwen-1.7b".into());
            g.model_state = ModelState::Loading;
        }
        vc.handle_protocol_line(
            1,
            r#"{"v":2,"kind":"error","generation":1,"reason":"gpu_oom","state":"error","message":"oom"}"#,
        );
        let reloaded = VoiceConfig::load(&dir).unwrap();
        assert_eq!(reloaded.profile, "qwen-0.6b");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_mic_closing_does_not_disarm_watchdog() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 5;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 2;
        }
        vc.set_listening(false);
        assert_eq!(vc.mic_state(), MicState::Closing);
        // Worker reporting closing timeout must NOT flip mic_state to Closed early.
        vc.handle_protocol_line(
            5,
            r#"{"v":2,"kind":"mic","generation":5,"session":2,"state":"closing","reason":"mic_close_timeout"}"#,
        );
        assert_eq!(vc.mic_state(), MicState::Closing);
        vc.handle_protocol_line(
            5,
            r#"{"v":2,"kind":"error","generation":5,"session":2,"reason":"mic_close_timeout","message":"timeout"}"#,
        );
        assert_eq!(vc.mic_state(), MicState::Closing);
        // After 2s watchdog expires, stuck generation is terminated and state transitions to Closed.
        thread::sleep(Duration::from_millis(2200));
        assert_eq!(vc.mic_state(), MicState::Closed);
    }

    #[test]
    fn voice_tts_config_validation() {
        let ok = VoiceConfig::parse_and_validate(
            r#"{"schema":1,"tts":{"enabled":true,"backend":"sapi","mode":"short_feedback","rate":-2,"volume":80,"allow_while_listening":false}}"#,
        )
        .unwrap();
        assert!(ok.tts.enabled);
        assert_eq!(ok.tts.backend, "sapi");
        assert_eq!(ok.tts.mode, "short_feedback");
        assert_eq!(ok.tts.rate, -2);
        assert_eq!(ok.tts.volume, 80);
        assert!(!ok.tts.allow_while_listening);

        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"backend":"powershell"}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"mode":"auto_all"}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"rate":11}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"rate":-11}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"volume":101}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"volume":-1}}"#).is_err());
        assert!(VoiceConfig::parse_and_validate(r#"{"schema":1,"tts":{"unknown":true}}"#).is_err());
    }

    #[test]
    fn voice_forbids_reopen_while_mic_closing() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 2;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Closing;
            g.desired_listening = false;
            g.session = 0;
        }
        vc.set_listening(true);
        assert_eq!(vc.mic_state(), MicState::Closing);
        assert!(!vc.gate.lock().unwrap().desired_listening);
        vc.toggle();
        assert_eq!(vc.mic_state(), MicState::Closing);
        assert!(!vc.gate.lock().unwrap().desired_listening);
        assert!(events.lock().unwrap().iter().any(|e| matches!(e, VoiceEvent::Error(_))));
    }

    #[test]
    fn voice_final_parses_realtime_timings() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 7;
            g.model_state = ModelState::Ready;
            g.mic_state = MicState::Listening;
            g.desired_listening = true;
            g.session = 3;
        }
        let now_qpc = crate::win32::qpc_ms();
        let line = format!(
            r#"{{"v":2,"kind":"final","generation":7,"session":3,"utt":9,"seq":2,"text":"保存","speaker":"pass","source":"qwen-1.7b","timings":{{"capture_qpc_ms":{:.2},"endpoint_qpc_ms":{:.2},"emit_qpc_ms":{:.2},"vad_silence_cfg_ms":384,"vad_compute_ms":1.5,"vad_ms":1.5,"vad_endpoint_wait_estimated_ms":390.0,"denoise_ms":2.0,"speaker_ms":12.3,"queue_ms":0.4,"infer_ms":420.0,"ipc_ms":4.2,"worker_total_ms":436.9}}}}"#,
            now_qpc - 500.0,
            now_qpc - 442.0,
            now_qpc - 5.0
        );
        vc.handle_protocol_line(7, &line);
        let evs = events.lock().unwrap();
        let ticket = evs
            .iter()
            .find_map(|e| match e {
                VoiceEvent::Final { ticket, .. } => Some(ticket.clone()),
                _ => None,
            })
            .expect("expected final ticket");
        let tm = ticket.timings.expect("expected parsed timings");
        assert!((tm.vad_silence_cfg_ms - 384.0).abs() < 0.01);
        assert!((tm.vad_compute_ms - 1.5).abs() < 0.01);
        assert!((tm.vad_endpoint_wait_estimated_ms - 390.0).abs() < 0.01);
        assert!((tm.speaker_ms - 12.3).abs() < 0.01);
        assert!((tm.infer_ms - 420.0).abs() < 0.01);
        assert!(tm.rust_ipc_ms >= 3.0 && tm.rust_ipc_ms < 2000.0);
        // Include the 58 ms callback-to-endpoint gap once, not just the 1.5 ms compute time.
        let expected_est = 390.0 + 500.0 + tm.rust_ipc_ms - 5.0;
        assert!((tm.after_speech_estimated_ms - expected_est).abs() < 0.1);
    }

    #[test]
    fn voice_old_close_ack_cannot_release_newer_mute_or_reopen() {
        let _pause = crate::input::isolated_pause_state();
        let vc = mk_controller(Arc::new(Mutex::new(Vec::new())));
        vc.force_test_mic_state(1, 3, ModelState::Ready, MicState::Listening, true);
        let (tx, rx) = std::sync::mpsc::channel();
        vc.attach_mock_worker_for_test(Arc::new(move |_, cmd| tx.send(cmd).unwrap()));
        let intent = vc.current_user_intent_epoch();
        assert!(vc.set_listening_if_epoch(false, intent));
        assert!(!vc.set_listening_if_epoch(true, intent));
        vc.set_listening(false);
        assert_eq!(rx.try_iter().filter(|m| m.get("enabled").unwrap().as_bool() == Some(false)).count(), 2);
        vc.handle_protocol_line(1, r#"{"v":2,"kind":"mic","generation":1,"session":3,"state":"closed","listen_epoch":1}"#);
        assert_eq!(vc.mic_state(), MicState::Closing);
        vc.handle_protocol_line(1, r#"{"v":2,"kind":"mic","generation":1,"session":0,"state":"closed","listen_epoch":2}"#);
        assert_eq!(vc.mic_state(), MicState::Closed);
        vc.shutdown();
    }

    #[test]
    fn voice_stale_open_after_close_barrier_keeps_mic_closed() {
        let _pause = crate::input::isolated_pause_state();
        for during_tts in [false, true] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let vc = mk_controller(Arc::clone(&events));
            let (tx, rx) = std::sync::mpsc::channel();
            let callbacks = Arc::new(AtomicU64::new(0));
            let cb = Arc::clone(&callbacks);
            let weak = Arc::downgrade(&vc);
            vc.attach_mock_worker_for_test(Arc::new(move |gen, msg| {
                let enabled = msg.get("enabled").unwrap().as_bool().unwrap();
                let le = msg.get("listen_epoch").unwrap().as_i64().unwrap();
                let sess = msg.get("session").unwrap().as_i64().unwrap();
                tx.send((enabled, le)).unwrap();
                if enabled {
                    cb.fetch_add(1, Ordering::SeqCst);
                } else {
                    let ack = format!(r#"{{"v":2,"kind":"mic","generation":{gen},"session":{sess},"listen_epoch":{le},"state":"closed"}}"#);
                    weak.upgrade().unwrap().handle_protocol_line(gen, &ack);
                }
            }));
            vc.force_test_mic_state(1, 0, ModelState::Ready, MicState::Closed, true);
            let (entered, wait_enter) = std::sync::mpsc::sync_channel(1);
            let (release, wait_release) = std::sync::mpsc::sync_channel(1);
            let limit = Duration::from_secs(2);
            *vc.test_before_open_send_hook.lock().unwrap() = Some(Box::new(move |le| {
                entered.send(le).unwrap();
                wait_release.recv_timeout(limit).expect("open barrier timed out");
            }));
            let opener = Arc::clone(&vc);
            let job = thread::spawn(move || opener.send_open_mic_if_desired());
            let old_le = wait_enter.recv_timeout(limit).expect("open did not reach send");
            if during_tts {
                let plan = vc.acquire_tts_playback_permit(true, limit).unwrap().unwrap();
                assert!(plan.waited_closed && plan.should_resume);
            } else {
                vc.set_listening(false);
            }
            release.send(()).unwrap();
            job.join().unwrap();
            assert_eq!(rx.try_iter().collect::<Vec<_>>(), [(false, old_le as i64 + 1)]);
            assert_eq!(callbacks.load(Ordering::SeqCst), 0);
            assert_eq!(vc.mic_state(), MicState::Closed);
            assert!(!vc.wants_or_is_listening());
            assert!(matches!(events.lock().unwrap().last(),
                Some(VoiceEvent::State { active: false, mic_state: MicState::Closed, .. })));
            if during_tts {
                vc.release_tts_playback_permit(Duration::ZERO);
            }
            vc.shutdown();
        }
    }

    #[test]
    fn voice_switch_while_loading_ignores_stale_init_ready_and_persists_target() {
        let dir = std::env::temp_dir().join(format!("dp_vsw_race_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let cb: Arc<dyn Fn(VoiceEvent) + Send + Sync> = Arc::new(move |ev| events.lock().unwrap().push(ev));
        let vc = VoiceController::new(dir.clone(), dir.clone(), cb, Arc::new(|| 0));
        {
            let mut cfg = vc.config.lock().unwrap();
            cfg.profile = "qwen-1.7b".into();
            cfg.save_atomic(&dir).unwrap();
        }
        {
            let mut g = vc.gate.lock().unwrap();
            g.generation = 1;
            g.profile = "qwen-0.6b".into();
            g.pending_profile = Some("qwen-0.6b".into());
            g.model_state = ModelState::Loading;
        }
        // Stale init ready(qwen-1.7b) arrives first: must NOT consume pending_profile or save 1.7b.
        vc.handle_protocol_line(
            1,
            r#"{"v":2,"kind":"ready","generation":1,"request_id":1,"profile":"qwen-1.7b","device":"cuda:0","mic":"closed","load_count":1}"#,
        );
        assert_eq!(vc.model_state(), ModelState::Loading);
        assert_eq!(vc.active_profile(), "qwen-0.6b");
        assert_eq!(VoiceConfig::load(&dir).unwrap().profile, "qwen-1.7b");

        // Target switch_model ready(qwen-0.6b) arrives: must transition to Ready and persist qwen-0.6b.
        vc.handle_protocol_line(
            1,
            r#"{"v":2,"kind":"ready","generation":1,"request_id":2,"profile":"qwen-0.6b","device":"cuda:0","mic":"closed","load_count":2}"#,
        );
        assert_eq!(vc.model_state(), ModelState::Ready);
        assert_eq!(vc.active_profile(), "qwen-0.6b");
        assert_eq!(VoiceConfig::load(&dir).unwrap().profile, "qwen-0.6b");
        vc.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_cloud_asr_config_and_final_source_accepted() {
        let cfg = VoiceConfig::parse_and_validate(
            r#"{"schema":1,"profile":"qwen-0.6b","cloud_asr":{"enabled":true,"mode":"auto","provider":"modelbest","api_key":"sk-test","gpu_util_threshold":70,"vram_util_threshold":80,"cpu_util_threshold":75,"local_slow_ms":1200,"timeout_sec":8,"fallback_local":true}}"#,
        )
        .expect("cloud_asr config should parse");
        assert!(cfg.cloud_asr.enabled);
        assert_eq!(cfg.cloud_asr.mode, "auto");
        assert_eq!(cfg.cloud_asr.provider, "modelbest");

        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        vc.force_test_mic_state(2, 1, ModelState::Ready, MicState::Listening, true);
        vc.handle_protocol_line(
            2,
            r#"{"v":2,"kind":"final","generation":2,"session":1,"utt":1,"seq":1,"text":"开大招","speaker":"pass","source":"MiniCPM-o-5.5(gpu=88%)"}"#,
        );
        let got = events.lock().unwrap().iter().any(|e| matches!(e, VoiceEvent::Final { text, .. } if text == "开大招"));
        assert!(got, "cloud ASR final event must be accepted");
        vc.shutdown();
    }

    #[test]
    fn voice_sensevoice_profile_and_speech_start_accepted() {
        let cfg = VoiceConfig::parse_and_validate(
            r#"{"schema":1,"profile":"sensevoice","device":"cpu","vad":{"threshold":0.5,"preroll_ms":320,"silence_ms":288,"tail_ms":64}}"#,
        )
        .expect("sensevoice cpu config should parse");
        assert_eq!(cfg.profile, "sensevoice");
        assert_eq!(cfg.device, "cpu");
        assert_eq!(cfg.vad.silence_ms, 288);
        assert_eq!(cfg.vad.tail_ms, 64);

        let events = Arc::new(Mutex::new(Vec::new()));
        let vc = mk_controller(Arc::clone(&events));
        vc.force_test_mic_state(2, 1, ModelState::Ready, MicState::Listening, true);
        vc.handle_protocol_line(
            2,
            r#"{"v":2,"kind":"speech_start","generation":2,"session":1,"utt":1}"#,
        );
        vc.handle_protocol_line(
            2,
            r#"{"v":2,"kind":"final","generation":2,"session":1,"utt":1,"seq":2,"text":"打开记事本","speaker":"pass","source":"sensevoice"}"#,
        );
        let evs = events.lock().unwrap();
        assert!(evs.iter().any(|e| matches!(e, VoiceEvent::SpeechStart)), "speech_start must emit VoiceEvent::SpeechStart");
        assert!(evs.iter().any(|e| matches!(e, VoiceEvent::Final { text, ticket } if text == "打开记事本" && ticket.source == "sensevoice")), "sensevoice final must be accepted");
        vc.shutdown();
    }
}
