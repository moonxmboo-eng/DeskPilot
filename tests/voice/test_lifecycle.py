"""Lifecycle tests for v2 voice_worker_v2.py persistent control protocol (no mic / no GPU weights)."""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import threading
import time
import unittest

HERE = Path(__file__).resolve().parent.parent.parent
WORKER = HERE / "voice_worker_v2.py"


class WorkerLifecycleTests(unittest.TestCase):
    def _spawn(self, *extra_args: str) -> subprocess.Popen:
        return subprocess.Popen(
            [sys.executable, "-B", "-u", str(WORKER), "--stub", *extra_args],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            cwd=str(HERE),
        )

    def _send(self, proc: subprocess.Popen, obj: dict) -> None:
        assert proc.stdin is not None
        proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        proc.stdin.flush()

    def _recv_until(self, proc: subprocess.Popen, pred, timeout: float = 4.0) -> dict:
        assert proc.stdout is not None
        deadline = time.monotonic() + timeout
        buf: list[dict] = []
        while time.monotonic() < deadline:
            line = proc.stdout.readline()
            if not line:
                break
            line = line.strip()
            if not line:
                continue
            msg = json.loads(line)
            buf.append(msg)
            if pred(msg):
                return msg
        raise AssertionError(f"timed out waiting for expected message; saw={buf}")

    def test_waits_for_init_and_never_opens_mic_on_prewarm(self):
        proc = self._spawn()
        try:
            # Must emit nothing before receiving v2 init
            time.sleep(0.2)
            self.assertIsNone(proc.poll(), "worker exited prematurely before init")
            self._send(proc, {
                "v": 2, "kind": "init", "generation": 1, "request_id": 1,
                "profile": "qwen-0.6b", "device": "cuda:0",
            })
            ready = self._recv_until(proc, lambda m: m.get("kind") == "ready")
            self.assertEqual(ready["generation"], 1)
            self.assertEqual(ready["request_id"], 1)
            self.assertEqual(ready["mic"], "closed")
            self.assertEqual(ready["load_count"], 1)

            # Toggle listen on/off 5 times without reloading model
            for sess in range(1, 6):
                rid_on = sess * 10
                self._send(proc, {
                    "v": 2, "kind": "listen", "generation": 1,
                    "request_id": rid_on, "session": sess, "enabled": True,
                })
                m_on = self._recv_until(proc, lambda m: m.get("kind") == "mic" and m.get("request_id") == rid_on and m.get("state") == "listening")
                self.assertEqual(m_on["session"], sess)
                self._send(proc, {
                    "v": 2, "kind": "listen", "generation": 1,
                    "request_id": rid_on + 1, "session": sess, "enabled": False,
                })
                m_off = self._recv_until(proc, lambda m: m.get("kind") == "mic" and m.get("request_id") == rid_on + 1 and m.get("state") == "closed")
                self.assertEqual(m_off["session"], sess)
                self.assertEqual(m_off.get("load_count", 1), 1)

            # Shutdown cleanly
            self._send(proc, {"v": 2, "kind": "shutdown", "generation": 1, "request_id": 99})
            self._recv_until(proc, lambda m: m.get("kind") == "bye")
            self.assertEqual(proc.wait(timeout=3.0), 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            for p in (proc.stdin, proc.stdout, proc.stderr):
                if p is not None:
                    p.close()

    def test_switch_model_and_unload(self):
        proc = self._spawn()
        try:
            self._send(proc, {
                "v": 2, "kind": "init", "generation": 2, "request_id": 1,
                "profile": "qwen-0.6b", "device": "cuda:0",
            })
            self._recv_until(proc, lambda m: m.get("kind") == "ready")
            self._send(proc, {
                "v": 2, "kind": "switch_model", "generation": 2, "request_id": 2,
                "profile": "qwen-1.7b", "device": "cuda:0",
            })
            switched = self._recv_until(proc, lambda m: m.get("kind") == "ready" and m.get("request_id") == 2)
            self.assertEqual(switched["profile"], "qwen-1.7b")
            self.assertEqual(switched["mic"], "closed")

            self._send(proc, {"v": 2, "kind": "unload", "generation": 2, "request_id": 3})
            unloaded = self._recv_until(proc, lambda m: m.get("kind") == "model" and m.get("state") == "unloaded")
            self.assertEqual(unloaded["request_id"], 3)

            self._send(proc, {"v": 2, "kind": "shutdown", "generation": 2, "request_id": 4})
            self.assertEqual(proc.wait(timeout=3.0), 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            for p in (proc.stdin, proc.stdout, proc.stderr):
                if p is not None:
                    p.close()

    def test_reset_session_and_rejects_bad_protocol(self):
        proc = self._spawn()
        try:
            # Sending non-v2 before init must emit error, not crash or open mic
            self._send(proc, {"kind": "listen", "enabled": True})
            err = self._recv_until(proc, lambda m: m.get("kind") == "error")
            self.assertEqual(err.get("reason"), "protocol_error")

            self._send(proc, {
                "v": 2, "kind": "init", "generation": 1, "request_id": 1,
                "profile": "qwen-0.6b", "device": "cuda:0",
            })
            self._recv_until(proc, lambda m: m.get("kind") == "ready")
            self._send(proc, {"v": 2, "kind": "reset_session", "generation": 1, "request_id": 2, "session": 9})
            ack = self._recv_until(proc, lambda m: m.get("kind") == "session_reset" and m.get("request_id") == 2)
            self.assertEqual(ack["session"], 9)

            self._send(proc, {"v": 2, "kind": "shutdown", "generation": 1, "request_id": 3})
            self.assertEqual(proc.wait(timeout=3.0), 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            for p in (proc.stdin, proc.stdout, proc.stderr):
                if p is not None:
                    p.close()


    def test_reset_session_resumes_speech_and_drops_inflight_old_session(self):
        import types
        import numpy as np
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        emitted: list[dict] = []
        w.emitter.emit = lambda obj: emitted.append(dict(obj))
        w._generation = 1
        w._session = 1
        w._model_state = "ready"
        w._mic_state = "listening"
        w._mic_stop_event.clear()

        # Fake frontend yields one frame, and emits utterance only when block[0] < 0
        class _FakeFE:
            def push(self, block, rate, sample_index):
                evs = [types.SimpleNamespace(kind="frame", samples=block, speaker_samples=block, truncated=False, reason="")]
                if block.size > 0 and float(block[0]) < 0.0:
                    evs.append(types.SimpleNamespace(kind="utterance", samples=np.ones(8000, dtype=np.float32), speaker_samples=np.ones(8000, dtype=np.float32), truncated=False, reason=""))
                return evs
            def reset(self):
                pass

        # Fake decoder returns scripted items queued per feed call
        scripted_items = []
        class _FakeDec:
            def feed(self, samples, rate):
                if scripted_items:
                    return [scripted_items.pop(0)]
                return []
            def reset(self):
                pass

        class _FakeQwen:
            is_alive = True
            def __init__(self):
                self.cancel_calls = []
                self.gate = threading.Event()
                self.started = threading.Event()
            def cancel(self, **kw):
                self.cancel_calls.append(kw)
            def transcribe(self, key, audio, context="", timeout_sec=8.0):
                # Session 1 blocks until reset_session runs so we can verify stale final is dropped.
                if key[1] == 1:
                    self.started.set()
                    self.gate.wait(timeout=2.0)
                    return types.SimpleNamespace(ok=True, text="旧会话指令", error_code="")
                return types.SimpleNamespace(ok=True, text="新会话打开记事本", error_code="")

        fake_qwen = _FakeQwen()
        w._frontend = _FakeFE()
        w._decoder = _FakeDec()
        w._qwen = fake_qwen
        w._speaker_policy_mode = "preserve_owner_lock"

        # 1) Session 1 partial & stop
        scripted_items.append({"text": "打开", "stopped": False, "final": False})
        w._process_audio_block(np.ones(512, dtype=np.float32), 16000, 0, generation=1)
        scripted_items.append({"text": "停", "stopped": True, "final": True})
        w._process_audio_block(np.ones(512, dtype=np.float32), 16000, 512, generation=1)
        self.assertTrue(any(m.get("kind") == "stop" and m.get("session") == 1 for m in emitted))

        # Start an in-flight _finalize_utterance on session 1 before reset_session
        old_ev = types.SimpleNamespace(kind="utterance", samples=np.ones(8000, dtype=np.float32), speaker_samples=np.ones(8000, dtype=np.float32), truncated=False, reason="")
        t_old = threading.Thread(target=w._finalize_utterance, args=(1, 1, 99, old_ev, "旧预览"), daemon=True)
        t_old.start()
        self.assertTrue(fake_qwen.started.wait(timeout=1.0))

        # 2) reset_session -> session 2 (NO close/reopen of mic!)
        w._handle_command({"v": 2, "kind": "reset_session", "generation": 1, "request_id": 10, "session": 2})
        fake_qwen.gate.set()
        t_old.join(timeout=2.0)

        # In-flight session 1 utterance must NOT emit final/review/blocked
        self.assertFalse(any(m.get("session") == 1 and m.get("utt") == 99 and m.get("kind") in ("final", "review", "blocked") for m in emitted))

        # 3) Continue feeding audio blocks with NO reopen; events MUST carry session=2!
        emitted.clear()
        scripted_items.append({"text": "新建", "stopped": False, "final": False})
        w._process_audio_block(np.ones(512, dtype=np.float32), 16000, 1024, generation=1)
        scripted_items.append({"text": "停下", "stopped": True, "final": True})
        w._process_audio_block(np.ones(512, dtype=np.float32), 16000, 1536, generation=1)
        self.assertTrue(any(m.get("kind") == "partial" and m.get("session") == 2 and m.get("text") == "新建" for m in emitted))
        self.assertTrue(any(m.get("kind") == "stop" and m.get("session") == 2 and m.get("text") == "停下" for m in emitted))

        # 4) Verify non-stop utterance after reset_session dispatches with session=2 (using fake verify_speaker)
        emitted.clear()
        import voice_policy as vp
        orig_verify = vp.verify_speaker
        try:
            vp.verify_speaker = lambda *a, **kw: vp.SpeakerDecision(status="pass", score=0.85, threshold=0.4, voiced_sec=0.8, reason="speaker_pass")
            w._stopped_utts.clear()
            w._active_utt_id = 0
            w._active_utt_preview = "打开记事本"
            w._process_audio_block(-np.ones(512, dtype=np.float32), 16000, 2048, generation=1)
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                if any(m.get("kind") == "final" and m.get("session") == 2 for m in emitted):
                    break
                time.sleep(0.02)
        finally:
            vp.verify_speaker = orig_verify
        self.assertTrue(
            any(m.get("kind") == "final" and m.get("session") == 2 and m.get("text") == "新会话打开记事本" for m in emitted),
            f"expected session=2 final after reset_session, got={emitted}",
        )

    def test_close_mic_timeout_reports_closing_and_error(self):
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        emitted: list[dict] = []
        w.emitter.emit = lambda obj: emitted.append(dict(obj))
        w._generation = 3
        w._session = 4
        w._mic_state = "listening"

        release = threading.Event()
        def _hung_mic():
            release.wait(timeout=2.0)

        thr = threading.Thread(target=_hung_mic, daemon=True)
        thr.start()
        w._mic_thread = thr
        try:
            w._close_mic(session=4, request_id=7, emit_state=True, join_timeout=0.08)
            self.assertEqual(w._mic_state, "closing")
            mic_msgs = [m for m in emitted if m.get("kind") == "mic"]
            self.assertEqual(len(mic_msgs), 1)
            self.assertEqual(mic_msgs[0]["state"], "closing")
            self.assertEqual(mic_msgs[0]["reason"], "mic_close_timeout")
            self.assertEqual(mic_msgs[0]["request_id"], 7)
            self.assertFalse(any(m.get("kind") == "mic" and m.get("state") == "closed" for m in emitted))
            err_msgs = [m for m in emitted if m.get("kind") == "error"]
            self.assertTrue(any(m.get("reason") == "mic_close_timeout" and "state" not in m for m in err_msgs))
        finally:
            release.set()
            thr.join(timeout=2.0)


    def test_consecutive_close_mic_retains_hung_thread_and_blocks_reopen(self):
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        emitted: list[dict] = []
        w.emitter.emit = lambda obj: emitted.append(dict(obj))
        w._generation = 3
        w._session = 4
        w._mic_state = "listening"
        old_stop = threading.Event()
        w._mic_stop_event = old_stop

        release = threading.Event()
        def _hung_mic():
            release.wait(timeout=2.0)
            # Mirror _mic_loop finally cleanup
            late_close_sess = None
            with w._state_lock:
                if w._mic_thread is threading.current_thread():
                    w._mic_thread = None
                    w._mic_queue = None
                    if w._mic_state == "closing":
                        late_close_sess = w._closing_session or 4
                    w._mic_state = "closed"
                    w._closing_session = None
            if late_close_sess is not None:
                w.emitter.emit({"kind": "mic", "generation": 3, "session": late_close_sess, "state": "closed", "reason": "late_close"})

        thr = threading.Thread(target=_hung_mic, daemon=True)
        thr.start()
        w._mic_thread = thr
        try:
            # 1st close times out -> closing, thread ref retained, old_stop set
            w._close_mic(session=4, request_id=1, emit_state=True, join_timeout=0.05)
            self.assertEqual(w._mic_state, "closing")
            self.assertIs(w._mic_thread, thr)
            self.assertTrue(old_stop.is_set())

            # 2nd close while thread is still alive MUST keep reporting closing (never closed!)
            w._close_mic(session=4, request_id=2, emit_state=True, join_timeout=0.05)
            self.assertEqual(w._mic_state, "closing")
            self.assertIs(w._mic_thread, thr)
            mic_req2 = [m for m in emitted if m.get("kind") == "mic" and m.get("request_id") == 2]
            self.assertEqual(len(mic_req2), 1)
            self.assertEqual(mic_req2[0]["state"], "closing")
            self.assertEqual(mic_req2[0]["reason"], "mic_close_timeout")

            # Attempt to reopen while closing MUST be rejected without clearing old_stop
            w._open_mic(request_id=3, session=5)
            self.assertEqual(w._mic_state, "closing")
            self.assertTrue(old_stop.is_set())
            self.assertIs(w._mic_thread, thr)
            self.assertTrue(any(m.get("kind") == "error" and m.get("reason") == "mic_closing_in_progress" for m in emitted))
            self.assertFalse(any(m.get("kind") == "mic" and m.get("state") == "listening" for m in emitted))

            # Release old thread -> emits late_close
            release.set()
            thr.join(timeout=2.0)
            self.assertTrue(any(m.get("kind") == "mic" and m.get("state") == "closed" and m.get("reason") == "late_close" for m in emitted))

            # Subsequent open gets a brand new unset stop_event and succeeds
            w._open_mic(request_id=4, session=6)
            self.assertIsNot(w._mic_stop_event, old_stop)
            self.assertTrue(old_stop.is_set())
            self.assertFalse(w._mic_stop_event.is_set())
            self.assertEqual(w._mic_state, "listening")
        finally:
            release.set()
            thr.join(timeout=2.0)

    def test_reset_session_does_not_retag_pre_reset_utterance_or_queued_blocks(self):
        import queue
        import types
        import numpy as np
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        w._generation = 1
        w._model_state = "ready"
        w._mic_state = "listening"
        w._session = 1

        # 1. Queue draining on reset_session
        mq = queue.Queue(maxsize=10)
        mq.put((np.zeros(160, dtype=np.float32), 0, False, 1))
        mq.put((np.zeros(160, dtype=np.float32), 160, False, 1))
        w._mic_queue = mq
        w._handle_command({"v": 2, "kind": "reset_session", "generation": 1, "request_id": 10, "session": 2})
        self.assertTrue(mq.empty())
        self.assertEqual(w._session, 2)

        # 2. Utterance segmented during session=2 must NOT be retagged to session=3
        w._session = 2
        finalize_calls: list[tuple[int, int]] = []
        w._finalize_utterance = lambda gen, sess, utt, ev, prev, stop_ev=None: finalize_calls.append((gen, sess))

        class _ResettingFrontend:
            def push(self, block, rate, idx):
                # Simulate reset_session arriving on another thread while push() runs
                w._session = 3
                return [
                    types.SimpleNamespace(
                        kind="utterance",
                        samples=np.zeros(1600, dtype=np.float32),
                        speaker_samples=np.zeros(1600, dtype=np.float32),
                        truncated=False,
                    )
                ]
            def reset(self):
                pass

        class _StubDecoder:
            def feed(self, s, r):
                return []
            def reset(self):
                pass

        w._frontend = _ResettingFrontend()
        w._decoder = _StubDecoder()
        w._process_audio_block(np.zeros(1600, dtype=np.float32), 16000, 0, generation=1, block_session=2)
        time.sleep(0.05)
        self.assertEqual(finalize_calls, [], f"pre-reset utterance leaked into finalize_utterance: {finalize_calls}")


    def test_finalize_utterance_emits_realtime_timings(self):
        import types
        import numpy as np
        import voice_policy as vp
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        emitted: list[dict] = []
        w.emitter.emit = lambda obj: emitted.append(dict(obj))
        w._generation = 1
        w._session = 5
        w._profile = "qwen-1.7b"

        class _StubQwen:
            is_alive = True
            def transcribe(self, key, audio, context="", timeout_sec=8.0):
                return types.SimpleNamespace(
                    ok=True, text="打开记事本", infer_ms=320.0, error_code="", message="",
                    meta={"queue_ms": 1.2, "ipc_ms": 3.4, "roundtrip_ms": 323.4},
                )
        w._qwen = _StubQwen()
        ev = types.SimpleNamespace(
            samples=np.zeros(16000, dtype=np.float32),
            speaker_samples=np.zeros(16000, dtype=np.float32),
            truncated=False,
            denoise_ms=2.5,
            vad_endpoint_wait_estimated_ms=416.0,
        )
        orig_verify = vp.verify_speaker
        vp.verify_speaker = lambda *a, **kw: vp.SpeakerDecision(status="pass", score=0.9, threshold=0.4, voiced_sec=1.0)
        try:
            w._finalize_utterance(1, 5, 11, ev, "打开记事本", vad_ms=1.8, capture_qpc_ms=100.0, endpoint_qpc_ms=590.0)
        finally:
            vp.verify_speaker = orig_verify

        finals = [m for m in emitted if m.get("kind") == "final"]
        self.assertEqual(len(finals), 1)
        tm = finals[0].get("timings")
        self.assertIsInstance(tm, dict)
        self.assertEqual(tm["capture_qpc_ms"], 100.0)
        self.assertEqual(tm["endpoint_qpc_ms"], 590.0)
        self.assertGreater(tm["emit_qpc_ms"], 0)
        self.assertEqual(tm["vad_silence_cfg_ms"], 384.0)
        self.assertEqual(tm["vad_compute_ms"], 1.8)
        self.assertEqual(tm["vad_ms"], 1.8)
        self.assertEqual(tm["vad_endpoint_wait_estimated_ms"], 416.0)
        self.assertEqual(tm["denoise_ms"], 2.5)
        self.assertEqual(tm["queue_ms"], 1.2)
        self.assertEqual(tm["infer_ms"], 320.0)
        self.assertEqual(tm["ipc_ms"], 3.4)


    def test_worker_rejects_stale_listen_epoch_out_of_order(self):
        import voice_worker_v2 as vw

        w = vw.PersistentVoiceWorker(resource_root=HERE, stub=True)
        emitted: list[dict] = []
        w.emitter.emit = lambda obj: emitted.append(dict(obj))
        w._generation = 2
        w._model_state = "ready"
        w._mic_state = "closed"
        w._last_listen_epoch = 0

        # Newer close (listen_epoch=2) arrives FIRST
        w._handle_command({"v": 2, "kind": "listen", "generation": 2, "request_id": 10, "session": 0, "listen_epoch": 2, "enabled": False})
        self.assertEqual(w._last_listen_epoch, 2)
        self.assertEqual(w._mic_state, "closed")

        # Stale open (listen_epoch=1) arrives OUT OF ORDER -> MUST be rejected!
        w._handle_command({"v": 2, "kind": "listen", "generation": 2, "request_id": 11, "session": 9, "listen_epoch": 1, "enabled": True})
        self.assertEqual(w._mic_state, "closed")
        self.assertEqual(w._mic_callbacks, 0)
        self.assertEqual(w._last_listen_epoch, 2)
        self.assertTrue(
            any(m.get("kind") == "mic" and m.get("reason") == "stale_listen_epoch" and m.get("state") == "closed" for m in emitted),
            f"expected stale_listen_epoch rejection, got={emitted}",
        )

        # A duplicate epoch, a different generation or an unversioned command must not bypass the close.
        base = dict(v=2, kind="listen", generation=2, request_id=12, session=10, enabled=True)
        for fields in ({}, {"listen_epoch": 2}, {"listen_epoch": -1}, {"listen_epoch": "4"},
                       {"generation": 1, "listen_epoch": 10}, {"enabled": "false", "listen_epoch": 10}):
            w._handle_command({**base, **fields})
            self.assertEqual((w._mic_state, w._mic_callbacks, w._last_listen_epoch), ("closed", 0, 2))

        # Fresh open (listen_epoch=3) succeeds normally
        w._handle_command({"v": 2, "kind": "listen", "generation": 2, "request_id": 12, "session": 10, "listen_epoch": 3, "enabled": True})
        self.assertEqual(w._mic_state, "listening")
        self.assertEqual(w._last_listen_epoch, 3)
        w._handle_command({**base, "listen_epoch": 2, "enabled": False})
        self.assertEqual((w._mic_state, w._session, w._last_listen_epoch), ("listening", 10, 3))


if __name__ == "__main__":
    unittest.main()
