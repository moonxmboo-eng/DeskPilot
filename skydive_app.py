"""Skydive-style standalone always-on-top floating desktop overlay for DeskPilot.

Features:
  - Invisible to screen capture (Win32 WDA_EXCLUDEFROMCAPTURE) so the model sees clean desktop frames
  - Provider-agnostic multimodal model loop (OpenAI-compatible / Gemini / Anthropic / local VLM)
  - Real-time text input (supports mid-task steering) + local X-ASR Mandarin/English voice button
  - One-time persistent desktop authorization + instant stop (button / F9 / Double Escape / physical input)
"""
from __future__ import annotations

import ctypes
import os
import queue
import tkinter as tk
from tkinter import ttk

from agent_llm import ModelConfig, load_config, save_config
from agent_loop import DesktopAgent, LiveVoiceController


WDA_EXCLUDEFROMCAPTURE = 0x00000011

COLORS = {
    "bg": "#151922",
    "surface": "#1E2433",
    "border": "#2E374B",
    "text": "#EDF2F7",
    "muted": "#8FA0BC",
    "accent": "#4F8CFF",
    "accent_hover": "#6BA0FF",
    "green": "#2ECC71",
    "blue": "#4F8CFF",
    "amber": "#F5B041",
    "red": "#E74C3C",
    "mic_on": "#E55353",
}


def _enable_dpi_awareness():
    if os.name != "nt":
        return
    try:
        ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
    except Exception:
        try:
            ctypes.windll.shcore.SetProcessDpiAwareness(2)
        except Exception:
            pass


def _exclude_from_capture(widget: tk.Misc):
    """Hide overlay from BitBlt/WGC screenshots while keeping it visible on screen."""
    if os.name != "nt":
        return
    try:
        widget.update_idletasks()
        hwnd = ctypes.windll.user32.GetParent(widget.winfo_id()) or widget.winfo_id()
        ctypes.windll.user32.SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
    except Exception:
        pass


class SettingsDialog(tk.Toplevel):
    """Quick model configuration modal with 1-click provider presets."""

    PRESETS = {
        "OpenAI": ("openai", "https://api.openai.com/v1", "gpt-4o"),
        "Gemini 原生": ("gemini", "https://generativelanguage.googleapis.com/v1beta", "gemini-2.5-flash"),
        "Claude 原生": ("anthropic", "https://api.anthropic.com/v1", "claude-sonnet-4-20250514"),
        "本地模型": ("openai", "http://127.0.0.1:18871/v1", "qwen2.5-vl"),
    }

    def __init__(self, master, config: ModelConfig, on_save):
        super().__init__(master)
        self.title("DeskPilot · 通用多模态模型设置")
        self.configure(bg=COLORS["bg"])
        self.attributes("-topmost", True)
        self.resizable(False, False)
        self.on_save = on_save
        self.config_obj = config

        pad = {"padx": 12, "pady": 6}
        preset_frame = tk.Frame(self, bg=COLORS["bg"])
        preset_frame.pack(fill="x", padx=12, pady=(12, 4))
        tk.Label(preset_frame, text="快捷预设：", bg=COLORS["bg"], fg=COLORS["muted"],
                 font=("Microsoft YaHei UI", 9)).pack(side="left")
        for label, values in self.PRESETS.items():
            btn = tk.Button(
                preset_frame, text=label, bg=COLORS["surface"], fg=COLORS["text"],
                activebackground=COLORS["accent"], activeforeground="white",
                relief="flat", bd=0, padx=8, pady=3, font=("Microsoft YaHei UI", 9),
                command=lambda v=values: self._apply_preset(*v),
            )
            btn.pack(side="left", padx=3)

        form = tk.Frame(self, bg=COLORS["bg"])
        form.pack(fill="both", expand=True, padx=12, pady=6)

        self.var_provider = tk.StringVar(value=config.provider)
        self.var_base = tk.StringVar(value=config.base_url)
        self.var_model = tk.StringVar(value=config.model)
        self.var_key = tk.StringVar(value=config.api_key)
        self.var_steps = tk.StringVar(value=str(config.max_steps))

        rows = [
            ("协议类型", ttk.Combobox(form, textvariable=self.var_provider,
                                      values=("auto", "openai", "gemini", "anthropic"),
                                      state="readonly", width=42)),
            ("Base URL", tk.Entry(form, textvariable=self.var_base, bg=COLORS["surface"],
                                  fg=COLORS["text"], insertbackground="white", relief="flat", width=45)),
            ("模型名称", tk.Entry(form, textvariable=self.var_model, bg=COLORS["surface"],
                                  fg=COLORS["text"], insertbackground="white", relief="flat", width=45)),
            ("API Key", tk.Entry(form, textvariable=self.var_key, show="*", bg=COLORS["surface"],
                                 fg=COLORS["text"], insertbackground="white", relief="flat", width=45)),
            ("最大步数", tk.Entry(form, textvariable=self.var_steps, bg=COLORS["surface"],
                                  fg=COLORS["text"], insertbackground="white", relief="flat", width=12)),
        ]
        for r, (label, widget) in enumerate(rows):
            tk.Label(form, text=label, bg=COLORS["bg"], fg=COLORS["text"],
                     font=("Microsoft YaHei UI", 9), anchor="w", width=10).grid(row=r, column=0, sticky="w", pady=5)
            widget.grid(row=r, column=1, sticky="w", pady=5, ipady=4)

        btns = tk.Frame(self, bg=COLORS["bg"])
        btns.pack(fill="x", **pad)
        tk.Button(
            btns, text="取消", bg=COLORS["surface"], fg=COLORS["text"], relief="flat",
            padx=14, pady=5, font=("Microsoft YaHei UI", 9), command=self.destroy,
        ).pack(side="right", padx=(6, 0))
        tk.Button(
            btns, text="保存配置", bg=COLORS["accent"], fg="white", relief="flat",
            padx=14, pady=5, font=("Microsoft YaHei UI", 9, "bold"), command=self._save,
        ).pack(side="right")

        self.update_idletasks()
        sw, sh = self.winfo_screenwidth(), self.winfo_screenheight()
        w, h = self.winfo_reqwidth(), self.winfo_reqheight()
        self.geometry(f"+{(sw - w) // 2}+{(sh - h) // 2 - 40}")
        _exclude_from_capture(self)
        self.grab_set()

    def _apply_preset(self, provider, base_url, model):
        self.var_provider.set(provider)
        self.var_base.set(base_url)
        self.var_model.set(model)

    def _save(self):
        try:
            steps = max(1, min(100, int(self.var_steps.get().strip() or "25")))
        except ValueError:
            steps = 25
        updated = ModelConfig(
            provider=self.var_provider.get().strip() or "auto",
            base_url=self.var_base.get().strip(),
            model=self.var_model.get().strip(),
            api_key=self.var_key.get().strip(),
            max_steps=steps,
            step_delay_s=self.config_obj.step_delay_s,
            jpeg_quality=self.config_obj.jpeg_quality,
            timeout_s=self.config_obj.timeout_s,
        )
        save_config(updated)
        self.on_save(updated)
        self.destroy()


class SkydiveOverlayApp:
    """Always-on-top Skydive floating bar driving DesktopAgent + LiveVoiceController."""

    def __init__(self):
        _enable_dpi_awareness()
        self.root = tk.Tk()
        self.root.title("DeskPilot")
        self.root.overrideredirect(True)
        self.root.attributes("-topmost", True)
        self.root.configure(bg=COLORS["border"])

        self._events: queue.Queue = queue.Queue()
        self.config = load_config()
        self.agent = DesktopAgent(self.config, self._push_event)
        self.voice = LiveVoiceController(
            on_partial=lambda t: self._push_event("voice_partial", t),
            on_final=lambda t: self._push_event("voice_final", t),
            on_stop_word=lambda t: self._push_event("voice_stop", t),
            on_state=lambda on, msg: self._push_event("voice_state", (on, msg)),
        )
        self._drag_offset = (0, 0)
        self._log_open = False
        self._settings_win = None

        self._build_ui()
        self._place_bottom_center()
        _exclude_from_capture(self.root)
        self._refresh_initial_status()
        self.root.after(60, self._poll_events)

    def _build_ui(self):
        outer = tk.Frame(self.root, bg=COLORS["bg"], padx=10, pady=8)
        outer.pack(fill="both", expand=True, padx=1, pady=1)

        # Top compact status / thought strip
        status_row = tk.Frame(outer, bg=COLORS["bg"])
        status_row.pack(fill="x", pady=(0, 6))

        self.dot = tk.Canvas(status_row, width=10, height=10, bg=COLORS["bg"], highlightthickness=0)
        self.dot_id = self.dot.create_oval(1, 1, 9, 9, fill=COLORS["green"], outline="")
        self.dot.pack(side="left", padx=(0, 6))

        self.status_label = tk.Label(
            status_row, text="就绪 · 全桌面模式", bg=COLORS["bg"], fg=COLORS["muted"],
            font=("Microsoft YaHei UI", 9), anchor="w",
        )
        self.status_label.pack(side="left", fill="x", expand=True)

        self.model_badge = tk.Label(
            status_row, text=self._badge_text(), bg=COLORS["surface"], fg=COLORS["muted"],
            font=("Consolas", 8), padx=6, pady=1,
        )
        self.model_badge.pack(side="right", padx=(6, 4))

        self.btn_log = tk.Button(
            status_row, text="日志 ▾", bg=COLORS["bg"], fg=COLORS["muted"],
            activebackground=COLORS["surface"], activeforeground=COLORS["text"],
            relief="flat", bd=0, font=("Microsoft YaHei UI", 8), command=self._toggle_log,
        )
        self.btn_log.pack(side="right", padx=2)

        btn_close = tk.Button(
            status_row, text="×", bg=COLORS["bg"], fg=COLORS["muted"],
            activebackground=COLORS["red"], activeforeground="white",
            relief="flat", bd=0, font=("Microsoft YaHei UI", 10, "bold"),
            padx=5, command=self._quit,
        )
        btn_close.pack(side="right")

        # Main floating control bar
        bar = tk.Frame(outer, bg=COLORS["bg"])
        bar.pack(fill="x")

        grip = tk.Label(
            bar, text="⋮⋮ DeskPilot", bg=COLORS["bg"], fg=COLORS["text"],
            font=("Microsoft YaHei UI", 9, "bold"), cursor="fleur", padx=4,
        )
        grip.pack(side="left", padx=(0, 8))
        for w in (grip, status_row, self.status_label):
            w.bind("<ButtonPress-1>", self._start_drag)
            w.bind("<B1-Motion>", self._do_drag)

        self.input_var = tk.StringVar()
        self.entry = tk.Entry(
            bar, textvariable=self.input_var, bg=COLORS["surface"], fg=COLORS["text"],
            insertbackground="white", relief="flat", bd=0, width=48,
            font=("Microsoft YaHei UI", 10),
        )
        self.entry.pack(side="left", fill="x", expand=True, ipady=6, ipadx=8)
        self.entry.bind("<Return>", lambda _e: self._submit_text())

        self.btn_send = tk.Button(
            bar, text="执行", bg=COLORS["accent"], fg="white",
            activebackground=COLORS["accent_hover"], activeforeground="white",
            relief="flat", bd=0, padx=12, pady=5, font=("Microsoft YaHei UI", 9, "bold"),
            command=self._submit_text,
        )
        self.btn_send.pack(side="left", padx=(6, 0))

        self.btn_mic = tk.Button(
            bar, text="🎤", bg=COLORS["surface"], fg=COLORS["text"],
            activebackground=COLORS["mic_on"], activeforeground="white",
            relief="flat", bd=0, padx=9, pady=5, font=("Segoe UI Emoji", 10),
            command=self.voice.toggle,
        )
        self.btn_mic.pack(side="left", padx=(5, 0))

        self.btn_stop = tk.Button(
            bar, text="⏹ 停止", bg=COLORS["surface"], fg=COLORS["amber"],
            activebackground=COLORS["red"], activeforeground="white",
            relief="flat", bd=0, padx=9, pady=5, font=("Microsoft YaHei UI", 9),
            command=lambda: self.agent.stop_task(disarm=False),
        )
        self.btn_stop.pack(side="left", padx=(5, 0))

        self.btn_cfg = tk.Button(
            bar, text="⚙", bg=COLORS["surface"], fg=COLORS["text"],
            activebackground=COLORS["accent"], activeforeground="white",
            relief="flat", bd=0, padx=9, pady=5, font=("Segoe UI Symbol", 10),
            command=self._open_settings,
        )
        self.btn_cfg.pack(side="left", padx=(5, 0))

        # Collapsible log drawer
        self.log_frame = tk.Frame(outer, bg=COLORS["surface"])
        self.log_text = tk.Text(
            self.log_frame, height=8, bg=COLORS["surface"], fg=COLORS["text"],
            relief="flat", bd=0, font=("Consolas", 9), wrap="word", state="disabled",
        )
        self.log_text.pack(fill="both", expand=True, padx=6, pady=6)

    def _badge_text(self) -> str:
        if not self.config.is_configured():
            return "未配置模型"
        return f"{self.config.resolved_provider()}:{self.config.model}"

    def _place_bottom_center(self):
        self.root.update_idletasks()
        sw, sh = self.root.winfo_screenwidth(), self.root.winfo_screenheight()
        w = max(720, self.root.winfo_reqwidth())
        h = self.root.winfo_reqheight()
        x = (sw - w) // 2
        y = sh - h - 72
        self.root.geometry(f"{w}x{h}+{x}+{y}")

    def _start_drag(self, event):
        self._drag_offset = (event.x_root - self.root.winfo_x(), event.y_root - self.root.winfo_y())

    def _do_drag(self, event):
        nx = event.x_root - self._drag_offset[0]
        ny = event.y_root - self._drag_offset[1]
        self.root.geometry(f"+{nx}+{ny}")

    def _toggle_log(self):
        self._log_open = not self._log_open
        if self._log_open:
            self.log_frame.pack(fill="both", expand=True, pady=(8, 0))
            self.btn_log.configure(text="日志 ▴")
        else:
            self.log_frame.pack_forget()
            self.btn_log.configure(text="日志 ▾")
        self.root.update_idletasks()
        w = self.root.winfo_width()
        h = self.root.winfo_reqheight()
        self.root.geometry(f"{w}x{h}")

    def _append_log(self, line: str):
        self.log_text.configure(state="normal")
        self.log_text.insert("end", line + "\n")
        self.log_text.see("end")
        self.log_text.configure(state="disabled")

    def _set_status(self, state: str, text: str):
        color = {
            "ready": COLORS["green"],
            "running": COLORS["blue"],
            "waiting": COLORS["amber"],
            "paused": COLORS["amber"],
            "error": COLORS["red"],
        }.get(state, COLORS["muted"])
        self.dot.itemconfig(self.dot_id, fill=color)
        self.status_label.configure(text=text)

    def _refresh_initial_status(self):
        st = self.agent.status()
        integrity = st.get("uipi", {}).get("self", "unknown")
        armed = st.get("armed", False)
        if not self.config.is_configured():
            self._set_status("waiting", f"请点击「⚙」配置通用多模态模型 API（{integrity}）")
        elif armed:
            self._set_status("ready", f"已就绪（一次授权生效 · {integrity}）— 输入指令或点击 🎤 说话")
        else:
            self._set_status("waiting", f"待首次授权（{integrity}）— 输入指令或按 F8 开始")
        self._append_log(f"后端：{st.get('backend')} | 权限：{integrity} | 版本：{st.get('build', 'Skydive-r5')}")

    def _submit_text(self):
        text = self.input_var.get().strip()
        if not text:
            return
        self.input_var.set("")
        self.agent.submit(text)

    def _open_settings(self):
        if self._settings_win and self._settings_win.winfo_exists():
            self._settings_win.lift()
            return
        self._settings_win = SettingsDialog(self.root, self.config, self._on_config_saved)

    def _on_config_saved(self, new_cfg: ModelConfig):
        self.config = new_cfg
        self.agent.update_config(new_cfg)
        self.model_badge.configure(text=self._badge_text())
        self._set_status("ready", f"已保存模型配置：{self._badge_text()}")
        self._append_log(f"更新配置：{new_cfg.resolved_provider()} | {new_cfg.base_url} | {new_cfg.model}")

    def _push_event(self, kind: str, payload):
        self._events.put((kind, payload))

    def _poll_events(self):
        while True:
            try:
                kind, payload = self._events.get_nowait()
            except queue.Empty:
                break
            if kind == "status":
                self._set_status(payload["state"], payload["text"])
            elif kind == "log":
                self._append_log(str(payload))
            elif kind == "need_config":
                self._open_settings()
            elif kind == "voice_partial":
                self.input_var.set(payload)
            elif kind == "voice_final":
                self.input_var.set("")
                self._append_log(f"🎤 语音指令：{payload}")
                self.agent.submit(payload)
            elif kind == "voice_stop":
                self._append_log(f"🎤 语音急停：{payload}")
                self.agent.stop_task(disarm=False)
            elif kind == "voice_state":
                on, msg = payload
                self.btn_mic.configure(bg=COLORS["mic_on"] if on else COLORS["surface"])
                if msg:
                    self._set_status("running" if on else "ready", msg)
        self.root.after(60, self._poll_events)

    def _quit(self):
        try:
            self.voice.stop()
            self.agent.close()
        finally:
            self.root.destroy()

    def run(self):
        self.root.mainloop()


if __name__ == "__main__":
    SkydiveOverlayApp().run()
