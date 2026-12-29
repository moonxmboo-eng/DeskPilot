"""Isolated local Qwen3-ASR GPU worker (runs inside .venv-qwen-asr).

Security & isolation:
- Forces HF_HUB_OFFLINE=1 and TRANSFORMERS_OFFLINE=1 before any HF/transformers import.
- Whitelists profiles strictly to {"qwen-0.6b", "qwen-1.7b"}.
- Verifies local model files via tools.voice_manifest (cached after first full hash).
- Never imports sounddevice, desktop control, or Agent modules.
- Private stdin/stdout UTF-8 JSONL protocol (<= 2 MiB line cap, <= 18 s mono float32 16 kHz).
- OOM/CUDA errors are reported verbatim without silent CPU fallback or profile switching.
"""
from __future__ import annotations

import os

# Enforce strict offline mode BEFORE importing huggingface_hub / transformers / qwen_asr.
os.environ["HF_HUB_OFFLINE"] = "1"
os.environ["TRANSFORMERS_OFFLINE"] = "1"
os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"
os.environ["TOKENIZERS_PARALLELISM"] = "false"

import argparse
import base64
import json
from pathlib import Path
import re
import sys
import time
from typing import Any

import numpy as np

HERE = Path(__file__).resolve().parent
if str(HERE) not in sys.path:
    sys.path.insert(0, str(HERE))

ALLOWED_PROFILES = ("qwen-0.6b", "qwen-1.7b")
TARGET_RATE = 16000
MAX_LINE_BYTES = 2 * 1024 * 1024
MAX_SAMPLES_18S = TARGET_RATE * 18  # 288,000 samples
MAX_CONTEXT_ITEMS = 24
MAX_CONTEXT_ITEM_CHARS = 32
MAX_CONTEXT_TOTAL_CHARS = 256

_URL_RE = re.compile(r"https?://\S+|www\.\S+", re.IGNORECASE)
_WIN_PATH_RE = re.compile(r"[a-zA-Z]:\\[^\s]+")
_UNIX_PATH_RE = re.compile(r"/(?:[\w.\-]+/)+[\w.\-]*")
_CTRL_RE = re.compile(r"[\x00-\x1f\x7f]+")
_INJECTION_RE = re.compile(
    r"\b(ignore\s+(?:previous|all)\s+instructions?|system\s*:|assistant\s*:|developer\s*:)\b",
    re.IGNORECASE,
)


def verify_offline_env() -> dict[str, str]:
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["TRANSFORMERS_OFFLINE"] = "1"
    os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"
    return {
        "HF_HUB_OFFLINE": os.environ["HF_HUB_OFFLINE"],
        "TRANSFORMERS_OFFLINE": os.environ["TRANSFORMERS_OFFLINE"],
        "HF_HUB_DISABLE_TELEMETRY": os.environ["HF_HUB_DISABLE_TELEMETRY"],
    }


def sanitize_context(raw: str | list[str] | None) -> str:
    """Sanitize optional hotword/app-name context strictly per Section 3.2 limits."""
    if not raw:
        return ""
    if isinstance(raw, list):
        tokens = [str(x) for x in raw]
    else:
        tokens = re.split(r"[,;\n\r\t]+", str(raw))
    cleaned: list[str] = []
    total = 0
    for tok in tokens:
        if len(cleaned) >= MAX_CONTEXT_ITEMS:
            break
        s = _CTRL_RE.sub(" ", tok)
        s = _URL_RE.sub(" ", s)
        s = _WIN_PATH_RE.sub(" ", s)
        s = _UNIX_PATH_RE.sub(" ", s)
        s = _INJECTION_RE.sub(" ", s)
        s = " ".join(s.split()).strip()
        if not s:
            continue
        if len(s) > MAX_CONTEXT_ITEM_CHARS:
            s = s[:MAX_CONTEXT_ITEM_CHARS].strip()
        if not s:
            continue
        add_len = len(s) + (1 if cleaned else 0)
        if total + add_len > MAX_CONTEXT_TOTAL_CHARS:
            break
        cleaned.append(s)
        total += add_len
    return " ".join(cleaned)


def decode_and_validate_pcm(msg: dict[str, Any]) -> np.ndarray:
    """Validate and decode Base64 mono little-endian float32 16 kHz audio."""
    rate = msg.get("sample_rate")
    if rate != TARGET_RATE:
        raise ValueError(f"invalid sample_rate: {rate!r} (expected {TARGET_RATE})")
    n_samples = msg.get("n_samples")
    if not isinstance(n_samples, int) or isinstance(n_samples, bool):
        raise ValueError(f"invalid n_samples: {n_samples!r}")
    if n_samples <= 0 or n_samples > MAX_SAMPLES_18S:
        raise ValueError(f"n_samples out of range (1..{MAX_SAMPLES_18S}): {n_samples}")
    b64 = msg.get("pcm_b64")
    if not isinstance(b64, str) or not b64:
        raise ValueError("missing pcm_b64")
    try:
        raw = base64.b64decode(b64.encode("ascii"), validate=True)
    except Exception as exc:
        raise ValueError(f"invalid base64 pcm_b64: {exc}") from exc
    expected_bytes = n_samples * 4
    if len(raw) != expected_bytes:
        raise ValueError(f"pcm byte length mismatch: got {len(raw)}, expected {expected_bytes}")
    arr = np.frombuffer(raw, dtype="<f4").copy()
    if arr.size != n_samples or not bool(np.all(np.isfinite(arr))):
        raise ValueError("pcm contains non-finite values or wrong length")
    return arr


def _emit(obj: dict[str, Any]) -> None:
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()



DECODE_CHUNK_STEPS = 4


class _FastQwenDecoder:
    """Lossless StaticCache + Multi-Step CUDA Graph decode accelerator for Qwen3ASRModel (BF16).

    Replaces Transformers eager per-token `generate()` kernel launch overhead on Windows WDDM
    while keeping identical official weights, prompt template, and greedy decoding.
    Uses a high-priority CUDA stream and a 4-step CUDA Graph (`_graph_k4`) with in-graph
    position/mask updates to cut Windows WDDM CPU<->GPU sync stalls by 4x under heavy 3D game load.
    Automatically falls back to 1-step graph or `qwen_model.transcribe(...)` when needed.
    """

    def __init__(
        self,
        qwen_model: Any,
        device: str = "cuda:0",
        *,
        max_new_tokens: int = 128,
        max_cache_len: int = 640,
    ) -> None:
        self.qwen_model = qwen_model
        self.device = device
        self.max_new_tokens = int(max_new_tokens)
        self.max_cache_len = int(max_cache_len)
        self._stream: Any = None
        self._graph: Any = None
        self._graph_k4: Any = None
        self._static_cache: Any = None
        self._buf_token: Any = None
        self._buf_cpos: Any = None
        self._buf_pos3: Any = None
        self._buf_mask: Any = None
        self._buf_zero: Any = None
        self._buf_next_token: Any = None
        self._buf_chunk: Any = None
        self._eos_ids: set[int] = {151643, 151645}
        self._base_prompt: str = ""
        self._dtype: Any = None
        self._min_val: float = -3.38e38

    @property
    def model(self) -> Any:
        return getattr(self.qwen_model, "model", self.qwen_model)

    @property
    def has_graph(self) -> bool:
        return self._graph is not None

    @property
    def has_chunk_graph(self) -> bool:
        return self._graph_k4 is not None

    def _decode_step_fn(self, chunk_slot: int | None = None) -> None:
        self._buf_mask.scatter_(3, self._buf_cpos.view(1, 1, 1, 1), self._buf_zero)
        thinker = self.qwen_model.model.thinker
        emb = thinker.get_input_embeddings()(self._buf_token)
        pe = thinker.model.rotary_emb(emb, self._buf_pos3)
        h = emb
        for layer in thinker.model.layers:
            h = layer(
                h,
                attention_mask=self._buf_mask,
                position_ids=self._buf_pos3[0],
                past_key_values=self._static_cache,
                cache_position=self._buf_cpos,
                position_embeddings=pe,
                use_cache=True,
            )
        h = thinker.model.norm(h)
        logits = thinker.lm_head(h)
        next_tok = logits[:, -1:, :].argmax(dim=-1)
        self._buf_next_token.copy_(next_tok)
        self._buf_token.copy_(next_tok)
        if chunk_slot is not None:
            self._buf_chunk[chunk_slot].copy_(next_tok.view(()))
        self._buf_cpos.add_(1)
        self._buf_pos3.add_(1)

    def _fallback_transcribe(self, audio16: np.ndarray, context: str) -> tuple[str, str]:
        import torch

        with torch.inference_mode():
            res = self.qwen_model.transcribe(
                audio=(audio16, TARGET_RATE),
                language=None,
                context=context,
                return_time_stamps=False,
            )
        item = res[0] if isinstance(res, (list, tuple)) and res else res
        return str(getattr(item, "text", "") or "").strip(), str(getattr(item, "language", "") or "")

    def warmup(self) -> float:
        import torch

        t_warm = time.perf_counter()
        self._base_prompt = self.qwen_model._build_text_prompt(context="", force_language=None)
        gen_cfg = getattr(self.qwen_model.model, "generation_config", None)
        eos_raw = getattr(gen_cfg, "eos_token_id", None) if gen_cfg is not None else None
        if isinstance(eos_raw, int):
            self._eos_ids = {eos_raw}
        elif isinstance(eos_raw, (list, tuple, set)):
            self._eos_ids = {int(x) for x in eos_raw}

        try:
            from transformers.cache_utils import StaticCache

            if not (self.device.startswith("cuda") and torch.cuda.is_available()):
                raise RuntimeError("CUDA not available for CUDA Graph")
            thinker = self.qwen_model.model.thinker
            self._dtype = getattr(self.qwen_model.model, "dtype", torch.bfloat16)
            self._min_val = float(torch.finfo(self._dtype).min)

            try:
                self._stream = torch.cuda.Stream(device=self.device, priority=-1)
            except Exception:
                self._stream = torch.cuda.Stream(device=self.device)

            self._static_cache = StaticCache(config=thinker.model.config, max_cache_len=self.max_cache_len)
            self._buf_token = torch.zeros((1, 1), dtype=torch.long, device=self.device)
            self._buf_cpos = torch.zeros((1,), dtype=torch.long, device=self.device)
            self._buf_pos3 = torch.zeros((3, 1, 1), dtype=torch.long, device=self.device)
            self._buf_mask = torch.full(
                (1, 1, 1, self.max_cache_len), self._min_val, dtype=self._dtype, device=self.device
            )
            self._buf_zero = torch.zeros((1, 1, 1, 1), dtype=self._dtype, device=self.device)
            self._buf_next_token = torch.zeros((1, 1), dtype=torch.long, device=self.device)
            self._buf_chunk = torch.zeros((DECODE_CHUNK_STEPS,), dtype=torch.long, device=self.device)

            # Single short prefill initializes audio_tower, thinker.model, and lazy StaticCache buffers.
            warm_audio = np.zeros(4000, dtype=np.float32)
            with torch.inference_mode(), torch.cuda.stream(self._stream):
                w_inp = self.qwen_model.processor(
                    text=[self._base_prompt], audio=[warm_audio], return_tensors="pt", padding=True
                )
                w_inp = w_inp.to(self.device).to(self._dtype)
                w_len = int(w_inp["input_ids"].shape[1])
                self._static_cache.reset()
                _ = thinker(
                    input_ids=w_inp["input_ids"],
                    input_features=w_inp["input_features"],
                    attention_mask=w_inp["attention_mask"],
                    feature_attention_mask=w_inp["feature_attention_mask"],
                    past_key_values=self._static_cache,
                    use_cache=True,
                    cache_position=torch.arange(w_len, device=self.device),
                )

                def _reset_warm_step() -> None:
                    self._buf_cpos.fill_(w_len)
                    self._buf_pos3.fill_(w_len)
                    self._buf_mask.fill_(self._min_val)
                    self._buf_mask[:, :, :, :w_len] = 0.0

                for _ in range(3):
                    _reset_warm_step()
                    self._decode_step_fn(0)

                _reset_warm_step()
                graph_k1 = torch.cuda.CUDAGraph()
                with torch.cuda.graph(graph_k1, stream=self._stream):
                    self._decode_step_fn(None)
                self._graph = graph_k1
                _reset_warm_step()
                self._graph.replay()

                try:
                    _reset_warm_step()
                    graph_k4 = torch.cuda.CUDAGraph()
                    with torch.cuda.graph(graph_k4, stream=self._stream):
                        for slot in range(DECODE_CHUNK_STEPS):
                            self._decode_step_fn(slot)
                    self._graph_k4 = graph_k4
                    _reset_warm_step()
                    self._graph_k4.replay()
                except Exception:
                    self._graph_k4 = None
            self._stream.synchronize()
        except Exception:
            # Safe fallback to native eager transcribe (never silently switches to CPU).
            self._stream = None
            self._graph = None
            self._graph_k4 = None
            self._static_cache = None
            warm_audio = np.zeros(4000, dtype=np.float32)
            with torch.inference_mode():
                _ = self.qwen_model.transcribe(
                    audio=(warm_audio, TARGET_RATE), language=None, context="", return_time_stamps=False
                )
            if torch.cuda.is_available():
                torch.cuda.synchronize(self.device)
        return round((time.perf_counter() - t_warm) * 1000.0, 1)

    def transcribe(self, audio16: np.ndarray, context: str = "") -> tuple[str, str]:
        if self._graph is None or self._static_cache is None or self._stream is None:
            return self._fallback_transcribe(audio16, context)

        import torch
        from qwen_asr.inference.utils import parse_asr_output

        prompt = self._base_prompt if not context else self.qwen_model._build_text_prompt(
            context=context, force_language=None
        )
        wav = np.ascontiguousarray(audio16, dtype=np.float32)
        inputs = self.qwen_model.processor(text=[prompt], audio=[wav], return_tensors="pt", padding=True)
        seq_len = int(inputs["input_ids"].shape[1])
        if seq_len <= 0 or seq_len + self.max_new_tokens > self.max_cache_len:
            return self._fallback_transcribe(audio16, context)

        attn_mask = inputs["attention_mask"]
        if int(attn_mask.sum().item()) != seq_len:
            return self._fallback_transcribe(audio16, context)

        from transformers.cache_utils import DynamicCache

        thinker = self.qwen_model.model.thinker
        with torch.inference_mode(), torch.cuda.stream(self._stream):
            inputs = inputs.to(self.device, non_blocking=True).to(self._dtype)
            # Prefill into DynamicCache so SDPA selects the exact same causal kernel as native generate()
            # (0.0 logit diff), then copy the populated K/V prefix into StaticCache for CUDA Graph decode.
            dyn_cache = DynamicCache(config=thinker.model.config)
            input_ids = inputs["input_ids"]
            attention_mask = inputs["attention_mask"]
            af = thinker.get_audio_features(
                inputs["input_features"],
                feature_attention_mask=inputs["feature_attention_mask"],
            )
            emb = thinker.get_input_embeddings()(input_ids)
            amask = thinker.get_placeholder_mask(input_ids, inputs_embeds=emb)
            emb = emb.masked_scatter(amask, af.to(emb.device, emb.dtype))
            delta0 = (1 - attention_mask).sum(dim=-1).unsqueeze(1)
            position_ids, rope_deltas = thinker.get_rope_index(attention_mask)
            rope_deltas = rope_deltas - delta0
            out_m = thinker.model(
                inputs_embeds=emb,
                attention_mask=attention_mask,
                position_ids=position_ids,
                past_key_values=dyn_cache,
                use_cache=True,
            )
            self._static_cache.reset()
            for s_layer, d_layer in zip(self._static_cache.layers, dyn_cache.layers):
                s_layer.keys[:, :, :seq_len, :].copy_(d_layer.keys)
                s_layer.values[:, :, :seq_len, :].copy_(d_layer.values)
            del dyn_cache
            logits = thinker.lm_head(out_m[0][:, -1:, :])
            first_tok = logits[:, -1:, :].argmax(dim=-1)
            first_id = int(first_tok.item())
            generated = [first_id]

            delta = int(rope_deltas.item()) if rope_deltas is not None else 0
            self._buf_mask.fill_(self._min_val)
            self._buf_mask[:, :, :, :seq_len] = 0.0
            self._buf_token.copy_(first_tok)
            self._buf_cpos.fill_(seq_len)
            self._buf_pos3.fill_(seq_len + delta)
            cur_pos = seq_len

            while generated[-1] not in self._eos_ids and len(generated) < self.max_new_tokens and cur_pos < self.max_cache_len:
                if (
                    self._graph_k4 is not None
                    and (cur_pos + DECODE_CHUNK_STEPS) <= self.max_cache_len
                    and (len(generated) + DECODE_CHUNK_STEPS) <= self.max_new_tokens
                ):
                    self._graph_k4.replay()
                    chunk_ids = self._buf_chunk.tolist()
                    cur_pos += DECODE_CHUNK_STEPS
                    for tid in chunk_ids:
                        tid_i = int(tid)
                        generated.append(tid_i)
                        if tid_i in self._eos_ids:
                            break
                else:
                    self._graph.replay()
                    tok_id = int(self._buf_next_token.item())
                    cur_pos += 1
                    generated.append(tok_id)

        raw_decoded = self.qwen_model.processor.tokenizer.decode(
            generated, skip_special_tokens=True, clean_up_tokenization_spaces=False
        )
        lang, txt = parse_asr_output(raw_decoded, user_language=None)
        return str(txt or "").strip(), str(lang or "")


def _load_qwen_model(resource_root: Path, profile: str, device: str = "cuda:0") -> tuple[Any, dict[str, Any]]:
    verify_offline_env()
    if profile not in ALLOWED_PROFILES:
        raise ValueError(f"profile not allowed: {profile!r} (allowed: {ALLOWED_PROFILES})")

    from tools.voice_manifest import profile_model_dir, verify_model

    errors = verify_model(resource_root, profile, use_cache=True)
    if errors:
        raise FileNotFoundError(f"model verification failed for {profile}: " + "; ".join(errors))

    local_dir = profile_model_dir(resource_root, profile)
    import torch
    from qwen_asr import Qwen3ASRModel

    if not device.startswith("cuda") or not torch.cuda.is_available():
        raise RuntimeError(f"CUDA device required ({device}), available={torch.cuda.is_available()}")

    bf16_ok = bool(torch.cuda.is_bf16_supported())
    dtype = torch.bfloat16 if bf16_ok else torch.float16
    dtype_name = "bfloat16" if bf16_ok else "float16"

    torch.set_grad_enabled(False)
    torch.backends.cudnn.benchmark = False
    torch.cuda.empty_cache()
    torch.cuda.reset_peak_memory_stats(device)
    free_before, total_mem = torch.cuda.mem_get_info(device)

    t0 = time.perf_counter()
    model = Qwen3ASRModel.from_pretrained(
        str(local_dir),
        dtype=dtype,
        device_map=device,
        max_inference_batch_size=1,
        max_new_tokens=128,
        local_files_only=True,
        trust_remote_code=False,
    )
    torch.cuda.synchronize(device)
    load_ms = round((time.perf_counter() - t0) * 1000.0, 1)

    # Check actual parameter devices (do not trust Task Manager GPU % alone).
    inner = getattr(model, "model", model)
    param_devices = sorted({str(p.device) for p in inner.parameters()}) if hasattr(inner, "parameters") else []
    if param_devices and any(not d.startswith("cuda") for d in param_devices):
        raise RuntimeError(f"model parameters not all on CUDA: {param_devices}")

    free_after, _ = torch.cuda.mem_get_info(device)
    # Wrap with lossless StaticCache + CUDA Graph decoder and warm up once.
    fast_model = _FastQwenDecoder(model, device=device, max_new_tokens=128, max_cache_len=640)
    warmup_ms = fast_model.warmup()

    info = {
        "torch_version": torch.__version__,
        "cuda_version": torch.version.cuda,
        "cuda_available": True,
        "device": device,
        "device_name": torch.cuda.get_device_name(device),
        "compute_cap": ".".join(str(x) for x in torch.cuda.get_device_capability(device)),
        "arch_list": list(torch.cuda.get_arch_list()),
        "bf16_supported": bf16_ok,
        "dtype": dtype_name,
        "param_devices": param_devices,
        "mem_total_mb": round(total_mem / (1024 * 1024), 1),
        "mem_free_before_mb": round(free_before / (1024 * 1024), 1),
        "mem_free_after_mb": round(free_after / (1024 * 1024), 1),
        "allocated_peak_mb": round(torch.cuda.max_memory_allocated(device) / (1024 * 1024), 1),
        "reserved_peak_mb": round(torch.cuda.max_memory_reserved(device) / (1024 * 1024), 1),
        "load_ms": load_ms,
        "warmup_ms": warmup_ms,
        "cuda_graph": bool(fast_model.has_graph),
        "cuda_graph_chunk": bool(fast_model.has_chunk_graph),
        "cuda_stream_priority": getattr(fast_model._stream, "priority", 0) if fast_model._stream is not None else 0,
        "load_count": 1,
        "pid": os.getpid(),
    }
    return fast_model, info


def _transcribe_one(model: Any, audio16: np.ndarray, context: str, device: str) -> tuple[str, float, dict[str, Any]]:
    import torch

    ctx = sanitize_context(context)
    t0 = time.perf_counter()
    if isinstance(model, _FastQwenDecoder):
        text, lang = model.transcribe(audio16, context=ctx)
        if model._stream is not None:
            model._stream.synchronize()
        else:
            torch.cuda.synchronize(device)
    else:
        with torch.inference_mode():
            res = model.transcribe(
                audio=(audio16, TARGET_RATE),
                language=None,
                context=ctx,
                return_time_stamps=False,
            )
        item = res[0] if isinstance(res, (list, tuple)) and res else res
        text = str(getattr(item, "text", "") or "").strip()
        lang = str(getattr(item, "language", "") or "")
        torch.cuda.synchronize(device)
    infer_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    extra = {
        "language": lang,
        "allocated_mb": round(torch.cuda.memory_allocated(device) / (1024 * 1024), 1),
        "reserved_mb": round(torch.cuda.memory_reserved(device) / (1024 * 1024), 1),
    }
    return text, infer_ms, extra


def _run_probe(resource_root: Path, profile: str, device: str) -> int:
    import torch

    free0, total0 = torch.cuda.mem_get_info(device) if torch.cuda.is_available() else (0, 0)
    matmul_ok = False
    if torch.cuda.is_available():
        a = torch.randn(128, 128, device=device)
        b = a @ a
        torch.cuda.synchronize(device)
        matmul_ok = bool(torch.isfinite(b).all().item())
        del a, b

    model, info = _load_qwen_model(resource_root, profile, device=device)
    # Run one real transcription against non-private repo fixture save.pcm if present.
    probe_wav = resource_root / "save.pcm"
    if probe_wav.is_file():
        audio = np.fromfile(probe_wav, dtype="<i2").astype(np.float32) / 32768.0
    else:
        audio = np.zeros(TARGET_RATE, dtype=np.float32)
    text, infer_ms, extra = _transcribe_one(model, audio, "", device=device)

    out = {
        "profile": profile,
        "matmul_ok": matmul_ok,
        "mem_free_initial_mb": round(free0 / (1024 * 1024), 1),
        "mem_total_initial_mb": round(total0 / (1024 * 1024), 1),
        **info,
        "probe_audio_sec": round(float(audio.size) / TARGET_RATE, 3),
        "probe_infer_ms": infer_ms,
        "probe_text": text,
        "probe_language": extra["language"],
        "allocated_after_probe_mb": extra["allocated_mb"],
        "reserved_after_probe_mb": extra["reserved_mb"],
    }
    print(json.dumps(out, ensure_ascii=False, indent=2))
    del model
    torch.cuda.empty_cache()
    return 0


def _serve_stdio(resource_root: Path) -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    if hasattr(sys.stdin, "reconfigure"):
        sys.stdin.reconfigure(encoding="utf-8", errors="replace")

    model = None
    profile = ""
    device = "cuda:0"
    generation = 0
    load_count = 0

    while True:
        raw = sys.stdin.buffer.readline(MAX_LINE_BYTES + 1)
        if not raw:
            break
        if len(raw) > MAX_LINE_BYTES:
            # Drain until newline without loading into memory.
            while raw and not raw.endswith(b"\n"):
                raw = sys.stdin.buffer.readline(65536)
            _emit({"v": 2, "kind": "error", "error_code": "line_too_large", "message": "request exceeded 2 MiB"})
            continue
        line = raw.decode("utf-8", errors="replace").strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except Exception as exc:
            _emit({"v": 2, "kind": "error", "error_code": "bad_json", "message": str(exc)})
            continue

        if not isinstance(msg, dict) or msg.get("v") != 2 or not isinstance(msg.get("kind"), str):
            _emit({"v": 2, "kind": "error", "error_code": "protocol_error", "message": "expected v=2 JSON object with string kind"})
            continue

        def _safe_int(val, default=0):
            if isinstance(val, bool):
                raise ValueError("bool is not valid int")
            return int(val if val is not None else default)

        kind = msg.get("kind")
        if kind == "init":
            req_profile = str(msg.get("profile") or "")
            req_device = str(msg.get("device") or "cuda:0")
            try:
                generation = _safe_int(msg.get("generation"), 0)
            except (TypeError, ValueError):
                _emit({"v": 2, "kind": "error", "error_code": "protocol_error", "message": "invalid generation"})
                continue
            try:
                if model is not None:
                    del model
                    model = None
                    import torch
                    if torch.cuda.is_available():
                        torch.cuda.empty_cache()
                model, info = _load_qwen_model(resource_root, req_profile, device=req_device)
                profile = req_profile
                device = req_device
                load_count += 1
                info["load_count"] = load_count
                _emit({"v": 2, "kind": "ready", "generation": generation, "profile": profile, **info})
            except Exception as exc:
                code = "gpu_oom" if "out of memory" in str(exc).lower() else "load_failed"
                _emit({"v": 2, "kind": "error", "generation": generation, "error_code": code, "message": str(exc)})
        elif kind == "transcribe":
            try:
                req_gen = _safe_int(msg.get("generation"), 0)
                sess = _safe_int(msg.get("session"), 0)
                utt = _safe_int(msg.get("utt"), 0)
            except (TypeError, ValueError):
                _emit({"v": 2, "kind": "error", "error_code": "protocol_error", "message": "invalid request ids"})
                continue
            if model is None:
                _emit({
                    "v": 2, "kind": "error", "generation": req_gen, "session": sess, "utt": utt,
                    "error_code": "not_loaded", "message": "model not loaded",
                })
                continue
            if req_gen != generation:
                _emit({
                    "v": 2, "kind": "error", "generation": req_gen, "session": sess, "utt": utt,
                    "error_code": "wrong_generation", "message": f"expected gen {generation}, got {req_gen}",
                })
                continue
            try:
                audio16 = decode_and_validate_pcm(msg)
            except Exception as exc:
                _emit({
                    "v": 2, "kind": "error", "generation": req_gen, "session": sess, "utt": utt,
                    "error_code": "invalid_pcm", "message": str(exc),
                })
                continue
            try:
                ctx = str(msg.get("context") or "")
                text, infer_ms, extra = _transcribe_one(model, audio16, ctx, device=device)
                _emit({
                    "v": 2, "kind": "result", "generation": req_gen, "session": sess, "utt": utt,
                    "text": text, "infer_ms": infer_ms, "profile": profile, **extra,
                })
            except Exception as exc:
                err_txt = str(exc)
                low = err_txt.lower()
                is_oom = ("out of memory" in low) or ("cuda" in low and "memory" in low)
                try:
                    import torch
                    if torch.cuda.is_available():
                        torch.cuda.empty_cache()
                except Exception:
                    pass
                _emit({
                    "v": 2, "kind": "error", "generation": req_gen, "session": sess, "utt": utt,
                    "error_code": "gpu_oom" if is_oom else "gpu_error",
                    "message": err_txt,
                })
        elif kind == "shutdown":
            try:
                if model is not None:
                    del model
                    model = None
                    import torch
                    if torch.cuda.is_available():
                        torch.cuda.empty_cache()
            except Exception:
                pass
            _emit({"v": 2, "kind": "bye"})
            break
        else:
            _emit({"v": 2, "kind": "error", "error_code": "unknown_kind", "message": str(kind)})
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Isolated Qwen3-ASR CUDA worker")
    parser.add_argument("--probe", action="store_true")
    parser.add_argument("--profile", choices=ALLOWED_PROFILES, default="qwen-0.6b")
    parser.add_argument("--device", default="cuda:0")
    parser.add_argument("--resource-root", default=str(HERE))
    args = parser.parse_args(argv)
    root = Path(args.resource_root).resolve()
    if args.probe:
        return _run_probe(root, args.profile, args.device)
    return _serve_stdio(root)


if __name__ == "__main__":
    raise SystemExit(main())
