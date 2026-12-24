"""Unit tests for voice benchmark metrics and strict paired-run checks."""
from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest

from tools.voice_bench import compare_runs, compute_error_rate, percentile


class MetricsTests(unittest.TestCase):
    def test_cer_insert_delete(self):
        # Reference "点击保存" (4 chars) vs "点击别保存" (1 insertion)
        ins = compute_error_rate("点击保存", "点击别保存", mode="cer")
        self.assertEqual(ins["ref_units"], 4)
        self.assertEqual(ins["ins"], 1)
        self.assertEqual(ins["distance"], 1)
        self.assertAlmostEqual(ins["rate"], 0.25)

        # Reference "点击保存" vs "点击保" (1 deletion)
        dele = compute_error_rate("点击保存", "点击保", mode="cer")
        self.assertEqual(dele["del"], 1)
        self.assertAlmostEqual(dele["rate"], 0.25)

        # English WER
        wer = compute_error_rate("open edge browser now", "open chrome browser", mode="wer")
        self.assertEqual(wer["ref_units"], 4)
        self.assertEqual(wer["sub"], 1)
        self.assertEqual(wer["del"], 1)
        self.assertAlmostEqual(wer["rate"], 0.5)

    def test_mixed_units(self):
        # "打开Edge浏览器" -> tokens: 打, 开, edge, 浏, 览, 器 (6 mixed units)
        res = compute_error_rate("打开 Edge 浏览器", "打开Edge浏览器", mode="mer")
        self.assertEqual(res["ref_units"], 6)
        self.assertEqual(res["distance"], 0)
        self.assertAlmostEqual(res["rate"], 0.0)

        res2 = compute_error_rate("用 DeepSeek 分析代码", "用 deep seek 分析代码", mode="mer")
        self.assertEqual(res2["ref_units"], 6)
        self.assertGreater(res2["distance"], 0)

    def test_failures_in_denominator(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            run_dir = base / "R1"
            run_dir.mkdir()
            rows = [
                {
                    "case_id": "c1", "group": "zh", "ref_text": "点击保存", "text": "点击保存",
                    "status": "ok", "action": "final", "latency_ms": 100.0, "rtf": 0.1,
                    "audio_sec": 1.0, "audio_sha256": "aaa",
                },
                {
                    "case_id": "c2", "group": "zh", "ref_text": "向下滚动", "text": "错误幻觉",
                    "status": "oom", "action": "error", "latency_ms": 500.0, "rtf": 0.5,
                    "audio_sec": 1.0, "audio_sha256": "bbb",
                },
            ]
            (run_dir / "results.jsonl").write_text("\n".join(json.dumps(r) for r in rows), encoding="utf-8")
            (run_dir / "meta.json").write_text(json.dumps({"run_id": "R1"}), encoding="utf-8")
            rep = compare_runs(base)
            s = rep["runs"]["R1"]
            self.assertEqual(s["cases"], 2)
            self.assertEqual(s["failures"], 1)
            # Failed case counts all 4 deleted chars in denominator (4 / 8 = 0.5)
            self.assertAlmostEqual(s["cer"], 0.5)

    def test_unpaired_cases_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            for rid, sha in [("R1", "aaa"), ("R2", "bbb")]:
                d = base / rid
                d.mkdir()
                row = {
                    "case_id": "c1", "group": "zh", "ref_text": "点击保存", "text": "点击保存",
                    "status": "ok", "action": "final", "latency_ms": 100.0, "rtf": 0.1,
                    "audio_sec": 1.0, "audio_sha256": sha,
                }
                (d / "results.jsonl").write_text(json.dumps(row), encoding="utf-8")
                (d / "meta.json").write_text(json.dumps({"run_id": rid}), encoding="utf-8")
            with self.assertRaises(ValueError):
                compare_runs(base)

    def test_percentile_helper(self):
        self.assertAlmostEqual(percentile([10.0, 20.0, 30.0, 40.0, 50.0], 50), 30.0)
        self.assertAlmostEqual(percentile([10.0, 20.0, 30.0, 40.0, 50.0], 95), 48.0)


if __name__ == "__main__":
    unittest.main()
