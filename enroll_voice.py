"""Enroll owner's 3D-Speaker voiceprint (3 guided takes + auto threshold calibration)."""
from __future__ import annotations

import time
import numpy as np
import sounddevice as sd

from asr import (
    THRESHOLD_FILE,
    VOICEPRINT_FILE,
    _find_denoiser,
    _resample_to_16k,
    build_speaker_extractor,
    extract_embedding,
    trim_silence,
)

PROMPTS = [
    "打开浏览器帮我查一下今天的天气",
    "把当前窗口最小化然后打开记事本",
    "帮我看看现在屏幕上显示了什么内容",
]


def record_take(idx: int, prompt: str, rate: int, denoiser, extractor) -> np.ndarray:
    duration_sec = 3.6
    while True:
        print(f"\n[{idx}/3] 请准备朗读：「{prompt}」")
        for n in (3, 2, 1):
            print(f"  {n}...", end="", flush=True)
            time.sleep(0.6)
        print(" 开始说！", flush=True)

        audio = sd.rec(int(round(duration_sec * rate)), samplerate=rate, channels=1, dtype="float32")
        sd.wait()
        mono = audio[:, 0].astype(np.float32)
        audio_16k = _resample_to_16k(mono, rate)

        if denoiser is not None:
            try:
                audio_16k = np.asarray(denoiser(audio_16k, 16000).samples, dtype=np.float32)
            except Exception:
                pass

        voiced = trim_silence(audio_16k)
        peak = float(np.max(np.abs(voiced))) if voiced.size else 0.0
        sec = voiced.size / 16000.0
        print(f"  捕获有效人声：{sec:.2f}s（峰值 {peak:.3f}）")
        if sec < 0.7 or peak < 0.01:
            print("  有效语音太短或音量过小，请贴近麦克风重试这一句。")
            continue

        emb = extract_embedding(extractor, audio_16k)
        if emb is None:
            print("  声纹提取失败，请重试这一句。")
            continue
        return emb


def _pick_input_device():
    try:
        for api in sd.query_hostapis():
            if "wasapi" in str(api.get("name", "")).lower():
                idx = api.get("default_input_device", -1)
                if idx is not None and int(idx) >= 0:
                    return int(idx), sd.query_devices(int(idx))
    except Exception:
        pass
    return None, sd.query_devices(kind="input")


def main() -> int:
    extractor = build_speaker_extractor()
    if extractor is None:
        print("未找到 3D-Speaker 声纹模型（models/3dspeaker*.onnx）。")
        return 1

    dev_idx, dev = _pick_input_device()
    if dev_idx is not None:
        sd.default.device = (dev_idx, sd.default.device[1])
    rate = int(dev["default_samplerate"])
    denoiser = _find_denoiser()
    print(f"当前麦克风：[{dev_idx}] {dev.get('name')} ({rate} Hz)")
    print(f"降噪引擎：{'GTCRN 已启用' if denoiser is not None else '未启用'}")
    print("接下来将录制 3 句短语音（每句约 3.6 秒），自动裁掉静音并校准机主声纹阈值。")

    embs = [record_take(i + 1, p, rate, denoiser, extractor) for i, p in enumerate(PROMPTS)]
    centroid = np.mean(np.stack(embs, axis=0), axis=0).astype(np.float32)
    centroid /= float(np.linalg.norm(centroid))

    self_scores = [float(np.dot(e, centroid)) for e in embs]
    min_self = min(self_scores)
    # Calibrate threshold conservatively below owner's lowest self-match while staying above bystander floor
    calibrated = round(max(0.30, min(0.52, min_self - 0.22)), 2)

    VOICEPRINT_FILE.parent.mkdir(parents=True, exist_ok=True)
    ts = time.strftime("%Y%m%d-%H%M%S")
    if VOICEPRINT_FILE.is_file():
        VOICEPRINT_FILE.with_name(f"{VOICEPRINT_FILE.stem}.{ts}.bak{VOICEPRINT_FILE.suffix}").write_bytes(
            VOICEPRINT_FILE.read_bytes()
        )
    if THRESHOLD_FILE.is_file():
        THRESHOLD_FILE.with_name(f"{THRESHOLD_FILE.stem}.{ts}.bak{THRESHOLD_FILE.suffix}").write_bytes(
            THRESHOLD_FILE.read_bytes()
        )
    np.save(str(VOICEPRINT_FILE), centroid)
    THRESHOLD_FILE.write_text(f"{calibrated:.2f}\n", encoding="utf-8")

    print("\n==========================================")
    print("3 段语音自匹配分值：", ", ".join(f"{s:.2f}" for s in self_scores))
    print(f"机主声纹已保存：{VOICEPRINT_FILE}")
    print(f"自动校准阈值：{calibrated:.2f}（写入 {THRESHOLD_FILE.name}）")
    print("请在 DeskPilot 里重新开关一次语音模式即可立即生效。")
    print("==========================================")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
