"""Offline stop-word handling without the microphone or model weights."""
import unittest
from unittest.mock import Mock

from asr import Decoder, is_stop_word


class StopWordTests(unittest.TestCase):
    def test_commands(self):
        for text in ("停！", "别 动", "Stop", " OK OK STOP STOP ", "okay, STOP!", "s t o p"):
            with self.subTest(text=text):
                self.assertTrue(is_stop_word(text))

    def test_ordinary_speech(self):
        for text in ("", "OK", "停止监听后继续", "stopwatch", "non-stop", "next stop", "不要停"):
            with self.subTest(text=text):
                self.assertFalse(is_stop_word(text))

    def test_interrupt_once_then_reset_at_endpoint(self):
        rec = Mock()
        rec.is_ready.side_effect = [True, True, True, True, True, False]
        rec.get_result.side_effect = ["STOP", "STOP STOP", "STOP STOP 请求", "确认", "停"]
        rec.is_endpoint.side_effect = [False, False, True, True, True]
        self.assertEqual(list(Decoder(rec).feed([0])), [
            {"text": "STOP", "stopped": True, "final": False},
            {"text": "确认", "stopped": False, "final": True},
            {"text": "停", "stopped": True, "final": True},
        ])
        self.assertEqual(rec.reset.call_count, 3)

    def test_single_character_noise(self):
        rec = Mock()
        rec.is_ready.side_effect = [True, False]
        rec.get_result.return_value = "嗯"
        rec.is_endpoint.return_value = True
        self.assertEqual(list(Decoder(rec).feed([0])), [])
