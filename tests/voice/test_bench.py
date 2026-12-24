"""Unit tests for tools.voice_bench side-effect isolation."""
from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from tools.voice_bench import RecorderSink, run_case, main as bench_main


class _DummyPipeline:
    name = "dummy"

    def run(self, case):
        return {
            "text": "点击保存",
            "status": "ok",
            "action": "final",
            "stopped": False,
            "latency_ms": 12.5,
            "rtf": 0.05,
        }


class BenchIsolationTests(unittest.TestCase):
    def test_replay_never_opens_mic_or_submit(self):
        with tempfile.TemporaryDirectory() as tmp:
            wav = Path(tmp) / "sample.pcm"
            wav.write_bytes(b"\x00\x00" * 1600)
            case = {
                "case_id": "t-001",
                "wav": str(wav),
                "sample_rate": 16000,
                "group": "zh",
                "source": "fixture",
                "ref_text": "点击保存",
                "must_stop": False,
                "must_submit": True,
            }
            sink = RecorderSink()

            def _forbidden(*args, **kwargs):
                raise AssertionError("microphone/network/agent access forbidden during replay")

            with patch.dict(sys.modules, {"sounddevice": None}):
                with patch("socket.create_connection", _forbidden):
                    res = run_case(case, _DummyPipeline(), sink)

            self.assertEqual(res.case_id, "t-001")
            self.assertEqual(res.text, "点击保存")
            self.assertEqual(len(sink.records), 1)
            self.assertEqual(sink.records[0]["case_id"], "t-001")
            self.assertFalse(sink.submitted_to_agent)

    def test_split_decisions_are_counted_independently_and_redacted(self):
        import json
        from types import SimpleNamespace
        import numpy as np
        from tools import voice_vad_experiment as vad

        samples = np.zeros(512, dtype=np.float32)
        utterance = SimpleNamespace(kind="utterance", samples=samples, truncated=False)
        case = dict(case_id="s01", group="zh", wav="fake.wav", ref_text="机密测试内容")
        results = iter(["机密测试内容", "点击保存", "打开文件", "停止", None])

        def transcribe(*args, **kwargs):
            text = next(results)
            return SimpleNamespace(ok=text is not None, text=text, infer_ms=12.0)

        with patch.object(vad, "AudioFrontEnd") as fe, \
             patch.object(vad, "load_audio_file", return_value=(samples, 16000)), \
             patch("builtins.print"):
            fe.return_value.push.return_value = []
            fe.return_value.flush.return_value = [utterance] * 4
            report = vad.eval_profile_silence(SimpleNamespace(transcribe=transcribe),
                                              "qwen-1.7b", [case], [224], Path("fake"))["224"]
        self.assertEqual(report["exact"], 1.0)
        self.assertEqual(report["multi_utt_count"], 1)
        self.assertEqual(report["per_segment_attempts"], 4)
        self.assertEqual(report["per_segment_failures"], 1)
        self.assertEqual(report["per_segment_final_count"], 2)
        self.assertEqual(report["per_segment_stop_count"], 1)
        self.assertEqual(report["multiple_final_cases"], 1)
        self.assertEqual(report["split_details"][0]["per_segment_actions"], ["final", "final", "stop", "error"])
        self.assertNotIn("机密测试内容", json.dumps(report, ensure_ascii=False))
        self.assertNotIn("点击保存", json.dumps(report, ensure_ascii=False))

    def test_cli_rejects_non_recorder_sink(self):
        with tempfile.TemporaryDirectory() as tmp:
            mf = Path(tmp) / "cases.jsonl"
            mf.write_text("", encoding="utf-8")
            rc = bench_main(["replay", "--manifest", str(mf), "--matrix", "smoke", "--sink", "live"])
            self.assertNotEqual(rc, 0)


if __name__ == "__main__":
    unittest.main()
