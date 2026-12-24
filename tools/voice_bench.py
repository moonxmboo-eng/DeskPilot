"""Offline, side-effect-free voice benchmark & replay harness for DeskPilot.

CLI:
  verify   --profiles all|qwen-0.6b|qwen-1.7b|silero-vad [--root DIR] [--cache]
  replay   --manifest PATH --matrix smoke|paired|baseline --sink recorder [--out DIR]
  compare  --input DIR --report PATH

Never opens real microphones, never connects to Agent/RPC, never invokes desktop input.
"""
from __future__ import annotations

import argparse
from collections import deque
import ctypes
from ctypes import wintypes
from dataclasses import asdict, dataclass, field
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
import unicodedata
from typing import Any, Callable, Protocol
import wave

HERE = Path(__file__).resolve().parent.parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

from tools.voice_manifest import MANIFEST, all_profiles, verify_model


# ---------------------------------------------------------------------------
# Metrics (also tested in Task 6 tests/voice/test_metrics.py)
# ---------------------------------------------------------------------------

_PUNCT_RE = re.compile(r"[^\w\u4e00-\u9fff]+", re.UNICODE)
_TOKEN_RE = re.compile(r"[\u4e00-\u9fff]|[a-z0-9]+(?:'[a-z0-9]+)?", re.UNICODE)


def normalize_text(text: str) -> str:
    s = unicodedata.normalize("NFKC", text or "").lower().strip()
    return s


def _edit_distance(a: list[str], b: list[str]) -> tuple[int, int, int, int]:
    """Return (distance, substitutions, deletions, insertions)."""
    n, m = len(a), len(b)
    dp = [[(0, 0, 0, 0) for _ in range(m + 1)] for _ in range(n + 1)]
    for i in range(1, n + 1):
        dp[i][0] = (i, 0, i, 0)
    for j in range(1, m + 1):
        dp[0][j] = (j, 0, 0, j)
    for i in range(1, n + 1):
        for j in range(1, m + 1):
            if a[i - 1] == b[j - 1]:
                dp[i][j] = dp[i - 1][j - 1]
            else:
                sub = dp[i - 1][j - 1]
                dele = dp[i - 1][j]
                ins = dp[i][j - 1]
                cand = [
                    (sub[0] + 1, sub[1] + 1, sub[2], sub[3]),
                    (dele[0] + 1, dele[1], dele[2] + 1, dele[3]),
                    (ins[0] + 1, ins[1], ins[2], ins[3] + 1),
                ]
                dp[i][j] = min(cand, key=lambda x: x[0])
    return dp[n][m]


def tokenize_zh_chars(text: str) -> list[str]:
    norm = _PUNCT_RE.sub("", normalize_text(text))
    return list(norm)


def tokenize_en_words(text: str) -> list[str]:
    norm = normalize_text(text)
    return re.findall(r"[a-z0-9]+(?:'[a-z0-9]+)?", norm)


def tokenize_mixed_units(text: str) -> list[str]:
    return _TOKEN_RE.findall(normalize_text(text))


def compute_error_rate(ref: str, hyp: str, mode: str = "cer") -> dict[str, Any]:
    if mode == "cer":
        r_tok = tokenize_zh_chars(ref)
        h_tok = tokenize_zh_chars(hyp)
    elif mode == "wer":
        r_tok = tokenize_en_words(ref)
        h_tok = tokenize_en_words(hyp)
    elif mode == "mer":
        r_tok = tokenize_mixed_units(ref)
        h_tok = tokenize_mixed_units(hyp)
    else:
        raise ValueError(f"Unknown metric mode: {mode!r}")
    dist, sub, dele, ins = _edit_distance(r_tok, h_tok)
    denom = len(r_tok)
    rate = (dist / denom) if denom > 0 else None
    return {
        "mode": mode,
        "ref_units": denom,
        "distance": dist,
        "sub": sub,
        "del": dele,
        "ins": ins,
        "rate": rate,
    }


def percentile(values: list[float], pct: float) -> float | None:
    if not values:
        return None
    s = sorted(values)
    if len(s) == 1:
        return float(s[0])
    k = (len(s) - 1) * (pct / 100.0)
    f = int(k)
    c = min(f + 1, len(s) - 1)
    d = k - f
    return float(s[f] + (s[c] - s[f]) * d)


# ---------------------------------------------------------------------------
# Data structures
# ---------------------------------------------------------------------------

@dataclass
class CaseResult:
    case_id: str
    pipeline: str
    group: str
    source: str
    ref_text: str
    text: str
    status: str  # ok | error | timeout | oom | gap | empty
    action: str  # final | stop | review | blocked | cancelled | error
    stopped: bool
    latency_ms: float
    rtf: float | None = None
    audio_sec: float = 0.0
    first_partial_ms: float | None = None
    after_speech_ms: float | None = None
    stop_ms: float | None = None
    error: str = ""
    audio_sha256: str = ""
    speaker_class: str = ""
    must_stop: bool = False
    must_submit: bool = False
    meta: dict[str, Any] = field(default_factory=dict)


class RecorderSink:
    """In-memory sink that strictly forbids microphone, RPC, or desktop submission."""

    submitted_to_agent = False

    def __init__(self) -> None:
        self.records: list[dict[str, Any]] = []

    def record(self, result: CaseResult) -> None:
        self.records.append(asdict(result))


class Pipeline(Protocol):
    name: str

    def run(self, case: dict[str, Any]) -> dict[str, Any]:
        ...


def run_case(case: dict[str, Any], pipeline: Pipeline, sink: RecorderSink) -> CaseResult:
    if not isinstance(sink, RecorderSink):
        raise ValueError("bench run_case only accepts RecorderSink")
    t0 = time.perf_counter()
    try:
        out = pipeline.run(case) or {}
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        result = CaseResult(
            case_id=str(case["case_id"]),
            pipeline=str(getattr(pipeline, "name", "unknown")),
            group=str(case.get("group", "")),
            source=str(case.get("source", "")),
            ref_text=str(case.get("ref_text", "")),
            text=str(out.get("text", "")),
            status=str(out.get("status", "ok")),
            action=str(out.get("action", "review")),
            stopped=bool(out.get("stopped", False)),
            latency_ms=float(out.get("latency_ms", elapsed_ms)),
            rtf=out.get("rtf"),
            audio_sec=float(out.get("audio_sec", 0.0)),
            first_partial_ms=out.get("first_partial_ms"),
            after_speech_ms=out.get("after_speech_ms"),
            stop_ms=out.get("stop_ms"),
            error=str(out.get("error", "")),
            audio_sha256=str(case.get("sha256", "")),
            speaker_class=str(case.get("speaker_class", "")),
            must_stop=bool(case.get("must_stop", False)),
            must_submit=bool(case.get("must_submit", False)),
            meta=dict(out.get("meta", {})),
        )
    except Exception as exc:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        result = CaseResult(
            case_id=str(case["case_id"]),
            pipeline=str(getattr(pipeline, "name", "unknown")),
            group=str(case.get("group", "")),
            source=str(case.get("source", "")),
            ref_text=str(case.get("ref_text", "")),
            text="",
            status="error",
            action="error",
            stopped=False,
            latency_ms=elapsed_ms,
            audio_sha256=str(case.get("sha256", "")),
            speaker_class=str(case.get("speaker_class", "")),
            must_stop=bool(case.get("must_stop", False)),
            must_submit=bool(case.get("must_submit", False)),
            error=str(exc),
        )
    sink.record(result)
    return result


# ---------------------------------------------------------------------------
# Audio loading (read-only)
# ---------------------------------------------------------------------------

def load_audio_file(path: Path, default_rate: int = 16000):
    import numpy as np

    p = Path(path)
    if p.suffix.lower() == ".pcm":
        data = np.fromfile(p, dtype="<i2").astype(np.float32) / 32768.0
        return data, default_rate
    with wave.open(str(p), "rb") as wf:
        ch = wf.getnchannels()
        sw = wf.getsampwidth()
        rate = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    if sw == 2:
        arr = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    elif sw == 4:
        arr = np.frombuffer(raw, dtype="<i4").astype(np.float32) / 2147483648.0
    elif sw == 1:
        arr = (np.frombuffer(raw, dtype=np.uint8).astype(np.float32) - 128.0) / 128.0
    else:
        raise ValueError(f"Unsupported WAV sample width: {sw}")
    if ch > 1:
        arr = arr.reshape(-1, ch).mean(axis=1)
    return arr.astype(np.float32), int(rate)


def file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with Path(path).open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest().lower()


# ---------------------------------------------------------------------------
# Resource sampler (stdlib Win32 ctypes + nvidia-smi)
# ---------------------------------------------------------------------------

class _PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.c_size_t),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", ctypes.c_long),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


class _PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


def collect_process_tree_pids(root_pid: int) -> list[int]:
    if sys.platform != "win32":
        return [root_pid]
    TH32CS_SNAPPROCESS = 0x00000002
    k32 = ctypes.windll.kernel32
    k32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    k32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    k32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
    k32.Process32FirstW.restype = wintypes.BOOL
    k32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
    k32.Process32NextW.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    snap = k32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == ctypes.c_void_p(-1).value:
        return [root_pid]
    children: dict[int, list[int]] = {}
    try:
        pe = _PROCESSENTRY32W()
        pe.dwSize = ctypes.sizeof(_PROCESSENTRY32W)
        ok = k32.Process32FirstW(snap, ctypes.byref(pe))
        while ok:
            children.setdefault(pe.th32ParentProcessID, []).append(pe.th32ProcessID)
            ok = k32.Process32NextW(snap, ctypes.byref(pe))
    finally:
        k32.CloseHandle(snap)
    out: list[int] = []
    seen: set[int] = set()
    stack = [root_pid]
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        out.append(pid)
        stack.extend(children.get(pid, []))
    return out


def sample_tree_memory_mb(root_pid: int) -> dict[str, float]:
    if sys.platform != "win32":
        return {"working_set_mb": 0.0, "private_mb": 0.0, "procs": 1}
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    k32 = ctypes.windll.kernel32
    psapi = ctypes.windll.psapi
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    psapi.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESS_MEMORY_COUNTERS_EX), wintypes.DWORD]
    psapi.GetProcessMemoryInfo.restype = wintypes.BOOL
    ws = 0
    priv = 0
    pids = collect_process_tree_pids(root_pid)
    for pid in pids:
        h = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
        if not h:
            continue
        try:
            pmc = _PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ctypes.sizeof(_PROCESS_MEMORY_COUNTERS_EX)
            if psapi.GetProcessMemoryInfo(h, ctypes.byref(pmc), pmc.cb):
                ws += int(pmc.WorkingSetSize)
                priv += int(pmc.PrivateUsage)
        finally:
            k32.CloseHandle(h)
    return {
        "working_set_mb": round(ws / (1024 * 1024), 2),
        "private_mb": round(priv / (1024 * 1024), 2),
        "procs": len(pids),
    }


def query_gpu_stats() -> dict[str, Any]:
    try:
        out = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=memory.used,memory.free,memory.total,temperature.gpu,clocks.sm,utilization.gpu",
                "--format=csv,noheader,nounits",
            ],
            text=True,
            timeout=5,
        ).strip()
        if not out:
            return {}
        parts = [p.strip() for p in out.splitlines()[0].split(",")]
        return {
            "vram_used_mb": float(parts[0]),
            "vram_free_mb": float(parts[1]),
            "vram_total_mb": float(parts[2]),
            "temp_c": float(parts[3]),
            "sm_mhz": float(parts[4]),
            "util_pct": float(parts[5]),
        }
    except Exception as exc:
        return {"error": str(exc)}


class ResourceSampler:
    def __init__(self, root_pid: int, interval_sec: float = 0.2) -> None:
        self.root_pid = root_pid
        self.interval_sec = interval_sec
        self.samples: list[dict[str, Any]] = []
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        self._stop.clear()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def stop(self) -> dict[str, Any]:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)
        if not self.samples:
            return {}
        ws = [s["working_set_mb"] for s in self.samples]
        priv = [s["private_mb"] for s in self.samples]
        vram = [s["vram_used_mb"] for s in self.samples if "vram_used_mb" in s]
        temps = [s["temp_c"] for s in self.samples if "temp_c" in s]
        return {
            "sample_count": len(self.samples),
            "peak_working_set_mb": max(ws) if ws else 0.0,
            "peak_private_mb": max(priv) if priv else 0.0,
            "peak_vram_used_mb": max(vram) if vram else None,
            "peak_temp_c": max(temps) if temps else None,
        }

    def _run(self) -> None:
        n = 0
        while not self._stop.is_set():
            rec: dict[str, Any] = {"t": time.monotonic()}
            rec.update(sample_tree_memory_mb(self.root_pid))
            if n % 5 == 0:
                gpu = query_gpu_stats()
                if "vram_used_mb" in gpu:
                    rec.update(gpu)
            self.samples.append(rec)
            n += 1
            self._stop.wait(self.interval_sec)


# ---------------------------------------------------------------------------
# Baseline pipelines (B0-raw, B0-full)
# ---------------------------------------------------------------------------

def _linear_resample_16k(samples, rate: int):
    import numpy as np

    arr = np.asarray(samples, dtype=np.float32).reshape(-1)
    if rate == 16000 or arr.size == 0:
        return arr
    out_len = max(1, int(round(arr.size * 16000.0 / float(rate))))
    x_old = np.linspace(0.0, 1.0, arr.size, endpoint=False, dtype=np.float32)
    x_new = np.linspace(0.0, 1.0, out_len, endpoint=False, dtype=np.float32)
    return np.interp(x_new, x_old, arr).astype(np.float32)


class XAsrRawPipeline:
    """B0-raw: old X-ASR direct decoding without noise gate or GTCRN."""

    name = "B0-raw"

    def __init__(self, recognizer=None) -> None:
        if recognizer is None:
            from asr import engine
            recognizer = engine()
        self.recognizer = recognizer

    def run(self, case: dict[str, Any]) -> dict[str, Any]:
        import numpy as np
        from asr import Decoder

        audio, rate = load_audio_file(Path(case["wav"]), int(case.get("sample_rate", 16000)))
        audio16 = _linear_resample_16k(audio, rate)
        audio_sec = float(audio16.size) / 16000.0
        padded = np.pad(audio16, (0, 24000))
        decoder = Decoder(self.recognizer)
        t0 = time.perf_counter()
        last_text = ""
        stopped = False
        for i in range(0, padded.size, 640):
            for item in decoder.feed(padded[i : i + 640], 16000):
                if item.get("stopped"):
                    stopped = True
                    last_text = item.get("text") or last_text
                elif item.get("text"):
                    last_text = item["text"]
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "text": last_text.strip(),
            "status": "ok" if (last_text.strip() or audio_sec == 0) else "empty",
            "action": "stop" if stopped else ("final" if last_text.strip() else "review"),
            "stopped": stopped,
            "latency_ms": round(elapsed_ms, 2),
            "rtf": round((elapsed_ms / 1000.0) / max(audio_sec, 1e-6), 4),
            "audio_sec": round(audio_sec, 3),
        }


class XAsrLegacyFullPipeline:
    """B0-full: reproduces legacy voice_worker.py (linear resample + zeroing gate + GTCRN + preroll)."""

    name = "B0-full"

    def __init__(self, recognizer=None, denoiser=None) -> None:
        if recognizer is None:
            from asr import engine
            recognizer = engine()
        if denoiser is None:
            from asr import build_online_denoiser
            denoiser = build_online_denoiser()
        self.recognizer = recognizer
        self.denoiser = denoiser

    def run(self, case: dict[str, Any]) -> dict[str, Any]:
        import numpy as np
        from asr import Decoder

        audio, rate = load_audio_file(Path(case["wav"]), int(case.get("sample_rate", 16000)))
        audio_sec = float(audio.size) / max(float(rate), 1.0)
        block_sz = max(1, round(rate * 0.04))
        padded = np.pad(audio, (0, round(rate * 1.5)))
        decoder = Decoder(self.recognizer)
        silence_40ms = np.zeros(640, dtype=np.float32)
        noise_floor = 0.0025
        hangover_blocks = 0
        preroll: deque = deque(maxlen=6)
        texts: list[str] = []
        stopped = False
        first_open_ms: float | None = None
        t0 = time.perf_counter()
        for i in range(0, padded.size, block_sz):
            raw_block = padded[i : i + block_sz]
            b16 = _linear_resample_16k(raw_block, rate)
            clean = self.denoiser.process(b16) if self.denoiser is not None else b16
            rms = float(np.sqrt(np.mean(clean * clean) + 1e-12)) if clean.size else 0.0
            gate_thresh = max(0.0045, noise_floor * 2.3)
            is_loud = rms >= gate_thresh
            if is_loud:
                hangover_blocks = 12
                if first_open_ms is None:
                    first_open_ms = round((i / float(rate)) * 1000.0, 1)
            else:
                noise_floor = 0.96 * noise_floor + 0.04 * min(rms, 0.015)
                if hangover_blocks > 0:
                    hangover_blocks -= 1
            active_audio = is_loud or hangover_blocks > 0 or bool(decoder.partial)
            if active_audio:
                preroll.clear()
                feed_chunk = clean
            else:
                preroll.append(clean)
                feed_chunk = silence_40ms
            for item in decoder.feed(feed_chunk, 16000):
                txt = (item.get("text") or "").strip()
                if item.get("stopped"):
                    stopped = True
                    if txt:
                        texts.append(txt)
                elif item.get("final") and txt:
                    texts.append(txt)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        final_text = " ".join(texts).strip()
        return {
            "text": final_text,
            "status": "ok" if (final_text or audio_sec == 0) else "empty",
            "action": "stop" if stopped else ("final" if final_text else "review"),
            "stopped": stopped,
            "latency_ms": round(elapsed_ms, 2),
            "rtf": round((elapsed_ms / 1000.0) / max(audio_sec, 1e-6), 4),
            "audio_sec": round(audio_sec, 3),
            "meta": {"gate_first_open_ms": first_open_ms},
        }


# ---------------------------------------------------------------------------
# Compare & Manifest CLI
# ---------------------------------------------------------------------------

def load_cases(manifest_path: Path) -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []
    with Path(manifest_path).open("r", encoding="utf-8") as fh:
        for line in fh:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            cases.append(json.loads(line))
    return cases


def _group_metric_mode(group: str) -> str:
    g = group.lower()
    if g in ("en", "english", "pure_en"):
        return "wer"
    if g in ("mix", "mixed", "zh_en", "code_switch"):
        return "mer"
    return "cer"


def compare_runs(input_dir: Path, report_path: Path | None = None) -> dict[str, Any]:
    """Compare paired benchmark runs strictly; reject unpaired cases or mismatched hashes."""
    in_path = Path(input_dir)
    run_files = sorted(in_path.rglob("results.jsonl"))
    if not run_files:
        raise ValueError(f"No results.jsonl found under {in_path}")

    runs: dict[str, dict[str, Any]] = {}
    for rf in run_files:
        meta_path = rf.parent / "meta.json"
        meta = json.loads(meta_path.read_text(encoding="utf-8")) if meta_path.is_file() else {}
        run_id = str(meta.get("run_id") or rf.parent.name)
        if run_id in runs:
            raise ValueError(f"Duplicate run_id detected: {run_id}")
        records = [json.loads(line) for line in rf.read_text(encoding="utf-8").splitlines() if line.strip()]
        seen_cids = set()
        for rec in records:
            cid = rec.get("case_id")
            if cid in seen_cids:
                raise ValueError(f"Duplicate case_id {cid!r} in run {run_id}")
            seen_cids.add(cid)
        runs[run_id] = {"meta": meta, "records": records}

    # Check strict pairing on case_id + audio_sha256 + ref_text across runs in same comparison group.
    run_ids = sorted(runs.keys())
    base_sig = {
        r["case_id"]: (r.get("audio_sha256", ""), r.get("ref_text", ""))
        for r in runs[run_ids[0]]["records"]
    }
    for rid in run_ids[1:]:
        cur_sig = {
            r["case_id"]: (r.get("audio_sha256", ""), r.get("ref_text", ""))
            for r in runs[rid]["records"]
        }
        if cur_sig != base_sig:
            missing = sorted(set(base_sig) - set(cur_sig))
            extra = sorted(set(cur_sig) - set(base_sig))
            changed = sorted(k for k in (set(base_sig) & set(cur_sig)) if base_sig[k] != cur_sig[k])
            raise ValueError(
                f"Unpaired runs detected between {run_ids[0]} and {rid}: "
                f"missing={missing[:5]} extra={extra[:5]} hash_or_ref_mismatch={changed[:5]}"
            )

    summaries: dict[str, dict[str, Any]] = {}
    for rid in run_ids:
        recs = runs[rid]["records"]
        meta = runs[rid]["meta"]
        by_mode: dict[str, list[dict[str, Any]]] = {"cer": [], "wer": [], "mer": []}
        latencies: list[float] = []
        after_speeches: list[float] = []
        inf_le2s: list[float] = []
        inf_2_8s: list[float] = []
        aft_le2s: list[float] = []
        aft_2_8s: list[float] = []
        rtfs: list[float] = []
        failures = 0
        stop_total = 0
        stop_hit = 0
        stop_false_positive = 0
        neg_total = 0
        neg_false_submit = 0
        neg_non_empty = 0
        neg_total_min = 0.0
        for r in recs:
            grp = str(r.get("group", ""))
            latencies.append(float(r.get("latency_ms", 0.0)))
            if r.get("rtf") is not None:
                rtfs.append(float(r["rtf"]))
            if r.get("status") in ("error", "timeout", "oom", "gap"):
                failures += 1
            if grp.lower() in ("neg", "negative"):
                neg_total += 1
                neg_total_min += float(r.get("audio_sec", 0.0)) / 60.0
                if str(r.get("text") or "").strip():
                    neg_non_empty += 1
                if r.get("action") in ("final", "stop") or r.get("stopped"):
                    neg_false_submit += 1
                continue
            asec = float(r.get("audio_sec", 0.0) or 0.0)
            lat_val = float(r.get("latency_ms", 0.0))
            if grp.lower() not in ("neg", "negative") and lat_val > 0:
                if asec <= 2.0:
                    inf_le2s.append(lat_val)
                elif asec <= 8.0:
                    inf_2_8s.append(lat_val)
            if r.get("after_speech_ms") is not None:
                av = float(r["after_speech_ms"])
                after_speeches.append(av)
                if asec <= 2.0:
                    aft_le2s.append(av)
                elif asec <= 8.0:
                    aft_2_8s.append(av)
            if r.get("must_stop"):
                stop_total += 1
                if r.get("stopped") or r.get("action") == "stop":
                    stop_hit += 1
            elif r.get("stopped") or r.get("action") == "stop":
                stop_false_positive += 1
            ref = str(r.get("ref_text", ""))
            hyp = "" if r.get("status") in ("error", "timeout", "oom", "gap") else str(r.get("text", ""))
            if ref.strip():
                mode = _group_metric_mode(grp)
                by_mode[mode].append(compute_error_rate(ref, hyp, mode=mode))

        def _agg(items: list[dict[str, Any]]) -> float | None:
            denom = sum(i["ref_units"] for i in items)
            if denom == 0:
                return None
            return round(sum(i["distance"] for i in items) / denom, 4)

        exact_total = 0
        exact_hit = 0
        by_group: dict[str, list[dict[str, Any]]] = {}
        for r in recs:
            grp = str(r.get("group", "")).lower() or "other"
            if grp in ("neg", "negative"):
                continue
            ref = str(r.get("ref_text", "")).strip()
            if not ref:
                continue
            hyp = "" if r.get("status") in ("error", "timeout", "oom", "gap") else str(r.get("text", "")).strip()
            exact_total += 1
            if normalize_text(_PUNCT_RE.sub("", ref)) == normalize_text(_PUNCT_RE.sub("", hyp)):
                exact_hit += 1
            mode = _group_metric_mode(grp)
            by_group.setdefault(grp, []).append(compute_error_rate(ref, hyp, mode=mode))

        summaries[rid] = {
            "meta": meta,
            "cases": len(recs),
            "failures": failures,
            "cer": _agg(by_mode["cer"]),
            "wer": _agg(by_mode["wer"]),
            "mer": _agg(by_mode["mer"]),
            "exact_match_rate": round(exact_hit / exact_total, 4) if exact_total else None,
            "by_group": {g: _agg(items) for g, items in sorted(by_group.items())},
            "stop_recall": round(stop_hit / stop_total, 4) if stop_total else None,
            "stop_false_positive": stop_false_positive,
            "neg_false_submit": neg_false_submit,
            "neg_non_empty": neg_non_empty,
            "neg_false_per_min": round(neg_false_submit / neg_total_min, 3) if neg_total_min > 0 else None,
            "lat_p50_ms": round(percentile(latencies, 50) or 0.0, 1),
            "lat_p95_ms": round(percentile(latencies, 95) or 0.0, 1),
            "infer_le2s_p50_ms": round(percentile(inf_le2s, 50), 1) if inf_le2s else None,
            "infer_le2s_p95_ms": round(percentile(inf_le2s, 95), 1) if inf_le2s else None,
            "infer_2_8s_p50_ms": round(percentile(inf_2_8s, 50), 1) if inf_2_8s else None,
            "infer_2_8s_p95_ms": round(percentile(inf_2_8s, 95), 1) if inf_2_8s else None,
            "after_speech_p50_ms": round(percentile(after_speeches, 50), 1) if after_speeches else None,
            "after_speech_p95_ms": round(percentile(after_speeches, 95), 1) if after_speeches else None,
            "after_speech_le2s_p50_ms": round(percentile(aft_le2s, 50), 1) if aft_le2s else None,
            "after_speech_le2s_p95_ms": round(percentile(aft_le2s, 95), 1) if aft_le2s else None,
            "after_speech_2_8s_p50_ms": round(percentile(aft_2_8s, 50), 1) if aft_2_8s else None,
            "after_speech_2_8s_p95_ms": round(percentile(aft_2_8s, 95), 1) if aft_2_8s else None,
            "rtf_median": round(percentile(rtfs, 50) or 0.0, 4) if rtfs else None,
        }

    report = {"runs": summaries}
    if report_path is not None:
        lines = [
            "# DeskPilot Voice Benchmark Comparison",
            "",
            "| Run | Cases | Fail | CER (zh) | WER (en) | MER (mix) | Exact | Stop Recall | Stop FP | Neg False | Neg Text | P50 ms | P95 ms | AfterSpeech P50 | AfterSpeech P95 | RTF P50 |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for rid, s in summaries.items():
            def _fmt(v):
                return "-" if v is None else f"{v}"
            lines.append(
                f"| `{rid}` | {s['cases']} | {s['failures']} | {_fmt(s['cer'])} | {_fmt(s['wer'])} | "
                f"{_fmt(s['mer'])} | {_fmt(s['exact_match_rate'])} | {_fmt(s['stop_recall'])} | {s['stop_false_positive']} | "
                f"{s['neg_false_submit']} | {s['neg_non_empty']} | "
                f"{s['lat_p50_ms']} | {s['lat_p95_ms']} | {_fmt(s['after_speech_p50_ms'])} | {_fmt(s['after_speech_p95_ms'])} | {_fmt(s['rtf_median'])} |"
            )
        rp = Path(report_path)
        rp.parent.mkdir(parents=True, exist_ok=True)
        rp.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return report


def _cmd_verify(args: argparse.Namespace) -> int:
    root = Path(args.root).resolve()
    profiles = all_profiles() if args.profiles == "all" else [p.strip() for p in args.profiles.split(",") if p.strip()]
    bad = 0
    for prof in profiles:
        errs = verify_model(root, prof, use_cache=bool(args.cache))
        if errs:
            bad += 1
            for e in errs:
                print(f"FAIL {e}")
        else:
            count = len(MANIFEST[prof]["files"])
            print(f"OK   [{prof}] verified {count} file(s) under {root / MANIFEST[prof]['rel_dir']}")
    return 1 if bad else 0


def _cmd_replay(args: argparse.Namespace) -> int:
    if args.sink != "recorder":
        print(f"ERROR: unsupported sink {args.sink!r}; only 'recorder' is allowed in offline replay", file=sys.stderr)
        return 2
    manifest_path = Path(args.manifest)
    if not manifest_path.is_file():
        print(f"ERROR: manifest not found: {manifest_path}", file=sys.stderr)
        return 2

    cases = load_cases(manifest_path)
    if args.matrix == "smoke":
        picked: list[dict[str, Any]] = []
        seen_groups: set[str] = set()
        for c in cases:
            g = str(c.get("group", ""))
            if g not in seen_groups:
                picked.append(c)
                seen_groups.add(g)
            if len(picked) >= 6:
                break
        cases = picked if picked else cases[:6]

    out_root = Path(args.out)
    out_root.mkdir(parents=True, exist_ok=True)

    if args.matrix in ("smoke", "paired"):
        from tools.voice_bench_paired import run_paired_matrix
        run_paired_matrix(manifest_path, out_root, limit=6 if args.matrix == "smoke" else None)
        return 0

    pipelines: list[tuple[str, Any]] = [
        ("B0-raw", XAsrRawPipeline()),
        ("B0-full", XAsrLegacyFullPipeline()),
    ]

    for run_id, pipe in pipelines:
        sink = RecorderSink()
        run_dir = out_root / run_id
        run_dir.mkdir(parents=True, exist_ok=True)
        for case in cases:
            run_case(case, pipe, sink)
        (run_dir / "results.jsonl").write_text(
            "\n".join(json.dumps(r, ensure_ascii=False) for r in sink.records) + "\n",
            encoding="utf-8",
        )
        (run_dir / "meta.json").write_text(
            json.dumps(
                {
                    "run_id": run_id,
                    "matrix": args.matrix,
                    "manifest_sha256": file_sha256(manifest_path),
                    "cases": len(cases),
                    "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S"),
                },
                ensure_ascii=False,
                indent=2,
            ),
            encoding="utf-8",
        )
        print(f"DONE [{run_id}] {len(cases)} cases -> {run_dir / 'results.jsonl'}")
    return 0


def _cmd_compare(args: argparse.Namespace) -> int:
    try:
        compare_runs(Path(args.input), Path(args.report) if args.report else None)
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    if args.report:
        print(f"REPORT written to {args.report}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="DeskPilot offline voice benchmark & verifier")
    sub = p.add_subparsers(dest="cmd", required=True)

    pv = sub.add_parser("verify", help="Verify local model files strictly against appendix A manifest")
    pv.add_argument("--root", default=str(HERE))
    pv.add_argument("--profiles", default="all")
    pv.add_argument("--cache", action="store_true")
    pv.set_defaults(func=_cmd_verify)

    pr = sub.add_parser("replay", help="Run offline replay strictly into a recorder sink")
    pr.add_argument("--manifest", required=True)
    pr.add_argument("--matrix", choices=["baseline", "smoke", "paired"], default="baseline")
    pr.add_argument("--sink", default="recorder")
    pr.add_argument("--out", default=str(HERE / ".voice-eval" / "runs"))
    pr.set_defaults(func=_cmd_replay)

    pc = sub.add_parser("compare", help="Compare paired benchmark runs")
    pc.add_argument("--input", required=True)
    pc.add_argument("--report", default="")
    pc.set_defaults(func=_cmd_compare)
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
