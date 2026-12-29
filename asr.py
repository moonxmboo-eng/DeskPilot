"""CPU streaming X-ASR + GTCRN neural denoiser + 3D-Speaker CAM++ voiceprint verification."""
from __future__ import annotations

from pathlib import Path
import time

import numpy as np
import sherpa_onnx

HERE = Path(__file__).resolve().parent
MODELS_DIR = HERE / "models"
MODEL = MODELS_DIR / "sherpa-onnx-x-asr-160ms-streaming-zipformer-transducer-zh-en-int8-2026-06-05"
SENSEVOICE_DIR = MODELS_DIR / "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09"
GTCRN_MODEL = MODELS_DIR / "gtcrn_simple.onnx"
VOICEPRINT_FILE = MODELS_DIR / "owner_voiceprint.npy"
THRESHOLD_FILE = MODELS_DIR / "voiceprint_threshold.txt"

import re as _re
from voice_policy import is_single_char_noise, is_stop_word

_SENSEVOICE_TAG_RE = _re.compile(r"<\|[^|>]+\|>")

STOP_WORDS = {"停", "停止", "停下", "暂停", "立刻停止", "取消操作", "马上停止", "别动"}
STOP_SUFFIXES = ("立刻停止", "马上停止", "取消操作", "停止操作", "给我停下", "停一下")


def _find_sensevoice_dir(models_dir: Path | None = None) -> Path | None:
    base = Path(models_dir) if models_dir is not None else MODELS_DIR
    candidates = [
        base / "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09",
        base / "sensevoice",
    ]
    if base.is_dir():
        candidates.extend(sorted(base.glob("sherpa-onnx-sense-voice*")))
    for d in candidates:
        if d.is_dir() and (d / "tokens.txt").is_file() and ((d / "model.int8.onnx").is_file() or (d / "model.onnx").is_file()):
            return d
    return None


def build_sensevoice_recognizer(models_dir: Path | None = None, num_threads: int = 4):
    """Build local CPU SenseVoice-Small int8 offline recognizer (~0.8s load, 55-150ms infer)."""
    d = _find_sensevoice_dir(models_dir)
    if d is None:
        return None
    model_file = d / "model.int8.onnx" if (d / "model.int8.onnx").is_file() else d / "model.onnx"
    tokens_file = d / "tokens.txt"
    return sherpa_onnx.OfflineRecognizer.from_sense_voice(
        model=str(model_file),
        tokens=str(tokens_file),
        num_threads=max(1, int(num_threads)),
        use_itn=True,
        provider="cpu",
    )


def transcribe_sensevoice(recognizer, samples_16k: np.ndarray) -> str:
    """Transcribe 16 kHz float32 audio with SenseVoice and strip special <|...|> tokens."""
    if recognizer is None:
        return ""
    arr = np.asarray(samples_16k, dtype=np.float32).reshape(-1)
    if arr.size == 0:
        return ""
    stream = recognizer.create_stream()
    stream.accept_waveform(16000, arr)
    recognizer.decode_stream(stream)
    raw = str(getattr(stream.result, "text", "") or "")
    cleaned = _SENSEVOICE_TAG_RE.sub("", raw).strip()
    return cleaned


def engine():
    files = {
        "encoder": "encoder.int8.onnx",
        "decoder": "decoder.onnx",
        "joiner": "joiner.int8.onnx",
        "tokens": "tokens.txt",
    }
    if not all((MODEL / name).is_file() for name in files.values()):
        raise FileNotFoundError("X-ASR files missing in models")
    return sherpa_onnx.OnlineRecognizer.from_transducer(
        **{key: str(MODEL / name) for key, name in files.items()},
        num_threads=4,
        provider="cpu",
        decoding_method="greedy_search",
        enable_endpoint_detection=True,
        rule1_min_trailing_silence=1.8,
        rule2_min_trailing_silence=0.85,
        rule3_min_utterance_length=18.0,
    )


def _resample_to_16k(samples: np.ndarray, rate: int) -> np.ndarray:
    """Anti-aliased resampler to 16kHz float32 mono (falls back to linear only if soxr unavailable)."""
    arr = np.asarray(samples, dtype=np.float32).reshape(-1)
    if rate == 16000 or arr.size == 0:
        return arr
    try:
        from voice_audio import resample_to_16k
        return resample_to_16k(arr, int(rate))
    except ImportError:
        out_len = max(1, int(round(arr.size * 16000.0 / float(rate))))
        x_old = np.linspace(0.0, 1.0, arr.size, endpoint=False, dtype=np.float32)
        x_new = np.linspace(0.0, 1.0, out_len, endpoint=False, dtype=np.float32)
        return np.interp(x_new, x_old, arr).astype(np.float32)


def _find_denoiser():
    """Offline GTCRN denoiser (used by enroll_voice.py and fallback)."""
    if not GTCRN_MODEL.is_file():
        return None
    try:
        cfg = sherpa_onnx.OfflineSpeechDenoiserConfig(
            model=sherpa_onnx.OfflineSpeechDenoiserModelConfig(
                gtcrn=sherpa_onnx.OfflineSpeechDenoiserGtcrnModelConfig(
                    model=str(GTCRN_MODEL)
                ),
                num_threads=2,
                provider="cpu",
            )
        )
        return sherpa_onnx.OfflineSpeechDenoiser(cfg)
    except Exception:
        return None


class StreamingDenoiser:
    """Streaming GTCRN neural speech denoiser wrapper with safe pass-through fallback."""

    def __init__(self, denoiser):
        self._denoiser = denoiser
        self._use_run = hasattr(denoiser, "run")

    def process(self, samples_16k: np.ndarray) -> np.ndarray:
        if self._denoiser is None or samples_16k.size == 0:
            return samples_16k
        try:
            res = (
                self._denoiser.run(samples_16k, 16000)
                if self._use_run
                else self._denoiser(samples_16k, 16000)
            )
            out = np.asarray(res.samples, dtype=np.float32).reshape(-1)
            return out
        except Exception:
            return samples_16k


def build_online_denoiser() -> StreamingDenoiser | None:
    """Build real-time streaming GTCRN denoiser if models/gtcrn_simple.onnx exists."""
    if not GTCRN_MODEL.is_file():
        return None
    try:
        if hasattr(sherpa_onnx, "OnlineSpeechDenoiser") and hasattr(
            sherpa_onnx, "OnlineSpeechDenoiserConfig"
        ):
            cfg = sherpa_onnx.OnlineSpeechDenoiserConfig(
                model=sherpa_onnx.OfflineSpeechDenoiserModelConfig(
                    gtcrn=sherpa_onnx.OfflineSpeechDenoiserGtcrnModelConfig(
                        model=str(GTCRN_MODEL)
                    ),
                    num_threads=2,
                    provider="cpu",
                )
            )
            return StreamingDenoiser(sherpa_onnx.OnlineSpeechDenoiser(cfg))
    except Exception:
        pass
    # Safe fallback to offline denoiser if online binding unavailable
    off = _find_denoiser()
    return StreamingDenoiser(off) if off is not None else None


def _find_speaker_model() -> Path | None:
    if not MODELS_DIR.is_dir():
        return None
    for p in sorted(MODELS_DIR.glob("3dspeaker*.onnx")):
        if p.is_file():
            return p
    return None


def build_speaker_extractor():
    """Build 3D-Speaker CAM++ embedding extractor if model is present."""
    model_path = _find_speaker_model()
    if model_path is None:
        return None
    try:
        cfg = sherpa_onnx.SpeakerEmbeddingExtractorConfig(
            model=str(model_path),
            num_threads=2,
            provider="cpu",
        )
        return sherpa_onnx.SpeakerEmbeddingExtractor(cfg)
    except Exception:
        return None


def estimate_speech_snr_db(audio_16k: np.ndarray, frame_ms: int = 20) -> float | None:
    """Estimate utterance speech-to-noise ratio (dB) from 20 ms frame RMS percentiles."""
    arr = np.asarray(audio_16k, dtype=np.float32).reshape(-1)
    frame = max(1, int(16000 * frame_ms / 1000))
    n_frames = arr.size // frame
    if n_frames < 10:
        return None
    trimmed = arr[: n_frames * frame].reshape(n_frames, frame)
    rms = np.sqrt(np.mean(trimmed * trimmed, axis=1) + 1e-12)
    noise_floor = float(np.percentile(rms, 15))
    speech_level = float(np.percentile(rms, 92))
    if speech_level <= 1e-6:
        return 0.0
    if noise_floor <= 1e-6:
        return 40.0
    return float(20.0 * np.log10(max(speech_level, 1e-6) / max(noise_floor, 1e-6)))


def trim_silence(
    audio_16k: np.ndarray,
    frame_ms: int = 20,
    rms_floor: float = 0.0012,
    pad_frames: int = 4,
) -> np.ndarray:
    """Trim leading and trailing silence or stationary ambient noise from 16kHz float32 audio."""
    arr = np.asarray(audio_16k, dtype=np.float32).reshape(-1)
    if arr.size == 0:
        return arr
    frame = max(1, int(16000 * frame_ms / 1000))
    n_frames = arr.size // frame
    if n_frames == 0:
        return arr
    trimmed = arr[: n_frames * frame].reshape(n_frames, frame)
    rms = np.sqrt(np.mean(trimmed * trimmed, axis=1) + 1e-12)
    ref_level = float(np.percentile(rms, 95)) if rms.size else 0.0
    thresh = max(rms_floor, ref_level * 0.08)
    if n_frames >= 10:
        noise_floor = float(np.percentile(rms, 15))
        if noise_floor > rms_floor and ref_level > noise_floor * 1.5:
            noise_thresh = min(ref_level * 0.50, noise_floor * 1.65)
            thresh = max(thresh, noise_thresh)
    voiced = np.flatnonzero(rms >= thresh)
    if voiced.size == 0:
        return np.empty(0, dtype=np.float32)
    start = max(0, int(voiced[0]) - pad_frames) * frame
    end = min(n_frames, int(voiced[-1]) + 1 + pad_frames) * frame
    return arr[start:end]


def extract_high_snr_voiced(
    audio_16k: np.ndarray,
    frame_ms: int = 20,
    rms_floor: float = 0.0012,
    dilate_frames: int = 2,
    min_voiced_sec: float = 0.32,
) -> np.ndarray:
    """Extract concatenated high-SNR voiced frames to prevent ambient noise from diluting CAM++ embeddings."""
    arr = np.asarray(audio_16k, dtype=np.float32).reshape(-1)
    frame = max(1, int(16000 * frame_ms / 1000))
    n_frames = arr.size // frame
    if n_frames < 15:
        return trim_silence(arr, frame_ms=frame_ms, rms_floor=rms_floor)
    trimmed = arr[: n_frames * frame].reshape(n_frames, frame)
    rms = np.sqrt(np.mean(trimmed * trimmed, axis=1) + 1e-12)
    noise_floor = float(np.percentile(rms, 15))
    speech_level = float(np.percentile(rms, 92))
    if speech_level <= rms_floor or speech_level <= noise_floor * 1.35:
        return trim_silence(arr, frame_ms=frame_ms, rms_floor=rms_floor)
    thresh = max(rms_floor, speech_level * 0.14, min(speech_level * 0.48, noise_floor * 1.65))
    mask = rms >= thresh
    if dilate_frames > 0 and np.any(mask):
        kernel = np.ones(2 * dilate_frames + 1, dtype=np.int32)
        mask = np.convolve(mask.astype(np.int32), kernel, mode="same") > 0
    selected = trimmed[mask].reshape(-1)
    if selected.size >= int(16000 * min_voiced_sec):
        return selected.astype(np.float32, copy=True)
    return trim_silence(arr, frame_ms=frame_ms, rms_floor=rms_floor)


def extract_embedding(extractor, audio_16k: np.ndarray) -> np.ndarray | None:
    """Extract L2-normalized speaker embedding from 16kHz float32 speech."""
    if extractor is None:
        return None
    voiced = trim_silence(audio_16k)
    if voiced.size < int(16000 * 0.32):
        return None
    try:
        stream = extractor.create_stream()
        stream.accept_waveform(16000, voiced)
        stream.input_finished()
        if not extractor.is_ready(stream):
            return None
        emb = np.asarray(extractor.compute(stream), dtype=np.float32).reshape(-1)
        norm = float(np.linalg.norm(emb))
        if norm < 1e-6:
            return None
        return emb / norm
    except Exception:
        return None


def load_owner_voiceprint() -> tuple[np.ndarray | None, float]:
    """Load owner centroid embedding and calibrated threshold from models/."""
    if not VOICEPRINT_FILE.is_file():
        return None, 0.40
    try:
        vec = np.load(str(VOICEPRINT_FILE)).astype(np.float32).reshape(-1)
        norm = float(np.linalg.norm(vec))
        if norm < 1e-6:
            return None, 0.40
        vec = vec / norm
    except Exception:
        return None, 0.40

    threshold = 0.40
    if THRESHOLD_FILE.is_file():
        try:
            threshold = float(THRESHOLD_FILE.read_text(encoding="utf-8").strip())
            threshold = max(0.25, min(0.75, threshold))
        except Exception:
            threshold = 0.40
    return vec, threshold


def score_speaker(
    extractor,
    owner_emb: np.ndarray,
    audio_16k: np.ndarray,
) -> tuple[float | None, float, float]:
    """Verify utterance against owner voiceprint.

    Returns (cosine_score_or_None, voiced_seconds, peak_rms).
    Never fakes 1.00 when audio is too short.
    """
    voiced = trim_silence(audio_16k)
    voiced_sec = float(voiced.size) / 16000.0
    peak_rms = float(np.sqrt(np.mean(voiced * voiced) + 1e-12)) if voiced.size else 0.0
    if voiced_sec < 0.32:
        return None, voiced_sec, peak_rms
    emb = extract_embedding(extractor, voiced)
    if emb is None or emb.shape != owner_emb.shape:
        return None, voiced_sec, peak_rms
    return float(np.dot(emb, owner_emb)), voiced_sec, peak_rms


class Decoder:
    def __init__(self, recognizer, lead_silence_ms: int = 0):
        self.recognizer = recognizer
        self._lead_silence_samples = max(0, int(round(16000 * int(lead_silence_ms) / 1000.0)))
        self.stream = recognizer.create_stream()
        self.partial = ""
        self._stopped_in_utt = False
        self._prime_silence()

    def _prime_silence(self) -> None:
        if self._lead_silence_samples <= 0:
            return
        self.stream.accept_waveform(16000, np.zeros(self._lead_silence_samples, dtype=np.float32))
        while self.recognizer.is_ready(self.stream):
            self.recognizer.decode_stream(self.stream)

    def reset(self):
        self.recognizer.reset(self.stream)
        self.partial = ""
        self._stopped_in_utt = False
        self._prime_silence()

    def feed(self, samples, rate=16000):
        rec, stream = self.recognizer, self.stream
        stream.accept_waveform(rate, samples)
        while rec.is_ready(stream):
            rec.decode_stream(stream)
            text = rec.get_result(stream).strip()
            stopped = is_stop_word(text)
            end = rec.is_endpoint(stream)
            if self._stopped_in_utt:
                # Suppress all trailing partials/final text in the same utterance after emergency stop.
                if end:
                    rec.reset(stream)
                    self.partial = ""
                    self._stopped_in_utt = False
                    self._prime_silence()
                continue
            if stopped:
                self._stopped_in_utt = not end
                self.partial = text
                yield {"text": text, "stopped": True, "final": end}
                if end:
                    rec.reset(stream)
                    self.partial = ""
                    self._stopped_in_utt = False
                    self._prime_silence()
                continue
            if end:
                if text and not is_single_char_noise(text):
                    yield {"text": text, "stopped": False, "final": True}
                rec.reset(stream)
                self.partial = ""
                self._stopped_in_utt = False
                self._prime_silence()
            elif text and text != self.partial:
                self.partial = text
                yield {"text": text, "stopped": False, "final": False}


def benchmark():
    started = time.perf_counter()
    model = engine()
    print("load_ms", round((time.perf_counter() - started) * 1000))
    success = True
    for label, filename in [("点击保存", "save"), ("向下滚动", "scroll"), ("停止", "stop")]:
        audio = np.fromfile(HERE / (filename + ".pcm"), "<i2").astype("float32") / 32768
        audible = np.flatnonzero(np.abs(audio) > 300 / 32768)
        onset, offset = audible[0] / 16000, audible[-1] / 16000
        audio = np.pad(audio, (0, 48000))
        stream = Decoder(model)
        start = time.perf_counter()
        first = final = stop = None
        last = ""
        for i in range(0, len(audio), 640):
            time.sleep(max(0, start + (i + 640) / 16000 - time.perf_counter()))
            for item in stream.feed(audio[i : i + 640]):
                now = time.perf_counter() - start
                if first is None:
                    first = round((now - onset) * 1000)
                last = item["text"]
                if item["stopped"] and stop is None:
                    stop = round((now - offset) * 1000)
                if item["final"]:
                    final = round((now - offset) * 1000)
            if final is not None:
                break
        print(filename, last, "first_ms", first, "after_speech_ms", final, "stop_ms", stop, flush=True)
        success &= (
            last.replace(" ", "") == label
            and final is not None
            and (stop is not None) == (filename == "stop")
        )
    return success


if __name__ == "__main__":
    raise SystemExit(0 if benchmark() else 1)
