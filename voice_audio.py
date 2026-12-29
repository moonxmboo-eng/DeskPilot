"""Anti-aliased streaming audio frontend, Silero VAD v5 segmenter, and WASAPI device selection.

Key guarantees:
- Resampling uses soxr HQ (anti-aliased, stateful across arbitrary chunk boundaries).
- Continuous 16 kHz raw audio feeds streaming X-ASR without legacy noise-gate zeroing.
- Utterance boundaries are tracked on the exact 16 kHz sample timeline with a >=2 s raw ring buffer.
- Pre-roll (384 ms) and tail (128 ms) are sliced from the raw ring buffer once (never double-padded).
- GTCRN denoising runs strictly on a separate speaker-verification view, honoring exact variable output
  lengths (0/256/512/768) without falling back to raw audio on empty chunks.
- Input gaps invalidate any in-progress utterance so broken commands are never spliced together.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
import time
from typing import Any

import numpy as np

TARGET_RATE = 16000
VAD_WINDOW = 512  # Silero VAD v5 expects 512 samples (32 ms) at 16 kHz


def resample_to_16k(samples: np.ndarray, rate: int, quality: str = "HQ") -> np.ndarray:
    """Offline/whole-clip anti-aliased resample to 16 kHz float32 mono."""
    arr = np.asarray(samples, dtype=np.float32).reshape(-1)
    if arr.size == 0 or int(rate) == TARGET_RATE:
        return arr.copy()
    import soxr

    out = soxr.resample(arr, float(rate), float(TARGET_RATE), quality=quality)
    return np.asarray(out, dtype=np.float32).reshape(-1)


class StreamResampler:
    """Stateful chunk-by-chunk anti-aliased resampler backed by soxr.ResampleStream."""

    def __init__(self, in_rate: int, out_rate: int = TARGET_RATE, quality: str = "HQ") -> None:
        self.in_rate = int(in_rate)
        self.out_rate = int(out_rate)
        self.quality = quality
        self._stream = None
        if self.in_rate != self.out_rate:
            import soxr

            self._stream = soxr.ResampleStream(self.in_rate, self.out_rate, num_channels=1, quality=quality)

    @property
    def delay_samples(self) -> float:
        if self._stream is None:
            return 0.0
        try:
            return float(self._stream.delay())
        except Exception:
            return 0.0

    def process(self, block: np.ndarray) -> np.ndarray:
        arr = np.asarray(block, dtype=np.float32).reshape(-1)
        if arr.size == 0:
            return np.empty(0, dtype=np.float32)
        if self._stream is None:
            return arr.copy()
        out = self._stream.resample_chunk(arr, last=False)
        return np.asarray(out, dtype=np.float32).reshape(-1)

    def flush(self) -> np.ndarray:
        if self._stream is None:
            return np.empty(0, dtype=np.float32)
        out = self._stream.resample_chunk(np.empty(0, dtype=np.float32), last=True)
        # Re-create clean stream after flush so caller never reuses finished state.
        import soxr

        self._stream = soxr.ResampleStream(self.in_rate, self.out_rate, num_channels=1, quality=self.quality)
        return np.asarray(out, dtype=np.float32).reshape(-1)

    def reset(self) -> None:
        if self.in_rate != self.out_rate:
            import soxr

            self._stream = soxr.ResampleStream(self.in_rate, self.out_rate, num_channels=1, quality=self.quality)
        else:
            self._stream = None


@dataclass
class AudioEvent:
    kind: str  # "frame" | "speech_start" | "settling" | "continued" | "utterance" | "gap"
    start_sample: int
    end_sample: int
    samples: np.ndarray = field(default_factory=lambda: np.empty(0, dtype=np.float32))
    speaker_samples: np.ndarray = field(default_factory=lambda: np.empty(0, dtype=np.float32))
    truncated: bool = False
    reason: str = ""
    raw_in_sample: int = 0
    denoise_ms: float = 0.0
    vad_endpoint_wait_estimated_ms: float = 0.0
    remaining_ms: int = 0


class _RingBuffer:
    """Exact sample-indexed 1D float32 ring buffer keeping at least `capacity` recent samples."""

    def __init__(self, capacity: int) -> None:
        self.capacity = max(capacity, TARGET_RATE * 2)
        self._buf = np.empty(0, dtype=np.float32)
        self._base_sample = 0  # absolute 16 kHz index of _buf[0]

    @property
    def end_sample(self) -> int:
        return self._base_sample + int(self._buf.size)

    def append(self, chunk: np.ndarray) -> None:
        if chunk.size == 0:
            return
        if self._buf.size == 0:
            self._buf = chunk.astype(np.float32, copy=True)
        else:
            self._buf = np.concatenate([self._buf, chunk.astype(np.float32, copy=False)])
        overflow = self._buf.size - self.capacity
        if overflow > 0:
            self._buf = self._buf[overflow:].copy()
            self._base_sample += overflow

    def slice(self, start: int, end: int) -> np.ndarray:
        if end <= start or self._buf.size == 0:
            return np.empty(0, dtype=np.float32)
        lo = max(start, self._base_sample)
        hi = min(end, self.end_sample)
        if hi <= lo:
            return np.empty(0, dtype=np.float32)
        return self._buf[lo - self._base_sample : hi - self._base_sample].copy()

    def reset(self, base_sample: int = 0) -> None:
        self._buf = np.empty(0, dtype=np.float32)
        self._base_sample = base_sample


class SileroVadSegmenter:
    """Sample-timeline wrapper around sherpa-onnx Silero VAD v5.

    NOTE on padding: sherpa-onnx's Silero VoiceActivityDetector returns segments
    with its own window start/end. We map segment coordinates back onto our exact
    16 kHz sample timeline and slice `[seg_start - preroll, seg_end + tail]` from
    the raw ring buffer ONCE (never concatenating VAD samples onto raw preroll).
    """

    def __init__(
        self,
        model_path: Path,
        *,
        threshold: float = 0.50,
        min_speech_ms: int = 96,
        silence_ms: int = 384,
        preroll_ms: int = 384,
        tail_ms: int = 128,
        max_utterance_s: float = 18.0,
        sample_rate: int = TARGET_RATE,
    ) -> None:
        import sherpa_onnx

        self.model_path = Path(model_path)
        if not self.model_path.is_file():
            raise FileNotFoundError(f"Silero VAD model missing: {self.model_path}")
        self.sample_rate = int(sample_rate)
        self.threshold = float(threshold)
        self.min_speech_samples = max(1, int(round(self.sample_rate * min_speech_ms / 1000.0)))
        self.silence_ms = int(silence_ms)
        self.preroll_samples = max(0, int(round(self.sample_rate * preroll_ms / 1000.0)))
        self.tail_samples = max(0, int(round(self.sample_rate * tail_ms / 1000.0)))
        self.max_samples = max(VAD_WINDOW, int(round(self.sample_rate * max_utterance_s)))

        cfg = sherpa_onnx.VadModelConfig()
        cfg.silero_vad.model = str(self.model_path)
        cfg.silero_vad.threshold = self.threshold
        cfg.silero_vad.min_silence_duration = max(0.064, silence_ms / 1000.0)
        cfg.silero_vad.min_speech_duration = max(0.032, min_speech_ms / 1000.0)
        cfg.silero_vad.window_size = VAD_WINDOW
        cfg.silero_vad.max_speech_duration = float(max_utterance_s)
        cfg.sample_rate = self.sample_rate
        cfg.num_threads = 1
        cfg.provider = "cpu"

        self._vad = sherpa_onnx.VoiceActivityDetector(cfg, buffer_size_in_seconds=max(30.0, max_utterance_s + 10.0))
        self._pending = np.empty(0, dtype=np.float32)
        self._timeline_offset = 0  # global 16 kHz sample corresponding to VAD internal index 0
        self._processed_samples = 0
        self._emitted_until = 0
        self._gap_cutoff = 0  # reject segments that began strictly before this sample
        self._awaiting_quiet_after_gap = False
        self._in_speech = False
        self._speech_onset_sample: int | None = None
        self._speech_started_flag = False
        self._noise_floor = 0.0025
        self._last_voiced_sample = 0
        self._voiced_run_samples = 0
        self._pause_phase = "listening"  # "listening" | "voiced" | "settling"
        self._settling_remaining_ms: int | None = None
        self._continued_flag = False

    @property
    def in_speech(self) -> bool:
        return self._in_speech

    @property
    def speech_onset_sample(self) -> int | None:
        return self._speech_onset_sample

    def consume_speech_started(self) -> bool:
        flag = self._speech_started_flag
        self._speech_started_flag = False
        return flag

    def consume_settling(self) -> int | None:
        rem = self._settling_remaining_ms
        self._settling_remaining_ms = None
        return rem

    def consume_continued(self) -> bool:
        flag = self._continued_flag
        self._continued_flag = False
        return flag

    def reset(self, timeline_offset: int = 0) -> None:
        self._vad.reset()
        self._pending = np.empty(0, dtype=np.float32)
        self._timeline_offset = int(timeline_offset)
        self._processed_samples = int(timeline_offset)
        self._emitted_until = int(timeline_offset)
        self._gap_cutoff = int(timeline_offset)
        self._awaiting_quiet_after_gap = False
        self._in_speech = False
        self._speech_onset_sample = None
        self._speech_started_flag = False
        self._last_voiced_sample = int(timeline_offset)
        self._voiced_run_samples = 0
        self._pause_phase = "listening"
        self._settling_remaining_ms = None
        self._continued_flag = False

    def mark_gap(self, timeline_offset: int) -> None:
        """Invalidate any in-flight utterance spanning an audio discontinuity."""
        self.reset(timeline_offset=timeline_offset)
        self._awaiting_quiet_after_gap = True

    def _poll_speech_state(self, win: np.ndarray) -> None:
        fn = getattr(self._vad, "is_speech_detected", None)
        if not callable(fn):
            return
        try:
            now_speech = bool(fn())
        except Exception:
            return
        rms = float(np.sqrt(np.mean(win * win) + 1e-12))
        if not now_speech:
            self._noise_floor = min(0.012, 0.96 * self._noise_floor + 0.04 * rms)
        if now_speech and not self._in_speech:
            self._in_speech = True
            self._speech_onset_sample = max(self._emitted_until, self._gap_cutoff, self._processed_samples - self.min_speech_samples)
            self._speech_started_flag = True
            self._last_voiced_sample = self._processed_samples
            self._voiced_run_samples = VAD_WINDOW
            self._pause_phase = "listening"
            self._settling_remaining_ms = None
            self._continued_flag = False
        elif not now_speech and self._in_speech:
            self._in_speech = False
            self._speech_onset_sample = None
            self._pause_phase = "listening"
            self._voiced_run_samples = 0
        elif now_speech and self._in_speech:
            voiced_thresh = max(0.0035, 1.8 * self._noise_floor)
            if rms >= voiced_thresh:
                self._last_voiced_sample = self._processed_samples
                self._voiced_run_samples += VAD_WINDOW
                if self._pause_phase == "settling" and self._voiced_run_samples >= int(self.sample_rate * 0.040):
                    self._pause_phase = "listening"
                    self._continued_flag = True
                if self._voiced_run_samples >= int(self.sample_rate * 0.120):
                    self._pause_phase = "voiced"
            else:
                self._voiced_run_samples = 0
                quiet_ms = (self._processed_samples - self._last_voiced_sample) * 1000.0 / float(self.sample_rate)
                if self._pause_phase == "voiced" and quiet_ms >= 96.0 and quiet_ms < self.silence_ms:
                    self._pause_phase = "settling"
                    self._settling_remaining_ms = max(0, int(round(self.silence_ms - quiet_ms)))

    def feed(self, samples_16k: np.ndarray, *, flush: bool = False) -> list[tuple[int, int, bool, int]]:
        """Feed 16 kHz samples and return (raw_start, raw_end, truncated, speech_end) spans."""
        if samples_16k.size > 0:
            if self._pending.size == 0:
                self._pending = samples_16k.astype(np.float32, copy=True)
            else:
                self._pending = np.concatenate([self._pending, samples_16k.astype(np.float32, copy=False)])

        spans: list[tuple[int, int, bool, int]] = []
        pos = 0
        while pos + VAD_WINDOW <= self._pending.size:
            win = self._pending[pos : pos + VAD_WINDOW]
            self._vad.accept_waveform(win)
            pos += VAD_WINDOW
            self._processed_samples += VAD_WINDOW
            self._poll_speech_state(win)
            spans.extend(self._drain())
        self._pending = self._pending[pos:].copy()

        if flush:
            if self._pending.size > 0:
                pad = np.zeros(VAD_WINDOW - self._pending.size, dtype=np.float32)
                self._vad.accept_waveform(np.concatenate([self._pending, pad]))
                self._processed_samples += VAD_WINDOW
                self._pending = np.empty(0, dtype=np.float32)
            self._vad.flush()
            self._in_speech = False
            self._speech_onset_sample = None
            spans.extend(self._drain())
        return spans

    def _drain(self) -> list[tuple[int, int, bool, int]]:
        out: list[tuple[int, int, bool, int]] = []
        while not self._vad.empty():
            seg = self._vad.front
            seg_start = self._timeline_offset + int(seg.start)
            seg_len = int(len(seg.samples))
            seg_end = seg_start + seg_len
            self._vad.pop()
            if seg_len < self.min_speech_samples or seg_start < self._gap_cutoff:
                continue
            if self._awaiting_quiet_after_gap:
                # Drop any trailing fragment that started immediately at/after the gap with no preceding silence.
                if seg_start <= self._gap_cutoff + VAD_WINDOW * 2:
                    self._emitted_until = max(self._emitted_until, seg_end + self.tail_samples)
                    self._awaiting_quiet_after_gap = False
                    continue
                self._awaiting_quiet_after_gap = False
            truncated = seg_len >= self.max_samples - VAD_WINDOW
            # Slice pre-roll and tail once, without overlapping previous emitted utterance.
            raw_start = max(self._emitted_until, self._gap_cutoff, seg_start - self.preroll_samples)
            raw_end = seg_end + self.tail_samples
            if raw_end - raw_start > self.max_samples:
                raw_end = raw_start + self.max_samples
                truncated = True
            if raw_end > raw_start:
                out.append((raw_start, raw_end, truncated, seg_end))
                self._emitted_until = raw_end
        return out


class AudioFrontEnd:
    """Unified streaming audio frontend: soxr HQ resampling + raw ring buffer + Silero VAD + GTCRN view."""

    def __init__(
        self,
        vad_model: Path | str | None = None,
        *,
        threshold: float = 0.50,
        min_speech_ms: int = 96,
        preroll_ms: int = 384,
        silence_ms: int = 384,
        tail_ms: int = 128,
        max_utterance_s: float = 18.0,
        denoiser: Any = None,
        speaker_max_s: float = 12.0,
    ) -> None:
        self._vad_model = Path(vad_model) if vad_model is not None else None
        self._vad_kwargs = {
            "threshold": threshold,
            "min_speech_ms": min_speech_ms,
            "preroll_ms": preroll_ms,
            "silence_ms": silence_ms,
            "tail_ms": tail_ms,
            "max_utterance_s": max_utterance_s,
        }
        self._denoiser = denoiser
        self._max_utterance_samples = int(round(TARGET_RATE * max_utterance_s))
        self._speaker_max_samples = int(round(TARGET_RATE * speaker_max_s))
        self._resampler: StreamResampler | None = None
        self._in_rate: int | None = None
        self._raw_ring = _RingBuffer(max(TARGET_RATE * 24, self._max_utterance_samples + TARGET_RATE * 4))
        self._spk_ring = _RingBuffer(max(TARGET_RATE * 14, self._speaker_max_samples + TARGET_RATE * 2))
        self._vad: SileroVadSegmenter | None = None
        if self._vad_model is not None and self._vad_model.is_file():
            self._vad = SileroVadSegmenter(self._vad_model, **self._vad_kwargs)
        self._out_sample_cursor = 0
        self._spk_cursor = 0
        self._raw_to_spk: list[tuple[int, int]] = []  # (raw_end, spk_end) monotonic alignment checkpoints
        self._in_sample_expected: int | None = None
        self._last_raw_in_sample = 0
        self._raw_to_denoise_ms: list[tuple[int, float]] = []
        self._denoise_cum_ms = 0.0

    @property
    def has_vad(self) -> bool:
        return self._vad is not None

    @property
    def in_speech(self) -> bool:
        return bool(self._vad is not None and self._vad.in_speech)

    def update_vad_pace(self, *, silence_ms: int, preroll_ms: int | None = None, tail_ms: int | None = None) -> None:
        """Hot-update Silero VAD endpoint silence / preroll / tail without reloading ASR models."""
        self._vad_kwargs["silence_ms"] = int(silence_ms)
        if preroll_ms is not None:
            self._vad_kwargs["preroll_ms"] = int(preroll_ms)
        if tail_ms is not None:
            self._vad_kwargs["tail_ms"] = int(tail_ms)
        if self._vad_model is not None and self._vad_model.is_file():
            self._vad = SileroVadSegmenter(self._vad_model, **self._vad_kwargs)
            self._vad.reset(self._out_sample_cursor)

    def active_speech_audio(self, max_s: float = 8.0) -> np.ndarray | None:
        """Return current in-progress utterance audio [onset - preroll, now] for live partial ASR."""
        if self._vad is None or not self._vad.in_speech:
            return None
        onset = self._vad.speech_onset_sample
        if onset is None:
            return None
        start = max(self._vad._emitted_until, self._vad._gap_cutoff, onset - self._vad.preroll_samples)
        end = self._raw_ring.end_sample
        max_len = int(TARGET_RATE * max_s)
        if end - start > max_len:
            start = end - max_len
        if end <= start:
            return None
        return self._raw_ring.slice(start, end)

    @property
    def resampler_delay_samples(self) -> float:
        return self._resampler.delay_samples if self._resampler is not None else 0.0

    def _ensure_rate(self, rate: int) -> None:
        rate_i = int(rate)
        if self._in_rate != rate_i or self._resampler is None:
            self._in_rate = rate_i
            self._resampler = StreamResampler(rate_i, TARGET_RATE)

    def push(self, block: np.ndarray, rate: int, sample_index: int) -> list[AudioEvent]:
        arr = np.asarray(block, dtype=np.float32).reshape(-1)
        rate_i = int(rate)
        events: list[AudioEvent] = []

        # Rate switch invalidates resampler filter state and must isolate previous tail.
        if self._in_rate is not None and self._in_rate != rate_i:
            events.extend(self.mark_gap(sample_index, reason="rate_switch"))
        elif self._in_sample_expected is not None:
            if sample_index > self._in_sample_expected:
                events.extend(self.mark_gap(sample_index, reason="audio_gap"))
            elif sample_index < self._in_sample_expected:
                events.extend(self.mark_gap(sample_index, reason="sample_rollback"))

        self._ensure_rate(rate_i)
        self._in_sample_expected = int(sample_index) + int(arr.size)
        self._last_raw_in_sample = int(sample_index)

        if arr.size == 0:
            return events

        assert self._resampler is not None
        chunk16 = self._resampler.process(arr)
        if chunk16.size == 0:
            return events

        return events + self._consume_16k(chunk16, raw_in_sample=sample_index, flush=False)

    def mark_gap(self, sample_index: int, reason: str = "audio_gap") -> list[AudioEvent]:
        """Record an audio discontinuity and drop any incomplete utterance."""
        cur = self._out_sample_cursor
        self._raw_ring.reset(base_sample=cur)
        self._spk_ring.reset(base_sample=self._spk_cursor)
        self._raw_to_spk.clear()
        if self._resampler is not None:
            self._resampler.reset()
        if self._vad is not None:
            self._vad.mark_gap(cur)
        self._in_sample_expected = int(sample_index)
        return [
            AudioEvent(
                kind="gap",
                start_sample=cur,
                end_sample=cur,
                reason=reason,
                raw_in_sample=int(sample_index),
            )
        ]

    def flush(self) -> list[AudioEvent]:
        events: list[AudioEvent] = []
        tail16 = self._resampler.flush() if self._resampler is not None else np.empty(0, dtype=np.float32)
        events.extend(self._consume_16k(tail16, raw_in_sample=self._last_raw_in_sample, flush=True))
        return events

    def reset(self) -> None:
        self._raw_ring.reset(base_sample=0)
        self._spk_ring.reset(base_sample=0)
        self._raw_to_spk.clear()
        if self._resampler is not None:
            self._resampler.reset()
        if self._vad is not None:
            self._vad.reset(0)
        self._out_sample_cursor = 0
        self._spk_cursor = 0
        self._in_sample_expected = None
        self._last_raw_in_sample = 0
        self._raw_to_denoise_ms.clear()
        self._denoise_cum_ms = 0.0

    def _run_denoiser(self, chunk16: np.ndarray) -> np.ndarray:
        if self._denoiser is None or chunk16.size == 0:
            return np.empty(0, dtype=np.float32) if self._denoiser is not None else chunk16.copy()
        out = self._denoiser.process(chunk16)
        # Honor exact GTCRN variable length (including empty chunks: NEVER backfill raw audio).
        return np.asarray(out, dtype=np.float32).reshape(-1) if out is not None else np.empty(0, dtype=np.float32)

    def _consume_16k(self, chunk16: np.ndarray, *, raw_in_sample: int, flush: bool) -> list[AudioEvent]:
        events: list[AudioEvent] = []
        start = self._out_sample_cursor
        _td0 = time.perf_counter() if (self._denoiser is not None and chunk16.size > 0) else 0.0
        spk_chunk = self._run_denoiser(chunk16) if chunk16.size > 0 else np.empty(0, dtype=np.float32)
        if self._denoiser is not None and chunk16.size > 0:
            self._denoise_cum_ms += (time.perf_counter() - _td0) * 1000.0
            self._raw_to_denoise_ms.append((self._out_sample_cursor + int(chunk16.size), self._denoise_cum_ms))
            if len(self._raw_to_denoise_ms) > 4096:
                self._raw_to_denoise_ms = self._raw_to_denoise_ms[-2048:]

        if chunk16.size > 0:
            self._raw_ring.append(chunk16)
            self._out_sample_cursor += int(chunk16.size)
            if spk_chunk.size > 0:
                self._spk_ring.append(spk_chunk)
                self._spk_cursor += int(spk_chunk.size)
                self._raw_to_spk.append((self._out_sample_cursor, self._spk_cursor))
                if len(self._raw_to_spk) > 4096:
                    self._raw_to_spk = self._raw_to_spk[-2048:]
            events.append(
                AudioEvent(
                    kind="frame",
                    start_sample=start,
                    end_sample=self._out_sample_cursor,
                    samples=chunk16.copy(),
                    speaker_samples=spk_chunk.copy(),
                    raw_in_sample=raw_in_sample,
                )
            )

        if self._vad is not None:
            spans = self._vad.feed(chunk16, flush=flush)
            if self._vad.consume_speech_started():
                onset = self._vad.speech_onset_sample or self._out_sample_cursor
                events.append(
                    AudioEvent(
                        kind="speech_start",
                        start_sample=onset,
                        end_sample=self._out_sample_cursor,
                        raw_in_sample=raw_in_sample,
                    )
                )
            rem_ms = self._vad.consume_settling()
            if rem_ms is not None and not spans:
                events.append(
                    AudioEvent(
                        kind="settling",
                        start_sample=self._out_sample_cursor,
                        end_sample=self._out_sample_cursor,
                        raw_in_sample=raw_in_sample,
                        remaining_ms=rem_ms,
                    )
                )
            if self._vad.consume_continued() and not spans:
                events.append(
                    AudioEvent(
                        kind="continued",
                        start_sample=self._out_sample_cursor,
                        end_sample=self._out_sample_cursor,
                        raw_in_sample=raw_in_sample,
                    )
                )
            for u_start, u_end, truncated, seg_end in spans:
                # Clamp end to available raw ring end (never invent samples past current buffer).
                actual_end = min(u_end, self._raw_ring.end_sample)
                utt_raw = self._raw_ring.slice(u_start, actual_end)
                if utt_raw.size == 0:
                    continue
                if utt_raw.size > self._max_utterance_samples:
                    utt_raw = utt_raw[: self._max_utterance_samples]
                    actual_end = u_start + utt_raw.size
                    truncated = True
                # Speaker view is independent and capped separately (never trims Qwen raw onset!).
                # Trim excess post-speech tail noise (>64 ms after VAD speech end) when speech is long enough.
                spk_raw_end = min(actual_end, seg_end + int(TARGET_RATE * 0.064))
                if spk_raw_end - u_start < int(TARGET_RATE * 0.32):
                    spk_raw_end = actual_end
                if self._denoiser is None:
                    spk_slice = self._raw_ring.slice(u_start, spk_raw_end)
                    utt_spk = spk_slice[-self._speaker_max_samples :].copy()
                else:
                    # Map raw utterance boundaries via GTCRN output checkpoints (no coordinate drift).
                    spk_lo = spk_hi = None
                    for r_end, s_end in self._raw_to_spk:
                        if spk_lo is None and r_end >= u_start:
                            spk_lo = s_end
                        if r_end >= spk_raw_end:
                            spk_hi = s_end
                            break
                    if spk_lo is None:
                        utt_spk = np.empty(0, dtype=np.float32)
                    else:
                        if spk_hi is None:
                            spk_hi = self._spk_ring.end_sample
                        spk_lo = max(spk_lo, spk_hi - self._speaker_max_samples)
                        utt_spk = self._spk_ring.slice(spk_lo, spk_hi)
                utt_den_ms = 0.0
                if self._denoiser is not None and self._raw_to_denoise_ms:
                    d_lo = d_hi = None
                    for r_end, d_cum in self._raw_to_denoise_ms:
                        if d_lo is None and r_end >= u_start:
                            d_lo = d_cum
                        if r_end >= actual_end:
                            d_hi = d_cum
                            break
                    if d_lo is not None:
                        if d_hi is None:
                            d_hi = self._denoise_cum_ms
                        utt_den_ms = max(0.0, d_hi - d_lo)
                events.append(
                    AudioEvent(
                        kind="utterance",
                        start_sample=u_start,
                        end_sample=actual_end,
                        samples=utt_raw,
                        speaker_samples=utt_spk,
                        truncated=truncated,
                        reason="max_length_18s" if truncated else "",
                        raw_in_sample=raw_in_sample,
                        denoise_ms=round(utt_den_ms, 2),
                        vad_endpoint_wait_estimated_ms=round(
                            max(0.0, (self._out_sample_cursor - seg_end) / 16.0), 2
                        ),
                    )
                )
        return events


# ---------------------------------------------------------------------------
# WASAPI device enumeration & selection (no hard-coded index 17)
# ---------------------------------------------------------------------------

def list_wasapi_input_devices(sd) -> list[dict[str, Any]]:
    devices: list[dict[str, Any]] = []
    try:
        apis = list(sd.query_hostapis())
        wasapi_ids = {i for i, a in enumerate(apis) if "wasapi" in str(a.get("name", "")).lower()}
        for idx, dev in enumerate(sd.query_devices()):
            if int(dev.get("max_input_channels", 0)) <= 0:
                continue
            hostapi = int(dev.get("hostapi", -1))
            if hostapi not in wasapi_ids:
                continue
            is_default = int(apis[hostapi].get("default_input_device", -1)) == idx
            devices.append(
                {
                    "index": idx,
                    "id": f"wasapi:{dev.get('name', '').strip()}",
                    "name": str(dev.get("name", "")).strip(),
                    "sample_rate": int(dev.get("default_samplerate", 48000)),
                    "is_default": is_default,
                }
            )
    except Exception:
        pass
    return devices


def select_input_device(sd, preference: str = "wasapi-default") -> tuple[int | None, dict[str, Any]]:
    """Select WASAPI input device by identifier or default (never hardcodes device index)."""
    pref = (preference or "wasapi-default").strip()
    wasapi_devs = list_wasapi_input_devices(sd)
    if pref and pref != "wasapi-default":
        for d in wasapi_devs:
            if d["id"] == pref or d["name"].lower() == pref.lower():
                return int(d["index"]), sd.query_devices(int(d["index"]))
        raise RuntimeError(f"Requested input device not found: {pref}")
    for d in wasapi_devs:
        if d["is_default"]:
            return int(d["index"]), sd.query_devices(int(d["index"]))
    if wasapi_devs:
        return int(wasapi_devs[0]["index"]), sd.query_devices(int(wasapi_devs[0]["index"]))
    return None, sd.query_devices(kind="input")


def _try_reinit_portaudio(sd) -> None:
    """Best-effort PortAudio re-initialization to recover stale Windows WASAPI handles."""
    try:
        term = getattr(sd, "_terminate", None)
        init = getattr(sd, "_initialize", None)
        if callable(term) and callable(init):
            term()
            time.sleep(0.05)
            init()
    except Exception:
        pass


def _iter_safe_input_candidates(sd, preference: str) -> list[tuple[int, dict[str, Any], str]]:
    """Return ordered (device_index, device_info, hostapi_name) candidates, avoiding flaky WDM-KS."""
    pref = (preference or "wasapi-default").strip()
    try:
        apis = list(sd.query_hostapis())
        devs = list(sd.query_devices())
    except Exception:
        return []

    # Priority order on Windows: WASAPI -> DirectSound -> MME (explicitly skip WDM-KS)
    api_order = [
        ("wasapi", 0),
        ("directsound", 1),
        ("mme", 2),
    ]

    def _api_rank(api_name: str) -> int | None:
        low = api_name.lower()
        if "wdm-ks" in low or "wdmks" in low:
            return None
        for key, rank in api_order:
            if key in low:
                return rank
        return 3

    pref_name_low = ""
    if pref and pref != "wasapi-default":
        pref_name_low = pref.split(":", 1)[1].strip().lower() if ":" in pref else pref.lower()

    ranked: list[tuple[int, int, int, dict[str, Any], str]] = []
    for idx, dev in enumerate(devs):
        if int(dev.get("max_input_channels", 0) or 0) <= 0:
            continue
        ha_idx = int(dev.get("hostapi", -1))
        if ha_idx < 0 or ha_idx >= len(apis):
            continue
        api_name = str(apis[ha_idx].get("name", ""))
        rank = _api_rank(api_name)
        if rank is None:
            continue
        dev_name = str(dev.get("name", "")).strip()
        is_default = int(apis[ha_idx].get("default_input_device", -1)) == idx
        if pref_name_low:
            if dev_name.lower() == pref_name_low or pref_name_low in dev_name.lower():
                ranked.append((0, rank, idx, dev, api_name))
            elif is_default:
                ranked.append((1, rank, idx, dev, api_name))
        else:
            if is_default:
                ranked.append((0, rank, idx, dev, api_name))
            else:
                ranked.append((1, rank, idx, dev, api_name))

    ranked.sort(key=lambda item: (item[0], item[1], item[2]))
    return [(idx, dev, api_name) for _, _, idx, dev, api_name in ranked]


def open_input_stream_resilient(
    sd,
    preference: str,
    callback: Any,
    *,
    block_ms: int = 20,
) -> tuple[Any, int, str]:
    """Open AND start a PortAudio InputStream with WASAPI -> DirectSound -> MME fallback.

    Calls `stream.start()` inside each attempt so host errors on stream start (such as
    Windows WASAPI reopen conflicts or WDM-KS -9999) trigger automatic fallback.
    Returns (started_stream, sample_rate, device_name).
    """
    last_exc: Exception | None = None

    def _try_open_and_start(dev_idx: int | None, dev_info: dict[str, Any], api_name: str) -> tuple[Any, int, str] | None:
        nonlocal last_exc
        rate = int(dev_info.get("default_samplerate", 48000) or 48000)
        dev_name = str(dev_info.get("name", "")).strip()
        max_ch = int(dev_info.get("max_input_channels", 1) or 1)
        blocksize = max(1, round(rate * (block_ms / 1000.0)))
        ch_candidates = [1]
        if max_ch >= 2:
            ch_candidates.append(2)
        for ch in ch_candidates:
            for lat in ("low", None):
                stream = None
                try:
                    kwargs = dict(
                        device=dev_idx,
                        channels=ch,
                        dtype="float32",
                        samplerate=rate,
                        blocksize=blocksize,
                        callback=callback,
                    )
                    if lat is not None:
                        kwargs["latency"] = lat
                    stream = sd.InputStream(**kwargs)
                    stream.start()
                    label = f"{dev_name} ({api_name})" if api_name else dev_name
                    return stream, rate, label
                except Exception as exc:
                    last_exc = exc
                    if stream is not None:
                        try:
                            stream.stop()
                        except Exception:
                            pass
                        try:
                            stream.close()
                        except Exception:
                            pass
        return None

    pref_norm = (preference or "wasapi-default").strip().lower()
    prefer_wasapi = not pref_norm or pref_norm == "wasapi-default" or pref_norm.startswith("wasapi:")
    candidates = _iter_safe_input_candidates(sd, preference)
    wasapi_cands = [c for c in candidates if "wasapi" in c[2].lower()]
    other_cands = [c for c in candidates if "wasapi" not in c[2].lower()]

    # Pass 1a: try preferred WASAPI devices first so voiceprint stays on the enrollment mic/rate.
    if prefer_wasapi and wasapi_cands:
        for dev_idx, dev, api_name in wasapi_cands:
            res = _try_open_and_start(dev_idx, dev, api_name)
            if res is not None:
                return res
        # Windows WASAPI handles can transiently fail right after close; reinit PortAudio once before
        # degrading to DirectSound 44.1 kHz.
        time.sleep(0.08)
        _try_reinit_portaudio(sd)
        refreshed = _iter_safe_input_candidates(sd, preference)
        for dev_idx, dev, api_name in refreshed:
            if "wasapi" not in api_name.lower():
                continue
            res = _try_open_and_start(dev_idx, dev, api_name)
            if res is not None:
                return res
        other_cands = [c for c in refreshed if "wasapi" not in c[2].lower()]
        for dev_idx, dev, api_name in other_cands:
            res = _try_open_and_start(dev_idx, dev, api_name)
            if res is not None:
                return res
        raise last_exc if last_exc is not None else RuntimeError("audio device open failed")

    # Non-WASAPI preference: try safe Host APIs in priority order, then refresh PortAudio once.
    for dev_idx, dev, api_name in candidates:
        res = _try_open_and_start(dev_idx, dev, api_name)
        if res is not None:
            return res

    _try_reinit_portaudio(sd)
    for dev_idx, dev, api_name in _iter_safe_input_candidates(sd, preference):
        res = _try_open_and_start(dev_idx, dev, api_name)
        if res is not None:
            return res

    raise last_exc if last_exc is not None else RuntimeError("audio device open failed")
