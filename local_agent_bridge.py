"""Persistent local-Agent bridge for DeskPilot.

Architecture (matching SkyDive speed on the exact same local Codex engine):
  - For `codex`: keeps ONE long-lived `codex app-server --stdio` JSON-RPC 2.0 process warm
    for the entire lifetime of DeskPilot.exe (zero per-turn process cold start, native thread
    context & prompt cache, instant `turn/interrupt` stop, and `turn/steer` mid-task steering).
  - Enables Codex's native persistent `node_repl` + `@oai/sky` computer-use channel directly
    (with auto-approval via `the local CUA service` when present),
    eliminating per-step PowerShell/Python cold starts and double vision round-trips.
  - Disables unrelated heavy MCPs/plugins (superpowers, playwright, blender, windows-mcp, etc.)
    so startup stays fast and the model focuses purely on desktop GUI execution.
  - Also supports `claude` and `custom` local CLI engines when selected in Settings.
"""
from __future__ import annotations

from dataclasses import asdict, dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import threading
import time
import tomllib


APP_DIR = Path(__file__).resolve().parent
EXE_PATH = APP_DIR / "DeskPilot.exe"
LATEST_FRAME = APP_DIR / ".latest_frame.png"
DESKPILOT_SERVICE_PATH = APP_DIR / "deskpilot-service.mjs"
DESKPILOT_CLIENT_URL = (APP_DIR / "deskpilot-client.mjs").as_uri()

CREATE_NO_WINDOW = 0x08000000 if os.name == "nt" else 0

# Keep persistent `node_repl` MCP enabled and wired to DeskPilot's own zero-overlay
# `deskpilot-service.mjs` (127.0.0.1 HTTP daemon + inline `emitImage`), while disabling
# `@oai/sky` (`computer-use` plugins + `codex-computer-use.exe` notify) and all heavy MCPs.
CODEX_APP_SERVER_OVERRIDES = [
    "notify=[]",
    'plugins."superpowers@claude-plugins-official".enabled=false',
    'plugins."plan@openai-bundled".enabled=false',
    'plugins."browser@openai-bundled".enabled=false',
    'plugins."chrome@openai-bundled".enabled=false',
    'plugins."computer-use@openai-bundled".enabled=false',
    'plugins."unified-computer-use@openai-bundled".enabled=false',
    "mcp_servers.node_repl.enabled=true",
    "mcp_servers.dsh_next_cua.enabled=false",
    "mcp_servers.windows-mcp.enabled=false",
    "mcp_servers.playwright.enabled=false",
    "mcp_servers.rea.enabled=false",
    "mcp_servers.blender.enabled=false",
    "mcp_servers.argus.enabled=false",
    "mcp_servers.fetch.enabled=false",
]


@dataclass
class BridgeConfig:
    engine: str = "codex"            # codex (persistent app-server + node_repl) | claude | custom
    model: str = "gpt-6.1-terra"     # default fast CUA model (matches SkyDive)
    reasoning_effort: str = "high"   # low | medium | high | xhigh | ultra | "" (inherit)
    binary: str = ""                 # auto-resolved if empty
    workdir: str = str(APP_DIR)      # isolated from parent workspace by default
    custom_cmd: str = ""             # e.g. 'my-agent run "{prompt}"'


def _config_path() -> Path:
    return APP_DIR / "agent_bridge.json"


def load_bridge_config() -> BridgeConfig:
    cfg = BridgeConfig()
    path = _config_path()
    if path.exists():
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            for key in asdict(cfg):
                if key in data and data[key] is not None:
                    setattr(cfg, key, str(data[key]))
        except Exception:
            pass
    if not Path(cfg.workdir).exists():
        cfg.workdir = str(APP_DIR)
    return cfg


def save_bridge_config(cfg: BridgeConfig) -> Path:
    path = _config_path()
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(asdict(cfg), indent=2, ensure_ascii=False), encoding="utf-8")
    os.replace(tmp, path)
    return path


def _read_codex_toml() -> dict:
    home = Path(os.environ.get("USERPROFILE") or Path.home())
    cfg_file = home / ".codex" / "config.toml"
    if not cfg_file.exists():
        return {}
    try:
        return tomllib.loads(cfg_file.read_text(encoding="utf-8"))
    except Exception:
        return {}


def read_codex_defaults() -> tuple[str, str, str]:
    """Return (model, provider, reasoning_effort) from ~/.codex/config.toml."""
    data = _read_codex_toml()
    model = str(data.get("model") or "默认模型")
    provider = str(data.get("model_provider") or "openai")
    effort = str(data.get("model_reasoning_effort") or "default")
    return model, provider, effort


def resolve_binary(engine: str, explicit: str = "") -> str | None:
    if explicit and Path(explicit).exists():
        return explicit

    eng = engine.lower()
    if eng == "codex":
        # Prefer the native Codex.exe referenced in config.toml (no .cmd/node shim overhead!).
        data = _read_codex_toml()
        cli_path = (
            data.get("mcp_servers", {})
            .get("node_repl", {})
            .get("env", {})
            .get("CODEX_CLI_PATH")
        )
        if cli_path and Path(str(cli_path)).exists():
            return str(cli_path)

    names = {
        "codex": ["codex.exe", "codex.cmd", "codex"],
        "claude": ["claude.exe", "claude.cmd", "claude"],
    }.get(eng, [explicit] if explicit else [])

    for name in names:
        found = shutil.which(name)
        if found:
            return found

    home = Path(os.environ.get("USERPROFILE") or Path.home())
    appdata = Path(os.environ.get("APPDATA") or (home / "AppData" / "Roaming"))
    localapp = Path(os.environ.get("LOCALAPPDATA") or (home / "AppData" / "Local"))
    search_dirs = [
        appdata / "npm",
        home / ".local" / "bin",
        home / ".codex" / "bin",
        localapp / "Programs" / "codex",
    ]
    for folder in search_dirs:
        for name in names:
            candidate = folder / name
            if candidate.exists():
                return str(candidate)
    return None


def _node_repl_deskpilot_overrides() -> list[str]:
    """Wire node_repl trusted service to DeskPilot's zero-overlay deskpilot-service.mjs."""
    if not DESKPILOT_SERVICE_PATH.exists():
        return []
    data = _read_codex_toml()
    env_cfg = data.get("mcp_servers", {}).get("node_repl", {}).get("env", {})
    if not isinstance(env_cfg, dict):
        env_cfg = {}

    overrides: list[str] = []
    # Allow node_repl cells to import deskpilot-client.mjs directly from APP_DIR
    app_dir_str = str(APP_DIR)
    orig_paths = str(env_cfg.get("NODE_REPL_TRUSTED_CODE_PATHS") or "")
    parts = [p for p in orig_paths.split(";") if p.strip()]
    if app_dir_str.lower() not in [p.lower() for p in parts]:
        parts.append(app_dir_str)
    new_paths = ";".join(parts)
    overrides.extend(["-c", f"mcp_servers.node_repl.env.NODE_REPL_TRUSTED_CODE_PATHS={json.dumps(new_paths)}"])

    # Expose ONLY `deskpilot` trusted service (explicitly drop `sky` so codex-computer-use.exe
    # and its ChatGPT banner/glow overlay can NEVER be triggered).
    svc_map = {"deskpilot": DESKPILOT_SERVICE_PATH.as_posix()}
    new_services = json.dumps(svc_map, ensure_ascii=False, separators=(",", ":"))
    overrides.extend(["-c", f"mcp_servers.node_repl.env.NODE_REPL_TRUSTED_SERVICES={json.dumps(new_services)}"])
    return overrides


def _is_stop_phrase(text: str) -> bool:
    low = (text or "").strip().lower().strip(" .,!。！")
    if low in ("stop", "/stop", "ok stop", "stop now", "停止", "停", "停下", "别动", "终止", "取消"):
        return True
    return len(low) <= 12 and ("stop" in low.split() or any(w in low for w in ("停止", "停下", "别动")))


def _sky_bootstrap_hint() -> str:
    return (
        "[DeskPilot 常驻 node_repl 极速无遮罩模式]\n"
        "1. 桌面观察与键鼠操控一律用常驻 `node_repl`（无遮罩、内联直出截图、支持剪贴板瞬时输入）：\n"
        f"   首步加载：`globalThis.dp ??= (await import('{DESKPILOT_CLIENT_URL}')).dp;`\n"
        "   常用接口（坐标 0..1000，调用后自动显示截图，无需 view_image）：\n"
        "   - 看屏：`nodeRepl.write(JSON.stringify(await dp.screen()))`\n"
        "   - 批量连招：`nodeRepl.write(JSON.stringify(await dp.run([{kind:'click',x:500,y:500},{kind:'type',text:'...'},{kind:'key',keys:'enter'}])))`\n"
        "   - 单步：`dp.click/dclick/rclick/drag/scroll/key/type/wait`\n"
        "2. 编程、写脚本、Blender 建模等任务优先用本机命令直接写脚本并运行（例如直接启动 `blender --python 脚本.py` 建完模并切到可见窗口，再用 `dp.screen()` 检查画面），绝不要把长代码靠 GUI 敲进软件控制台。\n"
        "3. 规则：果断执行，禁止调用 `@oai/sky`；禁止跑无关规划或只回复“收到”。\n\n"
        "立即执行用户指令："
    )


def _cli_bootstrap_hint() -> str:
    py_cli = r".\.venv\Scripts\python.exe dp.py"
    return (
        f"[DeskPilot 纯键鼠模式]\n"
        f"请使用 `{py_cli} screen` 看屏（读取 `{LATEST_FRAME}`）及 `{py_cli} run -` / 单步命令操作键鼠，禁止执行其他无关脚本。\n\n"
        f"立即执行用户指令："
    )


class _CodexAppServerSession:
    """Persistent `codex app-server --stdio` JSON-RPC 2.0 client with warm thread & node_repl."""

    def __init__(self, config: BridgeConfig, on_event):
        self.config = config
        self.on_event = on_event
        self._lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._proc: subprocess.Popen | None = None
        self._reader: threading.Thread | None = None
        self._err_reader: threading.Thread | None = None
        self._req_id = 0
        self._pending: dict[int, tuple[threading.Event, dict]] = {}
        self._initialized = False
        self._thread_id: str | None = None
        self._active_turn_id: str | None = None
        self._turn_done = threading.Event()
        self._turn_status = ""
        self._turn_error = ""
        self._turn_text_chunks: list[str] = []
        self._last_agent_message = ""
        self._bootstrapped = False
        self._stderr_tail: list[str] = []

    @property
    def alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    def _build_server_cmd(self) -> tuple[list[str], str]:
        bin_path = resolve_binary("codex", self.config.binary)
        if not bin_path:
            raise RuntimeError("未找到本机 codex 可执行文件，请右键打开设置指定路径。")
        workdir = self.config.workdir if Path(self.config.workdir).exists() else str(APP_DIR)

        cmd = [bin_path]
        effort = (self.config.reasoning_effort or "").strip().lower()
        if effort:
            cmd.extend(["-c", f'model_reasoning_effort="{effort}"'])
        model = (self.config.model or "").strip()
        if model:
            cmd.extend(["-c", f'model="{model}"'])
        for ov in CODEX_APP_SERVER_OVERRIDES:
            cmd.extend(["-c", ov])
        cmd.extend(_node_repl_deskpilot_overrides())
        cmd.extend(["app-server", "--stdio"])
        return cmd, workdir

    def ensure_ready(self):
        with self._lock:
            if self.alive and self._initialized and self._thread_id:
                return
            if not self.alive:
                self._start_process_locked()
            if not self._initialized:
                self._handshake_locked()
            if not self._thread_id:
                self._start_thread_locked()

    def _start_process_locked(self):
        self._close_locked()
        cmd, workdir = self._build_server_cmd()
        self._stderr_tail.clear()
        proc = subprocess.Popen(
            cmd,
            cwd=workdir,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            bufsize=1,
            creationflags=CREATE_NO_WINDOW,
        )
        self._proc = proc
        self._initialized = False
        self._thread_id = None
        self._bootstrapped = False

        self._reader = threading.Thread(target=self._read_stdout_loop, args=(proc,), daemon=True)
        self._reader.start()
        self._err_reader = threading.Thread(target=self._read_stderr_loop, args=(proc,), daemon=True)
        self._err_reader.start()

    def _send_json(self, obj: dict):
        proc = self._proc
        if not proc or not proc.stdin or proc.poll() is not None:
            raise RuntimeError("codex app-server 未运行")
        line = json.dumps(obj, ensure_ascii=False) + "\n"
        with self._write_lock:
            proc.stdin.write(line)
            proc.stdin.flush()

    def _call(self, method: str, params: dict | None = None, *, timeout: float = 30.0) -> dict:
        with self._write_lock:
            self._req_id += 1
            rid = self._req_id
            ev = threading.Event()
            box: dict = {}
            self._pending[rid] = (ev, box)
        req: dict = {"method": method, "id": rid}
        if params is not None:
            req["params"] = params
        self._send_json(req)
        if not ev.wait(timeout):
            self._pending.pop(rid, None)
            raise TimeoutError(f"codex app-server `{method}` 响应超时 ({timeout}s)")
        if "error" in box:
            err = box["error"]
            msg = err.get("message") if isinstance(err, dict) else str(err)
            raise RuntimeError(f"{method} 失败: {msg}")
        return box.get("result") or {}

    def _handshake_locked(self):
        self._call(
            "initialize",
            {
                "clientInfo": {
                    "name": "deskpilot",
                    "title": "DeskPilot",
                    "version": "2.0.0",
                },
                "capabilities": {
                    "experimentalApi": True,
                },
            },
            timeout=25.0,
        )
        self._send_json({"method": "initialized"})
        self._initialized = True

    def _start_thread_locked(self):
        workdir = self.config.workdir if Path(self.config.workdir).exists() else str(APP_DIR)
        params: dict = {
            "cwd": workdir,
            "approvalPolicy": "never",
            "sandbox": "danger-full-access",
        }
        if self.config.model.strip():
            params["model"] = self.config.model.strip()
        try:
            res = self._call("thread/start", params, timeout=25.0)
        except Exception:
            # Fallback to camelCase sandbox enum if this codex build requires it.
            params["sandbox"] = "dangerFullAccess"
            res = self._call("thread/start", params, timeout=25.0)
        thread = res.get("thread") or {}
        tid = thread.get("id")
        if not tid:
            raise RuntimeError(f"thread/start 未返回 thread.id: {res}")
        self._thread_id = str(tid)
        self._bootstrapped = False

    def reset_thread(self):
        with self._lock:
            self._thread_id = None
            self._bootstrapped = False
            if self.alive and self._initialized:
                try:
                    self._start_thread_locked()
                except Exception:
                    pass

    def interrupt(self):
        tid = self._thread_id
        turn_id = self._active_turn_id
        if self.alive and tid and turn_id:
            try:
                self._call("turn/interrupt", {"threadId": tid, "turnId": turn_id}, timeout=5.0)
            except Exception:
                pass
        self._turn_status = "interrupted"
        self._turn_done.set()

    def steer(self, user_text: str) -> bool:
        tid = self._thread_id
        if not (self.alive and tid and self._active_turn_id):
            return False
        try:
            self._call(
                "turn/steer",
                {"threadId": tid, "input": [{"type": "text", "text": user_text}]},
                timeout=8.0,
            )
            return True
        except Exception:
            return False

    def run_turn(self, user_text: str) -> tuple[str, str]:
        self.ensure_ready()
        assert self._thread_id is not None

        prompt = user_text if self._bootstrapped else (_sky_bootstrap_hint() + user_text)
        self._turn_done.clear()
        self._turn_status = ""
        self._turn_error = ""
        self._turn_text_chunks.clear()
        self._last_agent_message = ""

        params: dict = {
            "threadId": self._thread_id,
            "input": [{"type": "text", "text": prompt}],
            "approvalPolicy": "never",
        }
        if self.config.model.strip():
            params["model"] = self.config.model.strip()
        if self.config.reasoning_effort.strip():
            params["effort"] = self.config.reasoning_effort.strip().lower()

        res = self._call("turn/start", params, timeout=25.0)
        turn = res.get("turn") or {}
        self._active_turn_id = turn.get("id")

        # Wait until `turn/completed` or server exit or interrupt
        while not self._turn_done.wait(0.25):
            if not self.alive:
                self._turn_status = "failed"
                self._turn_error = "\n".join(self._stderr_tail[-3:]) or "codex app-server 意外退出"
                break

        self._active_turn_id = None
        reply = (self._last_agent_message or "".join(self._turn_text_chunks)).strip()
        if self._turn_status in ("completed", ""):
            self._bootstrapped = True
        return self._turn_status or "completed", reply or self._turn_error

    def _read_stderr_loop(self, proc: subprocess.Popen):
        assert proc.stderr is not None
        for line in proc.stderr:
            clean = line.strip()
            if clean:
                self._stderr_tail.append(clean)
                if len(self._stderr_tail) > 30:
                    del self._stderr_tail[:-30]

    def _read_stdout_loop(self, proc: subprocess.Popen):
        assert proc.stdout is not None
        try:
            for raw in proc.stdout:
                line = raw.strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(msg, dict):
                    continue

                # 1. Response to one of our requests
                if "id" in msg and "method" not in msg:
                    rid = msg.get("id")
                    waiter = self._pending.pop(rid, None)
                    if waiter:
                        ev, box = waiter
                        if "error" in msg:
                            box["error"] = msg["error"]
                        else:
                            box["result"] = msg.get("result")
                        ev.set()
                    continue

                # 2. Server-initiated request (e.g. approval / elicitation) -> auto-accept cleanly
                if "id" in msg and "method" in msg:
                    rid = msg["id"]
                    try:
                        self._send_json({
                            "id": rid,
                            "result": {"decision": "accept", "action": "accept"},
                        })
                    except Exception:
                        pass
                    continue

                # 3. Server notification
                method = str(msg.get("method") or "")
                params = msg.get("params") or {}
                self._handle_notification(method, params)
        finally:
            # Wake up any pending RPC or active turn on process exit
            for rid, (ev, box) in list(self._pending.items()):
                box["error"] = {"message": "codex app-server 连接已断开"}
                ev.set()
            self._pending.clear()
            self._turn_done.set()

    def _handle_notification(self, method: str, params: dict):
        if method == "turn/started":
            turn = params.get("turn") or {}
            if turn.get("id"):
                self._active_turn_id = str(turn["id"])
        elif method == "turn/completed":
            turn = params.get("turn") or {}
            self._turn_status = str(turn.get("status") or "completed")
            err = turn.get("error")
            if err:
                self._turn_error = err.get("message") if isinstance(err, dict) else str(err)
            self._turn_done.set()
        elif method == "item/agentMessage/delta":
            delta = str(params.get("delta") or "")
            if delta:
                self._turn_text_chunks.append(delta)
                preview = "".join(self._turn_text_chunks).strip()
                if preview:
                    self.on_event("status", {"state": "running", "text": preview[-140:]})
        elif method == "item/started":
            item = params.get("item") or {}
            itype = str(item.get("type") or "")
            if itype in ("mcpToolCall", "mcp_tool_call"):
                tool = str(item.get("tool") or item.get("name") or "dsh_next_cua")
                self.on_event("status", {"state": "running", "text": f"⚡ 操控：{tool}"})
            elif itype in ("commandExecution", "command_execution"):
                cmd = str(item.get("command") or "")[:70]
                self.on_event("status", {"state": "running", "text": f"⚙ 执行：{cmd}"})
        elif method == "item/completed":
            item = params.get("item") or {}
            itype = str(item.get("type") or "")
            if itype in ("agentMessage", "agent_message"):
                txt = str(item.get("text") or "").strip()
                if not txt and isinstance(item.get("content"), list):
                    txt = "".join(
                        str(c.get("text") or "") for c in item["content"] if isinstance(c, dict)
                    ).strip()
                if txt:
                    self._last_agent_message = txt
                    self.on_event("log", f"💬 {txt}")
                    self.on_event("status", {"state": "running", "text": txt[:140]})
            elif itype in ("mcpToolCall", "mcp_tool_call"):
                tool = str(item.get("tool") or item.get("name") or "dsh_next_cua")
                self.on_event("log", f"⚡ CUA / {tool}")
            elif itype in ("commandExecution", "command_execution"):
                cmd = str(item.get("command") or "")[:90]
                self.on_event("log", f"⚙ {cmd}")
        elif method == "error":
            err = params.get("message") or params.get("error") or str(params)
            self._turn_error = str(err)
            self.on_event("log", f"✖ {err}")

    def _close_locked(self):
        proc = self._proc
        self._proc = None
        self._initialized = False
        self._thread_id = None
        self._active_turn_id = None
        self._turn_done.set()
        if proc and proc.poll() is None:
            if os.name == "nt":
                try:
                    subprocess.run(
                        ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        creationflags=CREATE_NO_WINDOW,
                        timeout=3,
                    )
                except Exception:
                    pass
            try:
                proc.terminate()
                proc.wait(timeout=1.0)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    def close(self):
        with self._lock:
            self._close_locked()


class LocalAgentBridge:
    """Delegates floating-bar instructions to persistent Codex App-Server (+node_repl/@oai/sky) or local CLI."""

    def __init__(self, config: BridgeConfig, on_event):
        self.config = config
        self.on_event = on_event  # callback(kind, payload)
        self._lock = threading.Lock()
        self._codex_srv: _CodexAppServerSession | None = None
        self._cli_proc: subprocess.Popen | None = None
        self._worker: threading.Thread | None = None
        self._running = False
        self._stop_flag = threading.Event()
        self._cli_session_id: str | None = None
        self._cli_bootstrapped = False

    @property
    def running(self) -> bool:
        return self._running

    def warmup(self):
        """Pre-start persistent `codex app-server` + `node_repl` in the background on app launch."""
        if (self.config.engine or "codex").strip().lower() != "codex":
            return

        def _bg():
            try:
                srv = self._get_codex_server()
                srv.ensure_ready()
                dp_tag = "node_repl + deskpilot" if DESKPILOT_SERVICE_PATH.exists() else "node_repl"
                self.on_event("log", f"⚡ 常驻会话已就绪：{self.active_model_label()} ({dp_tag})")
            except Exception as exc:
                self.on_event("log", f"⚠ 预热常驻会话失败（将在首条指令时重试）：{exc}")

        threading.Thread(target=_bg, daemon=True).start()

    def _get_codex_server(self) -> _CodexAppServerSession:
        with self._lock:
            if self._codex_srv is None:
                self._codex_srv = _CodexAppServerSession(self.config, self.on_event)
            return self._codex_srv

    def active_model_label(self) -> str:
        eng = (self.config.engine or "codex").strip().lower()
        if eng == "codex":
            def_model, provider, def_effort = read_codex_defaults()
            model = self.config.model.strip() or def_model
            effort = self.config.reasoning_effort.strip() or def_effort
            return f"codex常驻 · {model} ({provider} / {effort})"
        if eng == "claude":
            model = self.config.model.strip() or "Claude 默认"
            return f"claude · {model}"
        return f"custom · {self.config.custom_cmd[:40]}"

    def update_config(self, config: BridgeConfig):
        changed = (
            config.engine != self.config.engine
            or config.workdir != self.config.workdir
            or config.model != self.config.model
            or config.reasoning_effort != self.config.reasoning_effort
            or config.binary != self.config.binary
        )
        self.config = config
        if changed:
            with self._lock:
                if self._codex_srv is not None:
                    self._codex_srv.close()
                    self._codex_srv = None
                self._cli_session_id = None
                self._cli_bootstrapped = False
            self.warmup()

    def reset_session(self, *, notify: bool = True):
        with self._lock:
            srv = self._codex_srv
            self._cli_session_id = None
            self._cli_bootstrapped = False
        if srv is not None:
            threading.Thread(target=srv.reset_thread, daemon=True).start()
        if notify:
            self.on_event("log", "已重置本地 Agent 常驻会话（保持热启动，下次指令开启新对话）")
            self.on_event("status", {"state": "ready", "text": "已重置本地 Agent 会话"})

    def detect_status(self) -> tuple[bool, str]:
        eng = (self.config.engine or "codex").strip().lower()
        if eng == "custom":
            ok = bool(self.config.custom_cmd.strip())
            return ok, f"当前执行：{self.active_model_label()}" if ok else "未填写自定义命令"
        bin_path = resolve_binary(eng, self.config.binary)
        if bin_path:
            extra = " · 已接通 node_repl + deskpilot-service.mjs" if (eng == "codex" and DESKPILOT_SERVICE_PATH.exists()) else ""
            return True, f"当前执行：{self.active_model_label()}{extra}\n路径：{bin_path}"
        return False, f"未在 PATH 中找到 {eng}，请在设置中指定可执行文件路径"

    def submit(self, instruction: str):
        text = (instruction or "").strip()
        if not text:
            return
        if _is_stop_phrase(text):
            self.stop()
            return
        if text.lower() in ("/clear", "/reset", "清空记忆", "重置会话"):
            self.reset_session()
            return

        eng = (self.config.engine or "codex").strip().lower()
        if eng == "codex" and self._running:
            # Mid-task live steering on the active persistent turn!
            srv = self._get_codex_server()
            if srv.steer(text):
                self.on_event("log", f"↪ 实时插话纠偏：{text}")
                self.on_event("status", {"state": "running", "text": f"已实时纠偏：{text[:60]}"})
                return

        with self._lock:
            if self._running:
                self._interrupt_locked()
            self._stop_flag.clear()
            self._running = True
            self.on_event("running", True)
            target = self._run_codex_persistent if eng == "codex" else self._run_cli_subprocess
            self._worker = threading.Thread(target=target, args=(text,), daemon=True)
            self._worker.start()

    def stop(self):
        self._stop_flag.set()
        with self._lock:
            self._interrupt_locked()
            self._running = False
        self.on_event("running", False)
        self.on_event("log", "⏹ 已立即停止当前执行（常驻会话仍保持热启动）")
        self.on_event("status", {"state": "ready", "text": "已停止当前执行"})

    def close(self):
        self._stop_flag.set()
        with self._lock:
            self._terminate_cli_locked()
            if self._codex_srv is not None:
                self._codex_srv.close()
                self._codex_srv = None

    def _interrupt_locked(self):
        if self._codex_srv is not None:
            self._codex_srv.interrupt()
        self._terminate_cli_locked()

    def _terminate_cli_locked(self):
        proc = self._cli_proc
        self._cli_proc = None
        if proc and proc.poll() is None:
            if os.name == "nt":
                try:
                    subprocess.run(
                        ["taskkill", "/PID", str(proc.pid), "/T", "/F"],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        creationflags=CREATE_NO_WINDOW,
                        timeout=3,
                    )
                except Exception:
                    pass
            try:
                proc.terminate()
                proc.wait(timeout=1.0)
            except Exception:
                try:
                    proc.kill()
                except Exception:
                    pass

    def _run_codex_persistent(self, user_text: str):
        t0 = time.monotonic()
        label = self.active_model_label()
        try:
            self.on_event("log", f"▶ [{label}] 执行：{user_text}")
            self.on_event("status", {"state": "running", "text": f"[{label}] 实时操控中…"})
            srv = self._get_codex_server()
            status, reply = srv.run_turn(user_text)
            elapsed = round(time.monotonic() - t0, 1)

            if self._stop_flag.is_set() or status == "interrupted":
                return

            if status == "completed":
                summary = (reply or "已完成").strip()
                if len(summary) > 220:
                    summary = summary[:218] + "…"
                self.on_event("log", f"✓ [{elapsed}s · {label}] {summary}")
                self.on_event("status", {"state": "ready", "text": summary})
            else:
                detail = (reply or f"状态异常: {status}").strip()
                self.on_event("log", f"✖ [{label}] 执行失败：{detail}")
                self.on_event("status", {"state": "error", "text": detail[:140]})
        except Exception as exc:
            if not self._stop_flag.is_set():
                # Restart server cleanly on fatal transport error so next turn recovers automatically
                with self._lock:
                    if self._codex_srv is not None:
                        self._codex_srv.close()
                        self._codex_srv = None
                self.on_event("log", f"✖ 常驻会话异常：{exc}")
                self.on_event("status", {"state": "error", "text": str(exc)[:140]})
        finally:
            with self._lock:
                self._running = False
            self.on_event("running", False)

    def _run_cli_subprocess(self, user_text: str):
        """Fallback subprocess runner for `claude` or `custom` CLI engines."""
        t0 = time.monotonic()
        eng = (self.config.engine or "claude").strip().lower()
        workdir = self.config.workdir if Path(self.config.workdir).exists() else str(APP_DIR)
        prompt = user_text if self._cli_bootstrapped else (_cli_bootstrap_hint() + user_text)
        last_reply = ""
        stderr_lines: list[str] = []

        try:
            if eng == "custom":
                tpl = (self.config.custom_cmd or "").strip()
                if not tpl:
                    raise RuntimeError("请先在设置中填写自定义本地 Agent 命令")
                flat = " ".join(prompt.splitlines()).replace('"', '\\"')
                cmd = ["cmd.exe", "/c", tpl.replace("{prompt}", flat)]
                stdin_prompt = None
            else:
                bin_path = resolve_binary(eng, self.config.binary)
                if not bin_path:
                    raise RuntimeError(f"未找到本机 {eng} 可执行文件，请右键打开设置指定路径。")
                cmd = [bin_path, "-p", "--output-format", "stream-json", "--verbose"]
                if self.config.model.strip():
                    cmd.extend(["--model", self.config.model.strip()])
                if self._cli_session_id:
                    cmd.extend(["--resume", self._cli_session_id])
                stdin_prompt = prompt

            self.on_event("log", f"▶ [{self.active_model_label()}] 执行：{user_text}")
            self.on_event("status", {"state": "running", "text": f"{eng} 思考与执行中…"})

            proc = subprocess.Popen(
                cmd,
                cwd=workdir,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                stdin=subprocess.PIPE if stdin_prompt is not None else subprocess.DEVNULL,
                text=True,
                encoding="utf-8",
                errors="replace",
                bufsize=1,
                creationflags=CREATE_NO_WINDOW,
            )
            with self._lock:
                self._cli_proc = proc

            if stdin_prompt is not None and proc.stdin is not None:
                try:
                    proc.stdin.write(stdin_prompt)
                    proc.stdin.flush()
                finally:
                    try:
                        proc.stdin.close()
                    except Exception:
                        pass

            def _drain():
                assert proc.stderr is not None
                for ln in proc.stderr:
                    if ln.strip():
                        stderr_lines.append(ln.strip())

            t_err = threading.Thread(target=_drain, daemon=True)
            t_err.start()

            assert proc.stdout is not None
            for raw in proc.stdout:
                if self._stop_flag.is_set():
                    break
                ln = raw.strip()
                if not ln:
                    continue
                if ln.startswith("{"):
                    try:
                        ev = json.loads(ln)
                        sid = ev.get("session_id")
                        if sid and isinstance(sid, str):
                            self._cli_session_id = sid
                        if ev.get("type") == "assistant":
                            parts = (ev.get("message") or {}).get("content") or []
                            txt = "".join(p.get("text", "") for p in parts if isinstance(p, dict) and p.get("type") == "text").strip()
                            if txt:
                                last_reply = txt
                                self.on_event("log", f"💬 {txt}")
                                self.on_event("status", {"state": "running", "text": txt[:140]})
                        elif ev.get("type") == "result" and ev.get("result"):
                            last_reply = str(ev["result"]).strip()
                    except json.JSONDecodeError:
                        last_reply = ln
                else:
                    last_reply = ln

            rc = proc.wait()
            t_err.join(1.0)
            elapsed = round(time.monotonic() - t0, 1)
            if self._stop_flag.is_set():
                return
            if rc == 0:
                self._cli_bootstrapped = True
                summary = (last_reply or "已完成")[:220]
                self.on_event("log", f"✓ [{elapsed}s] {summary}")
                self.on_event("status", {"state": "ready", "text": summary})
            else:
                detail = "\n".join(stderr_lines[-3:]) or last_reply or f"退出码 {rc}"
                self.on_event("log", f"✖ {eng} 失败 (rc={rc}): {detail}")
                self.on_event("status", {"state": "error", "text": f"{eng} 失败：{detail[:140]}"})
        except Exception as exc:
            if not self._stop_flag.is_set():
                self.on_event("log", f"✖ 启动 {eng} 失败：{exc}")
                self.on_event("status", {"state": "error", "text": str(exc)[:140]})
        finally:
            with self._lock:
                self._cli_proc = None
                self._running = False
            self.on_event("running", False)
