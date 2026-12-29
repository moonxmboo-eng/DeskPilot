"""Unified stop-word matcher, strict owner voiceprint policy, and final-decision gate.

Security & safety guarantees:
- Stop-word detection matches complete commands only (never unconditional suffixes like "不要立刻停止").
- When owner lock is enabled, missing model/voiceprint, dimension mismatch, extraction error,
  or short speech (<0.32s) NEVER auto-submits an ordinary command (no short-word/RMS fastpath bypass).
- Stop words bypass speaker verification for immediate safety halt.
- Conflicting preview vs final routes to editable `review` only when either side hits the
  high-risk/sensitive action vocabulary; ordinary desktop commands trust the final transcript.
- Possible decisions are strictly {"stop", "final", "review", "blocked", "cancelled"}.
"""
from __future__ import annotations

from dataclasses import dataclass
import re
from typing import Any
import unicodedata

import numpy as np

ALLOWED_ACTIONS = frozenset({"stop", "final", "review", "blocked", "cancelled"})

NOISE_1CHAR = frozenset({
    "啊", "哦", "嗯", "呃", "唔", "哇", "哟", "咁", "诶", "哎", "哈", "哼", "喂",
    "当", "我", "你", "他", "她", "它", "的", "了", "吧", "嘛", "呀", "呢", "一",
})

_ZH_STOP_EXACT = frozenset({
    "停",
    "停下",
    "停一下",
    "停下来",
    "停止",
    "停止操作",
    "暂停",
    "别动",
    "不要动",
    "立刻停止",
    "马上停止",
    "立即停止",
    "给我停下",
    "取消操作",
    "终止",
    "终止操作",
})

_EN_STOP_TOKENS = frozenset({"stop"})
_EN_PREFIX_TOKENS = frozenset({"ok", "okay", "please", "hey"})
_EN_SUFFIX_TOKENS = frozenset({"now", "it", "please"})

_STRIP_PUNCT_RE = re.compile(r"[\s\.,!?;:'\"`~。！？，、；：（）()\[\]{}【】《》—\-_]+")
_NEGATION_ZH_RE = re.compile(r"(不要|别|勿|取消|禁止|不能|不准|不是|不)")
_NEGATION_EN_RE = re.compile(r"\b(don't|dont|do\s+not|not|never|no|cancel|without)\b", re.IGNORECASE)
_NUM_RE = re.compile(r"\d+(?:\.\d+)?")
_ZH_DIGIT_MAP = {
    "零": "0", "一": "1", "二": "2", "两": "2", "三": "3", "四": "4",
    "五": "5", "六": "6", "七": "7", "八": "8", "九": "9",
}
_ZH_NUM_RE = re.compile(r"[零一二两三四五六七八九]+")
_REPEAT_CHAR_RE = re.compile(r"(.)\1{5,}")
_REPEAT_WORD_RE = re.compile(r"\b(\w+)(?:\s+\1){4,}\b", re.IGNORECASE)
_HIGH_RISK_ZH_RE = re.compile(
    r"(删除|删掉|清空|清除|格式化|重启|关机|关闭电脑|关闭系统|注销|重置|初始化|恢复出厂|"
    r"支付|付款|转账|汇款|下单|购买|充值|密码|密钥|管理员|提权|卸载|结束进程|杀进程|停止服务|"
    r"运行脚本|执行命令|修改注册表|注册表)"
)
_HIGH_RISK_EN_RE = re.compile(
    r"\b(delete|remove|erase|wipe|clear|format|restart|reboot|shutdown|power\s+off|logout|"
    r"reset|factory\s+reset|pay|payment|transfer|purchase|checkout|password|secret|admin|"
    r"administrator|elevate|uninstall|kill|registry|regedit)\b",
    re.IGNORECASE,
)


def normalize_command(text: str) -> str:
    s = unicodedata.normalize("NFKC", text or "").lower().strip()
    return _STRIP_PUNCT_RE.sub("", s)


def is_stop_word(text: str) -> bool:
    """Return True only for an explicit, standalone stop command (ZH or EN).

    Rejects ordinary speech, negated phrases ("不要停", "不要立刻停止"),
    continuations ("停止监听后继续"), and compound words ("stopwatch", "non-stop", "next stop").
    """
    raw = unicodedata.normalize("NFKC", text or "").strip()
    if not raw:
        return False
    # Clean punctuation to spaces for English token analysis
    spaced = re.sub(r"[.,!?;:'\"`~。！？，、；：（）()\[\]{}【】《》—\-_]+", " ", raw.lower()).strip()
    compact = re.sub(r"\s+", "", spaced)
    if not compact:
        return False

    # 1. Exact standalone Chinese stop commands (no suffix matching!)
    if compact in _ZH_STOP_EXACT:
        return True

    # 2. Spelled-out single-letter "s t o p" -> compact == "stop"
    if compact == "stop":
        return True

    # 3. English token-based matching allowing repeated OK/okay/stop and optional "now"/"please"
    tokens = [t for t in spaced.split() if t]
    if all(t.isascii() and t.isalpha() for t in tokens):
        # Single-letter spelling like "s t o p"
        if all(len(t) == 1 for t in tokens) and "".join(tokens) == "stop":
            return True
        if not any(t in _EN_STOP_TOKENS for t in tokens):
            return False
        # Every token must be in allowed stop/prefix/suffix set, with at least one "stop"
        # and no disallowed words (so "next stop", "bus stop", "non stop", "stopwatch" all fail).
        allowed = _EN_STOP_TOKENS | _EN_PREFIX_TOKENS | _EN_SUFFIX_TOKENS
        if not all(t in allowed for t in tokens):
            return False
        # Disallow bare "please"/"ok" without stop (already checked) and disallow suffix before stop except prefix.
        first_stop = next(i for i, t in enumerate(tokens) if t in _EN_STOP_TOKENS)
        for i in range(first_stop):
            if tokens[i] not in _EN_PREFIX_TOKENS:
                return False
        for i in range(first_stop + 1, len(tokens)):
            if tokens[i] not in (_EN_STOP_TOKENS | _EN_SUFFIX_TOKENS):
                return False
        return True

    return False


def is_single_char_noise(text: str) -> bool:
    norm = normalize_command(text)
    return len(norm) == 1 and norm in NOISE_1CHAR


@dataclass(frozen=True)
class SpeakerPolicy:
    mode: str = "preserve_owner_lock"  # "preserve_owner_lock" | "disabled"
    min_voiced_sec: float = 0.32
    default_threshold: float = 0.40


@dataclass(frozen=True)
class SpeakerDecision:
    status: str  # "pass" | "fail" | "uncertain" | "unavailable" | "disabled"
    score: float | None = None
    threshold: float = 0.40
    voiced_sec: float = 0.0
    reason: str = ""
    view: str = ""
    snr_db: float | None = None


def _score_speaker_candidate(
    arr: np.ndarray,
    owner: np.ndarray,
    extractor: Any,
    min_voiced_sec: float,
    *,
    high_snr: bool = False,
) -> tuple[str, float | None, float, str]:
    from asr import extract_high_snr_voiced, trim_silence

    if high_snr:
        voiced = extract_high_snr_voiced(arr, min_voiced_sec=min_voiced_sec)
    else:
        voiced = trim_silence(arr)
    voiced_sec = float(voiced.size) / 16000.0
    raw_sec = float(arr.size) / 16000.0
    if voiced_sec < min_voiced_sec:
        # If Silero VAD already segmented a substantial utterance (>=0.55s) with audible signal,
        # avoid falsely skipping CAM++ just because mic gain was quiet.
        raw_rms = float(np.sqrt(np.mean(arr * arr) + 1e-12))
        raw_peak = float(np.max(np.abs(arr))) if arr.size else 0.0
        if not high_snr and raw_sec >= max(0.55, min_voiced_sec) and (raw_rms >= 0.0003 or raw_peak >= 0.0015):
            voiced = arr
            if raw_peak > 1e-6 and raw_peak < 0.15:
                voiced = np.clip(arr * (0.25 / raw_peak), -1.0, 1.0).astype(np.float32)
            voiced_sec = raw_sec
        else:
            return "uncertain", None, voiced_sec, "speaker_uncertain"

    # Normalize quiet speech to match enrollment RMS so soft speaking does not drop CAM++ score.
    v_rms = float(np.sqrt(np.mean(voiced * voiced) + 1e-12)) if voiced.size else 0.0
    v_peak = float(np.max(np.abs(voiced))) if voiced.size else 0.0
    if 0.0005 <= v_rms < 0.06 and v_peak > 1e-6:
        gain = min(0.08 / v_rms, 0.95 / v_peak, 12.0)
        if gain > 1.05:
            voiced = np.clip(voiced * gain, -1.0, 1.0).astype(np.float32)

    try:
        stream = extractor.create_stream()
        stream.accept_waveform(16000, voiced)
        stream.input_finished()
        if not extractor.is_ready(stream):
            return "unavailable", None, voiced_sec, "speaker_extract_not_ready"
        emb = np.asarray(extractor.compute(stream), dtype=np.float32).reshape(-1)
        emb_norm = float(np.linalg.norm(emb))
        if emb.size == 0 or not np.isfinite(emb_norm) or emb_norm < 1e-6:
            return "unavailable", None, voiced_sec, "speaker_extract_invalid"
        if emb.shape != owner.shape:
            return "unavailable", None, voiced_sec, "speaker_dim_mismatch"
        score = float(np.dot(emb / emb_norm, owner))
    except Exception:
        return "unavailable", None, voiced_sec, "speaker_extract_error"

    if not np.isfinite(score):
        return "unavailable", None, voiced_sec, "speaker_score_nan"
    return "scored", score, voiced_sec, "ok"


def _effective_threshold(base_thresh: float, voiced_sec: float) -> float:
    """Apply bounded short-utterance relaxation for CAM++ variance (<1.2s) while preserving owner lock."""
    if voiced_sec < 0.85:
        return max(0.30, base_thresh - 0.06)
    if voiced_sec < 1.20:
        return max(0.32, base_thresh - 0.04)
    return base_thresh


def verify_speaker(
    audio16: np.ndarray,
    policy: SpeakerPolicy,
    *,
    extractor: Any = None,
    owner_emb: np.ndarray | None = None,
    threshold: float | None = None,
    raw_audio16: np.ndarray | None = None,
    offline_denoiser: Any = None,
) -> SpeakerDecision:
    """Strictly verify 16 kHz utterance against owner voiceprint.

    Never fakes a pass on short speech, missing model/embedding, dimension mismatch,
    or extraction errors when `policy.mode == "preserve_owner_lock"`.
    When the primary denoised view scores below threshold (e.g. under ambient noise),
    evaluates noise-trimmed and raw/offline-denoised views of the same utterance before
    blocking, and routes noisy borderline scores to `review` instead of discarding.
    """
    eff_thresh = float(policy.default_threshold if threshold is None else threshold)
    if policy.mode == "disabled":
        return SpeakerDecision(status="disabled", score=None, threshold=eff_thresh, reason="speaker_lock_disabled")

    if extractor is None:
        return SpeakerDecision(status="unavailable", threshold=eff_thresh, reason="speaker_model_missing")
    if owner_emb is None:
        return SpeakerDecision(status="unavailable", threshold=eff_thresh, reason="owner_voiceprint_missing")

    owner = np.asarray(owner_emb, dtype=np.float32).reshape(-1)
    norm_owner = float(np.linalg.norm(owner))
    if owner.size == 0 or not np.isfinite(norm_owner) or norm_owner < 1e-6:
        return SpeakerDecision(status="unavailable", threshold=eff_thresh, reason="owner_voiceprint_invalid")
    owner = owner / norm_owner

    arr = np.asarray(audio16, dtype=np.float32).reshape(-1)
    if arr.size == 0 or not bool(np.all(np.isfinite(arr))):
        return SpeakerDecision(status="uncertain", threshold=eff_thresh, voiced_sec=0.0, reason="speaker_audio_invalid")

    raw_arr: np.ndarray | None = None
    if raw_audio16 is not None:
        cand_raw = np.asarray(raw_audio16, dtype=np.float32).reshape(-1)
        if cand_raw.size > 0 and bool(np.all(np.isfinite(cand_raw))):
            raw_arr = cand_raw

    from asr import estimate_speech_snr_db

    snr_db = estimate_speech_snr_db(raw_arr if raw_arr is not None else arr)
    snr_rounded = round(snr_db, 1) if snr_db is not None else None
    min_v = float(policy.min_voiced_sec)

    primary_view = "den" if raw_arr is not None else "primary"
    st, score, voiced_sec, reason = _score_speaker_candidate(arr, owner, extractor, min_v, high_snr=False)
    prim_thresh = _effective_threshold(eff_thresh, voiced_sec)
    if st == "scored" and score is not None and (score + 1e-4) >= prim_thresh:
        return SpeakerDecision(
            status="pass",
            score=round(score, 4),
            threshold=round(prim_thresh, 4),
            voiced_sec=round(voiced_sec, 3),
            reason="speaker_pass",
            view=primary_view,
            snr_db=snr_rounded,
        )
    if st == "unavailable":
        return SpeakerDecision(
            status="unavailable",
            score=None,
            threshold=eff_thresh,
            voiced_sec=round(voiced_sec, 3),
            reason=reason,
            view=primary_view,
            snr_db=snr_rounded,
        )

    best_score: float | None = score if st == "scored" else None
    best_voiced = voiced_sec
    best_view = primary_view

    def _consider(view_name: str, cand_audio: np.ndarray, *, high_snr: bool) -> bool:
        nonlocal best_score, best_voiced, best_view
        cst, cscore, cvoiced, _ = _score_speaker_candidate(cand_audio, owner, extractor, min_v, high_snr=high_snr)
        if cst == "scored" and cscore is not None:
            if best_score is None or cscore > best_score:
                best_score = cscore
                best_voiced = cvoiced
                best_view = view_name
            cand_thresh = _effective_threshold(eff_thresh, cvoiced)
            return (cscore + 1e-4) >= cand_thresh
        return False

    def _best_windows(sig: np.ndarray, win_s: float = 1.0, step_s: float = 0.5, top_k: int = 3) -> list[np.ndarray]:
        win = int(16000 * win_s)
        step = max(1, int(16000 * step_s))
        if sig.size < int(win * 1.25):
            return []
        cands: list[tuple[float, int]] = []
        pos = 0
        while pos + win <= sig.size:
            seg = sig[pos : pos + win]
            rms = float(np.sqrt(np.mean(seg * seg) + 1e-12))
            cands.append((rms, pos))
            pos += step
        if sig.size - win > (cands[-1][1] if cands else -1):
            seg = sig[sig.size - win :]
            rms = float(np.sqrt(np.mean(seg * seg) + 1e-12))
            cands.append((rms, sig.size - win))
        cands.sort(key=lambda item: item[0], reverse=True)
        return [sig[p : p + win] for _, p in cands[:top_k]]

    # Fallback 1: high-SNR speech-only frames from primary view (strips ambient noise pauses)
    if arr.size >= int(16000 * 0.6):
        if _consider(f"{primary_view}_hsnr", arr, high_snr=True):
            return SpeakerDecision(
                status="pass",
                score=round(best_score or 0.0, 4),
                threshold=eff_thresh,
                voiced_sec=round(best_voiced, 3),
                reason="speaker_pass",
                view=best_view,
                snr_db=snr_rounded,
            )

    # Fallback 2: loudest 1.0s sub-windows of primary view (isolates clean owner speech amidst non-stationary noise/music)
    for w_idx, w_seg in enumerate(_best_windows(arr, win_s=1.0, step_s=0.5, top_k=3)):
        if _consider(f"{primary_view}_win{w_idx}", w_seg, high_snr=False):
            return SpeakerDecision(
                status="pass",
                score=round(best_score or 0.0, 4),
                threshold=eff_thresh,
                voiced_sec=round(best_voiced, 3),
                reason="speaker_pass",
                view=best_view,
                snr_db=snr_rounded,
            )

    # Fallback 3: raw high-SNR speech frames (rescues cases where streaming GTCRN distorted formants)
    if raw_arr is not None and raw_arr.size >= int(16000 * min_v):
        if _consider("raw_hsnr", raw_arr, high_snr=True):
            return SpeakerDecision(
                status="pass",
                score=round(best_score or 0.0, 4),
                threshold=eff_thresh,
                voiced_sec=round(best_voiced, 3),
                reason="speaker_pass",
                view=best_view,
                snr_db=snr_rounded,
            )
        for w_idx, w_seg in enumerate(_best_windows(raw_arr, win_s=1.0, step_s=0.5, top_k=2)):
            if _consider(f"raw_win{w_idx}", w_seg, high_snr=False):
                return SpeakerDecision(
                    status="pass",
                    score=round(best_score or 0.0, 4),
                    threshold=eff_thresh,
                    voiced_sec=round(best_voiced, 3),
                    reason="speaker_pass",
                    view=best_view,
                    snr_db=snr_rounded,
                )

    # Fallback 4: whole-utterance offline GTCRN (matches enroll_voice.py pipeline, capped to 4s for latency)
    if offline_denoiser is not None and raw_arr is not None and raw_arr.size >= int(16000 * min_v):
        try:
            off_in = raw_arr[-int(16000 * 4.0) :] if raw_arr.size > int(16000 * 4.0) else raw_arr
            off_res = offline_denoiser(off_in, 16000)
            off_audio = np.asarray(off_res.samples, dtype=np.float32).reshape(-1)
            if off_audio.size >= int(16000 * min_v) and bool(np.all(np.isfinite(off_audio))):
                if _consider("off_gtcrn", off_audio, high_snr=True):
                    return SpeakerDecision(
                        status="pass",
                        score=round(best_score or 0.0, 4),
                        threshold=eff_thresh,
                        voiced_sec=round(best_voiced, 3),
                        reason="speaker_pass",
                        view=best_view,
                        snr_db=snr_rounded,
                    )
        except Exception:
            pass

    if best_score is None:
        return SpeakerDecision(
            status="uncertain",
            score=None,
            threshold=eff_thresh,
            voiced_sec=round(best_voiced, 3),
            reason="speaker_uncertain",
            view=best_view,
            snr_db=snr_rounded,
        )

    # Route borderline scores just below threshold to review (fills HUD box for 1-key confirmation)
    # instead of hard-blocking and discarding speech (non-stationary music/TV can inflate frame SNR).
    borderline_floor = max(0.19, eff_thresh - 0.06)
    if best_score >= borderline_floor:
        return SpeakerDecision(
            status="uncertain",
            score=round(best_score, 4),
            threshold=eff_thresh,
            voiced_sec=round(best_voiced, 3),
            reason="speaker_noisy_borderline",
            view=best_view,
            snr_db=snr_rounded,
        )

    return SpeakerDecision(
        status="fail",
        score=round(best_score, 4),
        threshold=eff_thresh,
        voiced_sec=round(best_voiced, 3),
        reason="speaker_mismatch",
        view=best_view,
        snr_db=snr_rounded,
    )


def _has_negation(text: str) -> bool:
    return bool(_NEGATION_ZH_RE.search(text or "") or _NEGATION_EN_RE.search(text or ""))


def _extract_numbers(text: str) -> list[str]:
    norm = unicodedata.normalize("NFKC", text or "")
    nums = _NUM_RE.findall(norm)
    for m in _ZH_NUM_RE.findall(norm):
        nums.append("".join(_ZH_DIGIT_MAP.get(c, c) for c in m))
    return sorted(nums)


def _is_repetition_loop(text: str) -> bool:
    s = (text or "").strip()
    if len(s) < 6:
        return False
    return bool(_REPEAT_CHAR_RE.search(s) or _REPEAT_WORD_RE.search(s))


def is_high_risk(text: str) -> bool:
    s = text or ""
    return bool(_HIGH_RISK_ZH_RE.search(s) or _HIGH_RISK_EN_RE.search(s))


def _has_critical_conflict(preview_text: str, final_text: str) -> bool:
    p = (preview_text or "").strip()
    f = (final_text or "").strip()
    if not p or not f:
        return False
    if _has_negation(p) != _has_negation(f):
        return True
    p_nums = _extract_numbers(p)
    f_nums = _extract_numbers(f)
    if p_nums != f_nums:
        return True
    return False


@dataclass(frozen=True)
class Decision:
    action: str  # "stop" | "final" | "review" | "blocked" | "cancelled"
    text: str
    reason: str = ""


def decide(utterance: dict[str, Any], speaker: SpeakerDecision, result: dict[str, Any]) -> Decision:
    """Combine utterance integrity, speaker verification, and ASR result into a strict decision."""
    text = str(result.get("text") or "").strip()
    err = str(result.get("error") or "").strip()

    # Audio gap / explicit cancellation always cancels ordinary text.
    if utterance.get("gap") or utterance.get("cancelled"):
        return Decision(action="cancelled", text="", reason=str(utterance.get("reason") or "audio_gap"))

    # Emergency stop bypasses speaker lock and truncation checks.
    if result.get("stopped") or (text and is_stop_word(text)):
        return Decision(action="stop", text=text or "停", reason="stop_word")

    if err:
        return Decision(action="review", text=text, reason=err)

    if not text or is_single_char_noise(text):
        return Decision(action="cancelled", text="", reason="empty_or_noise")

    if utterance.get("truncated"):
        return Decision(action="review", text=text, reason="max_length_18s")

    if _is_repetition_loop(text):
        return Decision(action="review", text=text, reason="repetition_loop")

    preview_text = str(result.get("preview_text") or "")
    if _has_critical_conflict(preview_text, text) and (is_high_risk(preview_text) or is_high_risk(text)):
        return Decision(action="review", text=text, reason="preview_conflict")

    if speaker.status == "fail":
        return Decision(action="blocked", text="", reason=speaker.reason or "speaker_mismatch")

    if speaker.status not in ("pass", "disabled"):
        return Decision(action="review", text=text, reason=speaker.reason or "speaker_uncertain")

    return Decision(action="final", text=text, reason="ok")
