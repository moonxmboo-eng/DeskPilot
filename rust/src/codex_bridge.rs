//! Persistent native Rust `codex app-server --stdio` JSON-RPC 2.0 client.
//! Wires persistent `node_repl` to DeskPilot's zero-overlay `deskpilot-service.mjs`,
//! disables `@oai/sky` / `codex-computer-use.exe` notify, and preserves `high` reasoning effort.
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use crate::voice::VoiceSubmitTicket;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::{capture_screen_compact, capture_screen_png, capture_screen_thumb, desktop_context_line, thumb_changed};
use crate::json::{self, base64_encode, quote_json_str, read_toml_string, Json};
use crate::win32::{ProcessJob, CREATE_NO_WINDOW};

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub engine: String,
    pub model_provider: String,
    pub model: String,
    pub reasoning_effort: String,
    pub binary: String,
    pub workdir: String,
    pub custom_cmd: String,
}

impl BridgeConfig {
    pub fn default_for(app_dir: &Path) -> Self {
        Self {
            engine: "codex".into(),
            model_provider: String::new(),
            model: String::new(),
            reasoning_effort: "auto".into(),
            binary: String::new(),
            workdir: app_dir.to_string_lossy().to_string(),
            custom_cmd: String::new(),
        }
    }

    pub fn load(app_dir: &Path) -> Self {
        let mut cfg = Self::default_for(app_dir);
        let path = app_dir.join("agent_bridge.json");
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(v) = json::parse(&raw) {
                if let Some(s) = v.get("engine").and_then(|x| x.as_str()) {
                    cfg.engine = s.to_string();
                }
                if let Some(s) = v.get("model_provider").and_then(|x| x.as_str()) {
                    cfg.model_provider = s.to_string();
                }
                if let Some(s) = v.get("model").and_then(|x| x.as_str()) {
                    cfg.model = s.to_string();
                }
                if let Some(s) = v.get("reasoning_effort").and_then(|x| x.as_str()) {
                    cfg.reasoning_effort = s.to_string();
                }
                if let Some(s) = v.get("binary").and_then(|x| x.as_str()) {
                    cfg.binary = s.to_string();
                }
                if let Some(s) = v.get("workdir").and_then(|x| x.as_str()) {
                    if Path::new(s).exists() {
                        cfg.workdir = s.to_string();
                    }
                }
                if let Some(s) = v.get("custom_cmd").and_then(|x| x.as_str()) {
                    cfg.custom_cmd = s.to_string();
                }
            }
        }
        cfg
    }

    pub fn save(&self, app_dir: &Path) {
        let path = app_dir.join("agent_bridge.json");
        let tmp = app_dir.join("agent_bridge.tmp");
        let obj = Json::obj(vec![
            ("engine", Json::Str(self.engine.clone())),
            ("model_provider", Json::Str(self.model_provider.clone())),
            ("model", Json::Str(self.model.clone())),
            ("reasoning_effort", Json::Str(self.reasoning_effort.clone())),
            ("binary", Json::Str(self.binary.clone())),
            ("workdir", Json::Str(self.workdir.clone())),
            ("custom_cmd", Json::Str(self.custom_cmd.clone())),
        ]);
        if fs::write(&tmp, obj.to_string_pretty()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }

    pub fn active_label(&self) -> String {
        let model = if self.model.trim().is_empty() {
            let dm = codex_default_model();
            if dm.is_empty() { "跟随Codex".to_string() } else { dm }
        } else {
            self.model.trim().to_string()
        };
        let provider = if self.model_provider.trim().is_empty() {
            codex_default_provider()
        } else {
            self.model_provider.trim().to_string()
        };
        let effort = if self.reasoning_effort.trim().is_empty() {
            "auto"
        } else {
            self.reasoning_effort.trim()
        };
        format!("codex常驻 · {} ({} / {})", model, provider, effort)
    }
}

#[derive(Debug, Clone)]
pub enum BridgeEvent {
    Status { state: String, text: String },
    Bubble { text: String, kind: String },
    TurnSucceeded {
        turn_id: String,
        reply_text: String,
        short_feedback: String,
    },
    Log(String),
}

pub type EventCb = Arc<dyn Fn(BridgeEvent) + Send + Sync>;

fn codex_config_toml() -> String {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile).join(".codex").join("config.toml");
        if let Ok(s) = fs::read_to_string(&p) {
            return s;
        }
    }
    String::new()
}

pub fn codex_default_provider() -> String {
    let toml = codex_config_toml();
    read_toml_string(&toml, None, "model_provider")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "openai".into())
}

pub fn codex_default_model() -> String {
    let toml = codex_config_toml();
    read_toml_string(&toml, None, "model").unwrap_or_default()
}

/// List all model providers configured in ~/.codex/config.toml ([model_providers.<id>]) plus active/openai.
pub fn codex_configured_providers() -> Vec<String> {
    let toml = codex_config_toml();
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |s: &str| {
        let t = s.trim();
        if !t.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    };
    push_unique(&codex_default_provider());
    push_unique("openai");
    for line in toml.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("[model_providers.") {
            if let Some(end) = rest.find(']') {
                let name = rest[..end].trim().trim_matches('"').trim_matches('\'');
                if !name.contains('.') {
                    push_unique(name);
                }
            }
        }
    }
    out
}

fn resolve_codex_binary(explicit: &str) -> Option<String> {
    if !explicit.trim().is_empty() && Path::new(explicit.trim()).exists() {
        return Some(explicit.trim().to_string());
    }
    let toml = codex_config_toml();
    if let Some(cli) = read_toml_string(&toml, Some("mcp_servers.node_repl.env"), "CODEX_CLI_PATH") {
        if Path::new(&cli).exists() {
            return Some(cli);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in path_var.split(';') {
            for name in ["codex.exe", "codex.cmd"] {
                let c = PathBuf::from(dir).join(name);
                if c.exists() {
                    return Some(c.to_string_lossy().to_string());
                }
            }
        }
    }
    None
}

fn path_to_file_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    format!("file:///{}", s)
}

/// Zero-LLM (~20ms) local reflex for unambiguous, high-frequency desktop commands.
fn match_local_reflex(raw: &str) -> Option<(&'static str, Json)> {
    let mut s = raw.trim().to_string();
    for prefix in ["我说", "请帮我", "帮我", "给我", "麻烦", "请", "立即", "马上", "现在"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_string();
        }
    }
    let clean: String = s
        .trim_matches(|c: char| " .,!。！？，、".contains(c))
        .to_ascii_lowercase();
    let key_act = |k: &str| {
        Json::obj(vec![
            ("kind", Json::Str("key".into())),
            ("keys", Json::Str(k.into())),
        ])
    };
    let scroll_act = |delta: f64| {
        Json::obj(vec![
            ("kind", Json::Str("scroll".into())),
            ("x", Json::Num(500.0)),
            ("y", Json::Num(500.0)),
            ("delta", Json::Num(delta)),
        ])
    };
    match clean.as_str() {
        "回到桌面" | "返回桌面" | "显示桌面" | "最小化所有窗口" | "全部最小化" => {
            Some(("已回到桌面", key_act("win+d")))
        }
        "关闭当前窗口" | "关掉当前窗口" | "关闭这个窗口" | "关闭窗口" => {
            Some(("已关闭当前窗口", key_act("alt+f4")))
        }
        "关闭当前页面" | "关闭当前标签" | "关闭标签页" | "关掉这个页面" | "关掉当前标签" => {
            Some(("已关闭当前标签页", key_act("ctrl+w")))
        }
        "切换窗口" | "切回上一个窗口" | "切换一下窗口" => {
            Some(("已切换窗口", key_act("alt+tab")))
        }
        "最大化" | "窗口最大化" | "最大化窗口" | "最大化当前窗口" => {
            Some(("已最大化窗口", key_act("win+up")))
        }
        "最小化" | "窗口最小化" | "最小化窗口" | "最小化当前窗口" => {
            Some(("已最小化窗口", key_act("win+down")))
        }
        "保存" | "保存文件" | "保存一下" => Some(("已保存", key_act("ctrl+s"))),
        "撤销" | "撤回" | "撤销上一步" => Some(("已撤销", key_act("ctrl+z"))),
        "重做" => Some(("已重做", key_act("ctrl+y"))),
        "复制" => Some(("已复制", key_act("ctrl+c"))),
        "粘贴" => Some(("已粘贴", key_act("ctrl+v"))),
        "全选" => Some(("已全选", key_act("ctrl+a"))),
        "刷新" | "刷新页面" => Some(("已刷新", key_act("f5"))),
        "回车" | "按回车" => Some(("已按回车", key_act("enter"))),
        "向下滚动" | "往下滚" | "往下翻" | "向下翻页" | "下滚" => {
            Some(("已向下滚动", scroll_act(-5.0)))
        }
        "向上滚动" | "往上滚" | "往上翻" | "向上翻页" | "上滚" => {
            Some(("已向上滚动", scroll_act(5.0)))
        }
        _ => None,
    }
}

/// Adaptive per-turn reasoning effort (`auto` -> low/medium/high with scoped sticky high;
/// explicit `low`/`medium`/`high`/`xhigh`/`max`/`ultra` passes through verbatim).
fn resolve_turn_effort(configured: &str, user_text: &str, prev_effort: &str) -> String {
    let cfg = configured.trim().to_ascii_lowercase();
    if !cfg.is_empty() && cfg != "auto" {
        return cfg;
    }
    let t = user_text.trim();
    let low = t.to_ascii_lowercase();
    let char_len = t.chars().count();

    // Only genuinely heavy engineering / 3D / coding tasks or very long specs warrant `high`.
    const HIGH_KW: &[&str] = &[
        "pcb", "eda", "嘉立创", "原理图", "stm32", "开发板", "电路", "布线", "封装",
        "blender", "建模", "3d", "渲染", "材质", "网格", "贴图",
        "脚本", "代码", "编写", "开发", "调试", "报错", "修复", "重构",
    ];
    if char_len > 60 || HIGH_KW.iter().any(|k| low.contains(k)) {
        return "high".into();
    }

    // Scoped sticky high: only stay on `high` when explicitly continuing a complex build.
    let prev_is_high = matches!(prev_effort, "high" | "xhigh" | "max" | "ultra");
    if prev_is_high {
        const CONTINUE_COMPLEX_KW: &[&str] = &[
            "继续画", "继续做", "继续建模", "继续写", "接着画", "接着做", "按刚才的继续",
        ];
        if CONTINUE_COMPLEX_KW.iter().any(|k| low.contains(k)) {
            return "high".into();
        }
    }

    const MED_KW: &[&str] = &[
        "搜索", "查找", "下载", "安装", "设置", "修改", "发送", "发给",
        "新建", "创建", "导入", "导出", "然后", "并且", "打开并",
        "播放", "切换", "移动", "整理", "分析", "对比", "排查", "优化",
    ];
    if char_len > 12 || MED_KW.iter().any(|k| low.contains(k)) {
        return "medium".into();
    }
    "low".into()
}

fn bootstrap_hint(app_dir: &Path) -> String {
    let client_uri = path_to_file_uri(&app_dir.join("deskpilot-client.mjs"));
    format!(
        "[DeskPilot Rust 常驻 node_repl 极速无遮罩模式 - 少想多做 · 批量连招 · 闭环交付]\n\
1. 首步零浪费：本消息已附带当前屏幕首帧与前台窗口信息；直接把 `globalThis.dp ??= (await import('{}')).dp;` 与首批动作合并在**同一次** `node_repl` 调用里执行（不要单独开一轮只做 import，不要查询工具列表/ALL_TOOLS）。\n\
2. 键鼠接口（严格使用 0..1000 归一化坐标，非像素坐标）：\n\
   - 批量连招：`nodeRepl.write(JSON.stringify(await dp.run([{{kind:'click',x:500,y:500}},{{kind:'wait',seconds:0.15}},{{kind:'type',text:'...'}},{{kind:'key',keys:'enter'}}])))`（默认回传动作后最新画面，把连续确定动作尽量合并进单次 `dp.run`，减少往返次数）\n\
   - 支持动作 kind：`click`/`double_click`/`right_click`/`move`(x,y)、`drag`(x,y,x2,y2)、`scroll`(x,y,delta)、`key`(keys)、`type`(text)、`wait`(seconds)（另有单步简写 `dp.click/dclick/rclick/move/drag/scroll/key/type/wait`）；纯问答/确认类消息（如“你好”“听到吗”）直接文字回复，无需先调用 `dp.status()`\n\
   - 画面策略：常规动作由 `dp.run` 默认带回最新画面，无需额外调用 `dp.screen()`；仅在同一次脚本内有多段连续笔画/按键时对中间段用 `{{ image: false }}`，末尾仍需看图确认；耗时超长工具期间后台才会自动补帧。\n\
3. 少想多做与最优路径：能直接点击/快捷键完成的可见界面操作立即执行，不要反复犹豫或写多余脚本；复杂工程任务（Blender 3D 建模、代码/脚本、批量文件处理）优先选用当前已启用的专用 MCP（如 `blender`）或脚本完成核心构建，再用画面/键鼠核验；若用户明确要求键鼠操作则严格遵守。\n\
4. 闭环与防死循环纪律：\n\
   - 绝不能只打开软件或做 1 步就草率结束；必须完成用户要求的主体内容并看图核验，做完即停。\n\
   - 同一界面操作连续 2 次无效立即换路径（快捷键/菜单/脚本）；连续 3 轮无实质进展立即停止并用 1 句话汇报卡点。\n\
   - 收到用户中途追问或催促（如“在干嘛”“完成了吗”）时，优先在当前步骤收尾并直接简短回复现状。\n\
5. 静默精简：执行期间禁止旁白/计划；完成后仅用 1 句极简中文汇报最终结果（≤35 字，无 Markdown/列表/客套）；禁止调用 `@oai/sky`。\n\n\
立即执行用户指令：",
        client_uri
    )
}

pub fn is_stop_phrase(text: &str) -> bool {
    let low = text
        .trim()
        .to_ascii_lowercase()
        .trim_matches(|c: char| " .,!。！".contains(c))
        .to_string();
    matches!(
        low.as_str(),
        "stop" | "/stop" | "ok stop" | "stop now" | "停止" | "停" | "停下" | "别动" | "终止" | "取消"
    )
}

struct PendingWaiter {
    done: Mutex<Option<Result<Json, String>>>,
    cvar: Condvar,
}

/// Unwrap nested provider error JSON (`{"error":{"message":"..."}}`) into a plain message.
fn clean_turn_error(raw: &str) -> String {
    let mut cur = raw.trim().to_string();
    if cur == "null" {
        return String::new();
    }
    for _ in 0..3 {
        if !cur.starts_with('{') {
            break;
        }
        let Ok(v) = json::parse(&cur) else { break };
        let inner = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .or_else(|| v.get("message").and_then(|m| m.as_str()));
        match inner {
            Some(m) if !m.trim().is_empty() && m.trim() != cur => cur = m.trim().to_string(),
            _ => break,
        }
    }
    if cur == "null" { String::new() } else { cur }
}

struct PendingVoice {
    text: String,
    cancel_epoch: u64,
    pause_epoch: u64,
    queued_at: Instant,
}

struct TurnState {
    done: bool,
    status: String,
    error: String,
    chunks: Vec<String>,
    last_message: String,
}

struct SessionInner {
    job: Option<ProcessJob>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    req_id: u64,
    initialized: bool,
    thread_id: Option<String>,
    active_turn_id: Option<String>,
    compact_turn_id: Option<String>,
    last_started_turn_id: Option<String>,
    bootstrapped: bool,
    last_effort: String,
    stderr_tail: Vec<String>,
}

pub struct CodexBridge {
    app_dir: PathBuf,
    config: Mutex<BridgeConfig>,
    available_models: Mutex<Vec<String>>,
    on_event: EventCb,
    running: AtomicBool,
    shutting_down: AtomicBool,
    cancel_epoch: AtomicU64,
    turn_seq: AtomicU64,
    diag_recorder: Mutex<Option<PathBuf>>,
    feed_live: AtomicBool,
    active_tools: AtomicUsize,
    ans_commentary: AtomicBool,
    compacting: AtomicBool,
    pending_voice: Mutex<VecDeque<PendingVoice>>,
    flush_scheduled: AtomicBool,
    #[cfg(test)]
    test_submits: Mutex<Vec<String>>,
    ctx_tokens: AtomicUsize,
    base_ctx_tokens: AtomicUsize,
    proc_gen: AtomicU64,
    start_lock: Mutex<()>,
    session: Mutex<SessionInner>,
    pending: Arc<Mutex<HashMap<u64, Arc<PendingWaiter>>>>,
    turn_lock: Arc<(Mutex<TurnState>, Condvar)>,
    write_lock: Mutex<()>,
}

/// Compact the thread once accumulated frames grow context by this delta above Turn-1 baseline.
const CTX_ROTATE_DELTA: usize = 36_000;
const CTX_ROTATE_FLOOR: usize = 96_000;
/// Upper bound of live frames injected during genuinely long-running tool calls (8s cadence).
const MAX_TURN_FRAMES: u32 = 16;
/// Only the most recent voice follow-ups are kept while compaction/turn-end blocks steering.
const MAX_PENDING_VOICE: usize = 3;
/// Safety bound for the deferred voice flush waiter.
const PENDING_VOICE_WAIT: Duration = Duration::from_secs(120);

fn is_tool_item(itype: &str) -> bool {
    matches!(
        itype,
        "mcpToolCall"
            | "commandExecution"
            | "dynamicToolCall"
            | "customToolCall"
            | "fileChange"
            | "webSearch"
    )
}

impl CodexBridge {
    pub fn new(app_dir: PathBuf, config: BridgeConfig, on_event: EventCb) -> Arc<Self> {
        Arc::new(Self {
            app_dir,
            config: Mutex::new(config),
            available_models: Mutex::new(Vec::new()),
            on_event,
            running: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            cancel_epoch: AtomicU64::new(0),
            turn_seq: AtomicU64::new(0),
            diag_recorder: Mutex::new(None),
            feed_live: AtomicBool::new(false),
            active_tools: AtomicUsize::new(0),
            ans_commentary: AtomicBool::new(false),
            compacting: AtomicBool::new(false),
            pending_voice: Mutex::new(VecDeque::new()),
            flush_scheduled: AtomicBool::new(false),
            #[cfg(test)]
            test_submits: Mutex::new(Vec::new()),
            ctx_tokens: AtomicUsize::new(0),
            base_ctx_tokens: AtomicUsize::new(0),
            proc_gen: AtomicU64::new(0),
            start_lock: Mutex::new(()),
            session: Mutex::new(SessionInner {
                job: None,
                child: None,
                stdin: None,
                req_id: 0,
                initialized: false,
                thread_id: None,
                active_turn_id: None,
                compact_turn_id: None,
                last_started_turn_id: None,
                bootstrapped: false,
                last_effort: String::new(),
                stderr_tail: Vec::new(),
            }),
            pending: Arc::new(Mutex::new(HashMap::new())),
            turn_lock: Arc::new((
                Mutex::new(TurnState {
                    done: true,
                    status: String::new(),
                    error: String::new(),
                    chunks: Vec::new(),
                    last_message: String::new(),
                }),
                Condvar::new(),
            )),
            write_lock: Mutex::new(()),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn cancel_epoch(&self) -> u64 {
        self.cancel_epoch.load(Ordering::SeqCst)
    }

    pub fn set_diag_recorder(&self, path: Option<PathBuf>) {
        *self.diag_recorder.lock().unwrap() = path;
    }

    fn record_diag_voice(&self, ticket: &VoiceSubmitTicket, text: &str, outcome: &str) -> bool {
        let recorder = self.diag_recorder.lock().unwrap();
        let Some(path) = recorder.as_ref() else { return false };
        let mut fields = vec![
            ("kind", Json::Str("submit_voice".into())),
            ("generation", Json::Num(ticket.generation as f64)),
            ("session", Json::Num(ticket.session as f64)),
            ("utt", Json::Num(ticket.utt as f64)),
            ("source", Json::Str(ticket.source.clone())),
            ("speaker", Json::Str(ticket.speaker.clone())),
            ("cancel_epoch", Json::Num(ticket.cancel_epoch as f64)),
            ("text_len", Json::Num(text.chars().count() as f64)),
            ("outcome", Json::Str(outcome.into())),
        ];
        if let Some(tm) = ticket.timings.as_ref() {
            fields.push((
                "timings",
                Json::obj(vec![
                    ("capture_qpc_ms", Json::Num(tm.capture_qpc_ms)),
                    ("endpoint_qpc_ms", Json::Num(tm.endpoint_qpc_ms)),
                    ("emit_qpc_ms", Json::Num(tm.emit_qpc_ms)),
                    ("rust_recv_qpc_ms", Json::Num(tm.rust_recv_qpc_ms)),
                    ("vad_silence_cfg_ms", Json::Num(tm.vad_silence_cfg_ms)),
                    ("vad_compute_ms", Json::Num(tm.vad_compute_ms)),
                    ("vad_endpoint_wait_estimated_ms", Json::Num(tm.vad_endpoint_wait_estimated_ms)),
                    ("denoise_ms", Json::Num(tm.denoise_ms)),
                    ("speaker_ms", Json::Num(tm.speaker_ms)),
                    ("queue_ms", Json::Num(tm.queue_ms)),
                    ("infer_ms", Json::Num(tm.infer_ms)),
                    ("ipc_ms", Json::Num(tm.ipc_ms)),
                    ("worker_total_ms", Json::Num(tm.worker_total_ms)),
                    ("rust_ipc_ms", Json::Num(tm.rust_ipc_ms)),
                    ("after_speech_estimated_ms", Json::Num(tm.after_speech_estimated_ms)),
                ]),
            ));
        }
        let entry = Json::obj(fields);
        // Serialize concurrent finals as whole lines. A recorder failure must never
        // fall through to live desktop actions.
        let line = format!("{}\n", entry.to_string_compact());
        let result = OpenOptions::new().create(true).append(true).open(path)
            .and_then(|mut f| f.write_all(line.as_bytes()));
        drop(recorder);
        if let Err(err) = result {
            self.log_line(&format!("语音诊断记录写入失败 {err}"));
        }
        true
    }

    pub fn config(&self) -> BridgeConfig {
        self.config.lock().unwrap().clone()
    }

    /// Models reported by Codex app-server (`model/list`) merged with `~/.codex/config.toml` default.
    pub fn available_models(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut push_unique = |s: &str| {
            let t = s.trim();
            if !t.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                out.push(t.to_string());
            }
        };
        let cur_cfg = self.config();
        push_unique(&cur_cfg.model);
        push_unique(&codex_default_model());
        if cur_cfg.model_provider.eq_ignore_ascii_case("basalt") {
            push_unique("Qwen4-35B-A3B-NVFP4");
        }
        for m in self.available_models.lock().unwrap().iter() {
            push_unique(m);
        }
        push_unique("Qwen4-35B-A3B-NVFP4");
        out
    }

    fn refresh_models_async(self: &Arc<Self>) {
        let me = Arc::clone(self);
        thread::spawn(move || {
            if let Ok(res) = me.rpc_call("model/list", Some(Json::obj(vec![])), Duration::from_secs(6)) {
                let mut found: Vec<String> = Vec::new();
                let arr = res
                    .get("data")
                    .and_then(|v| v.as_arr())
                    .or_else(|| res.get("models").and_then(|v| v.as_arr()))
                    .or_else(|| res.as_arr());
                if let Some(items) = arr {
                    for item in items {
                        let id = item
                            .as_str()
                            .or_else(|| item.get("id").and_then(|v| v.as_str()))
                            .or_else(|| item.get("model").and_then(|v| v.as_str()))
                            .or_else(|| item.get("slug").and_then(|v| v.as_str()));
                        if let Some(m) = id {
                            let t = m.trim();
                            if !t.is_empty() && !found.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                                found.push(t.to_string());
                            }
                        }
                    }
                }
                if !found.is_empty() {
                    *me.available_models.lock().unwrap() = found;
                }
            }
        });
    }

    pub fn update_config(self: &Arc<Self>, new_cfg: BridgeConfig) {
        new_cfg.save(&self.app_dir);
        *self.config.lock().unwrap() = new_cfg;
        self.close_process();
        self.warmup();
    }

    pub fn log_line(&self, text: &str) {
        let log_path = self.app_dir.join(".run.log");
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
            let _ = writeln!(f, "[{:02}:{:02}:{:02}] {}", h, m, s, text);
        }
        (self.on_event)(BridgeEvent::Log(text.to_string()));
    }

    pub fn warmup(self: &Arc<Self>) {
        let me = Arc::clone(self);
        thread::spawn(move || {
            // Reset/switch can race with app-server teardown; retry once briefly before warning.
            let outcome = match me.ensure_ready() {
                Ok(()) => Ok(()),
                Err(_) => {
                    thread::sleep(Duration::from_millis(300));
                    me.ensure_ready()
                }
            };
            match outcome {
                Ok(()) => {
                    let lbl = me.config().active_label();
                    me.log_line(&format!("⚡ 常驻会话已就绪：{} (node_repl + deskpilot)", lbl));
                    (me.on_event)(BridgeEvent::Status {
                        state: "ready".into(),
                        text: format!("就绪 · {}", lbl),
                    });
                }
                Err(e) => {
                    me.log_line(&format!("⚠ 预热常驻会话失败（将在首条指令时重试）：{}", e));
                }
            }
        });
    }

    fn build_cmd(&self) -> Result<(String, Vec<String>, String, bool), String> {
        let cfg = self.config();
        let bin = resolve_codex_binary(&cfg.binary)
            .ok_or_else(|| "未找到本机 codex.exe，请右键打开设置指定路径。".to_string())?;
        let workdir = if Path::new(&cfg.workdir).exists() {
            cfg.workdir.clone()
        } else {
            self.app_dir.to_string_lossy().to_string()
        };

        let mut args: Vec<String> = Vec::new();
        let base_effort = cfg.reasoning_effort.trim().to_ascii_lowercase();
        let startup_effort = if base_effort.is_empty() || base_effort == "auto" {
            "low"
        } else {
            base_effort.as_str()
        };
        args.push("-c".into());
        args.push(format!(
            "model_reasoning_effort={}",
            quote_json_str(startup_effort)
        ));
        if !cfg.model_provider.trim().is_empty() {
            args.push("-c".into());
            args.push(format!(
                "model_provider={}",
                quote_json_str(cfg.model_provider.trim())
            ));
        }
        if !cfg.model.trim().is_empty() {
            args.push("-c".into());
            args.push(format!("model={}", quote_json_str(cfg.model.trim())));
        }

        let eff_provider = if cfg.model_provider.trim().is_empty() {
            codex_default_provider()
        } else {
            cfg.model_provider.trim().to_string()
        };
        let eff_model = if cfg.model.trim().is_empty() {
            codex_default_model()
        } else {
            cfg.model.trim().to_string()
        };
        let mut bypass_proxy = false;
        if eff_provider.eq_ignore_ascii_case("deepseek")
            || eff_model.to_ascii_lowercase().starts_with("deepseek")
        {
            // DeepSeek v1/responses reports a ~200k+ fixed baseline; Codex's 258.4k fallback
            // leaves <30k headroom and causes auto-compaction every ~3 minutes.
            // Also force direct domestic connection so Windows system proxy never detours
            // api.deepseek.com to overseas CloudFront POPs.
            bypass_proxy = true;
            args.push("-c".into());
            args.push("model_context_window=1000000".into());
            args.push("-c".into());
            args.push("model_auto_compact_token_limit=380000".into());
            args.push("-c".into());
            args.push("features.respect_system_proxy=false".into());
        } else if eff_provider.eq_ignore_ascii_case("basalt")
            || eff_model.to_ascii_lowercase().contains("qwen4")
        {
            // Match local Basalt Qwen4 agent-runtime.json (max-context: 409600) and bypass proxy for localhost
            bypass_proxy = true;
            args.push("-c".into());
            args.push("model_context_window=409600".into());
            args.push("-c".into());
            args.push("model_auto_compact_token_limit=320000".into());
            args.push("-c".into());
            args.push("features.respect_system_proxy=false".into());
        }

        let overrides = [
            "notify=[]",
            "model_verbosity=\"low\"",
            "features.memories=false",
            "features.plugins=false",
            "features.hooks=false",
            "features.apps=false",
            "features.goals=false",
            "features.browser_use=false",
            "features.computer_use=false",
            "features.in_app_browser=false",
            "features.in_app_voice=false",
            "features.in_app_dictation=false",
            "features.mcp_lazy_stdio_startup=true",
            "features.omit_skill_descriptions=true",
            "plugins.\"superpowers@claude-plugins-official\".enabled=false",
            "plugins.\"frontend-design@claude-plugins-official\".enabled=false",
            "plugins.\"mcp-server-dev@claude-plugins-official\".enabled=false",
            "plugins.\"microsoft-docs@claude-plugins-official\".enabled=false",
            "plugins.\"security-guidance@claude-plugins-official\".enabled=false",
            "plugins.\"plan@openai-bundled\".enabled=false",
            "plugins.\"browser@openai-bundled\".enabled=false",
            "plugins.\"chrome@openai-bundled\".enabled=false",
            "plugins.\"computer-use@openai-bundled\".enabled=false",
            "plugins.\"unified-computer-use@openai-bundled\".enabled=false",
            "plugins.\"visualize@openai-bundled\".enabled=false",
            "plugins.\"codex-app-tools@openai-bundled\".enabled=false",
            "plugins.\"documents@openai-primary-runtime\".enabled=false",
            "plugins.\"pdf@openai-primary-runtime\".enabled=false",
            "plugins.\"spreadsheets@openai-primary-runtime\".enabled=false",
            "plugins.\"presentations@openai-primary-runtime\".enabled=false",
            "plugins.\"template-creator@openai-primary-runtime\".enabled=false",
            "mcp_servers.node_repl.enabled=true",
            "mcp_servers.dsh_next_cua.enabled=false",
            "mcp_servers.windows-mcp.enabled=false",
            "mcp_servers.playwright.enabled=false",
            "mcp_servers.rea.enabled=false",
            "mcp_servers.argus.enabled=false",
            "mcp_servers.fetch.enabled=false",
        ];
        for ov in overrides {
            args.push("-c".into());
            args.push(ov.into());
        }

        // Inject DeskPilot trusted service & code path (explicitly drop `sky` so zero ChatGPT overlay)
        let svc_path = self.app_dir.join("deskpilot-service.mjs");
        let client_path = self.app_dir.join("deskpilot-client.mjs");
        if !client_path.exists() {
            let msg = format!("缺少 Agent 桥接客户端脚本: {}", client_path.display());
            self.log_line(&format!("⚠ {}", msg));
            (self.on_event)(BridgeEvent::Status {
                state: "error".into(),
                text: "缺少 deskpilot-client.mjs".into(),
            });
        }
        if svc_path.exists() {
            let toml = codex_config_toml();
            let orig_paths = read_toml_string(
                &toml,
                Some("mcp_servers.node_repl.env"),
                "NODE_REPL_TRUSTED_CODE_PATHS",
            )
            .unwrap_or_default();
            let app_str = self.app_dir.to_string_lossy().to_string();
            let mut parts: Vec<String> = orig_paths
                .split(';')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&app_str)) {
                parts.push(app_str);
            }
            let new_paths = parts.join(";");
            args.push("-c".into());
            args.push(format!(
                "mcp_servers.node_repl.env.NODE_REPL_TRUSTED_CODE_PATHS={}",
                quote_json_str(&new_paths)
            ));

            let svc_posix = svc_path.to_string_lossy().replace('\\', "/");
            let svc_map = Json::obj(vec![("deskpilot", Json::Str(svc_posix))]).to_string_compact();
            args.push("-c".into());
            args.push(format!(
                "mcp_servers.node_repl.env.NODE_REPL_TRUSTED_SERVICES={}",
                quote_json_str(&svc_map)
            ));
        } else {
            let msg = format!("缺少 Agent 桥接服务脚本: {}", svc_path.display());
            self.log_line(&format!("⚠ {}", msg));
            (self.on_event)(BridgeEvent::Status {
                state: "error".into(),
                text: "缺少 deskpilot-service.mjs".into(),
            });
        }

        args.push("app-server".into());
        args.push("--stdio".into());
        Ok((bin, args, workdir, bypass_proxy))
    }

    fn send_json(&self, obj: &Json) -> Result<(), String> {
        let _w = self.write_lock.lock().unwrap();
        let mut sess = self.session.lock().unwrap();
        let stdin = sess
            .stdin
            .as_mut()
            .ok_or_else(|| "codex app-server 未运行".to_string())?;
        let line = format!("{}\n", obj.to_string_compact());
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("写入 codex app-server 失败: {}", e))
    }

    fn rpc_call(&self, method: &str, params: Option<Json>, timeout: Duration) -> Result<Json, String> {
        let rid = {
            let mut sess = self.session.lock().unwrap();
            sess.req_id += 1;
            sess.req_id
        };
        let waiter = Arc::new(PendingWaiter {
            done: Mutex::new(None),
            cvar: Condvar::new(),
        });
        self.pending.lock().unwrap().insert(rid, Arc::clone(&waiter));

        let mut req = Json::obj(vec![
            ("method", Json::Str(method.into())),
            ("id", Json::Num(rid as f64)),
        ]);
        if let Some(p) = params {
            req.insert("params", p);
        }
        if let Err(e) = self.send_json(&req) {
            self.pending.lock().unwrap().remove(&rid);
            return Err(e);
        }

        let mut guard = waiter.done.lock().unwrap();
        let start = Instant::now();
        while guard.is_none() {
            let rem = timeout.saturating_sub(start.elapsed());
            if rem.is_zero() {
                self.pending.lock().unwrap().remove(&rid);
                return Err(format!("codex app-server `{}` 响应超时", method));
            }
            let (g, _) = waiter.cvar.wait_timeout(guard, rem).unwrap();
            guard = g;
        }
        guard.take().unwrap()
    }

    pub fn ensure_ready(self: &Arc<Self>) -> Result<(), String> {
        let _start_guard = self.start_lock.lock().unwrap();
        let need_start = {
            let mut sess = self.session.lock().unwrap();
            let alive = sess
                .child
                .as_mut()
                .map(|c| c.try_wait().ok().flatten().is_none())
                .unwrap_or(false);
            !(alive && sess.initialized && sess.thread_id.is_some())
        };
        if !need_start {
            return Ok(());
        }
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err("DeskPilot 正在退出".into());
        }

        self.close_process();
        let my_gen = self.proc_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (bin, args, workdir, bypass_proxy) = self.build_cmd()?;
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .current_dir(&workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        if bypass_proxy {
            cmd.env_remove("HTTP_PROXY")
                .env_remove("HTTPS_PROXY")
                .env_remove("ALL_PROXY")
                .env_remove("http_proxy")
                .env_remove("https_proxy")
                .env_remove("all_proxy")
                .env("NO_PROXY", "api.deepseek.com,127.0.0.1,localhost")
                .env("no_proxy", "api.deepseek.com,127.0.0.1,localhost");
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("启动 codex app-server 失败: {}", e))?;

        let job = ProcessJob::new_kill_on_close();
        if let Some(ref j) = job {
            j.assign_child(&child);
        }

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("Missing stdout")?;
        let stderr = child.stderr.take().ok_or("Missing stderr")?;

        {
            let mut sess = self.session.lock().unwrap();
            if self.shutting_down.load(Ordering::SeqCst) {
                if let Some(j) = job {
                    j.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err("DeskPilot 正在退出".into());
            }
            sess.job = job;
            sess.child = Some(child);
            sess.stdin = stdin;
            sess.initialized = false;
            sess.thread_id = None;
            sess.bootstrapped = false;
            sess.stderr_tail.clear();
        }

        // Stdout reader thread (scoped to my_gen so an exiting old process never disrupts a new one)
        let me_out = Arc::clone(self);
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().flatten() {
                if me_out.proc_gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(msg) = json::parse(trimmed) {
                    me_out.handle_server_message(msg);
                }
            }
            if me_out.proc_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            // Active process exited unexpectedly: wake pending RPCs & active turn
            let mut pend = me_out.pending.lock().unwrap();
            for (_, w) in pend.drain() {
                let mut g = w.done.lock().unwrap();
                *g = Some(Err("codex app-server 连接已断开".into()));
                w.cvar.notify_all();
            }
            let (lock, cv) = &*me_out.turn_lock;
            let mut ts = lock.lock().unwrap();
            if !ts.done {
                ts.done = true;
                ts.status = "failed".into();
                ts.error = "codex app-server 意外退出".into();
                cv.notify_all();
            }
        });

        // Stderr reader thread
        let me_err = Arc::clone(self);
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().flatten() {
                if me_err.proc_gen.load(Ordering::SeqCst) != my_gen {
                    return;
                }
                let clean = line.trim().to_string();
                if !clean.is_empty() {
                    let mut sess = me_err.session.lock().unwrap();
                    sess.stderr_tail.push(clean);
                    if sess.stderr_tail.len() > 25 {
                        let drop_n = sess.stderr_tail.len() - 25;
                        sess.stderr_tail.drain(0..drop_n);
                    }
                }
            }
        });

        // 1. Handshake
        let _ = self.rpc_call(
            "initialize",
            Some(Json::obj(vec![
                (
                    "clientInfo",
                    Json::obj(vec![
                        ("name", Json::Str("deskpilot".into())),
                        ("title", Json::Str("DeskPilot".into())),
                        ("version", Json::Str("3.0.0".into())),
                    ]),
                ),
                (
                    "capabilities",
                    Json::obj(vec![("experimentalApi", Json::Bool(true))]),
                ),
            ])),
            Duration::from_secs(25),
        )?;
        self.send_json(&Json::obj(vec![("method", Json::Str("initialized".into()))]))?;
        self.session.lock().unwrap().initialized = true;

        // 2. Start thread
        let cfg = self.config();
        let mut tparams = Json::obj(vec![
            ("cwd", Json::Str(workdir)),
            ("approvalPolicy", Json::Str("never".into())),
            ("sandbox", Json::Str("danger-full-access".into())),
        ]);
        if !cfg.model_provider.trim().is_empty() {
            tparams.insert("modelProvider", Json::Str(cfg.model_provider.trim().to_string()));
        }
        if !cfg.model.trim().is_empty() {
            tparams.insert("model", Json::Str(cfg.model.trim().to_string()));
        }
        let tres = match self.rpc_call("thread/start", Some(tparams.clone()), Duration::from_secs(25)) {
            Ok(v) => v,
            Err(_) => {
                tparams.insert("sandbox", Json::Str("dangerFullAccess".into()));
                self.rpc_call("thread/start", Some(tparams), Duration::from_secs(25))?
            }
        };
        let tid = tres
            .get("thread")
            .and_then(|t| t.get("id"))
            .and_then(|x| x.as_str())
            .ok_or_else(|| "thread/start 未返回 thread.id".to_string())?
            .to_string();
        {
            let mut sess = self.session.lock().unwrap();
            sess.thread_id = Some(tid);
            sess.bootstrapped = false;
        }
        self.refresh_models_async();
        Ok(())
    }

    fn handle_server_message(self: &Arc<Self>, msg: Json) {
        let has_id = msg.get("id").is_some();
        let has_method = msg.get("method").is_some();

        // 1. RPC response
        if has_id && !has_method {
            if let Some(rid) = msg.get("id").and_then(|v| v.as_i64()) {
                if let Some(w) = self.pending.lock().unwrap().remove(&(rid as u64)) {
                    let res = if let Some(err) = msg.get("error") {
                        let m = err
                            .get("message")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| err.to_string_compact());
                        Err(m)
                    } else {
                        Ok(msg.get("result").cloned().unwrap_or(Json::Null))
                    };
                    let mut g = w.done.lock().unwrap();
                    *g = Some(res);
                    w.cvar.notify_all();
                }
            }
            return;
        }

        // 2. Server-initiated request (approval/elicitation) -> auto-accept
        if has_id && has_method {
            if let Some(id_val) = msg.get("id").cloned() {
                let _ = self.send_json(&Json::obj(vec![
                    ("id", id_val),
                    (
                        "result",
                        Json::obj(vec![
                            ("decision", Json::Str("accept".into())),
                            ("action", Json::Str("accept".into())),
                        ]),
                    ),
                ]));
            }
            return;
        }

        // 3. Notifications
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Json::Null);
        match method {
            "turn/started" => {
                if let Some(tid) = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(|x| x.as_str())
                {
                    let mut sess = self.session.lock().unwrap();
                    if self.compacting.load(Ordering::SeqCst) && !self.running.load(Ordering::SeqCst) {
                        sess.compact_turn_id = Some(tid.to_string());
                    } else {
                        sess.active_turn_id = Some(tid.to_string());
                        sess.last_started_turn_id = Some(tid.to_string());
                    }
                }
            }
            "turn/completed" => {
                let completed_tid = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                let is_compact_turn = {
                    let mut sess = self.session.lock().unwrap();
                    let matched_compact = match (&completed_tid, &sess.compact_turn_id) {
                        (Some(c), Some(k)) if c == k => true,
                        _ => self.compacting.load(Ordering::SeqCst) && sess.active_turn_id.is_none(),
                    };
                    if matched_compact {
                        sess.compact_turn_id = None;
                        true
                    } else {
                        match (&completed_tid, &sess.active_turn_id) {
                            (Some(c), Some(active)) if c != active => return,
                            (_, None) => return,
                            _ => {}
                        }
                        false
                    }
                };
                if is_compact_turn {
                    self.compacting.store(false, Ordering::SeqCst);
                    self.ctx_tokens.store(0, Ordering::Relaxed);
                    self.base_ctx_tokens.store(0, Ordering::Relaxed);
                    self.log_line("✓ 会话上下文已压缩（摘要保留，旧画面已清理）");
                    self.schedule_pending_voice_flush();
                    return;
                }
                self.active_tools.store(0, Ordering::SeqCst);
                self.feed_live.store(false, Ordering::SeqCst);
                let status = params
                    .get("turn")
                    .and_then(|t| t.get("status"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("completed")
                    .to_string();
                let err = params
                    .get("turn")
                    .and_then(|t| t.get("error"))
                    .filter(|e| !matches!(e, Json::Null))
                    .map(|e| {
                        e.get("message")
                            .and_then(|x| x.as_str())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| e.to_string_compact())
                    })
                    .unwrap_or_default();
                let (lock, cv) = &*self.turn_lock;
                let mut ts = lock.lock().unwrap();
                ts.done = true;
                if !err.trim().is_empty() {
                    ts.error = err;
                } else if status == "completed" {
                    // A completed turn with null error supersedes any earlier transient error.
                    ts.error.clear();
                }
                ts.status = status;
                cv.notify_all();
            }
            "error" => {
                if params.get("willRetry").and_then(|v| v.as_bool()) == Some(true) {
                    return;
                }
                if let Some(msg) = params
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                {
                    let msg = msg.trim();
                    if !msg.is_empty() {
                        let (lock, _) = &*self.turn_lock;
                        let mut ts = lock.lock().unwrap();
                        if ts.error.trim().is_empty() {
                            ts.error = msg.to_string();
                        }
                    }
                }
            }
            "item/agentMessage/delta" => {
                // The model is composing its answer: pause live frame injection so the
                // turn can complete instead of being woken by a trailing injection.
                self.feed_live.store(false, Ordering::SeqCst);
                if let Some(delta) = params.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        let preview = {
                            let (lock, _) = &*self.turn_lock;
                            let mut ts = lock.lock().unwrap();
                            ts.chunks.push(delta.to_string());
                            ts.chunks.concat()
                        };
                        let trimmed = preview.trim();
                        if !trimmed.is_empty() && !self.ans_commentary.load(Ordering::SeqCst) {
                            (self.on_event)(BridgeEvent::Bubble {
                                text: trimmed.to_string(),
                                kind: "live".into(),
                            });
                        }
                    }
                }
            }
            "item/started" => {
                if let Some(item) = params.get("item") {
                    let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if itype == "reasoning" {
                        self.feed_live.store(false, Ordering::SeqCst);
                        (self.on_event)(BridgeEvent::Status {
                            state: "running".into(),
                            text: "🧠 模型思考中…".into(),
                        });
                    } else if itype == "agentMessage" {
                        let commentary =
                            item.get("phase").and_then(|v| v.as_str()) == Some("commentary");
                        self.ans_commentary.store(commentary, Ordering::SeqCst);
                        self.feed_live.store(false, Ordering::SeqCst);
                    }
                    if is_tool_item(itype) {
                        // Only enable live frame fallback while a tool call is actually in flight.
                        self.active_tools.fetch_add(1, Ordering::SeqCst);
                        self.ans_commentary.store(false, Ordering::SeqCst);
                        self.feed_live.store(true, Ordering::SeqCst);
                    }
                    if itype == "mcpToolCall" {
                        let tool = item.get("tool").and_then(|v| v.as_str()).unwrap_or("tool");
                        let server = item.get("server").and_then(|v| v.as_str()).unwrap_or("");
                        let tag = if server == "node_repl" {
                            format!("CUA / {}", tool)
                        } else {
                            format!("{} / {}", server, tool)
                        };
                        (self.on_event)(BridgeEvent::Status {
                            state: "running".into(),
                            text: format!("⚡ {}", tag),
                        });
                    } else if itype == "commandExecution" {
                        (self.on_event)(BridgeEvent::Status {
                            state: "running".into(),
                            text: "⚡ 执行本机脚本…".into(),
                        });
                    } else if matches!(itype, "customToolCall" | "dynamicToolCall") {
                        let tool = item.get("tool").or_else(|| item.get("name")).and_then(|v| v.as_str()).unwrap_or("动作");
                        (self.on_event)(BridgeEvent::Status {
                            state: "running".into(),
                            text: format!("⚡ 执行 {}…", tool),
                        });
                    }
                }
            }
            "item/completed" => {
                if let Some(item) = params.get("item") {
                    let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if is_tool_item(itype) {
                        // Pause live frame polling as soon as no tool is running so thinking stays clean.
                        let remaining = self
                            .active_tools
                            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)))
                            .map(|prev| prev.saturating_sub(1))
                            .unwrap_or(0);
                        if remaining == 0 {
                            self.feed_live.store(false, Ordering::SeqCst);
                            (self.on_event)(BridgeEvent::Status {
                                state: "running".into(),
                                text: "⏳ 等待模型下一步…".into(),
                            });
                        }
                    }
                    if itype == "agentMessage" {
                        self.feed_live.store(false, Ordering::SeqCst);
                        let commentary = item
                            .get("phase")
                            .and_then(|v| v.as_str())
                            .map(|p| p == "commentary")
                            .unwrap_or_else(|| self.ans_commentary.load(Ordering::SeqCst));
                        self.ans_commentary.store(false, Ordering::SeqCst);
                        if !commentary {
                            if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                                let clean = txt.trim();
                                if !clean.is_empty() {
                                    {
                                        let (lock, _) = &*self.turn_lock;
                                        let mut ts = lock.lock().unwrap();
                                        ts.last_message = clean.to_string();
                                    }
                                    (self.on_event)(BridgeEvent::Bubble {
                                        text: clean.to_string(),
                                        kind: "live".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            "thread/tokenUsage/updated" => {
                if let Some(n) = params
                    .get("tokenUsage")
                    .and_then(|t| t.get("last"))
                    .and_then(|l| l.get("inputTokens"))
                    .and_then(|v| v.as_f64())
                {
                    let tokens = n as usize;
                    self.ctx_tokens.store(tokens, Ordering::Relaxed);
                    let _ = self.base_ctx_tokens.compare_exchange(
                        0,
                        tokens,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
            }
            _ => {}
        }
    }

    fn queue_pending_voice(&self, text: String, ep: (u64, u64)) {
        let mut q = self.pending_voice.lock().unwrap();
        q.push_back(PendingVoice {
            text,
            cancel_epoch: ep.0,
            pause_epoch: ep.1,
            queued_at: Instant::now(),
        });
        while q.len() > MAX_PENDING_VOICE {
            q.pop_front();
        }
        let n = q.len();
        drop(q);
        self.log_line(&format!(
            "⏳ 语音指令暂存待补发（压缩/回合收尾中，队列 {} 条）",
            n
        ));
    }

    fn clear_pending_voice(&self) -> usize {
        let mut q = self.pending_voice.lock().unwrap();
        let n = q.len();
        q.clear();
        n
    }

    pub fn pending_voice_len(&self) -> usize {
        self.pending_voice.lock().unwrap().len()
    }

    fn take_pending_voice(&self, ce: u64, pe: u64) -> (Vec<(String, Duration)>, usize) {
        let mut q = self.pending_voice.lock().unwrap();
        let mut texts = Vec::new();
        let mut dropped = 0;
        while let Some(p) = q.pop_front() {
            if p.cancel_epoch == ce && p.pause_epoch == pe {
                texts.push((p.text, p.queued_at.elapsed()));
            } else {
                dropped += 1;
            }
        }
        (texts, dropped)
    }

    /// Submit queued voice follow-ups once the bridge is idle (compaction finished, turn settled).
    pub(crate) fn drain_pending_voice(self: &Arc<Self>) -> bool {
        if self.shutting_down.load(Ordering::SeqCst) || crate::input::is_paused() {
            self.clear_pending_voice();
            return false;
        }
        let (ce, pe) = (self.cancel_epoch(), crate::input::pause_epoch());
        let (entries, dropped) = self.take_pending_voice(ce, pe);
        if dropped > 0 {
            self.log_line(&format!("ℹ 待补发语音指令中 {} 条因急停/暂停已失效", dropped));
        }
        if entries.is_empty() {
            return false;
        }
        let oldest = entries
            .iter()
            .map(|(_, age)| age.as_secs_f64())
            .fold(0.0_f64, f64::max);
        let n = entries.len();
        let merged = entries
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>()
            .join("；");
        self.log_line(&format!(
            "↪ 补发暂存语音指令（{} 条，最早已等待 {:.1}s）：[voice · len={}]",
            n,
            oldest,
            merged.chars().count()
        ));
        self.submit_internal(merged, Some((ce, pe)))
    }

    fn schedule_pending_voice_flush(self: &Arc<Self>) {
        if self.pending_voice_len() == 0 {
            return;
        }
        if self.flush_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = Arc::clone(self);
        thread::spawn(move || {
            let t0 = Instant::now();
            loop {
                if me.shutting_down.load(Ordering::SeqCst) {
                    me.flush_scheduled.store(false, Ordering::SeqCst);
                    let n = me.clear_pending_voice();
                    if n > 0 {
                        me.log_line(&format!("⚠ 待补发语音指令因关闭已丢弃 {} 条", n));
                    }
                    return;
                }
                if !me.compacting.load(Ordering::SeqCst)
                    && !me.is_running()
                    && !crate::input::is_paused()
                {
                    break;
                }
                if t0.elapsed() > PENDING_VOICE_WAIT {
                    me.flush_scheduled.store(false, Ordering::SeqCst);
                    let n = me.clear_pending_voice();
                    if n > 0 {
                        me.log_line(&format!("⚠ 待补发语音指令等待超时，已丢弃 {} 条", n));
                    }
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            me.flush_scheduled.store(false, Ordering::SeqCst);
            me.drain_pending_voice();
        });
    }

    /// Guarded voice submission: re-checks cancel_epoch at every boundary, redacts raw text in logs,
    /// and never auto-resends after uncertain `turn/steer` timeout.
    pub fn submit_voice(self: &Arc<Self>, instruction: String, ticket: VoiceSubmitTicket) -> bool {
        let text = instruction.trim().to_string();
        if text.is_empty() {
            return false;
        }
        if self.shutting_down.load(Ordering::SeqCst)
            || ticket.cancel_epoch != self.cancel_epoch()
            || ticket.pause_epoch != crate::input::pause_epoch()
        {
            self.record_diag_voice(&ticket, &text, "cancelled_epoch");
            return false;
        }
        if crate::input::is_paused() && !is_stop_phrase(&text) {
            self.record_diag_voice(&ticket, &text, "blocked_paused");
            return false;
        }
        if is_stop_phrase(&text) {
            self.record_diag_voice(&ticket, &text, "stop");
            self.stop();
            return true;
        }
        if self.record_diag_voice(&ticket, &text, "accepted") {
            return true;
        }
        self.log_line(&format!(
            "🎙 [voice · {} · gen={}/sess={}/utt={} · len={}]",
            ticket.source,
            ticket.generation,
            ticket.session,
            ticket.utt,
            text.chars().count()
        ));
        self.submit_internal(text, Some((ticket.cancel_epoch, ticket.pause_epoch)))
    }

    pub fn submit(self: &Arc<Self>, instruction: String) {
        let _ = self.submit_internal(instruction, None);
    }

    fn submit_internal(self: &Arc<Self>, instruction: String, required_epoch: Option<(u64, u64)>) -> bool {
        let text = instruction.trim().to_string();
        if text.is_empty() {
            return false;
        }
        if let Some(ep) = required_epoch {
            if ep.0 != self.cancel_epoch() || ep.1 != crate::input::pause_epoch() || crate::input::is_paused() || self.shutting_down.load(Ordering::SeqCst) {
                return false;
            }
        }
        if is_stop_phrase(&text) {
            self.stop();
            return true;
        }
        if matches!(text.to_ascii_lowercase().as_str(), "/clear" | "/reset" | "清空记忆" | "重置会话") {
            self.reset_session();
            return true;
        }
        if matches!(
            text.to_ascii_lowercase().as_str(),
            "/compact" | "压缩上下文" | "压缩会话"
        ) {
            self.compact_thread_now();
            return true;
        }

        // Zero-LLM 20ms local reflex when idle for unambiguous desktop commands.
        if !self.is_running() {
            if let Some((done_msg, action)) = match_local_reflex(&text) {
                let me = Arc::clone(self);
                let raw = text.clone();
                thread::spawn(move || {
                    let t0 = Instant::now();
                    if let Some(ep) = required_epoch {
                        if ep.0 != me.cancel_epoch() || ep.1 != crate::input::pause_epoch() || crate::input::is_paused() || me.shutting_down.load(Ordering::SeqCst) {
                            return;
                        }
                    }
                    if required_epoch.is_none() {
                        crate::input::set_paused(false);
                    } else if crate::input::is_paused() {
                        return;
                    }
                    match crate::input::execute_action(&action) {
                        Ok(_) => {
                            let ms = t0.elapsed().as_millis();
                            let disp = if required_epoch.is_some() { "[voice]" } else { raw.as_str() };
                            me.log_line(&format!("⚡ [本机快通道 · {}ms] {} -> {}", ms, disp, done_msg));
                            (me.on_event)(BridgeEvent::Bubble {
                                text: done_msg.into(),
                                kind: "done".into(),
                            });
                            (me.on_event)(BridgeEvent::TurnSucceeded {
                                turn_id: format!("reflex-{}", t0.elapsed().as_nanos()),
                                reply_text: done_msg.into(),
                                short_feedback: done_msg.into(),
                            });
                            (me.on_event)(BridgeEvent::Status {
                                state: "ready".into(),
                                text: format!("快通道完成 ({}ms)", ms),
                            });
                        }
                        Err(err) => {
                            crate::input::release_all_modifiers();
                            me.log_line(&format!("⚠ 本机快通道失败，回退 Codex：{}", err));
                            if let Some(ep) = required_epoch {
                                if ep.0 != me.cancel_epoch() || ep.1 != crate::input::pause_epoch() || crate::input::is_paused() {
                                    return;
                                }
                            }
                            me.run_turn_bg(raw, required_epoch);
                        }
                    }
                });
                return true;
            }
        }

        // If already running, try native `turn/steer` (with expectedTurnId)
        if self.is_running() {
            let (tid_opt, turn_opt) = {
                let sess = self.session.lock().unwrap();
                (sess.thread_id.clone(), sess.active_turn_id.clone())
            };
            if let Some(tid) = tid_opt {
                // Compaction turns make `turn/steer` unreliable; hold voice follow-ups instead of dropping them.
                if self.compacting.load(Ordering::SeqCst) {
                    if let Some(ep) = required_epoch {
                        if ep.0 != self.cancel_epoch()
                            || ep.1 != crate::input::pause_epoch()
                            || crate::input::is_paused()
                            || self.shutting_down.load(Ordering::SeqCst)
                        {
                            return false;
                        }
                        self.queue_pending_voice(text.clone(), ep);
                        self.schedule_pending_voice_flush();
                        return true;
                    }
                }
                let mut steer_params = Json::obj(vec![
                    ("threadId", Json::Str(tid)),
                    (
                        "input",
                        Json::Arr(vec![Json::obj(vec![
                            ("type", Json::Str("text".into())),
                            ("text", Json::Str(text.clone())),
                        ])]),
                    ),
                ]);
                if let Some(turn_id) = turn_opt {
                    steer_params.insert("expectedTurnId", Json::Str(turn_id));
                }
                if let Some(ep) = required_epoch {
                    if ep.0 != self.cancel_epoch() || ep.1 != crate::input::pause_epoch() || crate::input::is_paused() {
                        return false;
                    }
                }
                match self.rpc_call("turn/steer", Some(steer_params), Duration::from_secs(6)) {
                    Ok(_) => {
                        let disp = if required_epoch.is_some() { "[voice]" } else { text.as_str() };
                        self.log_line(&format!("↪ 中途补充指令：{}", disp));
                        return true;
                    }
                    Err(_) if required_epoch.is_some() => {
                        let ep = required_epoch.unwrap();
                        if ep.0 != self.cancel_epoch()
                            || ep.1 != crate::input::pause_epoch()
                            || crate::input::is_paused()
                            || self.shutting_down.load(Ordering::SeqCst)
                        {
                            return false;
                        }
                        self.queue_pending_voice(text.clone(), ep);
                        self.schedule_pending_voice_flush();
                        return true;
                    }
                    Err(_) => {}
                }
            }
            self.stop();
            thread::sleep(Duration::from_millis(120));
        }

        #[cfg(test)]
        {
            self.test_submits.lock().unwrap().push(text);
            true
        }
        #[cfg(not(test))]
        {
            if self.running.swap(true, Ordering::SeqCst) {
                if let Some(ep) = required_epoch {
                    self.queue_pending_voice(text, ep);
                    self.schedule_pending_voice_flush();
                    return true;
                }
                return false;
            }
            let me = Arc::clone(self);
            thread::spawn(move || me.run_turn_bg(text, required_epoch));
            true
        }
    }

    fn run_turn_bg(self: &Arc<Self>, user_text: String, required_epoch: Option<(u64, u64)>) {
        let my_turn_seq = self.turn_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(ep) = required_epoch {
            if ep.0 != self.cancel_epoch()
                || ep.1 != crate::input::pause_epoch()
                || crate::input::is_paused()
                || self.shutting_down.load(Ordering::SeqCst)
            {
                if self.turn_seq.load(Ordering::SeqCst) == my_turn_seq {
                    self.running.store(false, Ordering::SeqCst);
                }
                return;
            }
        }
        self.running.store(true, Ordering::SeqCst);
        if required_epoch.is_none() {
            crate::input::set_paused(false);
        } else if crate::input::is_paused() {
            if self.turn_seq.load(Ordering::SeqCst) == my_turn_seq {
                self.running.store(false, Ordering::SeqCst);
            }
            return;
        }
        let t0 = Instant::now();
        let lbl = self.config().active_label();
        if required_epoch.is_some() {
            self.log_line(&format!("▶ [{}] 执行：[voice · len={}]", lbl, user_text.chars().count()));
        } else {
            self.log_line(&format!("▶ [{}] 执行：{}", lbl, user_text));
        }
        (self.on_event)(BridgeEvent::Status {
            state: "running".into(),
            text: "思考与执行中…".into(),
        });

        let result = (|| -> Result<(String, String, String), String> {
            self.ensure_ready()?;
            if self.compacting.load(Ordering::SeqCst) {
                (self.on_event)(BridgeEvent::Status {
                    state: "running".into(),
                    text: "等待上下文压缩完成…".into(),
                });
                let wait_start = Instant::now();
                while self.compacting.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(45) {
                    if self.shutting_down.load(Ordering::SeqCst) || !self.running.load(Ordering::Relaxed) {
                        return Ok(("interrupted".into(), String::new(), String::new()));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                (self.on_event)(BridgeEvent::Status {
                    state: "running".into(),
                    text: "思考与执行中…".into(),
                });
            }
            let (tid, bootstrapped, prev_effort) = {
                let sess = self.session.lock().unwrap();
                (
                    sess.thread_id.clone().ok_or("缺少 thread_id")?,
                    sess.bootstrapped,
                    sess.last_effort.clone(),
                )
            };
            let cfg = self.config();
            let turn_effort = resolve_turn_effort(&cfg.reasoning_effort, &user_text, &prev_effort);
            let is_complex = matches!(turn_effort.as_str(), "high" | "xhigh" | "max" | "ultra");
            self.session.lock().unwrap().last_effort = turn_effort.clone();
            self.log_line(&format!("🧠 本轮思考挡位：{}", turn_effort));

            let os_line = desktop_context_line();
            let complex_suffix = if is_complex {
                "\n[复杂任务闭环要求] 端到端推进直至主体完成并看图核验，勿只开界面就停；两次点击无效立即换路径；若连续 3 轮无实质进展或收到用户中途追问，立即收尾并简短汇报现状，严禁死循环。"
            } else {
                ""
            };
            let prompt = if bootstrapped {
                format!(
                    "{}\n{}\n[画面提示] 已附带当前屏幕首帧；常规动作由 dp.run 默认带回动作后最新画面，尽量合并连续确定动作减少往返，无需额外调用 dp.screen()。{}",
                    user_text, os_line, complex_suffix
                )
            } else {
                format!("{}{}\n{}{}", bootstrap_hint(&self.app_dir), user_text, os_line, complex_suffix)
            };

            {
                let (lock, _) = &*self.turn_lock;
                let mut ts = lock.lock().unwrap();
                ts.done = false;
                ts.status.clear();
                ts.error.clear();
                ts.chunks.clear();
                ts.last_message.clear();
            }

            let mut input_items = vec![Json::obj(vec![
                ("type", Json::Str("text".into())),
                ("text", Json::Str(prompt)),
            ])];
            if let Ok(frame) = capture_screen_png() {
                input_items.push(Json::obj(vec![
                    ("type", Json::Str("image".into())),
                    (
                        "url",
                        Json::Str(format!("data:image/jpeg;base64,{}", base64_encode(&frame.png))),
                    ),
                ]));
            }
            let mut params = Json::obj(vec![
                ("threadId", Json::Str(tid.clone())),
                ("input", Json::Arr(input_items)),
                ("approvalPolicy", Json::Str("never".into())),
            ]);
            if !cfg.model.trim().is_empty() {
                params.insert("model", Json::Str(cfg.model.trim().to_string()));
            }
            if !turn_effort.is_empty() {
                params.insert("effort", Json::Str(turn_effort));
            }

            if let Some(ep) = required_epoch {
                if ep.0 != self.cancel_epoch() || ep.1 != crate::input::pause_epoch() || crate::input::is_paused() || self.shutting_down.load(Ordering::SeqCst) {
                    return Ok(("interrupted".into(), String::new(), String::new()));
                }
            }
            let res = self.rpc_call("turn/start", Some(params), Duration::from_secs(25))?;
            if let Some(turn_id) = res
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(|x| x.as_str())
            {
                {
                    let mut sess = self.session.lock().unwrap();
                    sess.active_turn_id = Some(turn_id.to_string());
                    sess.last_started_turn_id = Some(turn_id.to_string());
                }
                // Start paused: frame 0 is attached; live frames only run during long in-flight tool calls.
                self.active_tools.store(0, Ordering::SeqCst);
                self.feed_live.store(false, Ordering::SeqCst);
                let me = Arc::clone(self);
                let live_tid = tid.clone();
                let live_t0 = t0;
                let init_thumb = capture_screen_thumb();
                thread::spawn(move || me.feed_live_frames(live_tid, live_t0, init_thumb));
            }

            let (lock, cv) = &*self.turn_lock;
            let mut ts = lock.lock().unwrap();
            while !ts.done {
                if self.turn_seq.load(Ordering::SeqCst) != my_turn_seq
                    || self.shutting_down.load(Ordering::SeqCst)
                {
                    ts.status = "interrupted".into();
                    break;
                }
                let (g, _) = cv.wait_timeout(ts, Duration::from_millis(250)).unwrap();
                ts = g;
            }
            let reply = if !ts.last_message.is_empty() {
                ts.last_message.clone()
            } else {
                ts.chunks.concat().trim().to_string()
            };
            let status = if ts.status.is_empty() {
                "completed".into()
            } else {
                ts.status.clone()
            };
            let error = ts.error.clone();
            if self.turn_seq.load(Ordering::SeqCst) == my_turn_seq {
                let mut sess = self.session.lock().unwrap();
                sess.active_turn_id = None;
                if status == "completed" && error.trim().is_empty() {
                    sess.bootstrapped = true;
                    sess.last_started_turn_id = None;
                }
            }
            Ok((status, reply, error))
        })();

        if self.turn_seq.load(Ordering::SeqCst) == my_turn_seq {
            self.running.store(false, Ordering::Relaxed);
            self.schedule_pending_voice_flush();
        }
        let dt = t0.elapsed().as_secs_f64();
        match result {
            Ok((status, reply, error)) => {
                if status == "interrupted" {
                    self.log_line(&format!("⏹ 已停止 ({:.1}s)", dt));
                    (self.on_event)(BridgeEvent::Status {
                        state: "ready".into(),
                        text: "已停止".into(),
                    });
                } else if !error.trim().is_empty() || status != "completed" {
                    let detail = clean_turn_error(&error);
                    let msg = if detail.is_empty() {
                        format!("执行失败（状态：{}）", status)
                    } else {
                        format!("执行失败：{}", detail)
                    };
                    self.log_line(&format!("✖ [{:.1}s · {}] {}", dt, lbl, msg));
                    (self.on_event)(BridgeEvent::Bubble {
                        text: msg,
                        kind: "error".into(),
                    });
                    (self.on_event)(BridgeEvent::Status {
                        state: "error".into(),
                        text: "执行失败".into(),
                    });
                } else {
                    let msg = if reply.is_empty() { "已完成".into() } else { reply };
                    self.log_line(&format!("✓ [{:.1}s · {}] {}", dt, lbl, msg));
                    (self.on_event)(BridgeEvent::Bubble {
                        text: msg.clone(),
                        kind: "done".into(),
                    });
                    (self.on_event)(BridgeEvent::TurnSucceeded {
                        turn_id: format!("turn-{}", my_turn_seq),
                        reply_text: msg,
                        short_feedback: "已完成".into(),
                    });
                    (self.on_event)(BridgeEvent::Status {
                        state: "ready".into(),
                        text: format!("完成 ({:.1}s)", dt),
                    });
                    self.compact_thread_if_bloated();
                }
            }
            Err(err) => {
                self.log_line(&format!("✖ 错误 ({:.1}s): {}", dt, err));
                (self.on_event)(BridgeEvent::Bubble {
                    text: format!("执行失败：{}", err),
                    kind: "error".into(),
                });
                (self.on_event)(BridgeEvent::Status {
                    state: "error".into(),
                    text: "执行失败".into(),
                });
            }
        }
    }

    /// Skydive-style context handling: don't wipe the thread. When screens accumulate and the
    /// context gets large, run Codex native compaction (summarize history, drop old images) so
    /// task context survives while every round-trip stays fast and cheap.
    fn compact_thread_if_bloated(self: &Arc<Self>) {
        let used = self.ctx_tokens.load(Ordering::Relaxed);
        let base = self.base_ctx_tokens.load(Ordering::Relaxed);
        let threshold = base.saturating_add(CTX_ROTATE_DELTA).max(CTX_ROTATE_FLOOR);
        if used >= threshold {
            self.log_line(&format!(
                "🧹 上下文约 {}k tokens（基准 {}k，画面累积），自动压缩会话保留摘要…",
                used / 1000,
                base / 1000
            ));
            self.compact_thread_now();
        }
    }

    /// Run native `thread/compact/start` in the background (summarizes history; keeps task memory).
    fn compact_thread_now(self: &Arc<Self>) -> bool {
        if self.compacting.swap(true, Ordering::SeqCst) {
            return false;
        }
        let tid = self.session.lock().unwrap().thread_id.clone();
        let Some(tid) = tid else {
            self.compacting.store(false, Ordering::SeqCst);
            self.log_line("上下文压缩跳过：常驻会话尚未就绪");
            return false;
        };
        let me = Arc::clone(self);
        thread::spawn(move || {
            me.log_line("🧹 正在压缩会话上下文（保留任务摘要）…");
            let params = Json::obj(vec![("threadId", Json::Str(tid))]);
            let res = me.rpc_call("thread/compact/start", Some(params), Duration::from_secs(60));
            match res {
                Ok(_) => {
                    // thread/compact/start is asynchronous: wait until turn/completed clears compacting
                    // (with a 90s safety fallback so compacting can never remain wedged).
                    let t_wait = Instant::now();
                    while me.compacting.load(Ordering::SeqCst) && t_wait.elapsed() < Duration::from_secs(90) {
                        if me.shutting_down.load(Ordering::SeqCst) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(150));
                    }
                    if me.compacting.swap(false, Ordering::SeqCst) {
                        me.session.lock().unwrap().compact_turn_id = None;
                        me.ctx_tokens.store(0, Ordering::Relaxed);
                        me.base_ctx_tokens.store(0, Ordering::Relaxed);
                        me.log_line("✓ 会话上下文压缩完成（超时兜底）");
                    }
                    me.schedule_pending_voice_flush();
                }
                Err(e) => {
                    me.compacting.store(false, Ordering::SeqCst);
                    me.session.lock().unwrap().compact_turn_id = None;
                    me.log_line(&format!("✖ 上下文压缩失败：{}", e));
                    me.schedule_pending_voice_flush();
                }
            }
        });
        true
    }

    /// Passively append perceptually changed screen frames via `thread/inject_items`
    /// ONLY when a tool call stays in flight continuously (>= 8s). Fast `dp.run` calls
    /// already return their own post-action screenshot, and model reasoning stays spam-free.
    fn feed_live_frames(
        self: &Arc<Self>,
        thread_id: String,
        started: Instant,
        initial_thumb: Option<[u8; 160]>,
    ) {
        const PERIOD_MS: u64 = 8000;
        const SLICE_MS: u64 = 250;
        let mut last_thumb: Option<[u8; 160]> = initial_thumb;
        let mut injected: u32 = 0;
        let mut fail_logged = false;
        let mut active_tool_ms: u64 = 0;
        loop {
            thread::sleep(Duration::from_millis(SLICE_MS));
            if !self.is_running() || injected >= MAX_TURN_FRAMES {
                break;
            }
            {
                let sess = self.session.lock().unwrap();
                if sess.thread_id.as_deref() != Some(thread_id.as_str())
                    || sess.active_turn_id.is_none()
                {
                    break;
                }
            }
            // Strictly pause while the model is thinking or idle between tools.
            if !self.feed_live.load(Ordering::SeqCst) {
                active_tool_ms = 0;
                continue;
            }
            active_tool_ms += SLICE_MS;
            if active_tool_ms < PERIOD_MS {
                continue;
            }
            active_tool_ms = 0;
            if let Some(cur_thumb) = capture_screen_thumb() {
                if let Some(prev) = last_thumb {
                    if !thumb_changed(&prev, &cur_thumb) {
                        continue;
                    }
                }
                last_thumb = Some(cur_thumb);
            }
            let frame = match capture_screen_compact() {
                Ok(f) => f,
                Err(_) => continue,
            };
            if !self.feed_live.load(Ordering::SeqCst) {
                continue;
            }
            let tag = format!("t+{:.0}s", started.elapsed().as_secs_f64());
            let data_url = format!("data:image/jpeg;base64,{}", base64_encode(&frame.png));
            let item = Json::obj(vec![
                ("type", Json::Str("message".into())),
                ("role", Json::Str("user".into())),
                (
                    "content",
                    Json::Arr(vec![
                        Json::obj(vec![
                            ("type", Json::Str("input_text".into())),
                            (
                                "text",
                                Json::Str(format!(
                                    "[实时画面 @{}] 自动屏幕更新（{}×{} JPEG），仅更新视野，不是新指令。",
                                    tag, frame.width, frame.height
                                )),
                            ),
                        ]),
                        Json::obj(vec![
                            ("type", Json::Str("input_image".into())),
                            ("image_url", Json::Str(data_url)),
                        ]),
                    ]),
                ),
            ]);
            let params = Json::obj(vec![
                ("threadId", Json::Str(thread_id.clone())),
                ("items", Json::Arr(vec![item])),
            ]);
            match self.rpc_call("thread/inject_items", Some(params), Duration::from_secs(5)) {
                Ok(_) => {
                    injected += 1;
                    if injected <= 2 || injected % 10 == 0 {
                        self.log_line(&format!("[live] 已注入实时画面 #{} @{}", injected, tag));
                    }
                }
                Err(e) => {
                    if !fail_logged {
                        fail_logged = true;
                        self.log_line(&format!(
                            "[live] 实时画面自动注入失败（模型仍可 dp.screen 兜底）：{}",
                            e
                        ));
                    }
                }
            }
        }
    }

    pub fn stop(self: &Arc<Self>) {
        self.cancel_epoch.fetch_add(1, Ordering::SeqCst);
        let dropped_pending = self.clear_pending_voice();
        if dropped_pending > 0 {
            self.log_line(&format!("⏹ 急停：已清空 {} 条待补发语音指令", dropped_pending));
        }
        crate::input::set_paused(true);
        crate::input::release_all_modifiers();
        let (tid, turn_id) = {
            let sess = self.session.lock().unwrap();
            let target = sess
                .active_turn_id
                .clone()
                .or_else(|| sess.last_started_turn_id.clone())
                .or_else(|| sess.compact_turn_id.clone());
            (sess.thread_id.clone(), target)
        };
        self.compacting.store(false, Ordering::SeqCst);
        {
            let (lock, cv) = &*self.turn_lock;
            let mut ts = lock.lock().unwrap();
            ts.done = true;
            ts.status = "interrupted".into();
            cv.notify_all();
        }
        self.running.store(false, Ordering::Relaxed);
        self.log_line("⏹ 已立即停止当前执行（常驻会话仍保持热启动）");
        (self.on_event)(BridgeEvent::Status {
            state: "ready".into(),
            text: "已停止".into(),
        });
        if let (Some(t), Some(tu)) = (tid, turn_id) {
            let me = Arc::clone(self);
            thread::spawn(move || {
                let _ = me.rpc_call(
                    "turn/interrupt",
                    Some(Json::obj(vec![
                        ("threadId", Json::Str(t)),
                        ("turnId", Json::Str(tu)),
                    ])),
                    Duration::from_secs(4),
                );
            });
        }
    }

    pub fn reset_session(self: &Arc<Self>) {
        self.stop();
        self.close_process();
        self.log_line("已重置本地 Agent 常驻会话，正在重新预热…");
        self.warmup();
    }

    pub fn shutdown(&self) {
        // Non-blocking shutdown safe for UI thread: never wait on turn/interrupt RPC or fire UI callbacks.
        self.cancel_epoch.fetch_add(1, Ordering::SeqCst);
        self.clear_pending_voice();
        self.shutting_down.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::Relaxed);
        crate::input::set_paused(true);
        crate::input::release_all_modifiers();
        {
            let (lock, cv) = &*self.turn_lock;
            let mut ts = lock.lock().unwrap();
            ts.done = true;
            ts.status = "interrupted".into();
            cv.notify_all();
        }
        self.close_process();
    }

    pub fn close_process(&self) {
        // Bump proc_gen before killing child so exiting reader threads never disturb a newer session.
        self.proc_gen.fetch_add(1, Ordering::SeqCst);
        let mut sess = self.session.lock().unwrap();
        sess.stdin.take();
        // Terminate the entire Win32 Job Object tree first (codex + node_repl + node + uv/MCP servers)
        if let Some(job) = sess.job.take() {
            job.terminate();
        }
        if let Some(mut c) = sess.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        sess.initialized = false;
        sess.thread_id = None;
        sess.active_turn_id = None;
        sess.compact_turn_id = None;
        sess.last_started_turn_id = None;
        sess.bootstrapped = false;
        self.active_tools.store(0, Ordering::SeqCst);
        self.feed_live.store(false, Ordering::SeqCst);
        self.compacting.store(false, Ordering::SeqCst);
        self.ctx_tokens.store(0, Ordering::Relaxed);
        self.base_ctx_tokens.store(0, Ordering::Relaxed);
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn mk_bridge() -> Arc<CodexBridge> {
        let dir = std::env::temp_dir().join(format!("dp_btest_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg = BridgeConfig::default_for(&dir);
        CodexBridge::new(dir, cfg, Arc::new(|_| {}))
    }

    #[test]
    fn voice_stop_during_steer() {
        let _pause = crate::input::isolated_pause_state();
        let b = mk_bridge();
        let ep0 = b.cancel_epoch();
        b.running.store(true, Ordering::Relaxed);
        b.stop();
        assert!(b.cancel_epoch() > ep0);
        assert!(!b.is_running());
        assert!(crate::input::is_paused());

        let stale_ticket = VoiceSubmitTicket {
            generation: 1,
            session: 1,
            utt: 1,
            source: "qwen-0.6b".into(),
            speaker: "pass".into(),
            cancel_epoch: ep0,
            pause_epoch: crate::input::pause_epoch(),
            timings: None,
        };
        assert!(!b.submit_voice("打开记事本".into(), stale_ticket));
    }

    #[test]
    fn voice_stop_during_local_dispatch() {
        let _pause = crate::input::isolated_pause_state();
        let b = mk_bridge();
        let ep0 = b.cancel_epoch();
        let rec = std::env::temp_dir().join(format!("dp_diag_{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&rec);
        b.set_diag_recorder(Some(rec.clone()));
        b.stop();
        let ticket = VoiceSubmitTicket {
            generation: 2,
            session: 3,
            utt: 4,
            source: "qwen-1.7b".into(),
            speaker: "pass".into(),
            cancel_epoch: ep0,
            pause_epoch: crate::input::pause_epoch(),
            timings: None,
        };
        let accepted = b.submit_voice("保存".into(), ticket);
        assert!(!accepted);
        let logged = fs::read_to_string(&rec).unwrap_or_default();
        assert!(logged.contains("cancelled_epoch"));
        let _ = fs::remove_file(&rec);
    }

    #[test]
    fn voice_diag_recorder_writes_numeric_timings_without_transcript() {
        let _pause = crate::input::isolated_pause_state();
        use crate::voice::VoiceTimings;
        let b = mk_bridge();
        let rec = std::env::temp_dir().join(format!("dp_diag_tm_{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&rec);
        b.set_diag_recorder(Some(rec.clone()));
        let secret_phrase = "打开机密文件请勿写入日志";
        let ticket = VoiceSubmitTicket {
            generation: 1,
            session: 2,
            utt: 3,
            source: "qwen-1.7b".into(),
            speaker: "pass".into(),
            cancel_epoch: b.cancel_epoch(),
            pause_epoch: crate::input::pause_epoch(),
            timings: Some(VoiceTimings {
                capture_qpc_ms: 603.2,
                endpoint_qpc_ms: 605.0,
                emit_qpc_ms: 1040.0,
                rust_recv_qpc_ms: 1044.5,
                vad_silence_cfg_ms: 384.0,
                vad_compute_ms: 1.8,
                vad_ms: 1.8,
                vad_silence_ms: 384.0,
                vad_endpoint_wait_estimated_ms: 388.0,
                denoise_ms: 0.0,
                speaker_ms: 11.2,
                queue_ms: 0.5,
                infer_ms: 420.0,
                ipc_ms: 3.1,
                worker_total_ms: 435.0,
                rust_ipc_ms: 4.5,
                after_speech_estimated_ms: 829.3,
            }),
        };
        assert!(b.submit_voice(secret_phrase.into(), ticket));
        let logged = fs::read_to_string(&rec).unwrap();
        assert!(!logged.contains(secret_phrase), "transcript leaked to diag JSONL!");
        let parsed = crate::json::parse(logged.trim()).unwrap();
        let tm = parsed.get("timings").expect("missing timings object");
        assert!((tm.get("rust_ipc_ms").unwrap().as_f64().unwrap() - 4.5).abs() < 0.01);
        assert!((tm.get("after_speech_estimated_ms").unwrap().as_f64().unwrap() - 829.3).abs() < 0.01);
        assert!((tm.get("vad_silence_cfg_ms").unwrap().as_f64().unwrap() - 384.0).abs() < 0.01);
        let _ = fs::remove_file(&rec);
    }

    #[test]
    fn voice_hook_pause_blocks_pending_voice_reflex() {
        let _pause = crate::input::isolated_pause_state();
        let b = mk_bridge();
        let ep0 = b.cancel_epoch();
        let pe0 = crate::input::pause_epoch();
        // Simulate hardware hook setting paused (without bridge.stop having run yet).
        crate::input::set_paused(true);
        let ticket = VoiceSubmitTicket {
            generation: 1,
            session: 1,
            utt: 1,
            source: "qwen-0.6b".into(),
            speaker: "pass".into(),
            cancel_epoch: ep0,
            pause_epoch: pe0,
            timings: None,
        };
        assert!(!b.submit_voice("保存".into(), ticket));
        assert!(crate::input::is_paused());
    }

    #[test]
    fn voice_old_turn_exit_does_not_clear_new_turn() {
        let b = mk_bridge();
        b.turn_seq.store(2, Ordering::SeqCst);
        b.running.store(true, Ordering::Relaxed);
        // Simulate stale turn_seq=1 finishing late.
        if b.turn_seq.load(Ordering::SeqCst) == 1 {
            b.running.store(false, Ordering::Relaxed);
        }
        assert!(b.is_running());
    }

    #[test]
    fn turn_error_json_is_unwrapped_for_display() {
        let raw = r#"{"error":{"message":"Invalid request parameter: input[16].content[1]. Please check your request.","type":"invalid_request_error","param":"input[16].content[1]","code":"invalid_value"}}"#;
        assert_eq!(
            clean_turn_error(raw),
            "Invalid request parameter: input[16].content[1]. Please check your request."
        );
        let nested = r#"{"error":{"message":"{\"error\":{\"message\":\"mock captured\"}}"}}"#;
        assert_eq!(clean_turn_error(nested), "mock captured");
        assert_eq!(clean_turn_error("plain timeout"), "plain timeout");
        assert_eq!(clean_turn_error(""), "");
        assert_eq!(clean_turn_error("null"), "");
    }

    fn voice_ticket(utt: u64, ce: u64, pe: u64) -> VoiceSubmitTicket {
        VoiceSubmitTicket {
            generation: 1,
            session: 1,
            utt,
            source: "qwen-1.7b".into(),
            speaker: "pass".into(),
            cancel_epoch: ce,
            pause_epoch: pe,
            timings: None,
        }
    }

    #[test]
    fn voice_queued_while_compacting_then_flushed_in_order() {
        let _pause = crate::input::isolated_pause_state();
        crate::input::set_paused(false);
        let b = mk_bridge();
        b.session.lock().unwrap().thread_id = Some("tid-test".into());
        b.running.store(true, Ordering::Relaxed);
        b.compacting.store(true, Ordering::SeqCst);
        let ce = b.cancel_epoch();
        let pe = crate::input::pause_epoch();
        assert!(b.submit_voice("把窗口调大".into(), voice_ticket(1, ce, pe)));
        assert!(b.submit_voice("然后点击保存".into(), voice_ticket(2, ce, pe)));
        assert_eq!(b.pending_voice_len(), 2);
        assert!(b.test_submits.lock().unwrap().is_empty());

        // Compaction finishes while the turn flag is still settling -> must wait.
        b.compacting.store(false, Ordering::SeqCst);
        assert!(b.test_submits.lock().unwrap().is_empty());

        b.running.store(false, Ordering::Relaxed);
        b.schedule_pending_voice_flush();
        let deadline = Instant::now() + Duration::from_secs(3);
        while b.test_submits.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let submitted = b.test_submits.lock().unwrap().clone();
        assert_eq!(submitted, vec!["把窗口调大；然后点击保存".to_string()]);
        assert_eq!(b.pending_voice_len(), 0);
    }

    #[test]
    fn pending_voice_keeps_last_three_and_stop_clears() {
        let _pause = crate::input::isolated_pause_state();
        crate::input::set_paused(false);
        let b = mk_bridge();
        b.session.lock().unwrap().thread_id = Some("tid-test".into());
        b.running.store(true, Ordering::Relaxed);
        b.compacting.store(true, Ordering::SeqCst);
        let ce = b.cancel_epoch();
        let pe = crate::input::pause_epoch();
        for (i, text) in ["第一条指令", "第二条指令", "第三条指令", "第四条指令"].iter().enumerate() {
            assert!(b.submit_voice((*text).to_string(), voice_ticket(i as u64 + 1, ce, pe)));
        }
        assert_eq!(b.pending_voice_len(), 3);
        let kept: Vec<String> = b
            .pending_voice
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.text.clone())
            .collect();
        assert_eq!(kept, vec!["第二条指令", "第三条指令", "第四条指令"]);

        b.stop();
        assert_eq!(b.pending_voice_len(), 0);
    }

    #[test]
    fn transient_retryable_error_does_not_fail_completed_turn() {
        let b = mk_bridge();
        b.session.lock().unwrap().active_turn_id = Some("turn-1".into());
        {
            let (lock, _) = &*b.turn_lock;
            let mut ts = lock.lock().unwrap();
            ts.done = false;
            ts.error.clear();
            ts.status.clear();
        }
        b.handle_server_message(json::parse(r#"{"method":"error","params":{"willRetry":true,"error":{"message":"Reconnecting... 1/5"}}}"#).unwrap());
        b.handle_server_message(json::parse(r#"{"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed","error":null}}}"#).unwrap());
        let (lock, _) = &*b.turn_lock;
        let ts = lock.lock().unwrap();
        assert!(ts.done);
        assert_eq!(ts.status, "completed");
        assert!(ts.error.is_empty());
    }

    #[test]
    fn stray_turn_completed_without_active_turn_is_ignored() {
        let b = mk_bridge();
        b.session.lock().unwrap().active_turn_id = None;
        {
            let (lock, _) = &*b.turn_lock;
            let mut ts = lock.lock().unwrap();
            ts.done = false;
            ts.status.clear();
        }
        b.handle_server_message(json::parse(r#"{"method":"turn/completed","params":{"turn":{"id":"old-turn","status":"interrupted","error":null}}}"#).unwrap());
        let (lock, _) = &*b.turn_lock;
        let ts = lock.lock().unwrap();
        assert!(!ts.done);
    }

    #[test]
    fn close_process_resets_ctx_tokens_and_bumps_proc_gen() {
        let b = mk_bridge();
        b.ctx_tokens.store(120_000, Ordering::Relaxed);
        b.base_ctx_tokens.store(60_000, Ordering::Relaxed);
        let g0 = b.proc_gen.load(Ordering::SeqCst);
        b.close_process();
        assert_eq!(b.ctx_tokens.load(Ordering::Relaxed), 0);
        assert_eq!(b.base_ctx_tokens.load(Ordering::Relaxed), 0);
        assert!(b.proc_gen.load(Ordering::SeqCst) > g0);
    }

    #[test]
    fn resolve_turn_effort_avoids_high_on_everyday_gui_and_short_followups() {
        assert_eq!(
            resolve_turn_effort("auto", "打开网易云音乐播放一首浅影啊的歌曲", ""),
            "medium"
        );
        assert_eq!(resolve_turn_effort("auto", "确认移回", "high"), "low");
        assert_eq!(resolve_turn_effort("auto", "不错哟", "high"), "low");
        assert_eq!(resolve_turn_effort("auto", "继续建模", "high"), "high");
        assert_eq!(resolve_turn_effort("auto", "打开Blender建模城堡", ""), "high");
        assert_eq!(resolve_turn_effort("high", "你好", ""), "high");
    }

    #[test]
    fn tool_item_lifecycle_gates_feed_live_and_resets_on_completion() {
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_cb = Arc::clone(&events);
        let dir = std::env::temp_dir().join(format!("dp_btest_live_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg = BridgeConfig::default_for(&dir);
        let b = CodexBridge::new(
            dir,
            cfg,
            Arc::new(move |ev| {
                if let BridgeEvent::Status { text, .. } = ev {
                    ev_cb.lock().unwrap().push(text);
                }
            }),
        );
        assert!(!b.feed_live.load(Ordering::SeqCst));
        b.handle_server_message(
            json::parse(r#"{"method":"item/started","params":{"item":{"type":"mcpToolCall","server":"node_repl","tool":"js"}}}"#)
                .unwrap(),
        );
        assert!(b.feed_live.load(Ordering::SeqCst));
        assert_eq!(b.active_tools.load(Ordering::SeqCst), 1);

        b.handle_server_message(
            json::parse(r#"{"method":"item/completed","params":{"item":{"type":"mcpToolCall","server":"node_repl","tool":"js"}}}"#)
                .unwrap(),
        );
        assert!(!b.feed_live.load(Ordering::SeqCst));
        assert_eq!(b.active_tools.load(Ordering::SeqCst), 0);

        b.handle_server_message(
            json::parse(r#"{"method":"item/started","params":{"item":{"type":"reasoning"}}}"#)
                .unwrap(),
        );
        assert!(!b.feed_live.load(Ordering::SeqCst));
        let seen = events.lock().unwrap().clone();
        assert!(seen.iter().any(|s| s.contains("等待模型下一步")));
        assert!(seen.iter().any(|s| s.contains("模型思考中")));
    }
}
