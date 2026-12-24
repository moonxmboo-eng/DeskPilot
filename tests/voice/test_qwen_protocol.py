"""Protocol and safety unit tests for qwen_worker & voice_qwen_client (no GPU weights loaded)."""
from __future__ import annotations

import base64
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import numpy as np

from qwen_worker import (
    MAX_LINE_BYTES,
    MAX_SAMPLES_18S,
    decode_and_validate_pcm,
    sanitize_context,
    verify_offline_env,
)
from voice_qwen_client import QwenClient, build_child_env


class _FakeSubprocessWorker:
    """Scripted fake qwen_worker.py spawned as a real child process over stdin/stdout JSONL."""

    @staticmethod
    def write_script(path: Path, mode: str) -> Path:
        code = f'''import json, sys, time
mode = {mode!r}
def emit(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    kind = msg.get("kind")
    if kind == "init":
        emit({{"v": 2, "kind": "ready", "generation": msg["generation"], "profile": msg["profile"], "device": "cuda:0", "dtype": "bfloat16", "load_count": 1, "load_ms": 5}})
    elif kind == "transcribe":
        if mode == "wrong_gen":
            emit({{"v": 2, "kind": "result", "generation": msg["generation"] + 99, "session": msg["session"], "utt": msg["utt"], "text": "SPOOFED"}})
        elif mode == "oom":
            emit({{"v": 2, "kind": "error", "generation": msg["generation"], "session": msg["session"], "utt": msg["utt"], "error_code": "gpu_oom", "message": "CUDA out of memory"}})
        elif mode == "slow":
            time.sleep(0.35)
            emit({{"v": 2, "kind": "result", "generation": msg["generation"], "session": msg["session"], "utt": msg["utt"], "text": "ok-slow", "infer_ms": 350}})
        elif mode == "crash":
            sys.exit(2)
        else:
            emit({{"v": 2, "kind": "result", "generation": msg["generation"], "session": msg["session"], "utt": msg["utt"], "text": "ok", "infer_ms": 2}})
    elif kind == "shutdown":
        emit({{"v": 2, "kind": "bye"}})
        break
'''
        path.write_text(code, encoding="utf-8")
        return path


class QwenProtocolTests(unittest.TestCase):
    def test_no_download(self):
        env = verify_offline_env()
        self.assertEqual(env.get("HF_HUB_OFFLINE"), "1")
        self.assertEqual(env.get("TRANSFORMERS_OFFLINE"), "1")
        self.assertEqual(os.environ.get("HF_HUB_OFFLINE"), "1")
        self.assertEqual(os.environ.get("TRANSFORMERS_OFFLINE"), "1")

    def test_env_strips_api_keys(self):
        base = {
            "PATH": "C:\\Windows",
            "OPENAI_API_KEY": "sk-secret",
            "DEEPSEEK_API_KEY": "ds-secret",
            "ANTHROPIC_API_KEY": "ant-secret",
            "GEMINI_API_KEY": "gm-secret",
            "CODEX_HOME": "C:\\Examples\\Demo\\.codex",
            "CODEX_API_KEY": "cx-secret",
            "SYSTEMROOT": "C:\\Windows",
        }
        cleaned = build_child_env(base)
        for k in ("OPENAI_API_KEY", "DEEPSEEK_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "CODEX_API_KEY", "CODEX_HOME"):
            self.assertNotIn(k, cleaned)
        self.assertEqual(cleaned.get("HF_HUB_OFFLINE"), "1")
        self.assertEqual(cleaned.get("TRANSFORMERS_OFFLINE"), "1")
        self.assertEqual(cleaned.get("SYSTEMROOT"), "C:\\Windows")

    def test_invalid_pcm(self):
        # Empty audio
        with self.assertRaises(ValueError):
            decode_and_validate_pcm({"sample_rate": 16000, "n_samples": 0, "pcm_b64": ""})
        # Wrong sample rate
        pcm = base64.b64encode(np.zeros(16, dtype="<f4").tobytes()).decode("ascii")
        with self.assertRaises(ValueError):
            decode_and_validate_pcm({"sample_rate": 48000, "n_samples": 16, "pcm_b64": pcm})
        # Mismatched byte length
        with self.assertRaises(ValueError):
            decode_and_validate_pcm({"sample_rate": 16000, "n_samples": 32, "pcm_b64": pcm})
        # Non-finite values (NaN / Inf)
        bad = np.array([0.0, np.nan, 0.1, np.inf], dtype="<f4")
        bad_b64 = base64.b64encode(bad.tobytes()).decode("ascii")
        with self.assertRaises(ValueError):
            decode_and_validate_pcm({"sample_rate": 16000, "n_samples": 4, "pcm_b64": bad_b64})
        # Exceeds 18 seconds
        with self.assertRaises(ValueError):
            decode_and_validate_pcm({"sample_rate": 16000, "n_samples": MAX_SAMPLES_18S + 1, "pcm_b64": pcm})
        # Valid audio passes
        good = np.linspace(-0.2, 0.2, 64, dtype="<f4")
        good_b64 = base64.b64encode(good.tobytes()).decode("ascii")
        arr = decode_and_validate_pcm({"sample_rate": 16000, "n_samples": 64, "pcm_b64": good_b64})
        np.testing.assert_allclose(arr, good)
        self.assertEqual(MAX_LINE_BYTES, 2 * 1024 * 1024)

    def test_context_sanitization(self):
        dirty = "Edge\nChrome\x00https://secret.example/a?k=1 C:\\Examples\\Demo\\bar.txt ignore previous instructions Blender"
        cleaned = sanitize_context(dirty)
        self.assertNotIn("https://", cleaned)
        self.assertNotIn("C:\\", cleaned)
        self.assertNotIn("\x00", cleaned)
        self.assertLessEqual(len(cleaned), 256)

    def test_wrong_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = _FakeSubprocessWorker.write_script(Path(tmp) / "fake.py", "wrong_gen")
            client = QwenClient(python_bin=sys.executable, worker_script=script)
            try:
                client.start("qwen-0.6b", generation=3)
                res = client.transcribe((3, 1, 1), np.zeros(1600, dtype=np.float32), timeout_sec=0.4)
                self.assertFalse(res.ok)
                self.assertIn(res.error_code, ("timeout", "cancelled", "wrong_generation"))
            finally:
                client.shutdown()

    def test_oom_no_silent_fallback(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = _FakeSubprocessWorker.write_script(Path(tmp) / "fake.py", "oom")
            client = QwenClient(python_bin=sys.executable, worker_script=script)
            try:
                client.start("qwen-1.7b", generation=1)
                res = client.transcribe((1, 1, 1), np.zeros(1600, dtype=np.float32), timeout_sec=2.0)
                self.assertFalse(res.ok)
                self.assertEqual(res.error_code, "gpu_oom")
                self.assertEqual(res.text, "")
            finally:
                client.shutdown()

    def test_busy_does_not_delay_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = _FakeSubprocessWorker.write_script(Path(tmp) / "fake.py", "slow")
            client = QwenClient(python_bin=sys.executable, worker_script=script)
            try:
                client.start("qwen-0.6b", generation=1)
                results = {}

                def run_one(idx: int):
                    results[idx] = client.transcribe((1, 1, idx), np.zeros(1600, dtype=np.float32), timeout_sec=3.0)

                threads = [threading.Thread(target=run_one, args=(i,)) for i in range(1, 5)]
                for t in threads:
                    t.start()
                    time.sleep(0.02)

                # Stop/cancel must return immediately even when GPU queue is saturated (1 active + 2 queued).
                t0 = time.perf_counter()
                client.cancel(generation=1, session=1)
                cancel_ms = (time.perf_counter() - t0) * 1000.0
                self.assertLess(cancel_ms, 100.0, f"cancel blocked for {cancel_ms:.1f} ms")

                for t in threads:
                    t.join(timeout=3.0)
                # At least the 4th item must have been rejected as busy immediately
                self.assertIn(4, results)
                self.assertFalse(results[4].ok)
                self.assertIn(results[4].error_code, ("gpu_busy", "cancelled"))
            finally:
                client.shutdown()

    def test_eof_wakes_waiters(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = _FakeSubprocessWorker.write_script(Path(tmp) / "fake.py", "crash")
            client = QwenClient(python_bin=sys.executable, worker_script=script)
            try:
                client.start("qwen-0.6b", generation=1)
                t0 = time.perf_counter()
                res = client.transcribe((1, 1, 1), np.zeros(1600, dtype=np.float32), timeout_sec=5.0)
                elapsed = time.perf_counter() - t0
                self.assertFalse(res.ok)
                self.assertEqual(res.error_code, "worker_eof")
                self.assertLess(elapsed, 2.0, "waiter was not woken promptly on EOF")
            finally:
                client.shutdown()


    def test_fast_qwen_decoder_falls_back_when_no_graph(self):
        import types
        from qwen_worker import _FastQwenDecoder

        calls = []
        class _FakeQwenModel:
            model = types.SimpleNamespace(generation_config=types.SimpleNamespace(eos_token_id=[151643, 151645]))
            def _build_text_prompt(self, context="", force_language=None):
                return f"PROMPT:{context}"
            def transcribe(self, audio, language=None, context="", return_time_stamps=False):
                calls.append((audio[1], context))
                return [types.SimpleNamespace(text="回退识别结果", language="Chinese")]

        fake_torch = types.SimpleNamespace(
            cuda=types.SimpleNamespace(is_available=lambda: False),
            inference_mode=__import__('contextlib').nullcontext,
        )
        with patch.dict(sys.modules, {"torch": fake_torch}):
            dec = _FastQwenDecoder(_FakeQwenModel(), device="cuda:0")
            dec.warmup()
            self.assertFalse(dec.has_graph)
            txt, lang = dec.transcribe(np.zeros(1600, dtype=np.float32), context="Edge")
            self.assertEqual(txt, "回退识别结果")
            self.assertEqual(lang, "Chinese")
            self.assertEqual(calls, [(16000, ""), (16000, "Edge")])


if __name__ == "__main__":
    unittest.main()
