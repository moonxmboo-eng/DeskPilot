"""Offline streaming X-ASR worker with GTCRN neural denoiser, adaptive noise gate,
and 3D-Speaker CAM++ owner voiceprint lock for DeskPilot (Rust UI).

Writes UTF-8 JSON lines to stdout:
  {"kind": "state",   "active": true,  "text": "..."}
  {"kind": "partial", "text": "..."}
  {"kind": "final",   "text": "..."}
  {"kind": "stop",    "text": "..."}
  {"kind": "error",   "text": "..."}
"""
from __future__ import annotations

from collections import deque
import json
from pathlib import Path
import queue
import sys
import time

import numpy as np

HERE = Path(__file__).resolve().parent
VOICE_LOG = HERE / ".voice.log"

INSTANT_SHORT = {
    "继续", "对", "是的", "好", "好的", "可以", "行", "确认", "确定",
    "取消", "保存", "撤销", "复制", "粘贴", "全选", "刷新", "回车",
    "回到桌面", "返回桌面", "最小化", "最大化", "关闭", "切换窗口",
    "向上滚动", "向下滚动", "上滚", "下滚",
}
NOISE_1CHAR = {
    "啊", "哦", "嗯", "呃", "唔", "哇", "哟", "咁", "诶", "哎", "哈", "哼", "喂",
    "当", "我", "你", "他", "她", "它", "的", "了", "吧", "嘛", "呀", "呢", "一",
}
COALESCE_MAX_LEN = 5
COALESCE_WAIT_SEC = 0.50
MAX_UTT_SAMPLES = 16000 * 12  # 12s cap for speaker verification buffer


def vlog(msg: str) -> None:
    try:
        if VOICE_LOG.is_file() and VOICE_LOG.stat().st_size > 262144:
            VOICE_LOG.write_text("", encoding="utf-8")
        ts = time.strftime("%H:%M:%S")
        with VOICE_LOG.open("a", encoding="utf-8") as f:
            f.write(f"[{ts}] {msg}\n")
    except Exception:
        pass


def emit(obj: dict) -> None:
    try:
        sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
        sys.stdout.flush()
    except Exception:
        pass


def _pick_input_device(sd):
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
    try:
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except Exception:
        pass

    vlog("voice_worker starting (X-ASR + GTCRN + CAM++)...")
    emit({"kind": "state", "active": True, "text": "正在加载语音识别、降噪与声纹模型…"})
    try:
        import sounddevice as sd
        from asr import (
            Decoder,
            _resample_to_16k,
            build_online_denoiser,
            build_speaker_extractor,
            engine,
            load_owner_voiceprint,
            score_speaker,
        )

        eng = engine()
        decoder = Decoder(eng)
        denoiser = build_online_denoiser()
        extractor = build_speaker_extractor()
        owner_emb, vp_thresh = load_owner_voiceprint()
        vp_enabled = extractor is not None and owner_emb is not None

        dev_idx, dev = _pick_input_device(sd)
        if dev_idx is not None:
            sd.default.device = (dev_idx, sd.default.device[1])
        rate = int(dev["default_samplerate"])
        blocks: queue.Queue = queue.Queue(maxsize=32)

        def callback(samples, count, timer, status):
            try:
                blocks.put_nowait(samples[:, 0].copy())
            except queue.Full:
                pass

        tags = ["X-ASR"]
        if denoiser is not None:
            tags.append("GTCRN降噪")
        if vp_enabled:
            tags.append(f"声纹锁({vp_thresh:.2f})")
        banner = " + ".join(tags)
        vlog(f"ready: {banner} | mic=[{dev_idx}] {dev.get('name')} rate={rate}")
        emit({"kind": "state", "active": True, "text": f"正在聆听（{banner} · 说「停」可急停）…"})

        # Adaptive noise gate + pre-roll buffer (6 x 40ms = 240ms)
        noise_floor = 0.0025
        hangover_blocks = 0
        preroll: deque[np.ndarray] = deque(maxlen=6)
        utt_chunks: list[np.ndarray] = []
        utt_samples = 0

        pending_text = ""
        pending_deadline = 0.0
        pending_chunks: list[np.ndarray] = []

        def append_utt(chunk: np.ndarray) -> None:
            nonlocal utt_samples
            utt_chunks.append(chunk)
            utt_samples += chunk.size
            while utt_samples > MAX_UTT_SAMPLES and utt_chunks:
                dropped = utt_chunks.pop(0)
                utt_samples -= dropped.size

        def take_utt_audio(extra_chunks: list[np.ndarray] | None = None) -> np.ndarray:
            nonlocal utt_chunks, utt_samples
            parts: list[np.ndarray] = []
            if extra_chunks:
                parts.extend(extra_chunks)
            if utt_chunks:
                parts.extend(utt_chunks)
            utt_chunks = []
            utt_samples = 0
            if not parts:
                return np.empty(0, dtype=np.float32)
            return np.concatenate(parts, axis=0)

        def verify_and_emit_final(text: str, audio_16k: np.ndarray) -> None:
            norm = "".join(text.split()).strip("。！？，,.!?")
            if not norm:
                return
            if len(norm) == 1 and norm in NOISE_1CHAR:
                vlog(f"SKIP_1CHAR raw={text!r}")
                return
            if vp_enabled:
                score, voiced_sec, peak_rms = score_speaker(extractor, owner_emb, audio_16k)
                if score is not None:
                    if score < vp_thresh:
                        vlog(
                            f"BLOCKED score={score:.2f}<{vp_thresh:.2f} "
                            f"dur={voiced_sec:.2f}s raw={text!r}"
                        )
                        return
                    vlog(f"PASS score={score:.2f} dur={voiced_sec:.2f}s raw={text!r}")
                else:
                    # Too short for voiceprint (<0.32s): only allow explicit near-field short commands.
                    near_thresh = max(0.025, noise_floor * 4.0)
                    if norm not in INSTANT_SHORT or peak_rms < near_thresh:
                        vlog(
                            f"BLOCKED_SHORT dur={voiced_sec:.2f}s "
                            f"rms={peak_rms:.4f}<{near_thresh:.4f} raw={text!r}"
                        )
                        return
                    vlog(f"PASS_SHORT dur={voiced_sec:.2f}s rms={peak_rms:.4f} raw={text!r}")
            else:
                vlog(f"FINAL (no-vp): {text!r}")
            emit({"kind": "final", "text": text})

        def flush_pending() -> None:
            nonlocal pending_text, pending_deadline, pending_chunks
            if pending_text:
                audio = (
                    np.concatenate(pending_chunks, axis=0)
                    if pending_chunks
                    else np.empty(0, dtype=np.float32)
                )
                txt = pending_text
                pending_text = ""
                pending_deadline = 0.0
                pending_chunks = []
                verify_and_emit_final(txt, audio)

        silence_40ms = np.zeros(640, dtype=np.float32)

        with sd.InputStream(
            device=dev_idx,
            channels=1,
            dtype="float32",
            samplerate=rate,
            blocksize=round(rate * 0.04),
            callback=callback,
        ):
            while True:
                now = time.monotonic()
                if pending_text and now >= pending_deadline:
                    flush_pending()
                try:
                    raw_block = blocks.get(timeout=0.08)
                except queue.Empty:
                    continue

                block_16k = _resample_to_16k(raw_block, rate)
                clean_16k = denoiser.process(block_16k) if denoiser is not None else block_16k
                rms = float(np.sqrt(np.mean(clean_16k * clean_16k) + 1e-12))

                gate_thresh = max(0.0045, noise_floor * 2.3)
                is_loud = rms >= gate_thresh
                if is_loud:
                    hangover_blocks = 12  # ~480ms tail after speech dips
                else:
                    # Slowly adapt background noise floor during quiet frames
                    noise_floor = 0.96 * noise_floor + 0.04 * min(rms, 0.015)
                    if hangover_blocks > 0:
                        hangover_blocks -= 1

                active_audio = is_loud or hangover_blocks > 0 or bool(decoder.partial)
                if active_audio:
                    if not utt_chunks and preroll:
                        for pr in preroll:
                            append_utt(pr)
                        preroll.clear()
                    append_utt(clean_16k)
                    feed_chunk = clean_16k
                else:
                    preroll.append(clean_16k)
                    feed_chunk = silence_40ms

                for item in decoder.feed(feed_chunk, 16000):
                    text = (item.get("text") or "").strip()
                    if item.get("stopped"):
                        pending_text = ""
                        pending_deadline = 0.0
                        pending_chunks = []
                        take_utt_audio()
                        vlog(f"STOP_WORD: {text!r}")
                        emit({"kind": "stop", "text": text or "停"})
                        continue
                    if item.get("final") and text:
                        norm = "".join(text.split()).strip("。！？，,.!?")
                        if pending_text:
                            combined = (pending_text + text).strip()
                            audio = take_utt_audio(pending_chunks)
                            pending_text = ""
                            pending_deadline = 0.0
                            pending_chunks = []
                            verify_and_emit_final(combined, audio)
                        elif (
                            len(norm) <= COALESCE_MAX_LEN
                            and norm not in INSTANT_SHORT
                            and not (len(norm) == 1 and norm in NOISE_1CHAR)
                        ):
                            pending_text = text
                            pending_deadline = time.monotonic() + COALESCE_WAIT_SEC
                            pending_chunks = list(utt_chunks)
                            utt_chunks = []
                            utt_samples = 0
                            emit({"kind": "partial", "text": pending_text + "…"})
                        else:
                            audio = take_utt_audio()
                            verify_and_emit_final(text, audio)
                    elif text:
                        if pending_text:
                            pending_deadline = time.monotonic() + COALESCE_WAIT_SEC
                            emit({"kind": "partial", "text": pending_text + text})
                        else:
                            emit({"kind": "partial", "text": text})
    except KeyboardInterrupt:
        pass
    except Exception as exc:
        vlog(f"ERROR: {exc}")
        emit({"kind": "error", "text": f"语音启动失败：{exc}"})
        return 1
    finally:
        emit({"kind": "state", "active": False, "text": ""})
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
