"""ModelBest MiniCPM-o 5.5 cloud realtime ASR client & system load monitor.

Zero external dependencies beyond Python stdlib + numpy:
- Pure stdlib RFC 6455 TLS WebSocket client (`wss://api.modelbest.cn/v1/realtime?model=MiniCPM-o-5.5&mode=audio`)
- Sends 1-second 16 kHz mono float32 LE PCM chunks (no WAV header) per official o5_5 protocol
- Background low-overhead GPU/VRAM/CPU load monitor for automatic cloud offload during gaming
"""
from __future__ import annotations

import base64
import ctypes
from dataclasses import dataclass
import hashlib
import json
import os
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
from typing import Any
from urllib.parse import urlparse

import numpy as np

DEFAULT_WS_URL = "wss://api.modelbest.cn/v1/realtime?model=MiniCPM-o-5.5&mode=audio"
DEFAULT_MODEL = "MiniCPM-o-5.5"
DEFAULT_ASR_SYSTEM_PROMPT = (
    "你是一个高精度语音转写引擎（ASR）。请严格逐字转写用户说出的中文或英文原话，"
    "保留自然标点，不要回答问题、不要解释、不要添加任何多余前缀或后缀。"
    "如果音频中没有清晰人声，只输出空字符串。"
)
CREATE_NO_WINDOW = 0x08000000 if sys.platform == "win32" else 0
UNIT_SAMPLES = 16000  # Official o5_5 spec: 1 second @ 16 kHz mono float32 LE PCM


@dataclass
class CloudAsrConfig:
    enabled: bool = False
    mode: str = "auto"  # "auto" | "cloud" | "local"
    provider: str = "modelbest"
    api_key: str = ""
    ws_url: str = DEFAULT_WS_URL
    model: str = DEFAULT_MODEL
    gpu_util_threshold: float = 70.0
    vram_util_threshold: float = 80.0
    cpu_util_threshold: float = 75.0
    local_slow_ms: float = 1200.0
    timeout_sec: float = 8.0
    fallback_local: bool = True

    @classmethod
    def from_dict(cls, data: dict[str, Any] | None) -> "CloudAsrConfig":
        if not isinstance(data, dict):
            return cls()
        return cls(
            enabled=bool(data.get("enabled", False)),
            mode=str(data.get("mode", "auto") or "auto").strip().lower(),
            provider=str(data.get("provider", "modelbest") or "modelbest").strip().lower(),
            api_key=str(data.get("api_key", "") or "").strip(),
            ws_url=str(data.get("ws_url", DEFAULT_WS_URL) or DEFAULT_WS_URL).strip(),
            model=str(data.get("model", DEFAULT_MODEL) or DEFAULT_MODEL).strip(),
            gpu_util_threshold=float(data.get("gpu_util_threshold", 70.0)),
            vram_util_threshold=float(data.get("vram_util_threshold", 80.0)),
            cpu_util_threshold=float(data.get("cpu_util_threshold", 75.0)),
            local_slow_ms=float(data.get("local_slow_ms", 1200.0)),
            timeout_sec=float(data.get("timeout_sec", 8.0)),
            fallback_local=bool(data.get("fallback_local", True)),
        )


@dataclass
class CloudAsrResult:
    ok: bool
    text: str = ""
    error_code: str = ""
    message: str = ""
    infer_ms: float = 0.0
    model: str = DEFAULT_MODEL
    request_id: str = ""


class _SimpleWebSocket:
    """Minimal RFC 6455 TLS WebSocket client using only Python stdlib."""

    def __init__(self, url: str, headers: dict[str, str], timeout: float = 8.0) -> None:
        parsed = urlparse(url)
        if parsed.scheme not in ("ws", "wss"):
            raise ValueError(f"unsupported websocket scheme: {parsed.scheme}")
        self._use_tls = parsed.scheme == "wss"
        self._host = parsed.hostname or ""
        if not self._host:
            raise ValueError("missing websocket host")
        self._port = parsed.port or (443 if self._use_tls else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"
        self._path = path
        self._headers = dict(headers)
        self._timeout = float(timeout)
        self._sock: socket.socket | None = None
        self._buf = bytearray()
        self.response_headers: dict[str, str] = {}

    def connect(self) -> None:
        raw = socket.create_connection((self._host, self._port), timeout=self._timeout)
        if self._use_tls:
            ctx = ssl.create_default_context()
            self._sock = ctx.wrap_socket(raw, server_hostname=self._host)
        else:
            self._sock = raw
        self._sock.settimeout(self._timeout)

        ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
        host_hdr = self._host if (self._use_tls and self._port == 443) or (not self._use_tls and self._port == 80) else f"{self._host}:{self._port}"
        lines = [
            f"GET {self._path} HTTP/1.1",
            f"Host: {host_hdr}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {ws_key}",
            "Sec-WebSocket-Version: 13",
        ]
        for k, v in self._headers.items():
            lines.append(f"{k}: {v}")
        req = ("\r\n".join(lines) + "\r\n\r\n").encode("utf-8")
        self._sock.sendall(req)

        # Read HTTP upgrade response headers, preserving any trailing WS frame bytes.
        while b"\r\n\r\n" not in self._buf:
            chunk = self._sock.recv(4096)
            if not chunk:
                raise ConnectionError("websocket handshake EOF")
            self._buf.extend(chunk)
            if len(self._buf) > 65536:
                raise ConnectionError("websocket handshake headers too large")

        sep_idx = self._buf.index(b"\r\n\r\n")
        header_bytes = bytes(self._buf[:sep_idx])
        del self._buf[: sep_idx + 4]

        header_lines = header_bytes.decode("latin1", errors="replace").split("\r\n")
        status_line = header_lines[0] if header_lines else ""
        parts = status_line.split(" ", 2)
        status_code = int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
        for line in header_lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                self.response_headers[k.strip().lower()] = v.strip()

        if status_code != 101:
            raise ConnectionError(f"websocket HTTP {status_code}: {status_line}")

        expected_accept = base64.b64encode(
            hashlib.sha1((ws_key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode("ascii")).digest()
        ).decode("ascii")
        got_accept = self.response_headers.get("sec-websocket-accept", "")
        if got_accept and got_accept != expected_accept:
            raise ConnectionError("websocket Sec-WebSocket-Accept mismatch")

    def _recv_exact(self, n: int, deadline: float) -> bytes:
        assert self._sock is not None
        while len(self._buf) < n:
            rem = deadline - time.perf_counter()
            if rem <= 0:
                raise TimeoutError("websocket recv timed out")
            self._sock.settimeout(max(0.05, rem))
            chunk = self._sock.recv(max(4096, n - len(self._buf)))
            if not chunk:
                raise EOFError("websocket closed by peer")
            self._buf.extend(chunk)
        out = bytes(self._buf[:n])
        del self._buf[:n]
        return out

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        assert self._sock is not None
        mask_key = os.urandom(4)
        length = len(payload)
        header = bytearray([0x80 | (opcode & 0x0F)])
        if length < 126:
            header.append(0x80 | length)
        elif length < 65536:
            header.append(0x80 | 126)
            header.extend(struct.pack("!H", length))
        else:
            header.append(0x80 | 127)
            header.extend(struct.pack("!Q", length))
        header.extend(mask_key)
        # Fast XOR masking
        masked = bytearray(length)
        for i in range(length):
            masked[i] = payload[i] ^ mask_key[i & 3]
        self._sock.sendall(bytes(header) + bytes(masked))

    def send_json(self, obj: dict[str, Any]) -> None:
        data = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self._send_frame(0x1, data)

    def recv_json(self, deadline: float) -> dict[str, Any] | None:
        fragments: list[bytes] = []
        while True:
            b1, b2 = self._recv_exact(2, deadline)
            fin = bool(b1 & 0x80)
            opcode = b1 & 0x0F
            masked = bool(b2 & 0x80)
            length = b2 & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2, deadline))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8, deadline))[0]
            mask_key = self._recv_exact(4, deadline) if masked else b""
            payload = self._recv_exact(length, deadline) if length > 0 else b""
            if masked and payload:
                payload = bytes(b ^ mask_key[i & 3] for i, b in enumerate(payload))

            if opcode == 0x8:  # Close
                return None
            if opcode == 0x9:  # Ping -> Pong
                try:
                    self._send_frame(0xA, payload)
                except Exception:
                    pass
                continue
            if opcode == 0xA:  # Pong
                continue
            if opcode in (0x1, 0x2, 0x0):
                fragments.append(payload)
                if fin:
                    raw_msg = b"".join(fragments)
                    return json.loads(raw_msg.decode("utf-8", errors="replace"))

    def close(self) -> None:
        if self._sock is not None:
            try:
                self._send_frame(0x8, b"")
            except Exception:
                pass
            try:
                self._sock.close()
            except Exception:
                pass
            self._sock = None


def encode_o55_audio_units(audio16: np.ndarray, *, trailing_silence_units: int = 1) -> list[str]:
    """Slice 16 kHz mono float32 audio into exact 1-second (16,000-sample) float32 LE base64 units."""
    arr = np.asarray(audio16, dtype=np.float32).reshape(-1)
    if arr.size == 0:
        return []
    arr = np.clip(arr, -1.0, 1.0)
    units: list[str] = []
    n_chunks = (arr.size + UNIT_SAMPLES - 1) // UNIT_SAMPLES
    for i in range(n_chunks):
        seg = arr[i * UNIT_SAMPLES : (i + 1) * UNIT_SAMPLES]
        if seg.size < UNIT_SAMPLES:
            padded = np.zeros(UNIT_SAMPLES, dtype=np.float32)
            padded[: seg.size] = seg
            seg = padded
        units.append(base64.b64encode(seg.astype("<f4", copy=False).tobytes()).decode("ascii"))
    if trailing_silence_units > 0:
        silence_b64 = base64.b64encode(np.zeros(UNIT_SAMPLES, dtype="<f4").tobytes()).decode("ascii")
        for _ in range(trailing_silence_units):
            units.append(silence_b64)
    return units


def clean_cloud_asr_text(raw: str) -> str:
    txt = str(raw or "").strip()
    for prefix in ("转写：", "转写:", "语音内容：", "语音内容:", "Transcript:", "ASR:"):
        if txt.startswith(prefix):
            txt = txt[len(prefix) :].strip()
    if len(txt) >= 2 and ((txt[0] == '"' and txt[-1] == '"') or (txt[0] == "“" and txt[-1] == "”")):
        txt = txt[1:-1].strip()
    return txt


class ModelBestO55Client:
    """Short-lived WebSocket ASR client for ModelBest MiniCPM-o 5.5 (`o5_5`)."""

    def __init__(self, cfg: CloudAsrConfig) -> None:
        self.cfg = cfg

    def transcribe(
        self,
        audio16: np.ndarray,
        *,
        timeout_sec: float | None = None,
    ) -> CloudAsrResult:
        t0 = time.perf_counter()
        if not self.cfg.api_key:
            return CloudAsrResult(ok=False, error_code="no_api_key", message="missing cloud_asr.api_key")
        units = encode_o55_audio_units(audio16, trailing_silence_units=1)
        if not units:
            return CloudAsrResult(ok=True, text="", infer_ms=0.0, model=self.cfg.model)

        timeout = float(timeout_sec if timeout_sec is not None else self.cfg.timeout_sec)
        deadline = t0 + max(2.0, timeout)
        ws = _SimpleWebSocket(
            self.cfg.ws_url,
            headers={"Authorization": f"Bearer {self.cfg.api_key}"},
            timeout=min(4.0, timeout),
        )
        req_id = ""
        try:
            ws.connect()
            req_id = ws.response_headers.get("x-request-id", "")
            ws.send_json(
                {
                    "type": "session.init",
                    "payload": {
                        "fc_duplex": False,
                        "system_prompt": DEFAULT_ASR_SYSTEM_PROMPT,
                        "use_tts": False,
                    },
                }
            )
            # Wait for session.created
            created = False
            while time.perf_counter() < deadline:
                ev = ws.recv_json(deadline)
                if ev is None:
                    break
                etype = str(ev.get("type") or "")
                if etype == "session.created":
                    created = True
                    break
                if etype == "error":
                    code = str(ev.get("code") or "session_error")
                    msg = str(ev.get("message") or ev)
                    return CloudAsrResult(
                        ok=False,
                        error_code=code,
                        message=msg,
                        infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                        model=self.cfg.model,
                        request_id=req_id,
                    )
            if not created:
                return CloudAsrResult(
                    ok=False,
                    error_code="session_init_failed",
                    message="did not receive session.created",
                    infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                    model=self.cfg.model,
                    request_id=req_id,
                )

            # Send 1-second PCM units
            for idx, b64_audio in enumerate(units):
                ws.send_json(
                    {
                        "type": "input.append",
                        "input": {
                            "input_id": f"unit_{idx:06d}",
                            "audio": b64_audio,
                        },
                    }
                )

            # Collect text deltas until response.done
            deltas: list[str] = []
            final_text = ""
            while time.perf_counter() < deadline:
                ev = ws.recv_json(deadline)
                if ev is None:
                    break
                etype = str(ev.get("type") or "")
                if etype == "response.output.delta":
                    kind = str(ev.get("kind") or "")
                    if kind == "text":
                        piece = ev.get("delta") or ev.get("text") or ev.get("content") or ""
                        if isinstance(piece, str) and piece:
                            deltas.append(piece)
                elif etype == "response.done":
                    done_txt = ev.get("text") or ev.get("full_text") or ""
                    if isinstance(done_txt, str) and done_txt.strip():
                        final_text = done_txt
                    break
                elif etype == "error":
                    code = str(ev.get("code") or "cloud_error")
                    msg = str(ev.get("message") or ev)
                    return CloudAsrResult(
                        ok=False,
                        error_code=code,
                        message=msg,
                        infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                        model=self.cfg.model,
                        request_id=req_id,
                    )
                elif etype == "session.closed":
                    break

            try:
                ws.send_json({"type": "session.close"})
            except Exception:
                pass

            text = clean_cloud_asr_text(final_text or "".join(deltas))
            return CloudAsrResult(
                ok=True,
                text=text,
                infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                model=self.cfg.model,
                request_id=req_id,
            )
        except TimeoutError as exc:
            return CloudAsrResult(
                ok=False,
                error_code="cloud_timeout",
                message=str(exc),
                infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                model=self.cfg.model,
                request_id=req_id,
            )
        except Exception as exc:
            return CloudAsrResult(
                ok=False,
                error_code="cloud_error",
                message=str(exc),
                infer_ms=round((time.perf_counter() - t0) * 1000.0, 2),
                model=self.cfg.model,
                request_id=req_id,
            )
        finally:
            ws.close()


class _FILETIME(ctypes.Structure):
    _fields_ = [("dwLowDateTime", ctypes.c_uint32), ("dwHighDateTime", ctypes.c_uint32)]


def _ft_to_int(ft: _FILETIME) -> int:
    return (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)


class SystemLoadMonitor:
    """Low-overhead GPU/VRAM/CPU load monitor for automatic cloud ASR offload under heavy load."""

    def __init__(self, poll_interval_sec: float = 2.5, cooldown_sec: float = 30.0) -> None:
        self._poll_interval = max(1.0, float(poll_interval_sec))
        self._cooldown_sec = max(5.0, float(cooldown_sec))
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

        self.gpu_util: float = 0.0
        self.vram_pct: float = 0.0
        self.cpu_util: float = 0.0
        self._last_cpu_times: tuple[int, int, int] | None = None
        self._local_slow_until: float = 0.0
        self._local_slow_reason: str = ""

    def start(self) -> None:
        with self._lock:
            if self._thread is not None and self._thread.is_alive():
                return
            self._stop.clear()
            self._thread = threading.Thread(target=self._loop, daemon=True, name="dp-load-mon")
            self._thread.start()

    def stop(self) -> None:
        self._stop.set()

    def _sample_cpu(self) -> float:
        if sys.platform != "win32":
            return 0.0
        try:
            idle = _FILETIME()
            kernel = _FILETIME()
            user = _FILETIME()
            if ctypes.windll.kernel32.GetSystemTimes(
                ctypes.byref(idle), ctypes.byref(kernel), ctypes.byref(user)
            ) == 0:
                return 0.0
            cur = (_ft_to_int(idle), _ft_to_int(kernel), _ft_to_int(user))
            prev = self._last_cpu_times
            self._last_cpu_times = cur
            if prev is None:
                return 0.0
            d_idle = cur[0] - prev[0]
            d_total = (cur[1] - prev[1]) + (cur[2] - prev[2])
            if d_total <= 0:
                return 0.0
            busy = max(0.0, min(100.0, (1.0 - (d_idle / d_total)) * 100.0))
            return round(busy, 1)
        except Exception:
            return 0.0

    def _sample_gpu(self) -> tuple[float, float]:
        try:
            out = subprocess.check_output(
                [
                    "nvidia-smi",
                    "--query-gpu=utilization.gpu,memory.used,memory.total",
                    "--format=csv,noheader,nounits",
                ],
                stderr=subprocess.DEVNULL,
                timeout=1.5,
                creationflags=CREATE_NO_WINDOW,
            )
            line = out.decode("utf-8", errors="replace").strip().splitlines()[0]
            parts = [p.strip() for p in line.split(",")]
            if len(parts) >= 3:
                util = float(parts[0])
                used = float(parts[1])
                total = max(1.0, float(parts[2]))
                return round(util, 1), round(used * 100.0 / total, 1)
        except Exception:
            pass
        return 0.0, 0.0

    def _loop(self) -> None:
        # Initial baseline sample for CPU delta
        self._sample_cpu()
        while not self._stop.is_set():
            cpu = self._sample_cpu()
            gpu, vram = self._sample_gpu()
            with self._lock:
                self.cpu_util = cpu
                self.gpu_util = gpu
                self.vram_pct = vram
            self._stop.wait(self._poll_interval)

    def note_local_result(self, ok: bool, infer_ms: float, error_code: str, slow_ms: float) -> None:
        now = time.perf_counter()
        if not ok and error_code in ("gpu_busy", "timeout", "gpu_unavailable", "worker_eof"):
            with self._lock:
                self._local_slow_until = now + self._cooldown_sec
                self._local_slow_reason = f"local_{error_code}"
        elif ok and slow_ms > 0 and infer_ms >= slow_ms:
            with self._lock:
                self._local_slow_until = now + self._cooldown_sec
                self._local_slow_reason = f"local_slow_{int(infer_ms)}ms"

    def should_use_cloud(self, cfg: CloudAsrConfig) -> tuple[bool, str]:
        if not cfg.enabled or not cfg.api_key:
            return False, "disabled"
        if cfg.mode == "cloud":
            return True, "mode_cloud"
        if cfg.mode == "local":
            return False, "mode_local"
        with self._lock:
            gpu = self.gpu_util
            vram = self.vram_pct
            cpu = self.cpu_util
            slow_until = self._local_slow_until
            slow_reason = self._local_slow_reason
        if gpu >= cfg.gpu_util_threshold:
            return True, f"gpu={gpu:.0f}%"
        if vram >= cfg.vram_util_threshold:
            return True, f"vram={vram:.0f}%"
        if cpu >= cfg.cpu_util_threshold:
            return True, f"cpu={cpu:.0f}%"
        if time.perf_counter() < slow_until:
            return True, slow_reason or "local_slow"
        return False, "low_load"
