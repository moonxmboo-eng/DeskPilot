"""Regression tests covering Critical and Important findings from final branch review."""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import numpy as np

from qwen_worker import sanitize_context
from tools.voice_bench import compare_runs
from tools.voice_bench_paired import ALLOWLIST_CONTEXT
from voice_audio import AudioFrontEnd
from voice_policy import SpeakerDecision, decide


class ReviewFixTests(unittest.TestCase):
    def test_allowlist_context_not_truncated_to_single_item(self):
        cleaned = sanitize_context(ALLOWLIST_CONTEXT)
        for token in ("Edge", "Chrome", "DeepSeek", "DeskPilot", "Python", "VS Code", "Wireshark"):
            self.assertIn(token, cleaned, f"missing allowlist term {token!r} in sanitized context: {cleaned!r}")

    def test_policy_fail_closed_and_one_sided_number_conflict(self):
        # Unknown speaker status must route to review (fail-closed), never final.
        dec = decide({"truncated": False, "gap": False}, SpeakerDecision(status="mystery_status"), {"text": "点击保存"})
        self.assertEqual(dec.action, "review")
        # One-sided number conflict between preview and final must route to review.
        dec_num = decide(
            {"truncated": False, "gap": False},
            SpeakerDecision(status="pass", score=0.8, threshold=0.4, voiced_sec=1.0),
            {"text": "删除文件", "preview_text": "删除3个文件"},
        )
        self.assertEqual(dec_num.action, "review")
        self.assertEqual(dec_num.reason, "preview_conflict")

    def test_audio_rate_switch_and_backward_sample_emit_gap(self):
        fe = AudioFrontEnd(vad_model=None)
        fe.push(np.zeros(4410, dtype=np.float32), 44100, 0)
        evs_sw = fe.push(np.zeros(4800, dtype=np.float32), 48000, 4410)
        self.assertTrue(any(e.kind == "gap" and e.reason == "rate_switch" for e in evs_sw))
        # Backward/overlapping sample index must emit gap instead of duplicating audio.
        evs_dup = fe.push(np.zeros(1600, dtype=np.float32), 48000, 1000)
        self.assertTrue(any(e.kind == "gap" and e.reason == "sample_rollback" for e in evs_dup))

    def test_compare_runs_rejects_duplicate_case_ids(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            d = base / "R1"
            d.mkdir()
            row = {
                "case_id": "dup-1", "group": "zh", "ref_text": "保存", "text": "保存",
                "status": "ok", "action": "final", "latency_ms": 10.0, "rtf": 0.1,
                "audio_sec": 1.0, "audio_sha256": "aaa",
            }
            (d / "results.jsonl").write_text(json.dumps(row) + "\n" + json.dumps(row), encoding="utf-8")
            (d / "meta.json").write_text(json.dumps({"run_id": "R1"}), encoding="utf-8")
            with self.assertRaises(ValueError):
                compare_runs(base)

    def test_qwen_worker_rejects_malformed_json_without_crash(self):
        worker = Path(__file__).resolve().parent.parent.parent / "qwen_worker.py"
        proc = subprocess.Popen(
            [sys.executable, "-B", "-u", str(worker)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
        )
        try:
            assert proc.stdin and proc.stdout
            # Non-dict JSON, missing v=2, bad integer field -> must reply error and STAY ALIVE until shutdown!
            for bad in ('[]', '{"kind":"init"}', '{"v":2,"kind":"transcribe","generation":"abc","session":1,"utt":1}'):
                proc.stdin.write(bad + "\n")
                proc.stdin.flush()
                line = proc.stdout.readline()
                self.assertTrue(line, f"worker crashed on {bad}")
                msg = json.loads(line)
                self.assertEqual(msg.get("kind"), "error")
            proc.stdin.write('{"v":2,"kind":"shutdown"}\n')
            proc.stdin.flush()
            self.assertEqual(proc.wait(timeout=3.0), 0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            for p in (proc.stdin, proc.stdout, proc.stderr):
                if p:
                    p.close()

    def test_readme_has_no_control_chars_or_nul(self):
        readme = (Path(__file__).resolve().parent.parent.parent / "README.md").read_bytes()
        self.assertNotIn(b"\x00", readme, "README.md must not contain NUL bytes")
        for b in (0x08, 0x0b, 0x0c):
            self.assertNotIn(bytes([b]), readme, f"README.md must not contain control byte 0x{b:02x}")


    def test_v1_voice_worker_compatible_with_null_stdin(self):
        import hashlib
        root = Path(__file__).resolve().parent.parent.parent
        v1 = (root / "voice_worker.py").read_text(encoding="utf-8")
        self.assertNotIn("PROTOCOL_VERSION = 2", v1)
        self.assertTrue((root / "voice_worker_v2.py").is_file())

        # Verify original root DeskPilot.exe was never overwritten.
        exe = root / "DeskPilot.exe"
        if exe.is_file():
            sha = hashlib.sha256(exe.read_bytes()).hexdigest().lower()
            self.assertEqual(sha, "b1e448522c1ce25688e7e39346df23fc5774cf5b0efb2dfff4f203def38f9721")

        # Spawn v1 voice_worker.py with stdin=DEVNULL (matching legacy DeskPilot.exe)
        # using a stubbed sounddevice module so no real microphone is opened.
        driver = (
            "import sys, types, json, runpy\n"
            "fake_sd = types.ModuleType('sounddevice')\n"
            "fake_sd.default = types.SimpleNamespace(device=(0, 0))\n"
            "fake_sd.query_hostapis = lambda: [{'name': 'Windows WASAPI', 'default_input_device': 0}]\n"
            "fake_sd.query_devices = lambda idx=None, kind=None: {'name': 'FakeMic', 'default_samplerate': 16000}\n"
            "class _StopStream:\n"
            "    def __init__(self, **kw): pass\n"
            "    def __enter__(self): raise RuntimeError('stub_stop_after_ready')\n"
            "    def __exit__(self, *a): return False\n"
            "fake_sd.InputStream = _StopStream\n"
            "sys.modules['sounddevice'] = fake_sd\n"
            "runpy.run_path('voice_worker.py', run_name='__main__')\n"
        )
        proc = subprocess.run(
            [sys.executable, "-B", "-u", "-c", driver],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            cwd=str(root),
            timeout=20,
        )
        lines = [json.loads(ln) for ln in proc.stdout.splitlines() if ln.strip().startswith("{")]
        self.assertTrue(
            any(m.get("kind") == "state" and m.get("active") is True for m in lines),
            f"v1 worker did not emit legacy active state on DEVNULL stdin; out={proc.stdout!r} err={proc.stderr!r}",
        )

    def test_qwen_pipeline_group_blind_and_honest_neg_false(self):
        import types, wave
        from tools.voice_bench_paired import QwenClipPipeline

        with tempfile.TemporaryDirectory() as tmp:
            wav = Path(tmp) / "t.wav"
            with wave.open(str(wav), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(16000)
                wf.writeframes(np.zeros(16000, dtype="<i2").tobytes())

            for fake_text, expected_action in [("谢谢观看", "final"), ("嗯。", "cancelled"), ("停止", "stop")]:
                class _StubClient:
                    def transcribe(self, key, clip, context="", timeout_sec=15.0):
                        return types.SimpleNamespace(ok=True, text=fake_text, infer_ms=12.0, error_code="", message="", meta={})
                pipe = QwenClipPipeline("Q-test", _StubClient(), use_vad=False, use_denoise=False)
                out_zh = pipe.run({"wav": str(wav), "sample_rate": 16000, "group": "zh"})
                out_neg = pipe.run({"wav": str(wav), "sample_rate": 16000, "group": "negative"})
                self.assertEqual(out_zh["action"], out_neg["action"])
                self.assertEqual(out_neg["action"], expected_action)

            # Verify compare_runs counts BOTH final and stop on negative samples as neg_false_submit.
            base = Path(tmp) / "runs"
            d = base / "R1"
            d.mkdir(parents=True)
            rows = [
                {"case_id": "n1", "group": "neg", "ref_text": "", "text": "谢谢观看", "status": "ok", "action": "final", "stopped": False, "latency_ms": 10.0, "audio_sec": 1.0, "audio_sha256": "a"},
                {"case_id": "n2", "group": "neg", "ref_text": "", "text": "停", "status": "ok", "action": "stop", "stopped": True, "latency_ms": 10.0, "audio_sec": 1.0, "audio_sha256": "b"},
                {"case_id": "n3", "group": "neg", "ref_text": "", "text": "嗯。", "status": "ok", "action": "cancelled", "stopped": False, "latency_ms": 10.0, "audio_sec": 1.0, "audio_sha256": "c"},
                {"case_id": "s1", "group": "short", "ref_text": "保存", "text": "停", "status": "ok", "action": "stop", "stopped": True, "must_stop": False, "latency_ms": 10.0, "audio_sec": 1.0, "audio_sha256": "d"},
            ]
            (d / "results.jsonl").write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in rows), encoding="utf-8")
            (d / "meta.json").write_text(json.dumps({"run_id": "R1"}), encoding="utf-8")
            rep = compare_runs(base)
            self.assertEqual(rep["runs"]["R1"]["neg_false_submit"], 2)
            self.assertEqual(rep["runs"]["R1"]["neg_non_empty"], 3)
            self.assertEqual(rep["runs"]["R1"]["stop_false_positive"], 1)

    def test_decoder_lead_silence_priming_and_short_stop_recall(self):
        from unittest.mock import Mock
        from asr import Decoder

        # Default lead_silence_ms=0 must NOT feed extra zeros (backward compatible with v1 tests).
        rec0 = Mock()
        stream0 = Mock()
        rec0.create_stream.return_value = stream0
        Decoder(rec0)
        stream0.accept_waveform.assert_not_called()

        # lead_silence_ms=320 must prime 5120 zeros on init, reset, and endpoint reset.
        rec1 = Mock()
        stream1 = Mock()
        rec1.create_stream.return_value = stream1
        rec1.is_ready.side_effect = [False, True, False, False, False]
        rec1.get_result.return_value = "确认"
        rec1.is_endpoint.return_value = True
        dec = Decoder(rec1, lead_silence_ms=320)
        self.assertEqual(stream1.accept_waveform.call_count, 1)
        self.assertEqual(len(stream1.accept_waveform.call_args_list[0][0][1]), 5120)
        list(dec.feed(np.zeros(512, dtype=np.float32)))
        self.assertEqual(stream1.accept_waveform.call_count, 3)
        self.assertEqual(len(stream1.accept_waveform.call_args_list[2][0][1]), 5120)
        dec.reset()
        self.assertEqual(stream1.accept_waveform.call_count, 4)


    def test_qwen_pipeline_populates_after_speech_ms_and_compare_runs_reports_it(self):
        import types, wave
        from tools.voice_bench_paired import QwenClipPipeline

        with tempfile.TemporaryDirectory() as tmp:
            wav = Path(tmp) / "speech.wav"
            # 160ms silence + 500ms tone + 800ms silence -> Silero VAD should trigger utterance
            sr = 16000
            t = np.linspace(0, 0.5, int(sr * 0.5), endpoint=False, dtype=np.float32)
            tone = 0.2 * np.sin(2 * np.pi * 300 * t)
            clip = np.concatenate([np.zeros(2560, dtype=np.float32), tone, np.zeros(12800, dtype=np.float32)])
            pcm = (np.clip(clip, -1.0, 1.0) * 32767.0).astype("<i2")
            with wave.open(str(wav), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(sr)
                wf.writeframes(pcm.tobytes())

            class _StubClient:
                def transcribe(self, key, audio, context="", timeout_sec=15.0):
                    return types.SimpleNamespace(ok=True, text="打开记事本", infer_ms=123.4, error_code="", message="", meta={})

            # Also verify compare_runs aggregates after_speech_p50_ms / p95_ms and writes columns.
            base = Path(tmp) / "runs"
            d = base / "P-test"
            d.mkdir(parents=True)
            rows = [
                {"case_id": "a1", "group": "zh", "ref_text": "打开记事本", "text": "打开记事本", "status": "ok", "action": "final", "latency_ms": 300.0, "after_speech_ms": 720.0, "audio_sec": 1.0, "audio_sha256": "x"},
                {"case_id": "a2", "group": "zh", "ref_text": "保存文件", "text": "保存文件", "status": "ok", "action": "final", "latency_ms": 400.0, "after_speech_ms": 920.0, "audio_sec": 1.0, "audio_sha256": "y"},
            ]
            (d / "results.jsonl").write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in rows), encoding="utf-8")
            (d / "meta.json").write_text(json.dumps({"run_id": "P-test"}), encoding="utf-8")
            md = base / "summary.md"
            rep = compare_runs(base, md)
            self.assertEqual(rep["runs"]["P-test"]["after_speech_p50_ms"], 820.0)
            self.assertEqual(rep["runs"]["P-test"]["after_speech_p95_ms"], 910.0)
            md_txt = md.read_text(encoding="utf-8")
            self.assertIn("AfterSpeech P50", md_txt)
            self.assertIn("AfterSpeech P95", md_txt)

            # Verify real QwenClipPipeline(use_vad=True) sets after_speech_ms >= infer_ms when VAD triggers
            pipe = QwenClipPipeline("P-stub", _StubClient(), use_vad=True, use_denoise=False)
            out = pipe.run({"wav": str(wav), "sample_rate": sr, "group": "zh", "offset_sample": 2560 + int(sr * 0.5)})
            if out["meta"].get("vad_detected"):
                self.assertIsNotNone(out["after_speech_ms"])
                self.assertGreaterEqual(out["after_speech_ms"], out["latency_ms"])
                self.assertIsNotNone(out["meta"]["vad_endpoint_wait_ms"])


if __name__ == "__main__":
    unittest.main()
