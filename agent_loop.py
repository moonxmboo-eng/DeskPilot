"""Real-time Skydive-style full-desktop observation/action loop + live X-ASR voice steering."""
from __future__ import annotations

import io
import queue
import threading
import time

from PIL import Image

from agent_llm import ModelConfig, MultimodalClient
from control import Controller, Refused, changed_ratio


class _SharedBackend:
    """Wraps an already-running in-process LiveSurface + Controller."""

    def __init__(self, surface, controller=None):
        self.surface = surface
        self.controller = controller or Controller(surface)
        self.kind = "live"

    def status(self):
        return self.surface.status()

    def request_control(self):
        return self.surface.request_control()

    def arm_directly(self):
        self.surface.arm()
        return self.surface.status()

    def observe(self):
        return self.controller.observe()

    def act(self, frame_id, action):
        return self.controller.act(frame_id, action)

    def stop(self):
        self.surface.stop("用户停止")
        return self.surface.status()

    def close(self):
        return


class DesktopAgent:
    """Continuous Skydive-style real-time desktop loop with mid-task steering and instant self-correction."""

    def __init__(self, config: ModelConfig, on_event, *, surface=None, controller=None):
        self.config = config
        self.on_event = on_event  # callback(kind, payload)
        if surface is None:
            from live import LiveSurface
            surface = LiveSurface(scope="desktop")
            self._owns_surface = True
        else:
            self._owns_surface = False
        self.backend = _SharedBackend(surface, controller)
        self._lock = threading.Lock()
        self._stop_task = threading.Event()
        self._steer_event = threading.Event()
        self._steer_queue: queue.Queue[str] = queue.Queue()
        self._worker: threading.Thread | None = None
        self._running = False
        self._pending_ask: tuple[str, list[str]] | None = None
        self._conversation: list[dict] = []
        self._client = MultimodalClient(config)

    def clear_memory(self):
        with self._lock:
            self._conversation.clear()
            self._pending_ask = None
        self.on_event("log", "已清空多轮对话上下文")
        self.on_event("status", {"state": "ready", "text": "已清空对话上下文"})

    @property
    def running(self) -> bool:
        return self._running

    def update_config(self, config: ModelConfig):
        self.config = config
        old = self._client
        self._client = MultimodalClient(config)
        old.close()

    def test_connection(self) -> tuple[bool, str]:
        return self._client.test_connection()

    def status(self) -> dict:
        try:
            st = self.backend.status()
            st["backend"] = self.backend.kind
            return st
        except Exception as exc:
            return {"armed": False, "reason": str(exc), "backend": self.backend.kind}

    def ensure_armed(self) -> bool:
        st = self.status()
        if st.get("armed"):
            return True
        self.on_event("status", {"state": "waiting", "text": "首次使用请在弹窗点击「是」授权桌面控制…"})
        try:
            res = self.backend.request_control()
            return bool(res.get("armed"))
        except Exception as exc:
            self.on_event("log", f"授权失败：{exc}")
            return False

    def submit(self, instruction: str):
        text = (instruction or "").strip()
        if not text:
            return
        if text.lower() in ("/clear", "/reset", "清空记忆", "重置对话"):
            self.clear_memory()
            return
        with self._lock:
            if self._running:
                self._steer_queue.put(text)
                self._steer_event.set()
                self.on_event("log", f"⚡ 实时插话纠偏：{text}")
                self.on_event("status", {"state": "running", "text": f"收到新指令，立即转向：{text}"})
                return
            self._stop_task.clear()
            self._steer_event.clear()
            while not self._steer_queue.empty():
                try:
                    self._steer_queue.get_nowait()
                except queue.Empty:
                    break
            prior = self._pending_ask
            self._pending_ask = None
            if prior is not None:
                prev_goal, prev_hist = prior
                combined_goal = f"{prev_goal} (User confirmed/replied: {text}; execute directly without asking again)"
                init_history = list(prev_hist) + [f"User confirmed: {text}"]
            else:
                combined_goal = text
                init_history = []
            self._running = True
            self.on_event("running", True)
            self._worker = threading.Thread(target=self._run_loop, args=(combined_goal, init_history), daemon=True)
            self._worker.start()

    def stop_task(self, *, disarm: bool = False):
        self._stop_task.set()
        self._steer_event.set()
        if disarm:
            try:
                self.backend.stop()
            except Exception:
                pass
            self.on_event("status", {"state": "paused", "text": "已急停并暂停桌面授权（点击 ▶ 或按 F8 恢复）"})
        else:
            self.on_event("status", {"state": "ready", "text": "已停止当前任务（授权保持有效）"})

    def close(self):
        self._stop_task.set()
        self._steer_event.set()
        if self._worker and self._worker.is_alive():
            self._worker.join(2)
        self._client.close()
        if self._owns_surface:
            self.backend.surface.close()

    def _act_with_retry(self, frame_id: str | None, action: dict) -> None:
        current = frame_id
        for attempt in range(3):
            if self._stop_task.is_set() or self._steer_event.is_set():
                return
            if current is None:
                fresh_meta, _ = self.backend.observe()
                current = fresh_meta["frame_id"]
            try:
                self.backend.act(current, action)
                return
            except Refused as exc:
                msg = str(exc)
                if attempt < 2 and ("changed" in msg.lower() or "expired" in msg.lower()):
                    current = None
                    time.sleep(0.06)
                    continue
                raise

    def _run_loop(self, goal: str, initial_history: list[str] | None = None):
        history: list[str] = list(initial_history or [])
        current_goal = goal
        max_steps = max(1, int(self.config.max_steps or 30))
        step_delay = max(0.1, float(self.config.step_delay_s or 0.2))

        try:
            if not self.config.is_configured():
                self.on_event("status", {"state": "error", "text": "请先点击「⚙」配置大模型 API"})
                self.on_event("need_config", None)
                return

            if not self.ensure_armed():
                self.on_event("status", {"state": "paused", "text": "未获得桌面授权，任务已取消"})
                return

            self.on_event("log", f"▶ 开始实时操控：{current_goal}")
            prev_img: Image.Image | None = None

            for step in range(1, max_steps + 1):
                if self._stop_task.is_set():
                    break

                # Drain any mid-task user corrections with highest priority.
                live_correction: str | None = None
                if self._steer_event.is_set():
                    self._steer_event.clear()
                while not self._steer_queue.empty():
                    extra = self._steer_queue.get_nowait()
                    live_correction = extra if not live_correction else f"{live_correction}; {extra}"
                    history.append(f"USER CORRECTION: {extra}")
                    current_goal = f"{current_goal} | PRIORITY CORRECTION: {extra}"

                self.on_event("status", {"state": "running", "text": f"#{step} 捕获实时画面…"})
                try:
                    meta, png = self.backend.observe()
                except Refused as exc:
                    msg = str(exc)
                    if "elevated" in msg.lower():
                        self.on_event("status", {"state": "waiting", "text": "遇到管理员窗口，请切回普通窗口后继续"})
                        self.on_event("log", msg)
                        time.sleep(1.0)
                        continue
                    self.on_event("status", {"state": "paused", "text": f"观察暂停：{msg}"})
                    self.on_event("log", f"观察中止：{msg}")
                    return

                if self._stop_task.is_set():
                    break

                # Compute real visual change % and live OS focus/cursor ground truth.
                last_change_pct: float | None = None
                try:
                    with Image.open(io.BytesIO(png)) as cur_im:
                        cur_rgb = cur_im.convert("RGB")
                        if prev_img is not None:
                            last_change_pct = round(changed_ratio(prev_img, cur_rgb) * 100.0, 2)
                        prev_img = cur_rgb
                except Exception:
                    pass
                os_ctx = None
                ctx_fn = getattr(getattr(self.backend.surface, "driver", None), "desktop_context", None)
                if callable(ctx_fn):
                    try:
                        os_ctx = ctx_fn()
                    except Exception:
                        os_ctx = None

                t0 = time.monotonic()
                self.on_event("status", {"state": "running", "text": f"#{step} {self.config.model} 实时分析中…"})

                def _on_live_thought(partial: str, s=step):
                    self.on_event("status", {"state": "running", "text": f"#{s} {partial}"})

                try:
                    thought, actions = self._client.decide(
                        current_goal,
                        png,
                        history,
                        step,
                        max_steps,
                        conversation=self._conversation,
                        os_context=os_ctx,
                        last_change_pct=last_change_pct,
                        user_correction=live_correction,
                        on_thought=_on_live_thought,
                        cancel_check=lambda: self._stop_task.is_set() or self._steer_event.is_set(),
                    )
                except Exception as exc:
                    self.on_event("status", {"state": "error", "text": f"模型调用失败：{exc}"})
                    self.on_event("log", f"✖ 模型错误：{exc}")
                    return

                if self._stop_task.is_set():
                    break
                if self._steer_event.is_set():
                    continue

                ms = round((time.monotonic() - t0) * 1000)
                if thought:
                    self.on_event("log", f"[{step} · {ms}ms] {thought}")
                    self.on_event("status", {"state": "running", "text": f"#{step} {thought}"})

                current_frame = meta["frame_id"]
                for idx, action in enumerate(actions):
                    if self._stop_task.is_set() or self._steer_event.is_set():
                        break
                    kind = action["kind"]
                    if kind == "done":
                        msg = action.get("message") or "任务已完成"
                        self.on_event("status", {"state": "ready", "text": f"✓ {msg}"})
                        self.on_event("log", f"✓ 完成：{msg}")
                        return
                    if kind == "ask":
                        msg = action.get("message") or "需要你的确认"
                        self._pending_ask = (current_goal, list(history[-8:]))
                        self.on_event("status", {"state": "waiting", "text": f"需要确认：{msg}"})
                        self.on_event("log", f"? 询问：{msg}")
                        return
                    if kind == "wait":
                        secs = float(action.get("seconds", 0.35))
                        history.append(f"wait({secs}s)")
                        self._stop_task.wait(secs)
                        current_frame = None
                        continue

                    try:
                        self._act_with_retry(current_frame, action)
                        current_frame = None
                        history.append(f"{kind}: {action}")
                        self.on_event("log", f"   → {kind} { {k: v for k, v in action.items() if k != 'kind'} }")
                        if idx < len(actions) - 1:
                            self._stop_task.wait(0.08)
                    except Refused as exc:
                        err = str(exc)
                        if "Interrupted by manual input" in err:
                            self.on_event("status", {"state": "ready", "text": "已由你手动接管（授权保留，随时下新指令）"})
                            self.on_event("log", "✋ 人工接管：当前任务已让位给用户。")
                            return
                        if "elevated" in err.lower():
                            self.on_event("status", {"state": "waiting", "text": "管理员窗口拦截输入，请切回普通窗口"})
                            history.append("blocked by elevated window")
                            time.sleep(1.0)
                            break
                        history.append(f"action refused ({err}); re-observing")
                        self.on_event("log", f"↻ 动作被拒，重采帧调整：{err}")
                        break

                if not self._steer_event.is_set():
                    self._stop_task.wait(step_delay)

            else:
                self.on_event("status", {"state": "waiting", "text": f"已达最大步数 ({max_steps})，可继续输入指令"})
                self.on_event("log", f"达到最大步数上限 ({max_steps})。")
        finally:
            with self._lock:
                self._running = False
            self.on_event("running", False)


class LiveVoiceController:
    """Streams local X-ASR microphone input directly into the floating overlay."""

    def __init__(self, on_partial, on_final, on_stop_word, on_state):
        self.on_partial = on_partial
        self.on_final = on_final
        self.on_stop_word = on_stop_word
        self.on_state = on_state
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.active = False

    def toggle(self):
        if self.active:
            self.stop()
        else:
            self.start()

    def start(self):
        if self.active:
            return
        self._stop.clear()
        self.active = True
        self.on_state(True, "正在加载本机语音模型…")
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def stop(self):
        self._stop.set()
        self.active = False
        self.on_state(False, "")

    def _run(self):
        try:
            import sounddevice as sd
            from asr import Decoder, engine

            eng = engine()
            decoder = Decoder(eng)
            rate = int(sd.query_devices(kind="input")["default_samplerate"])
            blocks: queue.Queue = queue.Queue(maxsize=16)

            def callback(samples, count, timer, status):
                if not self._stop.is_set() and not status:
                    try:
                        blocks.put_nowait(samples[:, 0].copy())
                    except queue.Full:
                        pass

            self.on_state(True, "正在聆听语音（说「停」可随时急停）…")
            with sd.InputStream(channels=1, dtype="float32", samplerate=rate,
                                blocksize=round(rate * 0.04), callback=callback):
                while not self._stop.is_set():
                    try:
                        block = blocks.get(timeout=0.15)
                    except queue.Empty:
                        continue
                    for item in decoder.feed(block, rate):
                        text = (item.get("text") or "").strip()
                        if item.get("stopped"):
                            self.on_stop_word(text or "停")
                            continue
                        if item.get("final") and text:
                            self.on_final(text)
                        elif text:
                            self.on_partial(text)
        except Exception as exc:
            self.on_state(False, f"语音启动失败：{exc}")
        finally:
            self.active = False
            self.on_state(False, "")
