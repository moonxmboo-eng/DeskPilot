"""Paired benchmark runner for DeskPilot Task 6 (B0/B1/Q0/Q1/P0/P1/D/C + S lifecycle & soak).

Strictly offline: never opens real microphones, never calls Agent/RPC, never invokes desktop input.
Runs Qwen models sequentially in isolated .venv-qwen-asr subprocesses, verifying full VRAM release
between 0.6B and 1.7B runs.
"""
from __future__ import annotations

import json
from pathlib import Path
import sys
import time
from typing import Any

import numpy as np

HERE = Path(__file__).resolve().parent.parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from tools.voice_bench import (
    RecorderSink,
    ResourceSampler,
    XAsrLegacyFullPipeline,
    XAsrRawPipeline,
    compare_runs,
    file_sha256,
    load_audio_file,
    load_cases,
    percentile,
    query_gpu_stats,
    run_case,
)
from voice_audio import AudioFrontEnd, resample_to_16k
from voice_policy import SpeakerDecision, decide
from voice_qwen_client import QwenClient

ALLOWLIST_CONTEXT = "Edge,Chrome,DeepSeek,Blender,Git,DeskPilot,Python,Rust,CUDA,PowerShell,VS Code,Notion,Docker,Figma,Slack,Excel,Qwen,Terminal,Wireshark"


class XAsrB1Pipeline:
    """B1: X-ASR with new anti-aliased soxr HQ resampling + Silero VAD (no zeroing noise gate)."""

    name = "B1"

    def __init__(self, recognizer=None, vad_model: Path | None = None) -> None:
        if recognizer is None:
            from asr import engine
            recognizer = engine()
        self.recognizer = recognizer
        self.vad_model = vad_model or (HERE / "models" / "vad" / "silero_vad.onnx")

    def run(self, case: dict[str, Any]) -> dict[str, Any]:
        from asr import Decoder

        audio, rate = load_audio_file(Path(case["wav"]), int(case.get("sample_rate", 16000)))
        audio16 = resample_to_16k(audio, rate)
        audio_sec = float(audio16.size) / 16000.0
        fe = AudioFrontEnd(vad_model=self.vad_model, threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128)
        padded = np.pad(audio16, (0, 12800))
        decoder = Decoder(self.recognizer, lead_silence_ms=320)
        t0 = time.perf_counter()
        last_text = ""
        stopped = False
        first_partial_ms: float | None = None
        stop_ms: float | None = None
        onset_ms = float(case.get("onset_sample", 0)) / 16.0
        offset_ms = float(case.get("offset_sample", 0)) / 16.0
        for i in range(0, padded.size, 512):
            for ev in fe.push(padded[i : i + 512], 16000, i):
                if ev.kind == "frame" and ev.samples.size > 0:
                    for item in decoder.feed(ev.samples, 16000):
                        txt = (item.get("text") or "").strip()
                        if txt and first_partial_ms is None:
                            first_partial_ms = round((i / 16.0) - onset_ms, 1)
                        if item.get("stopped"):
                            if not stopped:
                                stop_ms = round(((i + 512) / 16.0) - offset_ms, 1)
                            stopped = True
                            last_text = txt or last_text
                        elif item.get("final") and txt:
                            last_text = txt
                        elif txt:
                            last_text = txt
        for ev in fe.flush():
            if ev.kind == "frame" and ev.samples.size > 0:
                for item in decoder.feed(ev.samples, 16000):
                    if item.get("stopped"):
                        if not stopped:
                            stop_ms = round((padded.size / 16.0) - offset_ms, 1)
                        stopped = True
                    if item.get("text"):
                        last_text = item["text"].strip()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        clean_text = last_text.strip()
        dec = decide(
            {"truncated": False, "gap": False, "cancelled": False},
            SpeakerDecision(status="disabled"),
            {"text": clean_text, "stopped": stopped, "error": ""},
        )
        return {
            "text": clean_text,
            "status": "ok" if (clean_text or audio_sec == 0) else "empty",
            "action": dec.action,
            "stopped": dec.action == "stop",
            "latency_ms": round(elapsed_ms, 2),
            "rtf": round((elapsed_ms / 1000.0) / max(audio_sec, 1e-6), 4),
            "audio_sec": round(audio_sec, 3),
            "first_partial_ms": first_partial_ms,
            "stop_ms": stop_ms,
        }


class QwenClipPipeline:
    """Q0/Q1/D/C: isolated Qwen3-ASR whole-clip inference over persistent GPU worker."""

    def __init__(
        self,
        name: str,
        client: QwenClient,
        *,
        generation: int = 1,
        use_vad: bool = False,
        use_denoise: bool = False,
        context: str = "",
        denoiser=None,
    ) -> None:
        self.name = name
        self.client = client
        self.generation = generation
        self.use_vad = use_vad
        self.use_denoise = use_denoise
        self.context = context
        self.denoiser = denoiser
        self._utt = 0

    def run(self, case: dict[str, Any]) -> dict[str, Any]:
        self._utt += 1
        audio, rate = load_audio_file(Path(case["wav"]), int(case.get("sample_rate", 16000)))
        audio16 = resample_to_16k(audio, rate)
        audio_sec = float(audio16.size) / 16000.0

        clip = audio16
        vad_detected = True
        truncated = False
        trigger_sample: int | None = None
        denoise_ms = 0.0
        if self.use_vad:
            fe = AudioFrontEnd(
                vad_model=HERE / "models" / "vad" / "silero_vad.onnx",
                threshold=0.50, preroll_ms=384, silence_ms=384, tail_ms=128,
            )
            padded = np.pad(audio16, (0, 12800))
            utts = []
            for i in range(0, padded.size, 512):
                found = [e for e in fe.push(padded[i : i + 512], 16000, i) if e.kind == "utterance"]
                if found:
                    trigger_sample = i + 512
                    utts.extend(found)
            flushed = [e for e in fe.flush() if e.kind == "utterance"]
            if flushed:
                trigger_sample = int(padded.size)
                utts.extend(flushed)
            if not utts:
                vad_detected = False
                clip = np.empty(0, dtype=np.float32)
            else:
                truncated = any(bool(u.truncated) for u in utts)
                raw_cat = np.concatenate([u.samples for u in utts], axis=0)
                if raw_cat.size > 16000 * 18:
                    truncated = True
                clip = raw_cat[: 16000 * 18]

        if not vad_detected or clip.size == 0:
            return {
                "text": "",
                "status": "ok",
                "action": "cancelled",
                "stopped": False,
                "latency_ms": 0.0,
                "after_speech_ms": None,
                "rtf": 0.0,
                "audio_sec": round(audio_sec, 3),
                "meta": {"vad_detected": False},
            }

        if self.use_denoise:
            from asr import build_online_denoiser
            fresh_den = build_online_denoiser()
            if fresh_den is not None:
                td0 = time.perf_counter()
                parts = []
                for i in range(0, clip.size, 512):
                    out = fresh_den.process(clip[i : i + 512])
                    if out.size > 0:
                        parts.append(out)
                if parts:
                    clip = np.concatenate(parts, axis=0)
                denoise_ms = (time.perf_counter() - td0) * 1000.0

        res = self.client.transcribe((self.generation, 1, self._utt), clip, context=self.context, timeout_sec=15.0)
        if not res.ok:
            return {
                "text": "",
                "status": "oom" if res.error_code == "gpu_oom" else ("timeout" if res.error_code == "timeout" else "error"),
                "action": "review",
                "stopped": False,
                "latency_ms": res.infer_ms,
                "audio_sec": round(audio_sec, 3),
                "error": f"{res.error_code}: {res.message}",
            }

        txt = res.text.strip()
        # Strictly blind to ground-truth group/ref labels; run the real production policy.
        dec = decide(
            {"truncated": truncated, "gap": False, "cancelled": False},
            SpeakerDecision(status="disabled"),
            {"text": txt, "error": ""},
        )
        vad_endpoint_wait_ms: float | None = None
        after_speech_ms: float | None = None
        if self.use_vad and trigger_sample is not None:
            raw_off = float(case.get("offset_sample") or 0.0)
            speech_end_ms = (raw_off / 16.0) if raw_off > 0 else (audio_sec * 1000.0)
            vad_endpoint_wait_ms = max(0.0, (trigger_sample / 16.0) - speech_end_ms)
            after_speech_ms = round(vad_endpoint_wait_ms + denoise_ms + res.infer_ms, 2)

        return {
            "text": txt,
            "status": "ok" if txt else "empty",
            "action": dec.action,
            "stopped": dec.action == "stop",
            "latency_ms": round(res.infer_ms, 2),
            "after_speech_ms": after_speech_ms,
            "rtf": round((res.infer_ms / 1000.0) / max(audio_sec, 1e-6), 4),
            "audio_sec": round(audio_sec, 3),
            "meta": {
                "vad_detected": vad_detected,
                "truncated": truncated,
                "policy_reason": dec.reason,
                "lang": res.meta.get("language", ""),
                "vad_endpoint_wait_ms": round(vad_endpoint_wait_ms, 2) if vad_endpoint_wait_ms is not None else None,
                "denoise_ms": round(denoise_ms, 2),
            },
        }


def _save_run(out_root: Path, run_id: str, sink: RecorderSink, meta: dict[str, Any]) -> None:
    d = out_root / run_id
    d.mkdir(parents=True, exist_ok=True)
    (d / "results.jsonl").write_text(
        "\n".join(json.dumps(r, ensure_ascii=False) for r in sink.records) + "\n",
        encoding="utf-8",
    )
    (d / "meta.json").write_text(json.dumps(meta, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"SAVED [{run_id}] {len(sink.records)} cases -> {d}", flush=True)


def run_paired_matrix(manifest_path: Path, out_root: Path, *, limit: int | None = None) -> dict[str, Any]:
    cases = load_cases(manifest_path)
    if limit is not None:
        picked, seen_g = [], set()
        for c in cases:
            g = str(c.get("group", ""))
            if g not in seen_g:
                picked.append(c); seen_g.add(g)
            if len(picked) >= limit:
                break
        cases = picked if picked else cases[:limit]
    mhash = file_sha256(manifest_path)
    out_root.mkdir(parents=True, exist_ok=True)
    report_meta: dict[str, Any] = {"manifest_sha256": mhash, "case_count": len(cases), "profiles": {}}

    from asr import build_online_denoiser, engine
    rec = engine()
    den = build_online_denoiser()

    # 1. B0-raw, B0-full, B1 (CPU X-ASR baselines)
    for rid, pipe in [
        ("B0-raw", XAsrRawPipeline(recognizer=rec)),
        ("B0-full", XAsrLegacyFullPipeline(recognizer=rec, denoiser=den)),
        ("B1", XAsrB1Pipeline(recognizer=rec)),
    ]:
        sink = RecorderSink()
        for c in cases:
            run_case(c, pipe, sink)
        _save_run(out_root, rid, sink, {"run_id": rid, "manifest_sha256": mhash, "device": "cpu", "cases": len(cases)})

    # 2. Q0 / P0 / D / C for qwen-0.6b, then shutdown & verify VRAM release, then qwen-1.7b
    qwen_py = HERE / ".venv-qwen-asr" / "Scripts" / "python.exe"
    for prof, q_id, p_id, d_id, c_id in [
        ("qwen-0.6b", "Q0-0.6b", "P0-0.6b", "D-0.6b", "C-0.6b"),
        ("qwen-1.7b", "Q1-1.7b", "P1-1.7b", "D-1.7b", "C-1.7b"),
    ]:
        vram_before = query_gpu_stats()
        client = QwenClient(python_bin=qwen_py, worker_script=HERE / "qwen_worker.py", resource_root=HERE)
        t_start = time.perf_counter()
        info = client.start(prof, device="cuda:0", generation=1)
        cold_total_ms = round((time.perf_counter() - t_start) * 1000.0, 1)
        sampler = ResourceSampler(client.pid or 0, interval_sec=0.2)
        sampler.start()
        try:
            # Extra warmup call excluded from steady-state stats
            client.transcribe((1, 0, 0), np.zeros(16000, dtype=np.float32), timeout_sec=10.0)
            for rid, kwargs in [
                (q_id, {"use_vad": False, "use_denoise": False, "context": ""}),
                (p_id, {"use_vad": True, "use_denoise": False, "context": ""}),
                (d_id, {"use_vad": True, "use_denoise": True, "context": "", "denoiser": den}),
                (c_id, {"use_vad": True, "use_denoise": False, "context": ALLOWLIST_CONTEXT}),
            ]:
                pipe = QwenClipPipeline(rid, client, generation=1, **kwargs)
                sink = RecorderSink()
                for c in cases:
                    run_case(c, pipe, sink)
                _save_run(
                    out_root, rid, sink,
                    {
                        "run_id": rid,
                        "profile": prof,
                        "dtype": info.get("dtype", ""),
                        "device": info.get("device", "cuda:0"),
                        "manifest_sha256": mhash,
                        "cases": len(cases),
                    },
                )
        finally:
            res_summary = sampler.stop()
            client.shutdown()
            time.sleep(2.0)
            vram_after = query_gpu_stats()

        report_meta["profiles"][prof] = {
            "init_info": info,
            "cold_total_ms": cold_total_ms,
            "resource_summary": res_summary,
            "vram_before": vram_before,
            "vram_after": vram_after,
        }

    load_timings: dict[str, list[float]] = {"qwen-0.6b": [], "qwen-1.7b": []}
    for prof in (() if limit is not None else ("qwen-1.7b", "qwen-0.6b", "qwen-1.7b", "qwen-0.6b")):
        c = QwenClient(python_bin=qwen_py, worker_script=HERE / "qwen_worker.py", resource_root=HERE)
        try:
            info = c.start(prof, device="cuda:0", generation=1)
            load_timings[prof].append(float(info.get("load_ms", 0.0)))
        finally:
            c.shutdown()
            time.sleep(1.5)
    report_meta["extra_load_timings_ms"] = load_timings
    (out_root / "paired_meta.json").write_text(json.dumps(report_meta, ensure_ascii=False, indent=2), encoding="utf-8")

    compare_runs(out_root, out_root.parent / "summary.md")
    return report_meta


def run_soak(profile: str, duration_sec: int, out_json: Path) -> dict[str, Any]:
    """Run sustained continuous replay soak test on one Qwen profile with 200ms resource sampling."""
    qwen_py = HERE / ".venv-qwen-asr" / "Scripts" / "python.exe"
    cases = [c for c in load_cases(HERE / ".voice-eval" / "cases.jsonl") if c["group"] in ("zh", "en", "mix", "short", "long")][:24]
    client = QwenClient(python_bin=qwen_py, worker_script=HERE / "qwen_worker.py", resource_root=HERE)
    info = client.start(profile, device="cuda:0", generation=1)
    sampler = ResourceSampler(client.pid or 0, interval_sec=0.2)
    sampler.start()
    t0 = time.monotonic()
    idx = 0
    ok_cnt = 0
    err_cnt = 0
    oom_cnt = 0
    lat_ms: list[float] = []
    aborted_reason = ""
    try:
        while time.monotonic() - t0 < duration_sec:
            c = cases[idx % len(cases)]
            idx += 1
            audio, rate = load_audio_file(Path(c["wav"]), int(c.get("sample_rate", 16000)))
            a16 = resample_to_16k(audio, rate)
            res = client.transcribe((1, 1, idx), a16, timeout_sec=10.0)
            if res.ok:
                ok_cnt += 1
                lat_ms.append(res.infer_ms)
            else:
                err_cnt += 1
                if res.error_code == "gpu_oom":
                    oom_cnt += 1
                    aborted_reason = f"gpu_oom at iter {idx}: {res.message}"
                    break
            # Periodic thermal/VRAM safety guard
            if idx % 20 == 0:
                g = query_gpu_stats()
                if g.get("temp_c", 0) >= 88.0:
                    aborted_reason = f"thermal_guard temp={g['temp_c']}C at iter {idx}"
                    break
                if g.get("vram_free_mb", 9999) < 256.0:
                    aborted_reason = f"vram_guard free={g['vram_free_mb']}MB at iter {idx}"
                    break
    finally:
        elapsed = round(time.monotonic() - t0, 1)
        rs = sampler.stop()
        client.shutdown()
        time.sleep(2.0)
        vram_after = query_gpu_stats()

    summary = {
        "profile": profile,
        "target_duration_sec": duration_sec,
        "elapsed_sec": elapsed,
        "iterations": idx,
        "ok": ok_cnt,
        "errors": err_cnt,
        "oom": oom_cnt,
        "aborted_reason": aborted_reason,
        "load_count": info.get("load_count", 1),
        "lat_p50_ms": round(percentile(lat_ms, 50) or 0.0, 1),
        "lat_p95_ms": round(percentile(lat_ms, 95) or 0.0, 1),
        "resource_summary": rs,
        "vram_after": vram_after,
    }
    out_json.parent.mkdir(parents=True, exist_ok=True)
    out_json.write_text(json.dumps(summary, ensure_ascii=False, indent=2), encoding="utf-8")
    print(json.dumps(summary, ensure_ascii=False, indent=2), flush=True)
    return summary


if __name__ == "__main__":
    import argparse

    ap = argparse.ArgumentParser()
    ap.add_argument("mode", choices=["smoke", "paired", "soak"])
    ap.add_argument("--manifest", default=str(HERE / ".voice-eval" / "cases.jsonl"))
    ap.add_argument("--out", default=str(HERE / ".voice-eval" / "runs"))
    ap.add_argument("--profile", default="qwen-0.6b")
    ap.add_argument("--duration", type=int, default=600)
    args = ap.parse_args()
    if args.mode == "smoke":
        run_paired_matrix(Path(args.manifest), Path(args.out), limit=6)
    elif args.mode == "paired":
        run_paired_matrix(Path(args.manifest), Path(args.out))
    elif args.mode == "soak":
        run_soak(args.profile, args.duration, Path(args.out))
