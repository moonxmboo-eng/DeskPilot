"""Persistent v2 voice worker (CPU): X-ASR streaming preview/stop + Silero VAD + CAM++ + Qwen3-ASR GPU client.

Protocol: UTF-8 JSONL (no BOM) on stdin/stdout, strictly `v: 2`, max 64 KiB per line.
- Blocks on startup until valid `init` is received; NEVER opens the microphone on startup or prewarm.
- Service lifecycle (models resident) is decoupled from microphone lifecycle (device released immediately on mute).
- Emits `mic: listening` only AFTER the audio input stream opens AND the first valid callback arrives.
- Never writes raw transcripts or PCM into routine logs unless explicitly opted in via `log_text: true`.
- Supports `--stub` strictly for automated protocol/lifecycle unit tests (no mic / no GPU weights).
- Supports `--resource-root` pointing at a read-only model root directory.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import queue
import sys
import threading
import time
from typing import Any

import numpy as np

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

PROTOCOL_VERSION = 2
MAX_PROTO_LINE_BYTES = 64 * 1024
ALLOWED_PROFILES = frozenset({"sensevoice", "qwen-0.6b", "qwen-1.7b"})
PACE_PRESETS: dict[str, tuple[int, int, int]] = {
    "fast": (288, 320, 64),
    "relaxed": (620, 384, 128),
}
VOICE_LOG = HERE / ".voice.log"


def _vlog(msg: str) -> None:
    try:
        if VOICE_LOG.is_file() and VOICE_LOG.stat().st_size > 262144:
            VOICE_LOG.write_text("", encoding="utf-8")
        ts = time.strftime("%H:%M:%S")
        with VOICE_LOG.open("a", encoding="utf-8") as fh:
            fh.write(f"[{ts}] {msg}\n")
    except Exception:
        pass


class _ProtoEmitter:
    def __init__(self) -> None:
        self._lock = threading.Lock()

    def emit(self, obj: dict[str, Any]) -> None:
        payload = {"v": PROTOCOL_VERSION, **obj}
        line = json.dumps(payload, ensure_ascii=False)
        if len(line.encode("utf-8")) > MAX_PROTO_LINE_BYTES:
            payload = {
                "v": PROTOCOL_VERSION,
                "kind": "error",
                "generation": obj.get("generation", 0),
                "reason": "line_too_large",
                "message": "outgoing protocol line exceeded 64 KiB",
            }
            line = json.dumps(payload, ensure_ascii=False)
        with self._lock:
            try:
                sys.stdout.write(line + "\n")
                sys.stdout.flush()
            except Exception:
                pass


class PersistentVoiceWorker:
    def __init__(
        self,
        *,
        resource_root: Path,
        stub: bool = False,
        log_text: bool = False,
    ) -> None:
        self.resource_root = Path(resource_root).resolve()
        self.stub = bool(stub)
        self.log_text = bool(log_text)
        self.emitter = _ProtoEmitter()

        self._generation = 0
        self._profile = "qwen-0.6b"
        self._device = "cuda:0"
        self._input_device_pref = "wasapi-default"
        self._vad_cfg = {"threshold": 0.50, "preroll_ms": 384, "silence_ms": 384, "tail_ms": 128}
        self._asr_denoise = False
        self._speaker_policy_mode = "preserve_owner_lock"
        self._context_mode = "off"

        self._model_state = "unloaded"
        self._mic_state = "closed"
        self._closing_session: int | None = None
        self._load_count = 0
        self._session = 0
        self._last_listen_epoch = 0
        self._utt_counter = 0
        self._stop_requested = threading.Event()
        self._mic_stop_event = threading.Event()
        self._mic_thread: threading.Thread | None = None
        self._mic_queue: queue.Queue | None = None
        self._mic_callbacks = 0
        self._queue_drops = 0
        self._queue_peak = 0
        self._state_lock = threading.Lock()
        self._engine_lock = threading.RLock()
        self._stopped_utts: set[tuple[int, int]] = set()
        self._active_utt_id = 0
        self._active_utt_seq = 0
        self._active_utt_preview = ""

        # Loaded engine objects (retained across mute/unmute)
        self._xasr_engine = None
        self._sensevoice = None
        self._sensevoice_lock = threading.Lock()
        self._partial_busy = threading.Event()
        self._last_sv_partial_ts = 0.0
        self._last_level_ts = 0.0
        self._pace = "fast"
        self._spec_lock = threading.Lock()
        self._spec_busy = threading.Event()
        self._spec_utt_id = 0
        self._spec_session = 0
        self._spec_audio_len = 0
        self._spec_text = ""
        self._spec_infer_ms = 0.0
        self._spec_attempts = 0
        self._spec_invalidated = True
        self._decoder = None
        self._frontend = None
        self._denoiser = None
        self._offline_denoiser = None
        self._speaker_extractor = None
        self._owner_emb = None
        self._vp_thresh = 0.40
        self._qwen = None
        self._cloud_cfg = None
        self._cloud_client = None
        self._load_monitor = None

    # ------------------------------------------------------------------
    # Engine lifecycle (CPU + GPU)
    # ------------------------------------------------------------------

    def _load_cpu_engines(self) -> None:
        if self.stub:
            return
        from asr import (
            Decoder,
            _find_denoiser,
            build_online_denoiser,
            build_sensevoice_recognizer,
            build_speaker_extractor,
            engine,
            load_owner_voiceprint,
        )
        from voice_audio import AudioFrontEnd

        if self._xasr_engine is None:
            # Resolve models from resource_root when running in acceptance dir.
            import asr as asr_mod
            asr_mod.MODELS_DIR = self.resource_root / "models"
            asr_mod.MODEL = asr_mod.MODELS_DIR / "sherpa-onnx-x-asr-160ms-streaming-zipformer-transducer-zh-en-int8-2026-06-05"
            asr_mod.GTCRN_MODEL = asr_mod.MODELS_DIR / "gtcrn_simple.onnx"
            asr_mod.VOICEPRINT_FILE = asr_mod.MODELS_DIR / "owner_voiceprint.npy"
            asr_mod.THRESHOLD_FILE = asr_mod.MODELS_DIR / "voiceprint_threshold.txt"
            self._xasr_engine = engine()
        if self._sensevoice is None:
            try:
                self._sensevoice = build_sensevoice_recognizer(self.resource_root / "models", num_threads=4)
            except Exception as exc:
                _vlog(f"SENSEVOICE_LOAD_SKIP err={exc}")
                self._sensevoice = None
        if self._decoder is None:
            self._decoder = Decoder(self._xasr_engine, lead_silence_ms=320)
        if self._denoiser is None:
            self._denoiser = build_online_denoiser()
        if self._offline_denoiser is None:
            self._offline_denoiser = _find_denoiser()
        if self._speaker_extractor is None:
            self._speaker_extractor = build_speaker_extractor()
            self._owner_emb, self._vp_thresh = load_owner_voiceprint()
        if self._frontend is None:
            vad_path = self.resource_root / "models" / "vad" / "silero_vad.onnx"
            if not vad_path.is_file():
                raise FileNotFoundError(f"Silero VAD model missing: {vad_path}")
            self._frontend = AudioFrontEnd(
                vad_model=vad_path if vad_path.is_file() else None,
                threshold=float(self._vad_cfg.get("threshold", 0.50)),
                preroll_ms=int(self._vad_cfg.get("preroll_ms", 384)),
                silence_ms=int(self._vad_cfg.get("silence_ms", 384)),
                tail_ms=int(self._vad_cfg.get("tail_ms", 128)),
                denoiser=self._denoiser,
            )

    def _load_qwen(self, profile: str, device: str) -> dict[str, Any]:
        if profile not in ALLOWED_PROFILES:
            raise ValueError(f"unsupported profile: {profile!r}")
        if profile == "sensevoice":
            if self._qwen is not None:
                self._qwen.shutdown()
                self._qwen = None
            t0 = time.perf_counter()
            if not self.stub and self._sensevoice is None:
                from asr import build_sensevoice_recognizer
                self._sensevoice = build_sensevoice_recognizer(self.resource_root / "models", num_threads=4)
                if self._sensevoice is None:
                    raise FileNotFoundError("SenseVoice int8 model missing under models/")
            self._load_count += 1
            return {
                "profile": "sensevoice",
                "device": "cpu",
                "dtype": "int8",
                "load_count": self._load_count,
                "load_ms": round((time.perf_counter() - t0) * 1000.0, 1),
            }
        if self.stub:
            self._load_count += 1
            return {
                "profile": profile,
                "device": device,
                "dtype": "bfloat16",
                "load_count": self._load_count,
                "load_ms": 1.0,
            }
        from voice_qwen_client import QwenClient

        # Always recycle any previous GPU worker first (never dual-load 0.6B + 1.7B).
        if self._qwen is not None:
            self._qwen.shutdown()
            self._qwen = None

        qwen_py = self.resource_root / ".venv-qwen-asr" / "Scripts" / "python.exe"
        qwen_script = HERE / "qwen_worker.py"
        client = QwenClient(
            python_bin=qwen_py,
            worker_script=qwen_script,
            resource_root=self.resource_root,
        )
        info = client.start(profile, device=device, generation=self._generation)
        self._qwen = client
        self._load_count += 1
        info["load_count"] = self._load_count
        return info

    def _unload_all(self) -> None:
        self._close_mic(session=self._session, emit_state=False)
        if self._load_monitor is not None:
            self._load_monitor.stop()
            self._load_monitor = None
        self._cloud_client = None
        if self._qwen is not None:
            self._qwen.shutdown()
            self._qwen = None
        self._decoder = None
        self._frontend = None
        self._xasr_engine = None
        self._sensevoice = None
        self._denoiser = None
        self._offline_denoiser = None
        self._speaker_extractor = None
        self._model_state = "unloaded"

    # ------------------------------------------------------------------
    # Microphone lifecycle (decoupled from model residency)
    # ------------------------------------------------------------------

    def _invalidate_speculative(self) -> None:
        with self._spec_lock:
            self._spec_invalidated = True
            self._spec_text = ""
            self._spec_audio_len = 0
            self._spec_infer_ms = 0.0

    def _reset_stream_state(self) -> None:
        if self._decoder is not None:
            self._decoder.reset()
        if self._frontend is not None:
            self._frontend.reset()
        self._active_utt_id = 0
        self._active_utt_seq = 0
        self._active_utt_preview = ""
        self._stopped_utts.clear()
        with self._spec_lock:
            self._spec_utt_id = 0
            self._spec_session = 0
            self._spec_audio_len = 0
            self._spec_text = ""
            self._spec_infer_ms = 0.0
            self._spec_attempts = 0
            self._spec_invalidated = True

    def _get_live_session(self) -> int:
        with self._state_lock:
            return self._session

    def _open_mic(self, request_id: int, session: int) -> None:
        with self._state_lock:
            prev_alive = self._mic_thread is not None and self._mic_thread.is_alive()
            prev_closing = self._mic_state == "closing"
            close_sess = self._closing_session or self._session
        if prev_alive or prev_closing:
            self._close_mic(session=close_sess, emit_state=False)
        with self._state_lock:
            still_closing = (
                (self._mic_thread is not None and self._mic_thread.is_alive())
                or self._mic_state == "closing"
            )
            if still_closing:
                # Keep previous thread reference and its set stop_event untouched.
                gen = self._generation
            else:
                stop_event = threading.Event()
                self._mic_stop_event = stop_event
                self._session = session
                self._mic_state = "opening"
                self._closing_session = None
                self._mic_callbacks = 0
                self._queue_drops = 0
                self._queue_peak = 0
                self._reset_stream_state()
                gen = self._generation
        if still_closing:
            self.emitter.emit({
                "kind": "error",
                "generation": gen,
                "request_id": request_id,
                "session": session,
                "reason": "mic_closing_in_progress",
                "message": "previous microphone capture thread is still closing",
            })
            self.emitter.emit({
                "kind": "mic",
                "generation": gen,
                "request_id": request_id,
                "session": session,
                "state": "closing",
                "reason": "mic_closing_in_progress",
            })
            return

        if self.stub:
            with self._state_lock:
                self._mic_state = "listening"
                self._mic_callbacks = 1
            self.emitter.emit({
                "kind": "mic",
                "generation": gen,
                "request_id": request_id,
                "session": session,
                "state": "listening",
                "listen_epoch": self._last_listen_epoch,
                "load_count": self._load_count,
                "callbacks": self._mic_callbacks,
            })
            return

        thr = threading.Thread(
            target=self._mic_loop,
            args=(request_id, session, gen, stop_event),
            daemon=True,
        )
        with self._state_lock:
            self._mic_thread = thr
        thr.start()

    def _close_mic(
        self,
        session: int,
        request_id: int | None = None,
        emit_state: bool = True,
        join_timeout: float = 1.5,
    ) -> None:
        with self._state_lock:
            stop_event = self._mic_stop_event
            thr = self._mic_thread
        stop_event.set()
        if self._qwen is not None:
            self._qwen.cancel(generation=self._generation, session=session or self._get_live_session())
            self._qwen.cancel(generation=self._generation)
        still_alive = False
        if thr is not None and thr.is_alive() and thr is not threading.current_thread():
            thr.join(timeout=join_timeout)
            still_alive = thr.is_alive()
        if not still_alive:
            with self._engine_lock:
                with self._state_lock:
                    if self._mic_thread is thr:
                        self._mic_thread = None
                        self._mic_queue = None
                    self._reset_stream_state()
                    self._mic_state = "closed"
                    self._closing_session = None
        else:
            # Retain self._mic_thread until the capture thread genuinely exits.
            # Never block on _engine_lock while a stuck capture thread may still hold it.
            with self._state_lock:
                self._mic_state = "closing"
                if self._closing_session is None:
                    self._closing_session = session
        if emit_state:
            msg: dict[str, Any] = {
                "kind": "mic",
                "generation": self._generation,
                "session": session,
                "state": "closing" if still_alive else "closed",
                "listen_epoch": self._last_listen_epoch,
                "load_count": self._load_count,
                "callbacks": self._mic_callbacks,
                "queue_drops": self._queue_drops,
                "queue_peak": self._queue_peak,
            }
            if still_alive:
                msg["reason"] = "mic_close_timeout"
            if request_id is not None:
                msg["request_id"] = request_id
            self.emitter.emit(msg)
            if still_alive:
                err_msg: dict[str, Any] = {
                    "kind": "error",
                    "generation": self._generation,
                    "session": session,
                    "reason": "mic_close_timeout",
                    "message": "microphone capture thread did not stop within timeout",
                }
                if request_id is not None:
                    err_msg["request_id"] = request_id
                self.emitter.emit(err_msg)

    def _mic_loop(
        self,
        request_id: int,
        open_session: int,
        generation: int,
        stop_event: threading.Event | None = None,
    ) -> None:
        if stop_event is None:
            stop_event = self._mic_stop_event
        import sounddevice as sd
        from voice_audio import open_input_stream_resilient

        # 20 ms callback, 500 ms bounded queue (25 blocks), session-tagged per block
        q: queue.Queue[tuple[np.ndarray, int, bool, int, float]] = queue.Queue(maxsize=25)
        with self._state_lock:
            self._mic_queue = q
        sample_counter = [0]
        first_cb_emitted = False
        pending_gap = [False]

        def callback(samples, count, timer, status):
            if stop_event.is_set():
                return
            blk_sess = self._get_live_session()
            if blk_sess == 0:
                return
            # Time of arrival of the block ending at the current audio cursor.
            blk_qpc_ms = time.perf_counter() * 1000.0
            idx = sample_counter[0]
            sample_counter[0] += int(samples.shape[0])
            has_err = bool(status)
            try:
                q.put_nowait((samples[:, 0].copy(), idx, has_err, blk_sess, blk_qpc_ms))
            except queue.Full:
                self._queue_drops += 1
                pending_gap[0] = True

        stream = None
        try:
            stream, rate, dev_name = open_input_stream_resilient(
                sd,
                self._input_device_pref,
                callback,
                block_ms=20,
            )
            _vlog(f"MIC_OPEN gen={generation} sess={open_session} dev={dev_name!r} rate={rate}")
            while not stop_event.is_set():
                if pending_gap[0]:
                    pending_gap[0] = False
                    while True:
                        try:
                            q.get_nowait()
                        except queue.Empty:
                            break
                    with self._engine_lock:
                        if self._frontend is not None:
                            self._frontend.mark_gap(sample_counter[0], reason="audio_gap")
                        if self._decoder is not None:
                            self._decoder.reset()
                        self._active_utt_id = 0
                        self._active_utt_seq = 0
                        self._active_utt_preview = ""
                    cur_sess = self._get_live_session() or open_session
                    self.emitter.emit({
                        "kind": "cancelled",
                        "generation": generation,
                        "session": cur_sess,
                        "utt": 0,
                        "seq": 1,
                        "reason": "audio_gap",
                    })
                try:
                    block, idx, has_err, block_session, capture_qpc_ms = q.get(timeout=0.05)
                except queue.Empty:
                    continue

                if stop_event.is_set():
                    break
                if block_session == 0 or block_session != self._get_live_session():
                    continue
                # Drop stale audio blocks older than 500 ms so CPU spikes never build unbounded lag.
                if (time.perf_counter() * 1000.0) - capture_qpc_ms > 500.0:
                    self._queue_drops += 1
                    continue

                self._mic_callbacks += 1
                qsize = q.qsize()
                if qsize > self._queue_peak:
                    self._queue_peak = qsize

                if not first_cb_emitted:
                    with self._state_lock:
                        if stop_event.is_set() or block_session != self._session:
                            continue
                        self._mic_state = "listening"
                        first_cb_emitted = True
                        opening_epoch = self._last_listen_epoch
                    self.emitter.emit({
                        "kind": "mic",
                        "generation": generation,
                        "request_id": request_id,
                        "session": block_session,
                        "state": "listening",
                        "listen_epoch": opening_epoch,
                        "device_name": dev_name,
                        "sample_rate": rate,
                        "load_count": self._load_count,
                    })

                if has_err:
                    with self._engine_lock:
                        if self._frontend is not None:
                            self._frontend.mark_gap(idx, reason="audio_gap")
                        if self._decoder is not None:
                            self._decoder.reset()
                        self._active_utt_id = 0
                        self._active_utt_seq = 0
                        self._active_utt_preview = ""
                    continue

                self._process_audio_block(
                    block,
                    rate,
                    idx,
                    generation,
                    block_session=block_session,
                    stop_event=stop_event,
                    capture_qpc_ms=capture_qpc_ms,
                    qsize=qsize,
                )
        except Exception as exc:
            cur_sess = self._get_live_session() or open_session
            _vlog(f"MIC_ERROR gen={generation} sess={cur_sess} err={type(exc).__name__}: {exc}")
            self.emitter.emit({
                "kind": "error",
                "generation": generation,
                "session": cur_sess,
                "reason": "device_disconnected",
                "message": f"audio stream lost: {exc}",
            })
            self.emitter.emit({
                "kind": "mic",
                "generation": generation,
                "session": cur_sess,
                "state": "closed",
                "reason": "device_disconnected",
            })
        finally:
            if stream is not None:
                try:
                    stream.stop()
                except Exception:
                    pass
                try:
                    stream.close()
                except Exception:
                    pass
            late_close_sess: int | None = None
            with self._state_lock:
                is_current = self._mic_thread is threading.current_thread()
                if is_current:
                    self._mic_thread = None
                    self._mic_queue = None
                    if self._mic_state == "closing":
                        late_close_sess = self._closing_session or open_session
                        late_close_epoch = self._last_listen_epoch
                    self._mic_state = "closed"
                    self._closing_session = None
            if late_close_sess is not None:
                self.emitter.emit({
                    "kind": "mic",
                    "generation": generation,
                    "session": late_close_sess,
                    "state": "closed",
                    "reason": "late_close",
                    "listen_epoch": late_close_epoch,
                    "load_count": self._load_count,
                    "callbacks": self._mic_callbacks,
                    "queue_drops": self._queue_drops,
                    "queue_peak": self._queue_peak,
                })

    def _process_audio_block(
        self,
        block: np.ndarray,
        rate: int,
        sample_index: int,
        generation: int,
        block_session: int | None = None,
        stop_event: threading.Event | None = None,
        capture_qpc_ms: float = 0.0,
        qsize: int = 0,
    ) -> None:
        if self._frontend is None or self._decoder is None:
            return
        if block_session is None:
            block_session = self._get_live_session()
        ev_stop = stop_event if stop_event is not None else self._mic_stop_event
        if ev_stop.is_set() or block_session == 0:
            return

        emits: list[dict[str, Any]] = []
        qwen_cancel_sess: int | None = None
        finalize_jobs: list[tuple[int, int, int, Any, str, threading.Event, float, float, float]] = []
        spec_job = None

        # Emit 10 Hz real RMS audio level for UI waveform animation.
        now_lvl = time.perf_counter()
        if now_lvl - self._last_level_ts >= 0.10:
            self._last_level_ts = now_lvl
            rms = float(np.sqrt(np.mean(np.square(block.astype(np.float32, copy=False))))) if block.size else 0.0
            emits.append({
                "kind": "level",
                "generation": generation,
                "session": block_session,
                "level": round(min(1.0, rms * 8.0), 3),
            })

        # Hold _engine_lock across push + event classification so reset_session cannot retag
        # pre-reset audio or utterances with a newer session number.
        with self._engine_lock:
            if ev_stop.is_set() or block_session != self._get_live_session():
                return
            t_vad0 = time.perf_counter()
            events = self._frontend.push(block, rate, sample_index)
            vad_ms = round((time.perf_counter() - t_vad0) * 1000.0, 2)
            endpoint_qpc_ms = round(time.perf_counter() * 1000.0, 2)
            if ev_stop.is_set() or block_session != self._get_live_session():
                return
            for ev in events:
                if ev.kind == "gap":
                    self._decoder.reset()
                    self._active_utt_id = 0
                    self._active_utt_seq = 0
                    self._active_utt_preview = ""
                    self._invalidate_speculative()
                    emits.append({
                        "kind": "cancelled",
                        "generation": generation,
                        "session": block_session,
                        "utt": 0,
                        "seq": 1,
                        "reason": ev.reason or "audio_gap",
                    })
                    continue

                if ev.kind == "speech_start":
                    if self._active_utt_id == 0:
                        self._utt_counter += 1
                        self._active_utt_id = self._utt_counter
                        self._active_utt_seq = 0
                        self._active_utt_preview = ""
                    self._last_sv_partial_ts = 0.0
                    self._invalidate_speculative()
                    with self._spec_lock:
                        self._spec_utt_id = self._active_utt_id
                        self._spec_session = block_session
                        self._spec_attempts = 0
                    emits.append({
                        "kind": "speech_start",
                        "generation": generation,
                        "session": block_session,
                        "utt": self._active_utt_id,
                    })
                    continue

                if ev.kind == "settling":
                    emits.append({
                        "kind": "settling",
                        "generation": generation,
                        "session": block_session,
                        "utt": self._active_utt_id,
                        "remaining_ms": int(getattr(ev, "remaining_ms", 0) or 0),
                    })
                    # Trigger non-blocking speculative SenseVoice tail decode during VAD pause.
                    sv_ready = self._sensevoice is not None and (self._profile == "sensevoice" or self._qwen is None or not self._qwen.is_alive)
                    if (
                        sv_ready
                        and qsize < 2
                        and spec_job is None
                        and not self._spec_busy.is_set()
                        and self._active_utt_id > 0
                        and (block_session, self._active_utt_id) not in self._stopped_utts
                    ):
                        with self._spec_lock:
                            if self._spec_utt_id != self._active_utt_id or self._spec_session != block_session:
                                self._spec_utt_id = self._active_utt_id
                                self._spec_session = block_session
                                self._spec_attempts = 0
                            can_spec = self._spec_attempts < 2
                        if can_spec:
                            slice_audio = self._frontend.active_speech_audio(max_s=15.0)
                            if slice_audio is not None and slice_audio.size >= 4000:
                                with self._spec_lock:
                                    self._spec_attempts += 1
                                    self._spec_invalidated = False
                                self._spec_busy.set()
                                spec_job = (generation, block_session, self._active_utt_id, slice_audio, ev_stop)
                    continue

                if ev.kind == "continued":
                    self._invalidate_speculative()
                    emits.append({
                        "kind": "continued",
                        "generation": generation,
                        "session": block_session,
                        "utt": self._active_utt_id,
                    })
                    continue

                if ev.kind == "frame" and ev.samples.size > 0:
                    dec_items = list(self._decoder.feed(ev.samples, 16000))
                    if ev_stop.is_set() or block_session != self._get_live_session():
                        return
                    for item in dec_items:
                        txt = str(item.get("text") or "").strip()
                        if not txt:
                            continue
                        if self._active_utt_id == 0:
                            self._utt_counter += 1
                            self._active_utt_id = self._utt_counter
                            self._active_utt_seq = 0
                            self._active_utt_preview = ""
                        utt_id = self._active_utt_id
                        if item.get("stopped"):
                            if (block_session, utt_id) not in self._stopped_utts:
                                self._stopped_utts.add((block_session, utt_id))
                                self._active_utt_seq += 1
                                seq = self._active_utt_seq
                                qwen_cancel_sess = block_session
                                _vlog(f"STOP gen={generation} sess={block_session} utt={utt_id}")
                                emits.append({
                                    "kind": "stop",
                                    "generation": generation,
                                    "session": block_session,
                                    "utt": utt_id,
                                    "seq": seq,
                                    "text": txt,
                                })
                        elif item.get("final"):
                            if self._sensevoice is None:
                                self._active_utt_preview = txt
                        else:
                            # When SenseVoice is available, use clean periodic SenseVoice partials
                            # instead of noisy int8 X-ASR streaming homophones.
                            if self._sensevoice is None:
                                self._active_utt_preview = txt
                                self._active_utt_seq += 1
                                emits.append({
                                    "kind": "partial",
                                    "generation": generation,
                                    "session": block_session,
                                    "utt": utt_id,
                                    "seq": self._active_utt_seq,
                                    "text": txt,
                                })

                elif ev.kind == "utterance":
                    if ev_stop.is_set() or block_session != self._get_live_session():
                        return
                    utt_id = self._active_utt_id or (self._utt_counter + 1)
                    if utt_id > self._utt_counter:
                        self._utt_counter = utt_id
                    if (block_session, utt_id) in self._stopped_utts:
                        self._active_utt_id = 0
                        self._active_utt_preview = ""
                        continue
                    preview_text = self._active_utt_preview
                    self._active_utt_id = 0
                    self._active_utt_preview = ""
                    finalize_jobs.append((generation, block_session, utt_id, ev, preview_text, ev_stop, vad_ms, capture_qpc_ms, endpoint_qpc_ms))

            # Schedule non-blocking periodic SenseVoice partial (~220 ms) while user is speaking.
            sv_partial_job = None
            if (
                self._sensevoice is not None
                and self._frontend is not None
                and self._frontend.in_speech
                and not finalize_jobs
                and not self._partial_busy.is_set()
            ):
                now_ts = time.perf_counter()
                if now_ts - self._last_sv_partial_ts >= 0.22:
                    slice_audio = self._frontend.active_speech_audio(max_s=8.0)
                    if slice_audio is not None and slice_audio.size >= 4000:
                        if self._active_utt_id == 0:
                            self._utt_counter += 1
                            self._active_utt_id = self._utt_counter
                            self._active_utt_seq = 0
                            self._active_utt_preview = ""
                        utt_id_p = self._active_utt_id
                        if (block_session, utt_id_p) not in self._stopped_utts:
                            self._last_sv_partial_ts = now_ts
                            self._partial_busy.set()
                            sv_partial_job = (generation, block_session, utt_id_p, slice_audio, ev_stop)

        if qwen_cancel_sess is not None and self._qwen is not None:
            self._qwen.cancel(generation=generation, session=qwen_cancel_sess)
        for msg in emits:
            if msg.get("kind") == "partial" and (ev_stop.is_set() or block_session != self._get_live_session()):
                continue
            self.emitter.emit(msg)
        if spec_job is not None:
            threading.Thread(
                target=self._run_sensevoice_speculative,
                args=spec_job,
                daemon=True,
            ).start()
        if sv_partial_job is not None and spec_job is None:
            threading.Thread(
                target=self._run_sensevoice_partial,
                args=sv_partial_job,
                daemon=True,
            ).start()
        elif sv_partial_job is not None:
            self._partial_busy.clear()
        for job in finalize_jobs:
            gen_j, sess_j, utt_j, ev_j, prev_j, stop_j, vad_ms_j, cap_qpc_j, ep_qpc_j = job
            threading.Thread(
                target=self._finalize_utterance,
                args=(gen_j, sess_j, utt_j, ev_j, prev_j, stop_j, vad_ms_j, cap_qpc_j, ep_qpc_j),
                daemon=True,
            ).start()

    def _run_sensevoice_partial(
        self,
        generation: int,
        session: int,
        utt_id: int,
        audio_16k: np.ndarray,
        stop_event: threading.Event,
    ) -> None:
        try:
            sv = self._sensevoice
            if sv is None or stop_event.is_set() or session != self._get_live_session() or generation != self._generation:
                return
            from asr import transcribe_sensevoice
            from voice_policy import is_stop_word

            with self._sensevoice_lock:
                txt = transcribe_sensevoice(sv, audio_16k)
            if not txt or stop_event.is_set() or session != self._get_live_session() or generation != self._generation:
                return
            with self._engine_lock:
                if self._active_utt_id != utt_id or (session, utt_id) in self._stopped_utts:
                    return
                if is_stop_word(txt):
                    self._stopped_utts.add((session, utt_id))
                    self._active_utt_seq += 1
                    seq = self._active_utt_seq
                    self.emitter.emit({
                        "kind": "stop",
                        "generation": generation,
                        "session": session,
                        "utt": utt_id,
                        "seq": seq,
                        "text": txt,
                    })
                    return
                if txt == self._active_utt_preview:
                    return
                self._active_utt_preview = txt
                self._active_utt_seq += 1
                seq = self._active_utt_seq
            self.emitter.emit({
                "kind": "partial",
                "generation": generation,
                "session": session,
                "utt": utt_id,
                "seq": seq,
                "text": txt,
            })
        except Exception:
            pass
        finally:
            self._partial_busy.clear()

    def _run_sensevoice_speculative(
        self,
        generation: int,
        session: int,
        utt_id: int,
        audio_16k: np.ndarray,
        stop_event: threading.Event,
    ) -> None:
        try:
            sv = self._sensevoice
            if sv is None or stop_event.is_set() or session != self._get_live_session() or generation != self._generation:
                return
            from asr import transcribe_sensevoice
            t0 = time.perf_counter()
            with self._sensevoice_lock:
                txt = transcribe_sensevoice(sv, audio_16k)
                inf_ms = round((time.perf_counter() - t0) * 1000.0, 2)
                if txt and not stop_event.is_set() and session == self._get_live_session() and generation == self._generation:
                    with self._spec_lock:
                        if not self._spec_invalidated and self._spec_utt_id == utt_id and self._spec_session == session:
                            self._spec_audio_len = int(audio_16k.size)
                            self._spec_text = txt
                            self._spec_infer_ms = inf_ms
            if not txt or stop_event.is_set() or session != self._get_live_session() or generation != self._generation:
                return
            with self._engine_lock:
                if self._active_utt_id == utt_id and (session, utt_id) not in self._stopped_utts and txt != self._active_utt_preview:
                    self._active_utt_preview = txt
                    self._active_utt_seq += 1
                    seq = self._active_utt_seq
                    self.emitter.emit({
                        "kind": "partial",
                        "generation": generation,
                        "session": session,
                        "utt": utt_id,
                        "seq": seq,
                        "text": txt,
                    })
        except Exception:
            pass
        finally:
            self._spec_busy.clear()

    def _finalize_utterance(
        self,
        generation: int,
        session: int,
        utt_id: int,
        ev: Any,
        preview_text: str,
        stop_event: threading.Event | None = None,
        vad_ms: float = 0.0,
        capture_qpc_ms: float = 0.0,
        endpoint_qpc_ms: float = 0.0,
        allow_closed_session: bool = False,
    ) -> None:
        from voice_policy import SpeakerPolicy, decide, verify_speaker

        ev_stop = stop_event if stop_event is not None else self._mic_stop_event

        def _is_stale() -> bool:
            if ev_stop.is_set() or generation != self._generation:
                return True
            if allow_closed_session:
                with self._state_lock:
                    return self._session > session
            return session != self._get_live_session()

        if _is_stale():
            return
        t0 = time.perf_counter()
        spk_policy = SpeakerPolicy(mode=self._speaker_policy_mode, default_threshold=self._vp_thresh)
        has_spk_view = ev.speaker_samples.size >= int(16000 * 0.32)
        spk_audio = ev.speaker_samples if has_spk_view else ev.samples

        # Route between local Qwen GPU ASR and cloud ASR BEFORE running CPU speaker verification
        # so that CPU voiceprint verification and GPU Qwen inference execute in parallel.
        queue_ms = 0.0
        infer_ms = 0.0
        ipc_ms = 0.0
        qwen = self._qwen
        cloud_cfg = self._cloud_cfg
        cloud_client = self._cloud_client
        load_mon = self._load_monitor
        use_cloud = False
        cloud_reason = ""
        if cloud_cfg is not None and cloud_client is not None and load_mon is not None:
            use_cloud, cloud_reason = load_mon.should_use_cloud(cloud_cfg)
        if not use_cloud and (qwen is None or not qwen.is_alive) and cloud_client is not None and cloud_cfg is not None and cloud_cfg.enabled and cloud_cfg.api_key:
            use_cloud = True
            cloud_reason = "local_unavailable"

        # Overlap CPU speaker verification with GPU/network ASR inference to hide 15-210 ms of spk_ms.
        spk_box: list[Any] = [None]
        spk_ms_box: list[float] = [0.0]

        def _run_speaker_verify() -> None:
            ts0 = time.perf_counter()
            spk_box[0] = verify_speaker(
                spk_audio,
                spk_policy,
                extractor=self._speaker_extractor,
                owner_emb=self._owner_emb,
                threshold=self._vp_thresh,
                raw_audio16=ev.samples if has_spk_view else None,
                offline_denoiser=self._offline_denoiser,
            )
            spk_ms_box[0] = round((time.perf_counter() - ts0) * 1000.0, 2)

        sv = self._sensevoice
        use_sensevoice = (not use_cloud) and (self._profile == "sensevoice" or ((qwen is None or not qwen.is_alive) and sv is not None))

        spk_thread: threading.Thread | None = None
        if (use_cloud and cloud_client is not None) or use_sensevoice or (qwen is not None and qwen.is_alive):
            spk_thread = threading.Thread(target=_run_speaker_verify, daemon=True)
            spk_thread.start()
        else:
            _run_speaker_verify()

        asr_res: dict[str, Any]
        source = "x-asr-preview"

        if use_cloud and cloud_client is not None:
            cres = cloud_client.transcribe(ev.samples, timeout_sec=cloud_cfg.timeout_sec if cloud_cfg else 8.0)
            if _is_stale():
                return
            infer_ms = float(getattr(cres, "infer_ms", 0.0) or 0.0)
            if cres.ok:
                asr_res = {
                    "text": cres.text,
                    "preview_text": preview_text,
                    "error": "",
                }
                source = f"{cres.model}({cloud_reason})"
            elif cloud_cfg is not None and cloud_cfg.fallback_local and qwen is not None and qwen.is_alive:
                _vlog(f"CLOUD_FALLBACK err={cres.error_code} msg={cres.message[:120]}")
                qres = qwen.transcribe((generation, session, utt_id), ev.samples, context="", timeout_sec=8.0)
                if _is_stale():
                    return
                qmeta = getattr(qres, "meta", None) or {}
                queue_ms = float(qmeta.get("queue_ms", 0.0) or 0.0)
                infer_ms = float(getattr(qres, "infer_ms", 0.0) or 0.0)
                ipc_ms = float(qmeta.get("ipc_ms", 0.0) or 0.0)
                asr_res = {
                    "text": qres.text if qres.ok else preview_text,
                    "preview_text": preview_text,
                    "error": "" if qres.ok else (qres.error_code or "gpu_error"),
                }
                source = self._profile if qres.ok else "x-asr-preview"
            elif cloud_cfg is not None and cloud_cfg.fallback_local and sv is not None:
                from asr import transcribe_sensevoice
                t_sv0 = time.perf_counter()
                with self._sensevoice_lock:
                    sv_txt = transcribe_sensevoice(sv, ev.samples)
                infer_ms = round((time.perf_counter() - t_sv0) * 1000.0, 2)
                asr_res = {"text": sv_txt or preview_text, "preview_text": preview_text, "error": ""}
                source = "sensevoice"
            else:
                _vlog(f"CLOUD_ERR err={cres.error_code} req={cres.request_id} msg={cres.message[:120]}")
                asr_res = {
                    "text": preview_text,
                    "preview_text": preview_text,
                    "error": cres.error_code or "cloud_error",
                }
                source = "x-asr-preview"
        elif use_sensevoice and sv is not None:
            from asr import transcribe_sensevoice
            spec_hit = False
            sv_txt = ""
            # If a speculative decode for this utterance is finishing, wait for its lock release so we reuse it.
            if self._spec_busy.is_set():
                with self._sensevoice_lock:
                    pass
            with self._spec_lock:
                if (
                    not self._spec_invalidated
                    and self._spec_utt_id == utt_id
                    and self._spec_session == session
                    and self._spec_text
                    and self._spec_audio_len >= 4000
                    and ev.samples.size >= self._spec_audio_len
                ):
                    sv_txt = self._spec_text
                    infer_ms = 0.0
                    spec_hit = True
                    self._spec_invalidated = True
            if not spec_hit:
                t_sv0 = time.perf_counter()
                with self._sensevoice_lock:
                    sv_txt = transcribe_sensevoice(sv, ev.samples)
                if _is_stale():
                    return
                infer_ms = round((time.perf_counter() - t_sv0) * 1000.0, 2)
            asr_res = {
                "text": sv_txt or preview_text,
                "preview_text": preview_text,
                "error": "",
            }
            source = "sensevoice(spec)" if spec_hit else "sensevoice"
        elif qwen is not None and qwen.is_alive:
            qres = qwen.transcribe((generation, session, utt_id), ev.samples, context="", timeout_sec=8.0)
            if _is_stale():
                return
            qmeta = getattr(qres, "meta", None) or {}
            queue_ms = float(qmeta.get("queue_ms", 0.0) or 0.0)
            infer_ms = float(getattr(qres, "infer_ms", 0.0) or 0.0)
            ipc_ms = float(qmeta.get("ipc_ms", 0.0) or 0.0)
            if load_mon is not None and cloud_cfg is not None:
                load_mon.note_local_result(qres.ok, infer_ms, qres.error_code, cloud_cfg.local_slow_ms)
            if not qres.ok and cloud_client is not None and cloud_cfg is not None and cloud_cfg.enabled and cloud_cfg.api_key:
                _vlog(f"LOCAL_FAIL_TO_CLOUD err={qres.error_code}")
                cres = cloud_client.transcribe(ev.samples, timeout_sec=cloud_cfg.timeout_sec)
                if _is_stale():
                    return
                if cres.ok:
                    infer_ms = float(getattr(cres, "infer_ms", 0.0) or 0.0)
                    asr_res = {"text": cres.text, "preview_text": preview_text, "error": ""}
                    source = f"{cres.model}(fallback)"
                else:
                    asr_res = {
                        "text": preview_text,
                        "preview_text": preview_text,
                        "error": qres.error_code or "gpu_error",
                    }
                    source = "x-asr-preview"
            elif not qres.ok and sv is not None:
                from asr import transcribe_sensevoice
                t_sv0 = time.perf_counter()
                with self._sensevoice_lock:
                    sv_txt = transcribe_sensevoice(sv, ev.samples)
                infer_ms = round((time.perf_counter() - t_sv0) * 1000.0, 2)
                asr_res = {"text": sv_txt or preview_text, "preview_text": preview_text, "error": ""}
                source = "sensevoice"
            else:
                asr_res = {
                    "text": qres.text if qres.ok else preview_text,
                    "preview_text": preview_text,
                    "error": "" if qres.ok else (qres.error_code or "gpu_error"),
                }
                source = self._profile if qres.ok else "x-asr-preview"
        else:
            asr_res = {
                "text": preview_text,
                "preview_text": preview_text,
                "error": "gpu_unavailable",
            }
            source = "x-asr-preview"

        if spk_thread is not None:
            spk_thread.join()
        spk = spk_box[0]
        speaker_ms = spk_ms_box[0]

        dec = decide(
            {"truncated": ev.truncated, "gap": False, "cancelled": ev_stop.is_set()},
            spk,
            asr_res,
        )
        total_ms = round((time.perf_counter() - t0) * 1000.0, 1)
        dur_ms = round(ev.samples.size / 16.0, 1)
        denoise_ms = round(float(getattr(ev, "denoise_ms", 0.0) or 0.0), 2)
        vad_silence_cfg_ms = float(self._vad_cfg.get("silence_ms", 384))
        vad_ep_est_ms = round(float(getattr(ev, "vad_endpoint_wait_estimated_ms", 0.0) or 0.0), 2)
        timings = {
            "capture_qpc_ms": round(float(capture_qpc_ms), 2),
            "endpoint_qpc_ms": round(float(endpoint_qpc_ms), 2),
            "vad_silence_cfg_ms": vad_silence_cfg_ms,
            "vad_compute_ms": round(float(vad_ms), 2),
            "vad_ms": round(float(vad_ms), 2),
            "vad_silence_ms": vad_silence_cfg_ms,
            "vad_endpoint_wait_estimated_ms": vad_ep_est_ms,
            "denoise_ms": denoise_ms,
            "speaker_ms": speaker_ms,
            "queue_ms": round(queue_ms, 2),
            "infer_ms": round(infer_ms, 2),
            "ipc_ms": round(ipc_ms, 2),
            "worker_total_ms": total_ms,
        }
        spk_score_s = f"{spk.score:.2f}" if spk.score is not None else "na"
        spk_snr_s = f"{spk.snr_db:.1f}" if getattr(spk, "snr_db", None) is not None else "na"
        spk_view_s = getattr(spk, "view", "") or "na"
        log_msg = (
            f"DEC gen={generation} sess={session} utt={utt_id} action={dec.action} "
            f"reason={dec.reason} spk={spk.status} spk_score={spk_score_s} spk_view={spk_view_s} "
            f"snr_db={spk_snr_s} voiced_s={spk.voiced_sec:.2f} "
            f"dur_ms={dur_ms} vad_ms={vad_ms} "
            f"den_ms={denoise_ms} spk_ms={speaker_ms} q_ms={queue_ms:.1f} "
            f"inf_ms={infer_ms:.1f} ipc_ms={ipc_ms:.1f} total_ms={total_ms} src={source}"
        )
        if self.log_text and dec.text:
            log_msg += f" len={len(dec.text)}"
        _vlog(log_msg)

        seq = 1000
        if dec.action == "stop":
            if (session, utt_id) not in self._stopped_utts:
                self._stopped_utts.add((session, utt_id))
                self.emitter.emit({
                    "kind": "stop",
                    "generation": generation,
                    "session": session,
                    "utt": utt_id,
                    "seq": seq,
                    "text": dec.text,
                })
        elif dec.action == "final":
            with self._state_lock:
                session_mismatch = (self._session > session) if allow_closed_session else (session != self._session)
                if (
                    ev_stop.is_set()
                    or session_mismatch
                    or generation != self._generation
                    or (session, utt_id) in self._stopped_utts
                ):
                    return
            # Sample just before the pipe write, after logging and stale-session checks.
            timings["emit_qpc_ms"] = round(time.perf_counter() * 1000.0, 2)
            self.emitter.emit({
                "kind": "final",
                "generation": generation,
                "session": session,
                "utt": utt_id,
                "seq": seq,
                "text": dec.text,
                "speaker": spk.status,
                "source": source,
                "latency_ms": total_ms,
                "timings": timings,
            })
        elif dec.action == "review":
            self.emitter.emit({
                "kind": "review",
                "generation": generation,
                "session": session,
                "utt": utt_id,
                "seq": seq,
                "text": dec.text,
                "reason": dec.reason,
                "speaker": spk.status,
                "source": source,
            })
        elif dec.action == "blocked":
            self.emitter.emit({
                "kind": "blocked",
                "generation": generation,
                "session": session,
                "utt": utt_id,
                "seq": seq,
                "reason": dec.reason,
                "speaker": spk.status,
            })
        else:
            self.emitter.emit({
                "kind": "cancelled",
                "generation": generation,
                "session": session,
                "utt": utt_id,
                "seq": seq,
                "reason": dec.reason,
            })

    # ------------------------------------------------------------------
    # Control loop
    # ------------------------------------------------------------------

    def _handle_command(self, msg: dict[str, Any]) -> bool:
        kind = msg["kind"]
        try:
            req_id = int(msg.get("request_id") or 0)
            gen = int(msg.get("generation") or self._generation)
        except (TypeError, ValueError):
            self.emitter.emit({
                "kind": "error", "generation": self._generation,
                "reason": "protocol_error", "message": "invalid request_id or generation",
            })
            return True

        if kind == "init":
            # One Rust generation owns this process for its entire lifetime.
            if self._generation and gen != self._generation:
                self.emitter.emit({"kind": "error", "generation": self._generation, "request_id": req_id,
                                   "reason": "stale_generation", "message": "unexpected init generation"})
                return True
            self._generation = gen
            profile = str(msg.get("profile") or "qwen-0.6b")
            device = str(msg.get("device") or "cuda:0")
            if isinstance(msg.get("pace"), str) and msg["pace"] in PACE_PRESETS:
                self._pace = msg["pace"]
                s_ms, p_ms, t_ms = PACE_PRESETS[self._pace]
                self._vad_cfg.update({"silence_ms": s_ms, "preroll_ms": p_ms, "tail_ms": t_ms})
            if isinstance(msg.get("vad"), dict):
                self._vad_cfg.update(msg["vad"])
            if "input_device" in msg:
                self._input_device_pref = str(msg["input_device"])
            if "asr_denoise" in msg:
                self._asr_denoise = bool(msg["asr_denoise"])
            if "speaker_policy" in msg:
                sp = str(msg["speaker_policy"])
                if sp != "preserve_owner_lock":
                    self.emitter.emit({
                        "kind": "error", "generation": self._generation, "request_id": req_id,
                        "reason": "protocol_error", "message": f"disallowed speaker_policy: {sp}",
                    })
                    return True
                self._speaker_policy_mode = sp
            if "log_text" in msg:
                self.log_text = bool(msg["log_text"])
            if isinstance(msg.get("cloud_asr"), dict) and not self.stub:
                from voice_cloud_asr import CloudAsrConfig, ModelBestO55Client, SystemLoadMonitor
                ccfg = CloudAsrConfig.from_dict(msg["cloud_asr"])
                self._cloud_cfg = ccfg
                if ccfg.enabled and ccfg.api_key:
                    self._cloud_client = ModelBestO55Client(ccfg)
                    if self._load_monitor is None:
                        self._load_monitor = SystemLoadMonitor()
                    self._load_monitor.start()
                    _vlog(f"CLOUD_ASR enabled mode={ccfg.mode} model={ccfg.model} gpu_th={ccfg.gpu_util_threshold:.0f}% cpu_th={ccfg.cpu_util_threshold:.0f}%")
                else:
                    self._cloud_client = None
                    if self._load_monitor is not None:
                        self._load_monitor.stop()
                        self._load_monitor = None

            self._model_state = "loading"
            self.emitter.emit({
                "kind": "model",
                "generation": self._generation,
                "request_id": req_id,
                "state": "loading",
                "profile": profile,
            })
            try:
                self._load_cpu_engines()
                cloud_only = bool(self._cloud_cfg and self._cloud_cfg.enabled and self._cloud_cfg.api_key and self._cloud_cfg.mode == "cloud")
                eff_profile = profile
                eff_device = device
                if cloud_only:
                    qinfo = {"profile": profile, "device": "cloud", "dtype": "cloud", "load_count": self._load_count, "load_ms": 0.0}
                else:
                    try:
                        qinfo = self._load_qwen(profile, device)
                        eff_device = str(qinfo.get("device", device))
                    except Exception as q_exc:
                        if self._cloud_cfg and self._cloud_cfg.enabled and self._cloud_cfg.api_key:
                            _vlog(f"QWEN_LOAD_DEGRADED_TO_CLOUD err={q_exc}")
                            qinfo = {"profile": profile, "device": "cloud-fallback", "dtype": "cloud", "load_count": self._load_count, "load_ms": 0.0}
                        elif self._sensevoice is not None:
                            _vlog(f"QWEN_LOAD_FALLBACK_TO_SENSEVOICE err={q_exc}")
                            eff_profile = "sensevoice"
                            eff_device = "cpu"
                            self._load_count += 1
                            qinfo = {"profile": "sensevoice", "device": "cpu", "dtype": "int8", "load_count": self._load_count, "load_ms": 0.0}
                        else:
                            raise
                self._profile = eff_profile
                self._device = eff_device
                self._model_state = "ready"
                cloud_desc = f"{self._cloud_cfg.enabled}/{self._cloud_cfg.mode}" if self._cloud_cfg is not None else "off"
                _vlog(
                    f"MODEL_READY gen={self._generation} op=init profile={eff_profile} "
                    f"device={qinfo.get('device', eff_device)} load_ms={qinfo.get('load_ms', 0.0)} "
                    f"cloud_asr={cloud_desc}"
                )
                self.emitter.emit({
                    "kind": "ready",
                    "generation": self._generation,
                    "request_id": req_id,
                    "profile": eff_profile,
                    "device": eff_device,
                    "mic": "closed",
                    "load_count": qinfo.get("load_count", self._load_count),
                    "dtype": qinfo.get("dtype", ""),
                    "load_ms": qinfo.get("load_ms", 0.0),
                    "speaker_ready": bool(self.stub or (self._speaker_extractor is not None and self._owner_emb is not None)),
                })
            except Exception as exc:
                # If CPU engines loaded, report degraded preview-only mode (never auto-submit!).
                self._model_state = "degraded" if self._xasr_engine is not None else "error"
                reason = "gpu_oom" if "out of memory" in str(exc).lower() else "load_failed"
                self.emitter.emit({
                    "kind": "error",
                    "generation": self._generation,
                    "request_id": req_id,
                    "reason": reason,
                    "message": str(exc),
                    "state": self._model_state,
                    "profile": profile,
                })
            return True

        if kind == "listen":
            session = msg.get("session", 0)
            enabled = msg.get("enabled")
            epoch = msg.get("listen_epoch", 0)
            if (type(enabled) is not bool or type(session) is not int or session < 0
                    or (enabled and session == 0) or type(epoch) is not int or epoch < 0
                    or type(msg.get("generation")) is not int or msg["generation"] != self._generation
                    or self._generation <= 0):
                self.emitter.emit({"kind": "error", "generation": self._generation, "request_id": req_id,
                                   "reason": "protocol_error", "message": "invalid listen command or generation"})
                return True

            # Legacy v2 clients omit epochs. Once an ordered command has arrived,
            # never let a missing, duplicate or delayed command supersede it.
            with self._state_lock:
                stale = self._last_listen_epoch > 0 and epoch <= self._last_listen_epoch
                if not stale:
                    self._last_listen_epoch = epoch
                current_epoch, state, current_session = self._last_listen_epoch, self._mic_state, self._session
            if stale:
                self.emitter.emit({
                    "kind": "mic", "generation": self._generation, "request_id": req_id,
                    "session": current_session, "state": state, "reason": "stale_listen_epoch",
                    "listen_epoch": current_epoch,
                })
                return True
            if enabled:
                if self._model_state not in ("ready", "degraded"):
                    self.emitter.emit({
                        "kind": "error",
                        "generation": self._generation,
                        "request_id": req_id,
                        "session": session,
                        "reason": "model_not_ready",
                        "message": f"model state is {self._model_state}",
                    })
                else:
                    self._open_mic(req_id, session)
            else:
                flush_req = bool(msg.get("flush", False))
                flush_job = None
                if flush_req and not self.stub and self._frontend is not None:
                    with self._engine_lock:
                        if self._frontend.in_speech:
                            slice_audio = self._frontend.active_speech_audio(max_s=30.0)
                            if slice_audio is not None and slice_audio.size >= 3200:
                                from voice_audio import AudioEvent
                                utt_id = self._active_utt_id or (self._utt_counter + 1)
                                if utt_id > self._utt_counter:
                                    self._utt_counter = utt_id
                                if (session, utt_id) not in self._stopped_utts:
                                    ev_flush = AudioEvent(
                                        kind="utterance",
                                        start_sample=0,
                                        end_sample=int(slice_audio.size),
                                        samples=slice_audio,
                                        speaker_samples=slice_audio,
                                    )
                                    flush_job = (
                                        self._generation,
                                        session,
                                        utt_id,
                                        ev_flush,
                                        self._active_utt_preview,
                                    )
                self._close_mic(session=session, request_id=req_id, emit_state=True)
                if flush_job is not None:
                    gen_f, sess_f, utt_f, ev_f, prev_f = flush_job
                    threading.Thread(
                        target=self._finalize_utterance,
                        args=(gen_f, sess_f, utt_f, ev_f, prev_f, threading.Event(), 0.0, 0.0, 0.0, True),
                        daemon=True,
                    ).start()
            return True

        if kind == "set_pace":
            pace = str(msg.get("pace") or "").strip().lower()
            if pace not in PACE_PRESETS:
                self.emitter.emit({
                    "kind": "error", "generation": self._generation, "request_id": req_id,
                    "reason": "protocol_error", "message": f"unsupported pace: {pace!r}",
                })
                return True
            s_ms, p_ms, t_ms = PACE_PRESETS[pace]
            self._pace = pace
            self._vad_cfg.update({"silence_ms": s_ms, "preroll_ms": p_ms, "tail_ms": t_ms})
            with self._engine_lock:
                if self._frontend is not None:
                    self._frontend.update_vad_pace(silence_ms=s_ms, preroll_ms=p_ms, tail_ms=t_ms)
            _vlog(f"PACE_SET gen={self._generation} pace={pace} silence_ms={s_ms}")
            self.emitter.emit({
                "kind": "pace",
                "generation": self._generation,
                "request_id": req_id,
                "pace": pace,
                "silence_ms": s_ms,
            })
            return True

        if kind == "reset_session":
            session = int(msg.get("session") or self._session)
            if self._qwen is not None:
                self._qwen.cancel(generation=self._generation)
            with self._engine_lock:
                with self._state_lock:
                    self._session = session
                    mq = self._mic_queue
                    if mq is not None:
                        while True:
                            try:
                                mq.get_nowait()
                            except queue.Empty:
                                break
                    self._reset_stream_state()
            self.emitter.emit({
                "kind": "session_reset",
                "generation": self._generation,
                "request_id": req_id,
                "session": session,
            })
            return True

        if kind == "switch_model":
            profile = str(msg.get("profile") or "")
            device = str(msg.get("device") or self._device)
            self._close_mic(session=self._session, emit_state=True)
            self._model_state = "loading"
            self.emitter.emit({
                "kind": "model",
                "generation": self._generation,
                "request_id": req_id,
                "state": "loading",
                "profile": profile,
            })
            try:
                qinfo = self._load_qwen(profile, device)
                eff_device = str(qinfo.get("device", device))
                self._profile = profile
                self._device = eff_device
                self._model_state = "ready"
                _vlog(
                    f"MODEL_READY gen={self._generation} op=switch_model profile={profile} "
                    f"device={eff_device} load_ms={qinfo.get('load_ms', 0.0)}"
                )
                self.emitter.emit({
                    "kind": "ready",
                    "generation": self._generation,
                    "request_id": req_id,
                    "profile": profile,
                    "device": eff_device,
                    "mic": "closed",
                    "load_count": qinfo.get("load_count", self._load_count),
                    "dtype": qinfo.get("dtype", ""),
                    "load_ms": qinfo.get("load_ms", 0.0),
                })
            except Exception as exc:
                self._model_state = "degraded" if self._xasr_engine is not None else "error"
                reason = "gpu_oom" if "out of memory" in str(exc).lower() else "switch_failed"
                self.emitter.emit({
                    "kind": "error",
                    "generation": self._generation,
                    "request_id": req_id,
                    "reason": reason,
                    "message": str(exc),
                    "state": self._model_state,
                    "profile": profile,
                })
            return True

        if kind == "unload":
            self._model_state = "unloading"
            self._unload_all()
            self.emitter.emit({
                "kind": "model",
                "generation": self._generation,
                "request_id": req_id,
                "state": "unloaded",
                "mic": "closed",
            })
            return True

        if kind == "shutdown":
            self._stop_requested.set()
            self._unload_all()
            self.emitter.emit({
                "kind": "bye",
                "generation": self._generation,
                "request_id": req_id,
            })
            return False

        self.emitter.emit({
            "kind": "error",
            "generation": self._generation,
            "request_id": req_id,
            "reason": "protocol_error",
            "message": f"unknown kind: {kind}",
        })
        return True

    def run(self) -> int:
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        # Read stdin directly on main thread so CPython 3.12 Windows never finalizes while a daemon thread
        # is blocked in TextIOWrapper/BufferedReader.readline() (prevents 0xC0000005 on exit).
        try:
            while not self._stop_requested.is_set():
                raw = sys.stdin.buffer.readline(MAX_PROTO_LINE_BYTES + 1)
                if not raw:
                    self._unload_all()
                    break
                if len(raw) > MAX_PROTO_LINE_BYTES:
                    while raw and not raw.endswith(b"\n"):
                        raw = sys.stdin.buffer.readline(8192)
                    self.emitter.emit({
                        "kind": "error",
                        "generation": self._generation,
                        "reason": "line_too_large",
                        "message": "incoming line exceeded 64 KiB",
                    })
                    continue
                line = raw.decode("utf-8", errors="replace").strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except Exception as exc:
                    self.emitter.emit({
                        "kind": "error",
                        "generation": self._generation,
                        "reason": "protocol_error",
                        "message": f"invalid json: {exc}",
                    })
                    continue
                if not isinstance(msg, dict) or msg.get("v") != PROTOCOL_VERSION or not isinstance(msg.get("kind"), str):
                    self.emitter.emit({
                        "kind": "error",
                        "generation": self._generation,
                        "reason": "protocol_error",
                        "message": "expected v=2 JSON object with string kind",
                    })
                    continue
                if not self._handle_command(msg):
                    break
        except KeyboardInterrupt:
            self._unload_all()
        return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="DeskPilot persistent v2 voice worker")
    parser.add_argument("--resource-root", default=str(HERE))
    parser.add_argument("--stub", action="store_true")
    args = parser.parse_args(argv)
    worker = PersistentVoiceWorker(resource_root=Path(args.resource_root), stub=args.stub)
    return worker.run()


if __name__ == "__main__":
    raise SystemExit(main())
