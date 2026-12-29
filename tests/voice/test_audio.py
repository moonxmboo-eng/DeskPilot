"""Unit tests for voice_audio anti-aliasing, chunking, VAD boundaries, gap handling, and GTCRN alignment."""
from __future__ import annotations

from pathlib import Path
import unittest

import numpy as np

from tools.voice_bench import _linear_resample_16k as legacy_resample_to_16k
from voice_audio import AudioFrontEnd, StreamResampler, resample_to_16k

HERE = Path(__file__).resolve().parent.parent.parent
VAD_MODEL = HERE / "models" / "vad" / "silero_vad.onnx"


def _sine(freq_hz: float, rate: int, duration_s: float, amp: float = 0.5) -> np.ndarray:
    t = np.arange(int(round(rate * duration_s)), dtype=np.float64) / float(rate)
    return (amp * np.sin(2.0 * np.pi * freq_hz * t)).astype(np.float32)


def _tone_mag_db(signal: np.ndarray, rate: int, freq_hz: float) -> float:
    # Trim edges to skip filter transient
    trim = min(signal.size // 6, int(rate * 0.05))
    seg = signal[trim : signal.size - trim] if signal.size > 2 * trim + 16 else signal
    win = np.hanning(seg.size)
    spec = np.abs(np.fft.rfft(seg * win)) / (np.sum(win) * 0.5 + 1e-12)
    freqs = np.fft.rfftfreq(seg.size, d=1.0 / rate)
    idx = int(np.argmin(np.abs(freqs - freq_hz)))
    mag = float(spec[idx])
    return 20.0 * np.log10(max(mag, 1e-12))


class _FakeGtcrnDenoiser:
    """Simulates GTCRN variable output lengths: 0, 256, 512, 768."""

    def __init__(self) -> None:
        self._pattern = [0, 256, 512, 768, 256]
        self._idx = 0
        self.calls = 0

    def process(self, samples_16k: np.ndarray) -> np.ndarray:
        self.calls += 1
        n = self._pattern[self._idx % len(self._pattern)]
        self._idx += 1
        if n == 0:
            return np.empty(0, dtype=np.float32)
        return np.full(n, float(self.calls) * 0.001, dtype=np.float32)


class AudioFrontEndTests(unittest.TestCase):
    def test_endpoint_estimate_excludes_tail_padding(self):
        from unittest.mock import Mock
        fe = AudioFrontEnd()
        fe._vad = Mock()
        # Speech ends at sample 1024; the 128 ms retained tail ends at 3072.
        fe._vad.feed.return_value = [(0, 3072, False, 1024)]
        out = fe.push(np.zeros(7680, dtype=np.float32), 16000, 0)
        utt, = [ev for ev in out if ev.kind == "utterance"]
        self.assertEqual(utt.vad_endpoint_wait_estimated_ms, 416.0)

    def test_48k_alias(self):
        # 12 kHz tone at 48 kHz aliases to 4 kHz under naive 48->16 linear resampling.
        sig_12k = _sine(12000.0, 48000, 0.5, amp=0.5)
        sig_1k = _sine(1000.0, 48000, 0.5, amp=0.5)

        legacy_12k = legacy_resample_to_16k(sig_12k, 48000)
        legacy_1k = legacy_resample_to_16k(sig_1k, 48000)
        legacy_rejection_db = _tone_mag_db(legacy_1k, 16000, 1000.0) - _tone_mag_db(legacy_12k, 16000, 4000.0)
        self.assertLess(legacy_rejection_db, 20.0, "sanity check: legacy linear resample must alias 12kHz->4kHz")

        clean_12k = resample_to_16k(sig_12k, 48000)
        clean_1k = resample_to_16k(sig_1k, 48000)
        rejection_db = _tone_mag_db(clean_1k, 16000, 1000.0) - _tone_mag_db(clean_12k, 16000, 4000.0)
        self.assertGreaterEqual(rejection_db, 40.0, f"expected >=40 dB alias rejection, got {rejection_db:.1f} dB")

    def test_chunk_boundaries(self):
        rng = np.random.default_rng(42)
        for rate in (16000, 44100, 48000):
            with self.subTest(rate=rate):
                sig = _sine(440.0, rate, 1.0, amp=0.4)
                whole = resample_to_16k(sig, rate)
                rs = StreamResampler(rate, 16000)
                parts = []
                pos = 0
                while pos < sig.size:
                    step = int(rng.integers(128, 1200))
                    parts.append(rs.process(sig[pos : pos + step]))
                    pos += step
                parts.append(rs.flush())
                chunked = np.concatenate([p for p in parts if p.size > 0])
                self.assertLessEqual(abs(chunked.size - whole.size), 1)
                n = min(chunked.size, whole.size) - 64
                corr = float(np.corrcoef(chunked[32:n], whole[32:n])[0, 1])
                self.assertGreater(corr, 0.999)

    def test_quiet_onset(self):
        if not VAD_MODEL.is_file():
            self.skipTest("silero_vad.onnx missing")
        save = np.fromfile(HERE / "save.pcm", dtype="<i2").astype(np.float32) / 32768.0
        # Attenuate by -18 dB to simulate quiet onset that old noise gate zeroed.
        quiet_save = save * (10.0 ** (-18.0 / 20.0))
        lead = np.zeros(8000, dtype=np.float32)
        trail = np.zeros(16000, dtype=np.float32)
        full = np.concatenate([lead, quiet_save, trail])

        fe = AudioFrontEnd(vad_model=VAD_MODEL, threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128)
        frames = []
        utts = []
        for i in range(0, full.size, 320):
            for ev in fe.push(full[i : i + 320], 16000, i):
                if ev.kind == "frame":
                    frames.append(ev.samples)
                elif ev.kind == "utterance":
                    utts.append(ev)
        # Continuous frames must NEVER be zeroed out even during quiet onset.
        streamed = np.concatenate(frames)
        self.assertGreater(float(np.max(np.abs(streamed[lead.size : lead.size + 4000]))), 0.001)
        # Wait/flush check: utterance samples match original raw audio slice exactly (no zeroing, no dup).
        utts.extend(ev for ev in fe.flush() if ev.kind == "utterance")
        if utts:
            u = utts[0]
            expected = full[u.start_sample : u.end_sample]
            np.testing.assert_allclose(u.samples, expected, atol=1e-6)

    def test_preroll_once(self):
        if not VAD_MODEL.is_file():
            self.skipTest("silero_vad.onnx missing")
        save = np.fromfile(HERE / "save.pcm", dtype="<i2").astype(np.float32) / 32768.0
        full = np.concatenate([np.zeros(12000, np.float32), save, np.zeros(16000, np.float32)])
        fe = AudioFrontEnd(vad_model=VAD_MODEL, threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128)
        utts = []
        for i in range(0, full.size, 320):
            utts.extend(ev for ev in fe.push(full[i : i + 320], 16000, i) if ev.kind == "utterance")
        utts.extend(ev for ev in fe.flush() if ev.kind == "utterance")
        self.assertGreaterEqual(len(utts), 1)
        u = utts[0]
        self.assertEqual(u.samples.size, u.end_sample - u.start_sample)
        # Exact sample alignment proves preroll was included once and never duplicated.
        np.testing.assert_allclose(u.samples, full[u.start_sample : u.end_sample], atol=1e-6)

    def test_gap_blocks_final(self):
        if not VAD_MODEL.is_file():
            self.skipTest("silero_vad.onnx missing")
        save = np.fromfile(HERE / "save.pcm", dtype="<i2").astype(np.float32) / 32768.0
        first_half = np.concatenate([np.zeros(8000, np.float32), save[: save.size // 2]])
        second_half = np.concatenate([save[save.size // 2 :], np.zeros(16000, np.float32)])
        fe = AudioFrontEnd(vad_model=VAD_MODEL, threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128)
        evs = []
        for i in range(0, first_half.size, 320):
            evs.extend(fe.push(first_half[i : i + 320], 16000, i))
        gap_evs = fe.mark_gap(first_half.size, reason="audio_gap")
        self.assertTrue(any(e.kind == "gap" for e in gap_evs))
        # Even if second half arrives right after gap, the broken utterance must be invalidated.
        pos = first_half.size + 3200
        for i in range(0, second_half.size, 320):
            evs.extend(fe.push(second_half[i : i + 320], 16000, pos + i))
        utts_pre_gap = [e for e in evs if e.kind == "utterance" and e.start_sample < first_half.size]
        self.assertEqual(utts_pre_gap, [], "broken pre-gap utterance must be invalidated on gap")
        # Immediate post-gap fragment without preceding silence must also be suppressed.
        self.assertEqual([e for e in evs if e.kind == "utterance"], [], "post-gap fragment must be dropped")
        # A brand-new utterance after silence must succeed cleanly.
        scroll = np.fromfile(HERE / "scroll.pcm", dtype="<i2").astype(np.float32) / 32768.0
        fresh_base = pos + second_half.size
        fresh = np.concatenate([np.zeros(8000, np.float32), scroll, np.zeros(16000, np.float32)])
        fresh_utts = []
        for i in range(0, fresh.size, 320):
            fresh_utts.extend(e for e in fe.push(fresh[i : i + 320], 16000, fresh_base + i) if e.kind == "utterance")
        fresh_utts.extend(e for e in fe.flush() if e.kind == "utterance")
        self.assertGreaterEqual(len(fresh_utts), 1, "expected fresh utterance after silence boundary")

    def test_stop_then_reopen_clean(self):
        if not VAD_MODEL.is_file():
            self.skipTest("silero_vad.onnx missing")
        save = np.fromfile(HERE / "save.pcm", dtype="<i2").astype(np.float32) / 32768.0
        scroll = np.fromfile(HERE / "scroll.pcm", dtype="<i2").astype(np.float32) / 32768.0
        fe = AudioFrontEnd(vad_model=VAD_MODEL, threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128)
        # Feed partial utterance then reset (simulating mute/close).
        for i in range(0, save.size, 320):
            fe.push(save[i : i + 320], 16000, i)
        fe.reset()
        # Reopen with scroll.pcm -> must not leak save.pcm tail into new utterance.
        full2 = np.concatenate([np.zeros(8000, np.float32), scroll, np.zeros(16000, np.float32)])
        utts = []
        for i in range(0, full2.size, 320):
            utts.extend(ev for ev in fe.push(full2[i : i + 320], 16000, i) if ev.kind == "utterance")
        utts.extend(ev for ev in fe.flush() if ev.kind == "utterance")
        self.assertGreaterEqual(len(utts), 1)
        u = utts[0]
        np.testing.assert_allclose(u.samples, full2[u.start_sample : u.end_sample], atol=1e-6)

    def test_gtcrn_variable_output_alignment(self):
        denoiser = _FakeGtcrnDenoiser()
        fe = AudioFrontEnd(vad_model=None, denoiser=denoiser)
        total_out = 0
        for i in range(5):
            evs = fe.push(np.ones(512, dtype=np.float32) * 0.1, 16000, i * 512)
            for e in evs:
                if e.kind == "frame":
                    total_out += e.speaker_samples.size
        # Pattern is [0, 256, 512, 768, 256] => exact sum 1792, zero fallback to raw!
        self.assertEqual(total_out, 1792)

    def test_long_utterance_18s_truncated(self):
        if not VAD_MODEL.is_file():
            self.skipTest("silero_vad.onnx missing")
        save = np.fromfile(HERE / "save.pcm", dtype="<i2").astype(np.float32) / 32768.0
        # Repeat voiced speech continuously for ~20 seconds with no silence gap.
        voiced = save[6000:-6000]
        reps = int(np.ceil((20.0 * 16000) / voiced.size))
        continuous = np.tile(voiced, reps)[: 20 * 16000]
        fe = AudioFrontEnd(
            vad_model=VAD_MODEL,
            threshold=0.50,
            preroll_ms=384,
            silence_ms=384,
            tail_ms=128,
            max_utterance_s=18.0,
        )
        utts = []
        for i in range(0, continuous.size, 512):
            utts.extend(ev for ev in fe.push(continuous[i : i + 512], 16000, i) if ev.kind == "utterance")
        self.assertTrue(any(u.truncated for u in utts), "expected truncated flag at 18s cap")
        for u in utts:
            self.assertLessEqual(u.samples.size, 18 * 16000)

    def test_rate_switch_44100_to_48000(self):
        fe = AudioFrontEnd(vad_model=None)
        evs1 = fe.push(_sine(440.0, 44100, 0.2), 44100, 0)
        evs2 = fe.push(_sine(440.0, 48000, 0.2), 48000, 8820)
        self.assertTrue(any(e.kind == "frame" and e.samples.size > 0 for e in evs1))
        self.assertTrue(any(e.kind == "frame" and e.samples.size > 0 for e in evs2))

    def test_reset_clears_raw_to_spk_alignment(self):
        denoiser = _FakeGtcrnDenoiser()
        fe = AudioFrontEnd(vad_model=None, denoiser=denoiser)
        for i in range(6):
            fe.push(np.ones(512, dtype=np.float32) * 0.1, 16000, i * 512)
        self.assertGreater(len(fe._raw_to_spk), 0)
        fe.reset()
        self.assertEqual(fe._raw_to_spk, [])
        self.assertEqual(fe._out_sample_cursor, 0)
        self.assertEqual(fe._spk_cursor, 0)


if __name__ == "__main__":
    unittest.main()

