"""Medium-integrity local daemon and authenticated loopback bridge for DeskPilot.

Runs outside sandboxed MCP hosts (which often spawn stdio servers at Low integrity 0x1000)
so SendInput, global hotkeys, and WH_KEYBOARD_LL/WH_MOUSE_LL hooks operate normally against
regular Medium-integrity desktop windows, and one-time desktop approval persists across MCP
reconnects.
"""
import argparse
import asyncio
import base64
from collections import deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import tempfile
import threading
import time
import urllib.error
import urllib.request

from control import Controller, Refused


def state_dir():
    base = os.environ.get("LOCALAPPDATA") or tempfile.gettempdir()
    return Path(base) / "DeskPilot"


def state_path():
    return Path(__file__).resolve().parent / ".daemon.json"


def latest_frame_path():
    return Path(__file__).resolve().parent / ".latest_frame.png"


class _AsyncRunner:
    """Runs optional async Voice methods on a dedicated background event loop."""

    def __init__(self):
        self._loop = asyncio.new_event_loop()
        self._thread = threading.Thread(target=self._loop.run_forever, daemon=True)
        self._thread.start()

    def run(self, coro, timeout=30.0):
        return asyncio.run_coroutine_threadsafe(coro, self._loop).result(timeout=timeout)

    def close(self):
        self._loop.call_soon_threadsafe(self._loop.stop)
        self._thread.join(2)


class DaemonService:
    """Executes DeskPilot tool calls in-process with the same safety guards as server.py."""

    def __init__(self, surface, model=None, *, voice=False, on_activity=None):
        self.surface = surface
        self.controller = Controller(surface)
        self.model = model
        self.listener = None
        self._async = None
        self._on_activity = on_activity
        self._inbox_lock = threading.Lock()
        self._inbox: deque[str] = deque(maxlen=32)
        if voice:
            from voice import Voice
            self.listener = Voice(self.controller)
            self._async = _AsyncRunner()
        self._desktop_busy = threading.Lock()
        self._vision_busy = threading.Lock()

    def _emit_activity(self, state: str, text: str):
        if callable(self._on_activity):
            try:
                self._on_activity(state, text)
            except Exception:
                pass

    def push_instruction(self, text: str):
        clean = (text or "").strip()
        if not clean:
            return
        with self._inbox_lock:
            self._inbox.append(clean)
        self._emit_activity("waiting", f"待 Agent 读取指令：{clean}")

    def peek_instructions(self) -> list[str]:
        with self._inbox_lock:
            return list(self._inbox)

    def pop_instructions(self) -> list[str]:
        with self._inbox_lock:
            items = list(self._inbox)
            self._inbox.clear()
            return items

    def close(self):
        try:
            if self.listener and self._async:
                self._async.run(self.listener.close(), timeout=5.0)
        except Exception:
            pass
        if self._async:
            self._async.close()
        self.surface.close()

    def _save_latest_frame(self, png: bytes) -> str | None:
        try:
            path = latest_frame_path()
            path.parent.mkdir(parents=True, exist_ok=True)
            tmp = path.with_suffix(".tmp")
            tmp.write_bytes(png)
            os.replace(tmp, path)
            return str(path)
        except Exception:
            return None

    def call(self, name, arguments=None):
        arguments = arguments or {}
        if name == "desktop_request_control" and hasattr(self.surface, "request_control"):
            if arguments:
                raise Refused("This tool takes no arguments")
            self._emit_activity("waiting", "等待用户确认桌面授权…")
            res = self.surface.request_control()
            self._emit_activity("ready" if res.get("armed") else "paused",
                                "桌面已授权，等待 Agent 指令" if res.get("armed") else res.get("reason", "已暂停"))
            return res
        if name == "desktop_stop":
            self.controller.stop()
            if self.listener and self._async:
                self._async.run(self.listener.close(), timeout=5.0)
            self._emit_activity("paused", "Agent 已停止并暂停桌面控制")
            return self.surface.status()
        if name == "desktop_status":
            pending = self.peek_instructions()
            return {
                **self.surface.status(),
                "bridge": "daemon",
                "vision": self.model is not None,
                "voice": bool(self.listener),
                "listening": bool(self.listener and self.listener.active),
                "voice_pending": bool(self.listener and self.listener.pending),
                "speaking": bool(self.listener and self.listener.speaking),
                "pending_instructions": pending,
            }
        if name == "desktop_listen" and self.listener and self._async:
            self._emit_activity("running", "正在听取语音指令…")
            return self._async.run(self.listener.listen(), timeout=35.0)
        if self.listener and (self.listener.pending or self.listener.speaking) and name in ("desktop_act", "desktop_suggest"):
            raise Refused("Speech changed. Read desktop_listen and observe again.")
        if name == "desktop_suggest" and self.model is not None:
            if not self._vision_busy.acquire(blocking=False):
                raise Refused("Vision request already in progress")
            try:
                return self.controller.suggest(arguments["frame_id"], arguments["goal"], self.model)
            finally:
                self._vision_busy.release()
        if not self._desktop_busy.acquire(blocking=False):
            raise Refused("Desktop busy. Check status and observe again.")
        try:
            if name == "desktop_observe":
                self._emit_activity("running", "Agent 正在观察全屏画面…")
                meta, png = self.controller.observe()
                ctx_fn = getattr(getattr(self.surface, "driver", None), "desktop_context", None)
                os_ctx = ctx_fn() if callable(ctx_fn) else None
                if os_ctx:
                    meta["os_context"] = os_ctx
                frame_path = self._save_latest_frame(png)
                if frame_path:
                    meta["image_path"] = frame_path
                pending = self.pop_instructions()
                if pending:
                    meta["user_instructions"] = pending
                self._emit_activity("ready", f"已捕获全屏 ({meta['width']}×{meta['height']})")
                return {"meta": meta, "png_b64": base64.b64encode(png).decode("ascii")}
            if name == "desktop_act":
                action = arguments["action"]
                kind = action.get("kind", "action") if isinstance(action, dict) else "action"
                self._emit_activity("running", f"Agent 执行：{kind} {action}")
                res = self.controller.act(arguments["frame_id"], action)
                self._emit_activity("ready", f"已执行：{kind}")
                return res
            if name == "desktop_act_batch":
                actions = arguments.get("actions") or []
                if not isinstance(actions, list) or not actions:
                    raise Refused("actions must be a non-empty list")
                results = []
                frame_id = arguments.get("frame_id")
                for idx, action in enumerate(actions):
                    if not isinstance(action, dict) or not isinstance(action.get("kind"), str):
                        raise Refused("Invalid action in batch")
                    kind = action["kind"].strip().lower()
                    if kind == "wait":
                        secs = max(0.05, min(5.0, float(action.get("seconds", 0.3))))
                        self._emit_activity("running", f"等待 {secs:.2f}s ({idx + 1}/{len(actions)})")
                        time.sleep(secs)
                        results.append({"kind": "wait", "seconds": secs})
                        frame_id = None
                        continue
                    self._emit_activity("running", f"执行 {idx + 1}/{len(actions)}：{kind} {action}")
                    res = self.controller.act_direct(action)
                    results.append(res)
                    if idx < len(actions) - 1:
                        time.sleep(0.025)
                meta, png = self.controller.observe()
                ctx_fn = getattr(getattr(self.surface, "driver", None), "desktop_context", None)
                os_ctx = ctx_fn() if callable(ctx_fn) else None
                if os_ctx:
                    meta["os_context"] = os_ctx
                frame_path = self._save_latest_frame(png)
                if frame_path:
                    meta["image_path"] = frame_path
                self._emit_activity("ready", f"批量完成（共 {len(results)} 步）")
                out = {"ok": True, "steps": len(results), "results": results, "after": meta}
                if arguments.get("include_image"):
                    out["png_b64"] = base64.b64encode(png).decode("ascii")
                return out
        finally:
            self._desktop_busy.release()
        raise Refused("Unknown or disabled tool")


class DaemonServer:
    """Authenticated 127.0.0.1 JSON-RPC HTTP server hosting DaemonService."""

    def __init__(self, service, *, host="127.0.0.1", port=0, token=None, state_file=None):
        self.service = service
        self.token = token or secrets.token_hex(16)
        self.state_file = Path(state_file) if state_file is not None else state_path()
        expected_auth = "Bearer " + self.token
        daemon = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                return

            def _send(self, code, payload):
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _authorized(self):
                header = self.headers.get("Authorization", "")
                return secrets.compare_digest(header, expected_auth)

            def do_GET(self):
                if not self._authorized():
                    self._send(401, {"ok": False, "error": "Unauthorized"})
                    return
                if self.path == "/health":
                    st = daemon.service.surface.status()
                    self._send(200, {
                        "ok": True,
                        "pid": os.getpid(),
                        "build": st.get("build", "Skydive-r5"),
                        "scope": st.get("scope", "desktop"),
                        "voice": bool(daemon.service.listener),
                        "vision": daemon.service.model is not None,
                    })
                    return
                self._send(404, {"ok": False, "error": "Not found"})

            def do_POST(self):
                if not self._authorized():
                    self._send(401, {"ok": False, "error": "Unauthorized"})
                    return
                if self.path != "/rpc":
                    self._send(404, {"ok": False, "error": "Not found"})
                    return
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                    body = json.loads(self.rfile.read(length).decode("utf-8") or "{}")
                    result = daemon.service.call(body["tool"], body.get("arguments"))
                    self._send(200, {"ok": True, "result": result})
                except Refused as exc:
                    self._send(200, {"ok": False, "refused": True, "error": str(exc)})
                except Exception as exc:
                    self._send(200, {"ok": False, "refused": False, "error": str(exc)})

        self.httpd = ThreadingHTTPServer((host, port), Handler)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_address[1]
        self.url = f"http://{host}:{self.port}"

    def write_state(self):
        self.state_file.parent.mkdir(parents=True, exist_ok=True)
        st = self.service.surface.status()
        payload = {
            "url": self.url,
            "token": self.token,
            "pid": os.getpid(),
            "build": st.get("build", "Skydive-r5"),
            "scope": st.get("scope", "desktop"),
            "voice": bool(self.service.listener),
            "vision": self.service.model is not None,
        }
        tmp = self.state_file.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
        os.replace(tmp, self.state_file)

    def remove_state(self):
        try:
            if self.state_file.exists():
                data = json.loads(self.state_file.read_text(encoding="utf-8"))
                if data.get("pid") == os.getpid():
                    self.state_file.unlink()
        except Exception:
            pass

    def serve_forever(self):
        self.write_state()
        try:
            self.httpd.serve_forever()
        finally:
            self.remove_state()
            self.httpd.server_close()

    def shutdown(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.remove_state()


class BridgeClient:
    """Thin loopback client used by stdio MCP servers running in Low-integrity sandboxes."""

    def __init__(self, url, token, info=None):
        self.url = url.rstrip("/")
        self.token = token
        self.info = info or {}

    def _request(self, path, payload=None, timeout=30.0):
        data = None if payload is None else json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(
            self.url + path,
            data=data,
            headers={
                "Authorization": "Bearer " + self.token,
                "Content-Type": "application/json",
            },
            method="GET" if data is None else "POST",
        )
        # Bypass any system HTTP proxy for local 127.0.0.1 IPC.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def health(self, timeout=1.5):
        return self._request("/health", None, timeout=timeout)

    def call(self, tool, arguments=None, timeout=35.0):
        resp = self._request("/rpc", {"tool": tool, "arguments": arguments or {}}, timeout=timeout)
        if resp.get("ok"):
            return resp["result"]
        if resp.get("refused"):
            raise Refused(resp.get("error", "Refused by DeskPilot daemon"))
        raise RuntimeError(resp.get("error", "DeskPilot daemon error"))


def discover_daemon(state_file=None, timeout=1.5):
    path = Path(state_file) if state_file is not None else state_path()
    if not path.exists():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        client = BridgeClient(data["url"], data["token"], data)
        health = client.health(timeout=timeout)
        if health.get("ok"):
            client.info = health
            return client
    except Exception:
        return None
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--port", type=int, default=0, help="Local 127.0.0.1 port (default: ephemeral)")
    parser.add_argument("--single-window", action="store_true", help="Restrict authorization to a single window")
    parser.add_argument("--region", type=int, nargs=4, metavar=("X", "Y", "W", "H"),
                        help="Limit live capture and pointer input to a client rectangle (implies --single-window)")
    parser.add_argument("--vision", action="store_true", help="Enable the optional single-frame model tool")
    parser.add_argument("--voice", action="store_true", help="Enable on-demand local X-ASR speech input")
    args = parser.parse_args()

    model = None
    if args.vision:
        from vision import propose
        model = propose

    from live import LiveSurface
    scope = "window" if (args.single_window or args.region) else "desktop"
    surface = LiveSurface(region=args.region, scope=scope)
    service = DaemonService(surface, model, voice=args.voice)
    server = DaemonServer(service, port=args.port)
    st = surface.status()
    print(f"DeskPilot daemon ({st.get('build')}) listening on {server.url}")
    print(f"Scope: {scope} | Integrity: {st.get('uipi', {}).get('self', 'unknown')} | PID: {os.getpid()}")
    print(f"State file: {server.state_file}")
    print("Keep this window open while using DeskPilot MCP. Press Ctrl+C to stop.")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print("\nStopping DeskPilot daemon...")
    finally:
        service.close()


if __name__ == "__main__":
    main()
