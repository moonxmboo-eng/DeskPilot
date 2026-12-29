"""Standalone paced 20ms WAV/PCM benchmark for DeskPilot's SenseVoice + Silero VAD pipeline.

Feeds a 16 kHz mono WAV file (or generated synthetic speech-like signal) at real-time 20ms pacing
through `AudioFrontEnd` + `transcribe_sensevoice` with speculative tail decoding enabled, reporting:
  - load_ms
  - first_partial_ms
  - spec_hit (True/False)
  - infer_ms (post-endpoint inference time; ~0 ms on speculative hit)
  - estimated_tail_ms (VAD silence wait + post-endpoint infer)

Usage:
  .venv-voice\\Scripts\\python.exe tests\\voice\\bench_sensevoice.py --wav sample.wav --pace fast
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys
import time
import wave

import numpy as np

ROOT = Path(__file__).resolve().parents[2]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from asr import build_sensevoice_recognizer, transcribe_sensevoice
from voice_audio import AudioFrontEnd

PACE_PRESETS = {
    "fast": (288, 320, 64),
    "relaxed": (620, 384, 128),
}


def load_wav_16k(path: Path) -> np.ndarray:
    with wave.open(str(path), "rb") as wf:
        sr = wf.getframerate()
        ch = wf.getnchannels()
        sw = wf.getsampwidth()
        raw = wf.readframes(wf.getnframes())
    if sw == 2:
        data = np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0
    elif sw == 4:
        data = np.frombuffer(raw, dtype=np.int32).astype(np.float32) / 2147483648.0
    else:
        raise ValueError(f"Unsupported sample width: {sw} bytes")
    if ch > 1:
        data = data.reshape(-1, ch).mean(axis=1)
    if sr != 16000:
        from voice_audio import resample_to_16k
        data = resample_to_16k(data, sr)
    return data.astype(np.float32, copy=False)


def main() -> int:
    ap = argparse.ArgumentParser(description="DeskPilot SenseVoice + Silero VAD paced benchmark")
    ap.add_argument("--wav", required=True, help="Path to input WAV file")
    ap.add_argument("--pace", choices=("fast", "relaxed"), default="fast")
    ap.add_argument("--realtime", action="store_true", help="Sleep 20ms per block to simulate live mic")
    args = ap.parse_args()

    wav_path = Path(args.wav).resolve()
    audio = load_wav_16k(wav_path)
    # Pad 1.0s trailing silence so VAD always endpoints cleanly
    audio = np.concatenate([audio, np.zeros(16000, dtype=np.float32)])

    t_load0 = time.perf_counter()
    sv = build_sensevoice_recognizer(ROOT / "models", num_threads=4)
    if sv is None:
        raise SystemExit("SenseVoice int8 model missing under models/")
    vad_path = ROOT / "models" / "vad" / "silero_vad.onnx"
    s_ms, p_ms, t_ms = PACE_PRESETS[args.pace]
    fe = AudioFrontEnd(
        vad_model=vad_path if vad_path.is_file() else None,
        threshold=0.50,
        preroll_ms=p_ms,
        silence_ms=s_ms,
        tail_ms=t_ms,
    )
    load_ms = round((time.perf_counter() - t_load0) * 1000.0, 1)

    block_size = 320  # 20ms @ 16kHz
    results = []
    speech_t0 = None
    first_partial_ms = None
    spec_text = ""
    spec_len = 0
    spec_valid = False

    for pos in range(0, audio.size, block_size):
        blk = audio[pos : pos + block_size]
        if blk.size < block_size:
            blk = np.pad(blk, (0, block_size - blk.size))
        t_blk = time.perf_counter()
        events = fe.push(blk, 16000, pos)
        for ev in events:
            if ev.kind == "speech_start":
                speech_t0 = time.perf_counter()
                first_partial_ms = None
                spec_text = ""
                spec_len = 0
                spec_valid = False
            elif ev.kind == "continued":
                spec_valid = False
            elif ev.kind == "settling" and not spec_valid:
                sl = fe.active_speech_audio(max_s=15.0)
                if sl is not None and sl.size >= 4000:
                    spec_text = transcribe_sensevoice(sv, sl)
                    spec_len = int(sl.size)
                    spec_valid = bool(spec_text)
                    if spec_valid and first_partial_ms is None and speech_t0 is not None:
                        first_partial_ms = round((time.perf_counter() - speech_t0) * 1000.0, 1)
            elif ev.kind == "utterance":
                spec_hit = spec_valid and bool(spec_text) and ev.samples.size >= spec_len
                if spec_hit:
                    txt = spec_text
                    infer_ms = 0.0
                else:
                    t_inf = time.perf_counter()
                    txt = transcribe_sensevoice(sv, ev.samples)
                    infer_ms = round((time.perf_counter() - t_inf) * 1000.0, 1)
                results.append({
                    "text": txt,
                    "dur_ms": round(ev.samples.size / 16.0, 1),
                    "first_partial_ms": first_partial_ms,
                    "spec_hit": spec_hit,
                    "infer_ms": infer_ms,
                    "estimated_tail_ms": round(s_ms + infer_ms, 1),
                })
                spec_valid = False
        if args.realtime:
            rem = 0.020 - (time.perf_counter() - t_blk)
            if rem > 0:
                time.sleep(rem)

    report = {
        "wav": str(wav_path),
        "pace": args.pace,
        "silence_ms": s_ms,
        "load_ms": load_ms,
        "utterances": results,
    }
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
