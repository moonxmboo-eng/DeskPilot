"""Client managing the isolated Qwen3-ASR GPU subprocess over private JSONL stdin/stdout.

Key guarantees:
- Strips Agent API keys and Codex credentials from the child environment.
- Forces HF_HUB_OFFLINE=1 and TRANSFORMERS_OFFLINE=1.
- Bounds concurrency to 1 active + 2 queued; excess requests immediately return `gpu_busy`.
- Hard 8 s timeout; cancellation, timeout, error, and EOF wake every waiter immediately.
- Never silently falls back to CPU or another model profile, and never retries infinitely.
"""
from __future__ import annotations

import base64
from collections import deque
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
from typing import Any

import numpy as np

HERE = Path(__file__).resolve().parent
CREATE_NO_WINDOW = 0x08000000 if sys.platform == "win32" else 0
ABOVE_NORMAL_PRIORITY_CLASS = 0x00008000 if sys.platform == "win32" else 0
MAX_QUEUE_DEPTH = 2  # plus 1 in-flight = max 3 total

_STRIP_ENV_PREFIXES = ("OPENAI_", "DEEPSEEK_", "ANTHROPIC_", "GEMINI_", "CODEX_", "AZURE_OPENAI_")
_STRIP_ENV_EXACT = frozenset({"HF_TOKEN", "HUGGING_FACE_HUB_TOKEN", "DASHSCOPE_API_KEY"})


def build_child_env(base_env: dict[str, str] | None = None) -> dict[str, str]:
    src = dict(os.environ if base_env is None else base_env)
    cleaned: dict[str, str] = {}
    for k, v in src.items():
        up = k.upper()
        if up in _STRIP_ENV_EXACT or any(up.startswith(pfx) for pfx in _STRIP_ENV_PREFIXES):
            continue
        cleaned[k] = v
    cleaned["PYTHONUTF8"] = "1"
    cleaned["PYTHONIOENCODING"] = "utf-8"
    cleaned["HF_HUB_OFFLINE"] = "1"
    cleaned["TRANSFORMERS_OFFLINE"] = "1"
    cleaned["HF_HUB_DISABLE_TELEMETRY"] = "1"
    cleaned["TOKENIZERS_PARALLELISM"] = "false"
    return cleaned


@dataclass
class QwenResult:
    ok: bool
    key: tuple[int, int, int]
    text: str = ""
    error_code: str = ""
    message: str = ""
    infer_ms: float = 0.0
    profile: str = ""
    meta: dict[str, Any] = field(default_factory=dict)


class _Waiter:
    def __init__(self, key: tuple[int, int, int], payload: dict[str, Any]) -> None:
        self.key = key
        self.payload = payload
        self.event = threading.Event()
        self.cancelled = False
        self.result: QwenResult | None = None
        self.enqueued_at = time.perf_counter()
        self.dispatched_at = 0.0

    def resolve(self, res: QwenResult) -> None:
        if self.result is None:
            self.result = res
        self.event.set()


class QwenClient:
    def __init__(
        self,
        *,
        python_bin: Path | str | None = None,
        worker_script: Path | str | None = None,
        resource_root: Path | str | None = None,
    ) -> None:
        self.python_bin = Path(python_bin) if python_bin else (HERE / ".venv-qwen-asr" / "Scripts" / "python.exe")
        self.worker_script = Path(worker_script) if worker_script else (HERE / "qwen_worker.py")
        self.resource_root = Path(resource_root) if resource_root else HERE
        self._proc: subprocess.Popen | None = None
        self._ready_info: dict[str, Any] = {}
        self._ready_event = threading.Event()
        self._ready_error: str = ""
        self._generation = 0
        self._profile = ""
        self._lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._active: _Waiter | None = None
        self._queue: deque[_Waiter] = deque()
        self._dead = False
        self._stderr_tail: deque[str] = deque(maxlen=40)
        self._reader_thread: threading.Thread | None = None
        self._stderr_thread: threading.Thread | None = None

    @property
    def ready_info(self) -> dict[str, Any]:
        return dict(self._ready_info)

    @property
    def pid(self) -> int | None:
        return self._proc.pid if self._proc is not None else None

    @property
    def is_alive(self) -> bool:
        return self._proc is not None and self._proc.poll() is None and not self._dead

    def start(
        self,
        profile: str,
        *,
        device: str = "cuda:0",
        generation: int = 1,
        init_timeout_sec: float = 120.0,
    ) -> dict[str, Any]:
        self.shutdown()
        if not self.python_bin.is_file():
            raise FileNotFoundError(f"Qwen Python runtime missing: {self.python_bin}")
        if not self.worker_script.is_file():
            raise FileNotFoundError(f"qwen_worker.py missing: {self.worker_script}")

        with self._lock:
            self._generation = int(generation)
            self._profile = str(profile)
            self._ready_info = {}
            self._ready_error = ""
            self._ready_event.clear()
            self._dead = False
            self._active = None
            self._queue.clear()
            self._stderr_tail.clear()

        env = build_child_env()
        cmd = [
            str(self.python_bin),
            "-B",
            "-u",
            str(self.worker_script),
            "--resource-root",
            str(self.resource_root),
        ]
        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            cwd=str(self.resource_root),
            creationflags=CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY_CLASS,
            bufsize=0,
        )
        self._reader_thread = threading.Thread(target=self._read_stdout, daemon=True)
        self._stderr_thread = threading.Thread(target=self._drain_stderr, daemon=True)
        self._reader_thread.start()
        self._stderr_thread.start()

        self._send_json(
            {
                "v": 2,
                "kind": "init",
                "generation": self._generation,
                "profile": self._profile,
                "device": device,
            }
        )
        if not self._ready_event.wait(timeout=init_timeout_sec):
            self.shutdown()
            raise TimeoutError(f"Qwen worker init timed out after {init_timeout_sec}s")
        if self._ready_error:
            err = self._ready_error
            self.shutdown()
            raise RuntimeError(err)
        return dict(self._ready_info)

    def _send_json(self, obj: dict[str, Any]) -> bool:
        proc = self._proc
        if proc is None or proc.stdin is None:
            return False
        data = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")
        try:
            with self._write_lock:
                proc.stdin.write(data)
                proc.stdin.flush()
            return True
        except OSError:
            return False

    def _drain_stderr(self) -> None:
        proc = self._proc
        if proc is None or proc.stderr is None:
            return
        try:
            for raw in iter(proc.stderr.readline, b""):
                line = raw.decode("utf-8", errors="replace").strip()
                if line:
                    self._stderr_tail.append(line[:240])
        except Exception:
            pass

    def _fail_all_waiters(self, error_code: str, message: str) -> None:
        with self._lock:
            self._dead = True
            active = self._active
            self._active = None
            queued = list(self._queue)
            self._queue.clear()
        if not self._ready_event.is_set():
            self._ready_error = f"{error_code}: {message}"
            self._ready_event.set()
        if active is not None:
            active.resolve(QwenResult(ok=False, key=active.key, error_code=error_code, message=message))
        for w in queued:
            w.resolve(QwenResult(ok=False, key=w.key, error_code=error_code, message=message))

    def _dispatch_next(self) -> None:
        nxt: _Waiter | None = None
        with self._lock:
            if self._active is not None or self._dead:
                return
            while self._queue:
                cand = self._queue.popleft()
                if cand.cancelled:
                    cand.resolve(QwenResult(ok=False, key=cand.key, error_code="cancelled", message="cancelled"))
                    continue
                self._active = cand
                nxt = cand
                break
        if nxt is not None:
            nxt.dispatched_at = time.perf_counter()
            if not self._send_json(nxt.payload):
                self._fail_all_waiters("worker_eof", "stdin write failed")

    def _read_stdout(self) -> None:
        proc = self._proc
        if proc is None or proc.stdout is None:
            self._fail_all_waiters("worker_eof", "missing stdout")
            return
        try:
            while True:
                raw = proc.stdout.readline()
                if not raw:
                    break
                line = raw.decode("utf-8", errors="replace").strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except Exception:
                    continue
                kind = msg.get("kind")
                if kind == "ready":
                    if int(msg.get("generation", -1)) == self._generation:
                        self._ready_info = dict(msg)
                        self._ready_event.set()
                elif kind == "bye":
                    break
                elif kind in ("result", "error"):
                    if not self._ready_event.is_set() and "utt" not in msg:
                        self._ready_error = f"{msg.get('error_code', 'load_failed')}: {msg.get('message', '')}"
                        self._ready_event.set()
                        continue
                    msg_key = (
                        int(msg.get("generation", -1)),
                        int(msg.get("session", -1)),
                        int(msg.get("utt", -1)),
                    )
                    with self._lock:
                        active = self._active
                        if active is None:
                            continue
                        if active.key != msg_key:
                            # Reject mismatched generation/session/utt strictly.
                            if int(msg.get("generation", -1)) != active.key[0]:
                                active.resolve(
                                    QwenResult(
                                        ok=False,
                                        key=active.key,
                                        error_code="wrong_generation",
                                        message=f"got {msg_key}, expected {active.key}",
                                    )
                                )
                                self._active = None
                            else:
                                continue
                        else:
                            self._active = None
                            if active.cancelled:
                                active.resolve(QwenResult(ok=False, key=active.key, error_code="cancelled"))
                            elif kind == "result":
                                now_pc = time.perf_counter()
                                infer_ms = float(msg.get("infer_ms") or 0.0)
                                q_ms = max(0.0, (active.dispatched_at - active.enqueued_at) * 1000.0) if active.dispatched_at > 0 else 0.0
                                rt_ms = max(0.0, (now_pc - active.dispatched_at) * 1000.0) if active.dispatched_at > 0 else 0.0
                                ipc_ms = max(0.0, rt_ms - infer_ms)
                                meta_out = {k: v for k, v in msg.items() if k not in ("v", "kind", "text")}
                                meta_out["queue_ms"] = round(q_ms, 2)
                                meta_out["roundtrip_ms"] = round(rt_ms, 2)
                                meta_out["ipc_ms"] = round(ipc_ms, 2)
                                active.resolve(
                                    QwenResult(
                                        ok=True,
                                        key=active.key,
                                        text=str(msg.get("text") or ""),
                                        infer_ms=infer_ms,
                                        profile=str(msg.get("profile") or self._profile),
                                        meta=meta_out,
                                    )
                                )
                            else:
                                active.resolve(
                                    QwenResult(
                                        ok=False,
                                        key=active.key,
                                        error_code=str(msg.get("error_code") or "gpu_error"),
                                        message=str(msg.get("message") or ""),
                                        profile=self._profile,
                                    )
                                )
                    self._dispatch_next()
        finally:
            self._fail_all_waiters("worker_eof", "qwen worker exited")

    def transcribe(
        self,
        key: tuple[int, int, int],
        audio16: np.ndarray,
        context: str = "",
        *,
        timeout_sec: float = 8.0,
    ) -> QwenResult:
        gen, sess, utt = int(key[0]), int(key[1]), int(key[2])
        if gen != self._generation:
            return QwenResult(ok=False, key=key, error_code="wrong_generation", message=f"expected gen {self._generation}")
        arr = np.asarray(audio16, dtype="<f4").reshape(-1)
        if arr.size == 0 or arr.size > 16000 * 18 or not bool(np.all(np.isfinite(arr))):
            return QwenResult(ok=False, key=key, error_code="invalid_pcm", message="invalid audio buffer")

        payload = {
            "v": 2,
            "kind": "transcribe",
            "generation": gen,
            "session": sess,
            "utt": utt,
            "sample_rate": 16000,
            "n_samples": int(arr.size),
            "context": str(context or ""),
            "pcm_b64": base64.b64encode(arr.tobytes()).decode("ascii"),
        }
        waiter = _Waiter(key=(gen, sess, utt), payload=payload)
        with self._lock:
            if self._dead or self._proc is None:
                return QwenResult(ok=False, key=waiter.key, error_code="worker_eof", message="worker not running")
            if self._active is not None and len(self._queue) >= MAX_QUEUE_DEPTH:
                return QwenResult(ok=False, key=waiter.key, error_code="gpu_busy", message="GPU queue full")
            self._queue.append(waiter)
        self._dispatch_next()

        if not waiter.event.wait(timeout=timeout_sec):
            with self._lock:
                waiter.cancelled = True
                was_active = self._active is waiter
            if was_active:
                # Underlying GPU subprocess cannot be pre-empted mid-forward; terminate cleanly to prevent desync.
                self._fail_all_waiters("timeout", f"GPU worker timed out after {timeout_sec}s")
                self.shutdown(timeout_sec=1.0)
            return QwenResult(ok=False, key=waiter.key, error_code="timeout", message=f"timed out after {timeout_sec}s")
        assert waiter.result is not None
        return waiter.result

    def cancel(
        self,
        key: tuple[int, int, int] | None = None,
        *,
        generation: int | None = None,
        session: int | None = None,
    ) -> None:
        """Non-blocking cancellation: immediately invalidates matching active/queued requests."""
        to_resolve: list[_Waiter] = []
        with self._lock:
            def _match(w: _Waiter) -> bool:
                if key is not None:
                    return w.key == key
                if generation is not None and w.key[0] != generation:
                    return False
                if session is not None and w.key[1] != session:
                    return False
                return True

            if self._active is not None and _match(self._active):
                self._active.cancelled = True
                to_resolve.append(self._active)
            remaining: deque[_Waiter] = deque()
            for w in self._queue:
                if _match(w):
                    w.cancelled = True
                    to_resolve.append(w)
                else:
                    remaining.append(w)
            self._queue = remaining
        for w in to_resolve:
            w.resolve(QwenResult(ok=False, key=w.key, error_code="cancelled", message="cancelled"))

    def shutdown(self, timeout_sec: float = 2.0) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                try:
                    with self._write_lock:
                        proc.stdin.write(b'{"v":2,"kind":"shutdown"}\n')
                        proc.stdin.flush()
                except OSError:
                    pass
                try:
                    proc.stdin.close()
                except OSError:
                    pass
            try:
                proc.wait(timeout=timeout_sec)
            except subprocess.TimeoutExpired:
                proc.terminate()
                try:
                    proc.wait(timeout=1.5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=1.5)
        finally:
            self._fail_all_waiters("worker_eof", "shutdown")
            if self._reader_thread is not None:
                self._reader_thread.join(timeout=1.0)
            if self._stderr_thread is not None:
                self._stderr_thread.join(timeout=0.5)
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    try:
                        pipe.close()
                    except OSError:
                        pass
