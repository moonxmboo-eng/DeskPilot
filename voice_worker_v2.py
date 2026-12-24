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
ALLOWED_PROFILES = frozenset({"qwen-0.6b", "qwen-1.7b"})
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
        self._decoder = None
        self._frontend = None
        self._denoiser = None
        self._speaker_extractor = None
        self._owner_emb = None
        self._vp_thresh = 0.40
        self._qwen = None

    # ------------------------------------------------------------------
    # Engine lifecycle (CPU + GPU)
    # ------------------------------------------------------------------

    def _load_cpu_engines(self) -> None:
        if self.stub:
            return
        from asr import (
            Decoder,
            build_online_denoiser,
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
        if self._decoder is None:
            self._decoder = Decoder(self._xasr_engine, lead_silence_ms=320)
        if self._denoiser is None:
            self._denoiser = build_online_denoiser()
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
        if self._qwen is not None:
            self._qwen.shutdown()
            self._qwen = None
        self._decoder = None
        self._frontend = None
        self._xasr_engine = None
        self._denoiser = None
        self._speaker_extractor = None
        self._model_state = "unloaded"

    # ------------------------------------------------------------------
    # Microphone lifecycle (decoupled from model residency)
    # ------------------------------------------------------------------

    def _reset_stream_state(self) -> None:
        if self._decoder is not None:
            self._decoder.reset()
        if self._frontend is not None:
            self._frontend.reset()
        self._active_utt_id = 0
        self._active_utt_seq = 0
        self._active_utt_preview = ""
        self._stopped_utts.clear()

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
                    emits.append({
                        "kind": "cancelled",
                        "generation": generation,
                        "session": block_session,
                        "utt": 0,
                        "seq": 1,
                        "reason": ev.reason or "audio_gap",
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
                            self._active_utt_preview = txt
                        else:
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

        if qwen_cancel_sess is not None and self._qwen is not None:
            self._qwen.cancel(generation=generation, session=qwen_cancel_sess)
        for msg in emits:
            if msg.get("kind") == "partial" and (ev_stop.is_set() or block_session != self._get_live_session()):
                continue
            self.emitter.emit(msg)
        for job in finalize_jobs:
            gen_j, sess_j, utt_j, ev_j, prev_j, stop_j, vad_ms_j, cap_qpc_j, ep_qpc_j = job
            threading.Thread(
                target=self._finalize_utterance,
                args=(gen_j, sess_j, utt_j, ev_j, prev_j, stop_j, vad_ms_j, cap_qpc_j, ep_qpc_j),
                daemon=True,
            ).start()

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
    ) -> None:
        from voice_policy import SpeakerPolicy, decide, verify_speaker

        ev_stop = stop_event if stop_event is not None else self._mic_stop_event
        if ev_stop.is_set() or session != self._get_live_session() or generation != self._generation:
            return
        t0 = time.perf_counter()
        t_spk0 = time.perf_counter()
        spk_policy = SpeakerPolicy(mode=self._speaker_policy_mode, default_threshold=self._vp_thresh)
        spk_audio = (
            ev.speaker_samples
            if ev.speaker_samples.size >= int(16000 * 0.32)
            else ev.samples
        )
        spk = verify_speaker(
            spk_audio,
            spk_policy,
            extractor=self._speaker_extractor,
            owner_emb=self._owner_emb,
            threshold=self._vp_thresh,
        )
        speaker_ms = round((time.perf_counter() - t_spk0) * 1000.0, 2)

        # Transcribe via isolated Qwen GPU worker when healthy; never auto-submit preview if GPU unavailable.
        queue_ms = 0.0
        infer_ms = 0.0
        ipc_ms = 0.0
        qwen = self._qwen
        if qwen is not None and qwen.is_alive:
            qres = qwen.transcribe((generation, session, utt_id), ev.samples, context="", timeout_sec=8.0)
            if ev_stop.is_set() or session != self._get_live_session() or generation != self._generation:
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
        else:
            asr_res = {
                "text": preview_text,
                "preview_text": preview_text,
                "error": "gpu_unavailable",
            }
            source = "x-asr-preview"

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
        log_msg = (
            f"DEC gen={generation} sess={session} utt={utt_id} action={dec.action} "
            f"reason={dec.reason} spk={spk.status} spk_score={spk_score_s} voiced_s={spk.voiced_sec:.2f} "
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
                if (
                    ev_stop.is_set()
                    or session != self._session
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
                qinfo = self._load_qwen(profile, device)
                self._profile = profile
                self._device = device
                self._model_state = "ready"
                self.emitter.emit({
                    "kind": "ready",
                    "generation": self._generation,
                    "request_id": req_id,
                    "profile": profile,
                    "device": device,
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
                self._close_mic(session=session, request_id=req_id, emit_state=True)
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
                self._profile = profile
                self._device = device
                self._model_state = "ready"
                self.emitter.emit({
                    "kind": "ready",
                    "generation": self._generation,
                    "request_id": req_id,
                    "profile": profile,
                    "device": device,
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
