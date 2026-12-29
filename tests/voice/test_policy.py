"""Unit tests for voice_policy stop words, speaker lock, and decision routing."""
from __future__ import annotations

import unittest
from unittest.mock import Mock

import numpy as np

from asr import Decoder, is_stop_word
from voice_policy import (
    Decision,
    SpeakerDecision,
    SpeakerPolicy,
    decide,
    is_stop_word as policy_is_stop_word,
    verify_speaker,
)


class PolicyTests(unittest.TestCase):
    def test_negated_stop(self):
        self.assertIs(is_stop_word, policy_is_stop_word)
        positives = [
            "停",
            "停！",
            "别 动",
            "停止",
            "停下",
            "暂停",
            "立刻停止",
            "马上停止",
            "取消操作",
            "停止操作",
            "给我停下",
            "停一下",
            "Stop",
            "OK stop",
            "stop now",
            " OK OK STOP STOP ",
            "okay, STOP!",
            "s t o p",
        ]
        for text in positives:
            with self.subTest(pos=text):
                self.assertTrue(is_stop_word(text), f"expected stop word: {text!r}")

        negatives = [
            "",
            "OK",
            "不要停",
            "不要立刻停止",
            "别停",
            "别立刻停下来",
            "停止监听后继续",
            "stopwatch",
            "non-stop",
            "next stop",
            "bus stop",
            "取消下载",
            "暂停一下视频",
        ]
        for text in negatives:
            with self.subTest(neg=text):
                self.assertFalse(is_stop_word(text), f"must NOT match stop word: {text!r}")

    def test_stop_once_until_endpoint(self):
        rec = Mock()
        rec.is_ready.side_effect = [True, True, True, True, False]
        # Partial "停" -> grows into longer sentence -> endpoint -> next sentence
        rec.get_result.side_effect = ["停", "停止监听后继续", "停止监听后继续", "点击保存"]
        rec.is_endpoint.side_effect = [False, False, True, True]
        events = list(Decoder(rec).feed([0]))
        self.assertEqual(events, [
            {"text": "停", "stopped": True, "final": False},
            {"text": "点击保存", "stopped": False, "final": True},
        ])
        self.assertEqual(rec.reset.call_count, 2)

    def test_missing_owner_lock(self):
        audio = np.ones(16000, dtype=np.float32) * 0.1
        policy = SpeakerPolicy(mode="preserve_owner_lock")

        # Missing extractor
        d1 = verify_speaker(audio, policy, extractor=None, owner_emb=np.ones(192, np.float32), threshold=0.40)
        self.assertEqual(d1.status, "unavailable")
        self.assertEqual(decide({"truncated": False, "gap": False}, d1, {"text": "点击保存"}).action, "review")

        # Missing owner embedding
        d2 = verify_speaker(audio, policy, extractor=object(), owner_emb=None, threshold=0.40)
        self.assertEqual(d2.status, "unavailable")
        self.assertEqual(decide({"truncated": False, "gap": False}, d2, {"text": "点击保存"}).action, "review")

        # Shape mismatch must NOT pass
        bad_extractor = Mock()
        fake_stream = Mock()
        bad_extractor.create_stream.return_value = fake_stream
        bad_extractor.is_ready.return_value = True
        bad_extractor.compute.return_value = np.ones(64, dtype=np.float32)
        d3 = verify_speaker(audio, policy, extractor=bad_extractor, owner_emb=np.ones(192, np.float32), threshold=0.40)
        self.assertEqual(d3.status, "unavailable")
        self.assertEqual(decide({"truncated": False, "gap": False}, d3, {"text": "点击保存"}).action, "review")

    def test_no_fastpath_for_weak_speaker(self):
        # Short (<0.32s) loud command MUST be uncertain -> review, never auto-submit!
        short_audio = np.ones(int(16000 * 0.2), dtype=np.float32) * 0.25
        policy = SpeakerPolicy(mode="preserve_owner_lock")
        d = verify_speaker(short_audio, policy, extractor=object(), owner_emb=np.ones(192, np.float32), threshold=0.40)
        self.assertEqual(d.status, "uncertain")
        dec = decide({"truncated": False, "gap": False}, d, {"text": "保存", "preview_text": "保存"})
        self.assertEqual(dec.action, "review")
        self.assertEqual(dec.reason, "speaker_uncertain")

        # Stop word still bypasses speaker lock immediately!
        stop_dec = decide({"truncated": False, "gap": False}, d, {"text": "停", "stopped": True})
        self.assertEqual(stop_dec.action, "stop")

    def test_conflict_goes_to_review(self):
        pass_spk = SpeakerDecision(status="pass", score=0.72, threshold=0.40, voiced_sec=1.2)
        # High-risk verb + negation conflict routes to review
        dec = decide(
            {"truncated": False, "gap": False},
            pass_spk,
            {"text": "删除文件", "preview_text": "不要删除文件"},
        )
        self.assertEqual(dec.action, "review")
        self.assertEqual(dec.reason, "preview_conflict")

        # High-risk verb + number conflict routes to review
        dec_num = decide(
            {"truncated": False, "gap": False},
            pass_spk,
            {"text": "删除文件", "preview_text": "删除3个文件"},
        )
        self.assertEqual(dec_num.action, "review")
        self.assertEqual(dec_num.reason, "preview_conflict")

        # High-risk verb only on the final side still routes to review
        dec_final = decide(
            {"truncated": False, "gap": False},
            pass_spk,
            {"text": "不要删除文件", "preview_text": "把文件打开"},
        )
        self.assertEqual(dec_final.action, "review")
        self.assertEqual(dec_final.reason, "preview_conflict")

    def test_ordinary_conflict_trusts_final(self):
        pass_spk = SpeakerDecision(status="pass", score=0.72, threshold=0.40, voiced_sec=1.2)
        # Ordinary desktop command with negation/number diff trusts qwen final
        dec = decide(
            {"truncated": False, "gap": False},
            pass_spk,
            {"text": "点击保存", "preview_text": "不要点击保存"},
        )
        self.assertEqual(dec.action, "final")
        self.assertEqual(dec.text, "点击保存")

        dec_num = decide(
            {"truncated": False, "gap": False},
            pass_spk,
            {"text": "打开第3个标签", "preview_text": "打开第5个标签"},
        )
        self.assertEqual(dec_num.action, "final")
        self.assertEqual(dec_num.text, "打开第3个标签")

    def test_decision_enum_strict(self):
        allowed = {"stop", "final", "review", "blocked", "cancelled"}
        pass_spk = SpeakerDecision(status="pass", score=0.8, threshold=0.40, voiced_sec=1.0)
        fail_spk = SpeakerDecision(status="fail", score=0.1, threshold=0.40, voiced_sec=1.0)
        cases = [
            ({"truncated": False, "gap": True}, pass_spk, {"text": "点击保存"}),
            ({"truncated": True, "gap": False}, pass_spk, {"text": "点击保存"}),
            ({"truncated": False, "gap": False}, fail_spk, {"text": "点击保存"}),
            ({"truncated": False, "gap": False}, pass_spk, {"text": "点击保存"}),
            ({"truncated": False, "gap": False}, pass_spk, {"text": "停"}),
            ({"truncated": False, "gap": False}, pass_spk, {"text": "", "error": "gpu_oom"}),
            ({"truncated": False, "gap": False}, pass_spk, {"text": "好好好好好好好好好好好好"}),
        ]
        for utt, spk, res in cases:
            dec = decide(utt, spk, res)
            self.assertIsInstance(dec, Decision)
            self.assertIn(dec.action, allowed)

    def test_noisy_multiview_fallback_and_borderline_review(self):
        from asr import extract_high_snr_voiced, trim_silence

        rng = np.random.default_rng(7)
        # 1.2s ambient noise + 0.6s speech + 0.6s ambient noise
        noise_pre = rng.standard_normal(int(16000 * 1.2)).astype(np.float32) * 0.015
        speech = rng.standard_normal(int(16000 * 0.6)).astype(np.float32) * 0.08
        noise_post = rng.standard_normal(int(16000 * 0.6)).astype(np.float32) * 0.015
        noisy_utt = np.concatenate([noise_pre, speech, noise_post])

        trimmed = trim_silence(noisy_utt)
        self.assertLess(trimmed.size, int(noisy_utt.size * 0.65), "trim_silence must strip ambient noise edges")
        hsnr = extract_high_snr_voiced(noisy_utt)
        self.assertGreaterEqual(hsnr.size, int(16000 * 0.32))
        self.assertLess(hsnr.size, int(noisy_utt.size * 0.65))

        owner = np.zeros(192, dtype=np.float32)
        owner[0] = 1.0
        low_vec = np.zeros(192, dtype=np.float32)
        low_vec[0], low_vec[1] = 0.25, 0.9682
        border_vec = np.zeros(192, dtype=np.float32)
        border_vec[0], border_vec[1] = 0.30, 0.9539
        pass_vec = np.zeros(192, dtype=np.float32)
        pass_vec[0], pass_vec[1] = 0.62, 0.7846

        # Primary denoised view fails (0.25), sub-window / raw fallback rescues (0.62) -> pass
        ext_rescue = Mock()
        ext_rescue.create_stream.side_effect = lambda: Mock()
        ext_rescue.is_ready.return_value = True
        ext_rescue.compute.side_effect = [low_vec, low_vec, low_vec, low_vec, low_vec, pass_vec]
        d_rescue = verify_speaker(
            noisy_utt,
            SpeakerPolicy(mode="preserve_owner_lock"),
            extractor=ext_rescue,
            owner_emb=owner,
            threshold=0.34,
            raw_audio16=noisy_utt,
        )
        self.assertEqual(d_rescue.status, "pass")
        self.assertEqual(d_rescue.view, "raw_hsnr")

        # Noisy borderline (0.30 vs 0.34, SNR < 16 dB) -> uncertain (routes to review, never auto-submits)
        ext_border = Mock()
        ext_border.create_stream.side_effect = lambda: Mock()
        ext_border.is_ready.return_value = True
        ext_border.compute.return_value = border_vec
        d_border = verify_speaker(
            noisy_utt,
            SpeakerPolicy(mode="preserve_owner_lock"),
            extractor=ext_border,
            owner_emb=owner,
            threshold=0.34,
            raw_audio16=noisy_utt,
        )
        self.assertEqual(d_border.status, "uncertain")
        self.assertEqual(d_border.reason, "speaker_noisy_borderline")
        self.assertEqual(decide({"truncated": False, "gap": False}, d_border, {"text": "打开浏览器"}).action, "review")

        # Clearly mismatched bystander (0.15) stays strictly blocked even under noise
        bystander_vec = np.zeros(192, dtype=np.float32)
        bystander_vec[0], bystander_vec[1] = 0.15, 0.9887
        ext_bystander = Mock()
        ext_bystander.create_stream.side_effect = lambda: Mock()
        ext_bystander.is_ready.return_value = True
        ext_bystander.compute.return_value = bystander_vec
        d_bystander = verify_speaker(
            noisy_utt,
            SpeakerPolicy(mode="preserve_owner_lock"),
            extractor=ext_bystander,
            owner_emb=owner,
            threshold=0.34,
            raw_audio16=noisy_utt,
        )
        self.assertEqual(d_bystander.status, "fail")
        self.assertEqual(decide({"truncated": False, "gap": False}, d_bystander, {"text": "删除文件"}).action, "blocked")


if __name__ == "__main__":
    unittest.main()
