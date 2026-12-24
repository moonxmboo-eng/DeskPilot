"""Independent paired VAD silence_ms experiment (384 / 288 / 224 / 160 ms).

Strictly offline: uses the identical 120-case manifest (.voice-eval/cases.jsonl).
Never modifies default voice_config.json / voice_config.example.json.
"""
from __future__ import annotations

import argparse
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
    _PUNCT_RE,
    _group_metric_mode,
    compute_error_rate,
    load_audio_file,
    load_cases,
    normalize_text,
    percentile,
    query_gpu_stats,
)
from voice_audio import AudioFrontEnd, resample_to_16k
from voice_policy import SpeakerDecision, decide
from voice_qwen_client import QwenClient


def eval_profile_silence(
    client: QwenClient,
    profile: str,
    cases: list[dict[str, Any]],
    silence_values: list[int],
    vad_model: Path,
) -> dict[str, Any]:
    results: dict[str, Any] = {}
    utt_seq = 0
    for sil_ms in silence_values:
        by_mode: dict[str, list[dict[str, Any]]] = {"cer": [], "wer": [], "mer": []}
        inf_all: list[float] = []
        inf_le2: list[float] = []
        inf_2_8: list[float] = []
        vad_all: list[float] = []
        aft_all: list[float] = []
        aft_le2: list[float] = []
        aft_2_8: list[float] = []
        exact_hit = 0
        exact_tot = 0
        stop_hit = 0
        stop_tot = 0
        stop_fp = 0
        neg_false = 0
        neg_text = 0
        neg_tot = 0
        neg_preserved_hit = 0
        neg_preserved_tot = 0
        speech_tot = 0
        vad_miss = 0
        truncated_cnt = 0
        multi_utt_cnt = 0
        failures = 0
        split_details: list[dict[str, Any]] = []
        segment_attempts = 0
        segment_failures = 0
        segment_final_count = 0
        segment_stop_count = 0
        multiple_final_cases = 0

        for c in cases:
            grp = str(c.get("group", "")).lower()
            is_neg = grp in ("neg", "negative")
            audio, rate = load_audio_file(Path(c["wav"]), int(c.get("sample_rate", 16000)))
            a16 = resample_to_16k(audio, rate)
            audio_sec = float(a16.size) / 16000.0
            fe = AudioFrontEnd(
                vad_model=vad_model,
                threshold=0.50,
                preroll_ms=384,
                silence_ms=int(sil_ms),
                tail_ms=128,
            )
            padded = np.pad(a16, (0, 12800))
            utts = []
            trigger_sample: int | None = None
            for i in range(0, padded.size, 512):
                found = [e for e in fe.push(padded[i : i + 512], 16000, i) if e.kind == "utterance"]
                if found:
                    trigger_sample = i + 512
                    utts.extend(found)
            flushed = [e for e in fe.flush() if e.kind == "utterance"]
            if flushed:
                trigger_sample = int(padded.size)
                utts.extend(flushed)

            if is_neg:
                neg_tot += 1
                if not utts:
                    continue
            else:
                speech_tot += 1
                if not utts:
                    vad_miss += 1
                    hyp = ""
                    ref = str(c.get("ref_text", ""))
                    if ref.strip():
                        mode = _group_metric_mode(grp)
                        by_mode[mode].append(compute_error_rate(ref, hyp, mode=mode))
                        exact_tot += 1
                    if c.get("must_stop"):
                        stop_tot += 1
                    continue

            # Keep the original concatenated benchmark; audit each split separately.
            # Never save transcripts in the new diagnostics.
            raw_cat = np.concatenate([u.samples for u in utts], axis=0)
            trunc = any(u.truncated for u in utts) or raw_cat.size > 16000 * 18
            if trunc and not is_neg:
                truncated_cnt += 1
            utt_seq += 1
            qres = client.transcribe((1, sil_ms, utt_seq), raw_cat[:16000 * 18], context="", timeout_sec=15.0)
            txt = qres.text.strip() if qres.ok else ""
            dec = decide(
                {"truncated": trunc, "gap": False, "cancelled": False},
                SpeakerDecision(status="disabled"),
                {"text": txt, "error": "" if qres.ok else "transcribe_failed"},
            )
            if len(utts) > 1:
                if not is_neg:
                    multi_utt_cnt += 1
                actions: list[str] = []
                for u in utts:
                    utt_seq += 1
                    segment_attempts += 1
                    res = client.transcribe((1, sil_ms, utt_seq), u.samples[:16000 * 18], context="", timeout_sec=15.0)
                    if not res.ok:
                        segment_failures += 1
                        actions.append("error")
                        continue
                    segment_decision = decide(
                        {"truncated": bool(u.truncated) or u.samples.size > 16000 * 18,
                         "gap": False, "cancelled": False},
                        SpeakerDecision(status="disabled"),
                        {"text": res.text.strip(), "error": ""},
                    )
                    actions.append(segment_decision.action)
                finals = actions.count("final")
                segment_final_count += finals
                segment_stop_count += actions.count("stop")
                multiple_final_cases += int(finals > 1)
                split_details.append({
                    "case_id": c.get("case_id", ""),
                    "group": grp,
                    "segments": len(utts),
                    "concat_action": dec.action if qres.ok else "error",
                    "per_segment_actions": actions,
                    "final_count": finals,
                })
            if not qres.ok:
                failures += 1
                continue
            if is_neg:
                if txt:
                    neg_text += 1
                if dec.action in ("final", "stop"):
                    neg_false += 1
                continue

            raw_off = float(c.get("offset_sample") or 0.0)
            speech_end_ms = (raw_off / 16.0) if raw_off > 0 else (audio_sec * 1000.0)
            vad_wait_ms = max(0.0, ((trigger_sample or 0) / 16.0) - speech_end_ms)
            after_ms = vad_wait_ms + qres.infer_ms

            inf_all.append(qres.infer_ms)
            vad_all.append(vad_wait_ms)
            aft_all.append(after_ms)
            if audio_sec <= 2.0:
                inf_le2.append(qres.infer_ms)
                aft_le2.append(after_ms)
            elif audio_sec <= 8.0:
                inf_2_8.append(qres.infer_ms)
                aft_2_8.append(after_ms)

            if c.get("must_stop"):
                stop_tot += 1
                if dec.action == "stop":
                    stop_hit += 1
            elif dec.action == "stop":
                stop_fp += 1

            slots = c.get("slots") or {}
            if slots.get("negated"):
                neg_preserved_tot += 1
                if any(w in txt for w in ("不要", "别", "不", "not", "don't", "do not", "never", "without")):
                    neg_preserved_hit += 1

            ref = str(c.get("ref_text", "")).strip()
            if ref:
                mode = _group_metric_mode(grp)
                by_mode[mode].append(compute_error_rate(ref, txt, mode=mode))
                exact_tot += 1
                if normalize_text(_PUNCT_RE.sub("", ref)) == normalize_text(_PUNCT_RE.sub("", txt)):
                    exact_hit += 1

        def _agg(items):
            d = sum(i["ref_units"] for i in items)
            return round(sum(i["distance"] for i in items) / d, 4) if d else None

        def _p(vals, pct):
            return round(percentile(vals, pct), 1) if vals else None

        results[str(sil_ms)] = {
            "silence_ms": sil_ms,
            "profile": profile,
            "failures": failures,
            "speech_total": speech_tot,
            "vad_miss": vad_miss,
            "truncated_count": truncated_cnt,
            "truncated_rate": round(truncated_cnt / max(speech_tot, 1), 4),
            "multi_utt_count": multi_utt_cnt,
            "multi_utt_rate": round(multi_utt_cnt / max(speech_tot, 1), 4),
            "per_segment_attempts": segment_attempts,
            "per_segment_failures": segment_failures,
            "per_segment_final_count": segment_final_count,
            "per_segment_stop_count": segment_stop_count,
            "multiple_final_cases": multiple_final_cases,
            "split_details": split_details,
            "cer": _agg(by_mode["cer"]),
            "wer": _agg(by_mode["wer"]),
            "mer": _agg(by_mode["mer"]),
            "exact": round(exact_hit / max(exact_tot, 1), 4),
            "stop_recall": f"{stop_hit}/{stop_tot}",
            "stop_fp": stop_fp,
            "neg_false": f"{neg_false}/{neg_tot}",
            "neg_text": neg_text,
            "negation_kept": f"{neg_preserved_hit}/{neg_preserved_tot}",
            "infer_p50_ms": _p(inf_all, 50),
            "infer_p95_ms": _p(inf_all, 95),
            "infer_le2s_p50_ms": _p(inf_le2, 50),
            "infer_le2s_p95_ms": _p(inf_le2, 95),
            "infer_2_8s_p50_ms": _p(inf_2_8, 50),
            "infer_2_8s_p95_ms": _p(inf_2_8, 95),
            "vad_wait_p50_ms": _p(vad_all, 50),
            "vad_wait_p95_ms": _p(vad_all, 95),
            "after_speech_p50_ms": _p(aft_all, 50),
            "after_speech_p95_ms": _p(aft_all, 95),
            "after_speech_le2s_p50_ms": _p(aft_le2, 50),
            "after_speech_le2s_p95_ms": _p(aft_le2, 95),
            "after_speech_2_8s_p50_ms": _p(aft_2_8, 50),
            "after_speech_2_8s_p95_ms": _p(aft_2_8, 95),
        }
        print(json.dumps(results[str(sil_ms)], ensure_ascii=False), flush=True)
    return results


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--profile", required=True, choices=["qwen-1.7b", "qwen-0.6b"])
    ap.add_argument("--silence", default="384,288,224,160")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    sils = [int(x.strip()) for x in args.silence.split(",") if x.strip()]
    cases = load_cases(HERE / ".voice-eval" / "cases.jsonl")
    vad_model = HERE / "models" / "vad" / "silero_vad.onnx"
    qwen_py = HERE / ".venv-qwen-asr" / "Scripts" / "python.exe"

    vram_before = query_gpu_stats()
    client = QwenClient(python_bin=qwen_py, worker_script=HERE / "qwen_worker.py", resource_root=HERE)
    info = client.start(args.profile, device="cuda:0", generation=1)
    try:
        client.transcribe((1, 0, 0), np.zeros(16000, dtype=np.float32), timeout_sec=10.0)
        res = eval_profile_silence(client, args.profile, cases, sils, vad_model)
    finally:
        client.shutdown()
        time.sleep(2.0)
        vram_after = query_gpu_stats()

    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    payload = {
        "profile": args.profile,
        "init_info": info,
        "vram_before": vram_before,
        "vram_after": vram_after,
        "results": res,
    }
    out_path.write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")
    print(f"SAVED {out_path} vram_after={vram_after.get('vram_used_mb')} MiB", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
