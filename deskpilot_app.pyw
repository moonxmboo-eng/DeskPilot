"""DeskPilot Desktop App: pure Windows desktop executor + minimalist floating pill + local Agent takeover.

Zero external LLM APIs. Zero homemade agent loop.
  - Ultra-compact floating input pill (~450x46px) at bottom center:
      [Status Orb (drag / double-click Settings / right-click menu)] [Compact Input] [Voice 🎙] [Send ➤ / Stop ■]
  - Delegates all thinking, context, caching, memory, and tools directly to the user's local Agent CLI
    (Codex CLI / Claude Code / custom CLI) via LocalAgentBridge.
  - Hosts the Medium-integrity local execution daemon (`DeskPilot.exe screen|run|status|stop`).
  - Model replies float cleanly in a separate no-activate bubble ABOVE the pill.
"""
from __future__ import annotations

import ctypes
import math
import os
import queue
import threading
import time
import tkinter as tk

from agent_loop import LiveVoiceController
from daemon import DaemonServer, DaemonService
from live import LiveSurface
from local_agent_bridge import (
    BridgeConfig,
    LocalAgentBridge,
    load_bridge_config,
    save_bridge_config,
)


WDA_EXCLUDEFROMCAPTURE = 0x00000011
DWMWA_WINDOW_CORNER_PREFERENCE = 33
DWMWA_BORDER_COLOR = 34
DWMWCP_ROUND = 2

THEME = {
    "bg": "#0F1219",
    "card": "#151A24",
    "input_bg": "#181E2B",
    "input_focus": "#1D2434",
    "hover": "#232C40",
    "divider": "#263042",
    "text": "#F1F5F9",
    "subtext": "#94A3B8",
    "placeholder": "#5F6C84",
    "accent": "#3B82F6",
    "accent_hover": "#60A5FA",
    "green": "#10B981",
    "amber": "#F59E0B",
    "red": "#EF4444",
    "red_hover": "#F87171",
    "coral": "#F43F5E",
}

BORDER_COLORS = {
    "ready": 0x00423026,
    "running": 0x00F6823B,
    "waiting": 0x000B9EF5,
    "paused": 0x00444455,
    "listening": 0x005E3FF4,
    "error": 0x004444EF,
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


def _hwnd_for(widget: tk.Misc) -> int:
    widget.update_idletasks()
    return ctypes.windll.user32.GetParent(widget.winfo_id()) or widget.winfo_id()


def _style_win11_window(widget: tk.Misc, border_colorref: int = BORDER_COLORS["ready"]):
    if os.name != "nt":
        return
    try:
        hwnd = _hwnd_for(widget)
        ctypes.windll.user32.SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
        dwm = ctypes.windll.dwmapi
        pref = ctypes.c_int(DWMWCP_ROUND)
        dwm.DwmSetWindowAttribute(
            hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, ctypes.byref(pref), ctypes.sizeof(pref)
        )
        col = ctypes.c_uint(border_colorref)
        dwm.DwmSetWindowAttribute(
            hwnd, DWMWA_BORDER_COLOR, ctypes.byref(col), ctypes.sizeof(col)
        )
    except Exception:
        pass


def _set_dwm_border(widget: tk.Misc, colorref: int):
    if os.name != "nt":
        return
    try:
        hwnd = _hwnd_for(widget)
        col = ctypes.c_uint(colorref)
        ctypes.windll.dwmapi.DwmSetWindowAttribute(
            hwnd, DWMWA_BORDER_COLOR, ctypes.byref(col), ctypes.sizeof(col)
        )
    except Exception:
        pass


def _make_noactivate(widget: tk.Misc):
    if os.name != "nt":
        return
    try:
        hwnd = _hwnd_for(widget)
        GWL_EXSTYLE = -20
        WS_EX_NOACTIVATE = 0x08000000
        WS_EX_TOOLWINDOW = 0x00000080
        user32 = ctypes.windll.user32
        style = user32.GetWindowLongW(hwnd, GWL_EXSTYLE)
        user32.SetWindowLongW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
    except Exception:
        pass


def _show_noactivate(widget: tk.Misc):
    if os.name != "nt":
        widget.deiconify()
        return
    try:
        hwnd = _hwnd_for(widget)
        ctypes.windll.user32.ShowWindow(hwnd, 4)  # SW_SHOWNOACTIVATE
    except Exception:
        widget.deiconify()


class PillButton(tk.Canvas):
    """Anti-aliased rounded icon/text pill button with smooth hover transitions."""

    def __init__(
        self,
        parent,
        text: str,
        command,
        *,
        width: int = 32,
        height: int = 32,
        radius: int = 11,
        bg: str = THEME["card"],
        hover_bg: str = THEME["hover"],
        fg: str = THEME["text"],
        font=("Segoe UI Symbol", 10),
        parent_bg: str = THEME["bg"],
    ):
        super().__init__(
            parent,
            width=width,
            height=height,
            bg=parent_bg,
            highlightthickness=0,
            bd=0,
            cursor="hand2",
        )
        self._cmd = command
        self._btn_w = width
        self._btn_h = height
        self._r = radius
        self._bg = bg
        self._hover_bg = hover_bg
        self._fg = fg
        self._text = text
        self._font = font
        self._hovered = False
        self._draw()
        self.bind("<Enter>", self._on_enter)
        self.bind("<Leave>", self._on_leave)
        self.bind("<ButtonRelease-1>", lambda _e: self._cmd())

    def _rounded_rect(self, x1, y1, x2, y2, r, **kwargs):
        points = [
            x1 + r, y1, x2 - r, y1,
            x2, y1, x2, y1 + r,
            x2, y2 - r, x2, y2,
            x2 - r, y2, x1 + r, y2,
            x1, y2, x1, y2 - r,
            x1, y1 + r, x1, y1,
        ]
        return self.create_polygon(points, smooth=True, splinesteps=18, **kwargs)

    def _draw(self):
        self.delete("all")
        fill = self._hover_bg if self._hovered else self._bg
        self._rounded_rect(1, 1, self._btn_w - 1, self._btn_h - 1, self._r, fill=fill, outline="")
        self.create_text(
            self._btn_w // 2,
            self._btn_h // 2,
            text=self._text,
            fill=self._fg,
            font=self._font,
        )

    def _on_enter(self, _e):
        self._hovered = True
        self._draw()

    def _on_leave(self, _e):
        self._hovered = False
        self._draw()

    def set_style(self, *, text=None, bg=None, hover_bg=None, fg=None):
        if text is not None:
            self._text = text
        if bg is not None:
            self._bg = bg
        if hover_bg is not None:
            self._hover_bg = hover_bg
        if fg is not None:
            self._fg = fg
        self._draw()


class DeskPilotDesktopApp:
    """Pure desktop executor HUD controlled by the user's native local Agent CLI."""

    PLACEHOLDER = "发给本地 Agent，右键打开设置…"

    def __init__(self):
        _enable_dpi_awareness()
        self._cleanup_previous_instance()

        self.root = tk.Tk()
        self.root.title("DeskPilot")
        self.root.overrideredirect(True)
        self.root.attributes("-topmost", True)
        self.root.configure(bg=THEME["bg"])

        self._events: queue.Queue = queue.Queue()
        self._drag_offset = (0, 0)
        self._settings_win: tk.Toplevel | None = None
        self._settings_log_text: tk.Text | None = None
        self._log_history: list[str] = []
        self._bubble_win: tk.Toplevel | None = None
        self._bubble_label: tk.Label | None = None
        self._bubble_dot: tk.Canvas | None = None
        self._bubble_dot_id: int | None = None
        self._bubble_hide_after: str | None = None

        self._state = "ready"
        self._running = False
        self._listening = False
        self._pulse_phase = 0.0
        self._placeholder_active = True
        self._last_external_hwnd: int = 0

        self.bridge_cfg: BridgeConfig = load_bridge_config()

        # Pure Medium-integrity desktop executor daemon (`DeskPilot.exe screen|run|status|stop`)
        self.surface = LiveSurface(scope="desktop")
        self.service = DaemonService(self.surface, voice=True, on_activity=self._on_activity)
        self.server = DaemonServer(self.service, port=0)
        self.server.write_state()
        self._server_thread = threading.Thread(target=self.server.httpd.serve_forever, daemon=True)
        self._server_thread.start()

        # Native local Agent bridge (Codex / Claude / custom CLI — zero external LLM APIs!)
        self.bridge = LocalAgentBridge(self.bridge_cfg, on_event=self._push)

        self.voice = LiveVoiceController(
            on_partial=lambda t: self._push("voice_partial", t),
            on_final=lambda t: self._push("voice_final", t),
            on_stop_word=lambda t: self._push("voice_stop", t),
            on_state=lambda on, msg: self._push("voice_state", (on, msg)),
        )

        self._build_pill()
        self._build_context_menu()
        self._place_bottom_center()
        self.root.deiconify()
        self.root.lift()
        self.root.update()
        _style_win11_window(self.root, BORDER_COLORS["ready"])

        self.root.after(60, self._poll_events)
        self.root.after(65, self._animate_orb)
        self.root.after(400, self._periodic_sync)
        self.bridge.warmup()

    # ── Ultra-compact floating input pill ────────────────────────────────────

    def _build_pill(self):
        bar = tk.Frame(self.root, bg=THEME["bg"], padx=10, pady=7)
        bar.pack(fill="both", expand=True)

        self.orb = tk.Canvas(
            bar, width=22, height=32, bg=THEME["bg"], highlightthickness=0, cursor="fleur"
        )
        self.orb.pack(side="left", padx=(0, 8))
        self.orb_halo = self.orb.create_oval(4, 9, 18, 23, fill="", outline=THEME["divider"], width=1.2)
        self.orb_core = self.orb.create_oval(7, 12, 15, 20, fill=THEME["green"], outline="")

        # Pack right-side action buttons FIRST so they are never clipped at any Windows DPI.
        self.btn_send = PillButton(
            bar,
            "➤",
            self._on_send_or_stop,
            width=34,
            height=32,
            radius=11,
            bg=THEME["accent"],
            hover_bg=THEME["accent_hover"],
            fg="white",
            font=("Segoe UI Symbol", 11, "bold"),
        )
        self.btn_send.pack(side="right")

        self.btn_mic = PillButton(
            bar,
            "🎙",
            self.voice.toggle,
            width=32,
            height=32,
            radius=11,
            bg=THEME["card"],
            hover_bg=THEME["hover"],
            fg=THEME["text"],
            font=("Segoe UI Emoji", 10),
        )
        self.btn_mic.pack(side="right", padx=(0, 6))

        self.input_shell = tk.Frame(
            bar,
            bg=THEME["input_bg"],
            highlightbackground=THEME["divider"],
            highlightcolor=THEME["accent"],
            highlightthickness=1,
            padx=10,
            pady=4,
        )
        self.input_shell.pack(side="left", fill="x", expand=True, padx=(0, 8))

        self.input_var = tk.StringVar()
        self.entry = tk.Entry(
            self.input_shell,
            textvariable=self.input_var,
            bg=THEME["input_bg"],
            fg=THEME["placeholder"],
            insertbackground=THEME["accent_hover"],
            selectbackground=THEME["accent"],
            selectforeground="white",
            relief="flat",
            bd=0,
            width=1,
            font=("Microsoft YaHei UI", 10),
        )
        self.entry.insert(0, self.PLACEHOLDER)
        self.entry.pack(fill="x", expand=True, ipady=2)
        self.entry.bind("<FocusIn>", self._on_focus_in)
        self.entry.bind("<FocusOut>", self._on_focus_out)
        self.entry.bind("<Return>", lambda _e: self._submit_input())
        self.entry.bind("<Escape>", lambda _e: self.bridge.stop())
        self.entry.bind("<Control-comma>", lambda _e: self._open_settings())

        for target in (bar, self.orb):
            target.bind("<ButtonPress-1>", self._start_drag)
            target.bind("<B1-Motion>", self._do_drag)
        self.orb.bind("<Double-Button-1>", lambda _e: self._open_settings())
        for target in (bar, self.orb, self.input_shell, self.entry, self.btn_mic, self.btn_send):
            target.bind("<Button-3>", self._show_context_menu)

    def _build_context_menu(self):
        self.menu = tk.Menu(
            self.root,
            tearoff=0,
            bg=THEME["card"],
            fg=THEME["text"],
            activebackground=THEME["accent"],
            activeforeground="white",
            bd=0,
            font=("Microsoft YaHei UI", 9),
        )
        self.menu.add_command(label="⚙  本地 Agent 与日志设置…", command=self._open_settings)
        self.menu.add_command(label="🧹  重置 Agent 会话", command=self.bridge.reset_session)
        self.menu.add_command(label="⏸  暂停 / 恢复桌面授权", command=self._toggle_arm)
        self.menu.add_separator()
        self.menu.add_command(label="✕  退出 DeskPilot", command=self._quit)

    def _show_context_menu(self, event):
        try:
            self.menu.tk_popup(event.x_root, event.y_root)
        finally:
            self.menu.grab_release()

    # ── Separate no-activate floating reply bubble (ABOVE pill) ──────────────

    def _ensure_bubble(self):
        if self._bubble_win and self._bubble_win.winfo_exists():
            return
        win = tk.Toplevel(self.root)
        win.overrideredirect(True)
        win.attributes("-topmost", True)
        win.configure(bg=THEME["card"])

        frame = tk.Frame(win, bg=THEME["card"], padx=12, pady=8)
        frame.pack(fill="both", expand=True)

        dot = tk.Canvas(frame, width=10, height=10, bg=THEME["card"], highlightthickness=0)
        dot_id = dot.create_oval(1, 1, 9, 9, fill=THEME["accent"], outline="")
        dot.pack(side="left", padx=(0, 8), pady=(3, 0), anchor="n")

        lbl = tk.Label(
            frame,
            text="",
            bg=THEME["card"],
            fg=THEME["text"],
            font=("Microsoft YaHei UI", 9),
            justify="left",
            anchor="w",
            wraplength=400,
        )
        lbl.pack(side="left", fill="x", expand=True)

        dismiss = tk.Label(
            frame,
            text="✕",
            bg=THEME["card"],
            fg=THEME["placeholder"],
            font=("Segoe UI", 8),
            cursor="hand2",
            padx=4,
        )
        dismiss.pack(side="right", anchor="n", padx=(8, 0))
        dismiss.bind("<Button-1>", lambda _e: self._hide_bubble())

        self._bubble_win = win
        self._bubble_label = lbl
        self._bubble_dot = dot
        self._bubble_dot_id = dot_id

    def _position_bubble(self):
        if not (self._bubble_win and self._bubble_win.winfo_exists()):
            return
        self._bubble_win.update_idletasks()
        bw = min(460, max(240, self._bubble_win.winfo_reqwidth()))
        bh = self._bubble_win.winfo_reqheight()
        rx = self.root.winfo_x()
        ry = self.root.winfo_y()
        rw = self.root.winfo_width()
        x = max(16, rx + (rw - bw) // 2)
        y = max(24, ry - bh - 10)
        self._bubble_win.geometry(f"{bw}x{bh}+{x}+{y}")

    def _show_bubble(self, state: str, text: str, *, auto_hide_ms: int | None = None):
        if self._bubble_hide_after:
            try:
                self.root.after_cancel(self._bubble_hide_after)
            except Exception:
                pass
            self._bubble_hide_after = None

        self._ensure_bubble()
        assert self._bubble_win and self._bubble_label and self._bubble_dot and self._bubble_dot_id is not None
        color = {
            "ready": THEME["green"],
            "running": THEME["accent"],
            "waiting": THEME["amber"],
            "paused": THEME["placeholder"],
            "listening": THEME["coral"],
            "error": THEME["red"],
        }.get(state, THEME["accent"])
        self._bubble_dot.itemconfig(self._bubble_dot_id, fill=color)
        self._bubble_label.configure(text=text)
        self._position_bubble()
        _make_noactivate(self._bubble_win)
        _show_noactivate(self._bubble_win)
        _style_win11_window(self._bubble_win, BORDER_COLORS.get(state, BORDER_COLORS["ready"]))

        if auto_hide_ms:
            self._bubble_hide_after = self.root.after(auto_hide_ms, self._hide_bubble)

    def _hide_bubble(self):
        if self._bubble_hide_after:
            try:
                self.root.after_cancel(self._bubble_hide_after)
            except Exception:
                pass
            self._bubble_hide_after = None
        if self._bubble_win and self._bubble_win.winfo_exists():
            self._bubble_win.withdraw()

    # ── Focus, Drag & Orb Animation ──────────────────────────────────────────

    def _on_focus_in(self, _e):
        self.input_shell.configure(bg=THEME["input_focus"], highlightbackground=THEME["accent"])
        self.entry.configure(bg=THEME["input_focus"])
        if self._placeholder_active:
            self.entry.delete(0, "end")
            self.entry.configure(fg=THEME["text"])
            self._placeholder_active = False

    def _on_focus_out(self, _e):
        self.input_shell.configure(bg=THEME["input_bg"], highlightbackground=THEME["divider"])
        self.entry.configure(bg=THEME["input_bg"])
        if not self.input_var.get().strip():
            self._placeholder_active = True
            self.entry.delete(0, "end")
            self.entry.insert(0, self.PLACEHOLDER)
            self.entry.configure(fg=THEME["placeholder"])

    def _place_bottom_center(self):
        self.root.update_idletasks()
        sw, sh = self.root.winfo_screenwidth(), self.root.winfo_screenheight()
        w = 460
        h = max(46, self.root.winfo_reqheight())
        self.root.geometry(f"{w}x{h}+{(sw - w) // 2}+{sh - h - 64}")

    def _start_drag(self, event):
        self._drag_offset = (event.x_root - self.root.winfo_x(), event.y_root - self.root.winfo_y())

    def _do_drag(self, event):
        self.root.geometry(f"+{event.x_root - self._drag_offset[0]}+{event.y_root - self._drag_offset[1]}")
        if self._bubble_win and self._bubble_win.winfo_exists() and self._bubble_win.state() == "normal":
            self._position_bubble()

    def _animate_orb(self):
        color = {
            "ready": THEME["green"],
            "running": THEME["accent"],
            "waiting": THEME["amber"],
            "paused": THEME["placeholder"],
            "listening": THEME["coral"],
            "error": THEME["red"],
        }.get(self._state, THEME["green"])

        self._pulse_phase += 0.22 if (self._running or self._listening) else 0.08
        pulse = (math.sin(self._pulse_phase) + 1.0) * 0.5
        if self._running or self._listening:
            pad = 1.5 + pulse * 3.5
            self.orb.coords(self.orb_halo, 11 - (5 + pad), 16 - (5 + pad), 11 + (5 + pad), 16 + (5 + pad))
            self.orb.itemconfig(self.orb_halo, outline=color, width=1.5)
        else:
            self.orb.coords(self.orb_halo, 5, 10, 17, 22)
            self.orb.itemconfig(self.orb_halo, outline=THEME["divider"], width=1.0)
        self.orb.itemconfig(self.orb_core, fill=color)
        self.root.after(65, self._animate_orb)

    def _append_log(self, text: str):
        ts = time.strftime("%H:%M:%S")
        line = f"[{ts}] {text}"
        self._log_history.append(line)
        if len(self._log_history) > 200:
            self._log_history = self._log_history[-200:]
        try:
            from pathlib import Path
            with (Path(__file__).resolve().parent / ".run.log").open("a", encoding="utf-8") as fh:
                fh.write(line + "\n")
        except Exception:
            pass
        if self._settings_log_text and self._settings_log_text.winfo_exists():
            try:
                self._settings_log_text.configure(state="normal")
                self._settings_log_text.insert("end", line + "\n")
                self._settings_log_text.see("end")
                self._settings_log_text.configure(state="disabled")
            except tk.TclError:
                pass

    def _set_status(self, state: str, text: str):
        self._state = state
        _set_dwm_border(self.root, BORDER_COLORS.get(state, BORDER_COLORS["ready"]))
        if text:
            auto_ms = 6000 if state in ("ready", "paused") else None
            self._show_bubble(state, text, auto_hide_ms=auto_ms)

    def _track_external_window(self):
        if os.name != "nt":
            return
        try:
            user32 = ctypes.windll.user32
            fg = user32.GetForegroundWindow()
            if fg:
                pid = ctypes.c_ulong(0)
                user32.GetWindowThreadProcessId(fg, ctypes.byref(pid))
                if pid.value and pid.value != os.getpid():
                    self._last_external_hwnd = fg
        except Exception:
            pass

    def _yield_focus_to_desktop(self):
        if os.name != "nt":
            return
        try:
            user32 = ctypes.windll.user32
            target = self._last_external_hwnd
            if target and user32.IsWindow(target) and user32.IsWindowVisible(target):
                user32.SetForegroundWindow(target)
            else:
                sh = user32.GetShellWindow()
                if sh:
                    user32.SetForegroundWindow(sh)
        except Exception:
            pass

    def _periodic_sync(self):
        self._track_external_window()
        self.root.after(400, self._periodic_sync)

    def _set_running_ui(self, running: bool):
        self._running = running
        if running:
            self.btn_send.set_style(text="■", bg=THEME["red"], hover_bg=THEME["red_hover"], fg="white")
        else:
            self.btn_send.set_style(text="➤", bg=THEME["accent"], hover_bg=THEME["accent_hover"], fg="white")

    def _on_send_or_stop(self):
        text = "" if self._placeholder_active else self.input_var.get().strip()
        if self._running and not text:
            self.bridge.stop()
            return
        self._submit_input()

    def _submit_input(self):
        if self._placeholder_active:
            return
        text = self.input_var.get().strip()
        if not text:
            return
        self.input_var.set("")
        if text.lower() in ("stop", "/stop", "停止", "停", "终止", "取消"):
            self.bridge.stop()
            self.surface.stop("用户手动停止")
            return
        self._yield_focus_to_desktop()
        self.service.push_instruction(text)
        self.bridge.submit(text)

    def _toggle_arm(self):
        st = self.surface.status()
        if st.get("armed"):
            self.bridge.stop()
            self.surface.stop("用户暂停桌面授权")
            self._set_status("paused", "已暂停桌面授权")
            self._append_log("手动暂停桌面控制")
        else:
            self.surface.arm()
            self._set_status("ready", "桌面授权已恢复")
            self._append_log("恢复桌面控制授权")

    # ── Dedicated DeskPilot Settings & Log Window (Zero External API!) ───────

    def _open_settings(self):
        if self._settings_win and self._settings_win.winfo_exists():
            self._settings_win.lift()
            self._settings_win.focus_force()
            return

        win = tk.Toplevel(self.root)
        win.title("DeskPilot · 本地 Agent 接管设置")
        win.attributes("-topmost", True)
        win.configure(bg=THEME["bg"])
        win.resizable(False, False)
        self._settings_win = win

        body = tk.Frame(win, bg=THEME["bg"], padx=18, pady=16)
        body.pack(fill="both", expand=True)

        head = tk.Frame(body, bg=THEME["bg"])
        head.pack(fill="x", pady=(0, 12))
        tk.Label(
            head, text="本地 Agent 接管设置（纯执行器模式）", bg=THEME["bg"], fg=THEME["text"],
            font=("Microsoft YaHei UI", 11, "bold"),
        ).pack(side="left")

        armed = bool(self.surface.status().get("armed"))
        PillButton(
            head,
            "⏸ 暂停授权" if armed else "▶ 恢复授权",
            lambda: (self._toggle_arm(), win.destroy(), self._open_settings()),
            width=96,
            height=28,
            radius=9,
            bg=THEME["card"],
            hover_bg=THEME["hover"],
            fg=THEME["amber"] if armed else THEME["green"],
            font=("Microsoft YaHei UI", 8, "bold"),
            parent_bg=THEME["bg"],
        ).pack(side="right")

        def _field(label: str, initial: str):
            tk.Label(
                body, text=label, bg=THEME["bg"], fg=THEME["subtext"],
                font=("Microsoft YaHei UI", 8), anchor="w",
            ).pack(fill="x", pady=(6, 2))
            var = tk.StringVar(value=initial)
            e = tk.Entry(
                body, textvariable=var, bg=THEME["input_bg"], fg=THEME["text"],
                insertbackground="white", relief="flat", bd=0,
                highlightbackground=THEME["divider"], highlightcolor=THEME["accent"],
                highlightthickness=1, font=("Consolas", 9), width=52,
            )
            e.pack(fill="x", ipady=5, ipadx=8)
            return var

        v_engine = _field("本地 Agent 引擎 (codex / claude / custom)", self.bridge_cfg.engine)
        v_model = _field("执行模型覆盖 (留空则使用 ~/.codex/config.toml 默认模型)", self.bridge_cfg.model)
        v_effort = _field("思考档位 (可选 low / medium / high / xhigh / ultra，留空继承全局配置)", self.bridge_cfg.reasoning_effort)
        v_workdir = _field("工作目录 (默认 DeskPilot 目录，避免加载无关项目规则)", self.bridge_cfg.workdir)
        v_binary = _field("可执行文件路径 (留空自动从 PATH 检测)", self.bridge_cfg.binary)
        v_custom = _field("自定义命令模板 (仅 engine=custom 时生效，含 {prompt})", self.bridge_cfg.custom_cmd)

        ok, detect_msg = self.bridge.detect_status()
        status_lbl = tk.Label(
            body, text=detect_msg, bg=THEME["bg"], fg=THEME["green"] if ok else THEME["amber"],
            font=("Microsoft YaHei UI", 8), anchor="w", justify="left", wraplength=440,
        )
        status_lbl.pack(fill="x", pady=(8, 4))

        btn_row = tk.Frame(body, bg=THEME["bg"])
        btn_row.pack(fill="x", pady=(4, 12))

        def _do_save():
            cfg = BridgeConfig(
                engine=(v_engine.get().strip() or "codex").lower(),
                model=v_model.get().strip(),
                reasoning_effort=v_effort.get().strip().lower() or "high",
                workdir=v_workdir.get().strip() or str(APP_DIR),
                binary=v_binary.get().strip(),
                custom_cmd=v_custom.get().strip(),
            )
            self.bridge_cfg = cfg
            save_bridge_config(cfg)
            self.bridge.update_config(cfg)
            ok2, msg2 = self.bridge.detect_status()
            status_lbl.configure(text=msg2, fg=THEME["green"] if ok2 else THEME["red"])
            if ok2:
                self._set_status("ready", f"已切换：{self.bridge.active_model_label()}")
                self._append_log(f"已切换本地 Agent：{self.bridge.active_model_label()}")
                win.destroy()

        PillButton(
            btn_row, "重置会话", self.bridge.reset_session, width=84, height=32, radius=10,
            bg=THEME["card"], hover_bg=THEME["hover"], fg=THEME["text"],
            font=("Microsoft YaHei UI", 9), parent_bg=THEME["bg"],
        ).pack(side="left")

        PillButton(
            btn_row, "退出程序", self._quit, width=84, height=32, radius=10,
            bg=THEME["card"], hover_bg=THEME["red"], fg=THEME["subtext"],
            font=("Microsoft YaHei UI", 9), parent_bg=THEME["bg"],
        ).pack(side="left", padx=(8, 0))

        PillButton(
            btn_row, "保存生效", _do_save, width=90, height=32, radius=10,
            bg=THEME["accent"], hover_bg=THEME["accent_hover"], fg="white",
            font=("Microsoft YaHei UI", 9, "bold"), parent_bg=THEME["bg"],
        ).pack(side="right")

        tk.Label(
            body, text="实时执行日志", bg=THEME["bg"], fg=THEME["subtext"],
            font=("Microsoft YaHei UI", 8, "bold"), anchor="w",
        ).pack(fill="x", pady=(2, 4))

        log_box = tk.Text(
            body,
            height=9,
            bg=THEME["card"],
            fg=THEME["text"],
            relief="flat",
            bd=0,
            font=("Consolas", 8),
            wrap="word",
            state="normal",
        )
        if self._log_history:
            log_box.insert("end", "\n".join(self._log_history) + "\n")
            log_box.see("end")
        log_box.configure(state="disabled")
        log_box.pack(fill="both", expand=True)
        self._settings_log_text = log_box

        win.update_idletasks()
        sw, sh = win.winfo_screenwidth(), win.winfo_screenheight()
        w, h = win.winfo_reqwidth(), win.winfo_reqheight()
        win.geometry(f"{w}x{h}+{(sw - w) // 2}+{(sh - h) // 2}")
        _style_win11_window(win, BORDER_COLORS["running"])

    # ── Event loop & lifecycle ───────────────────────────────────────────────

    def _on_activity(self, state: str, text: str):
        self._push("activity", (state, text))

    def _push(self, kind: str, payload):
        self._events.put((kind, payload))

    def _poll_events(self):
        try:
            while True:
                kind, payload = self._events.get_nowait()
                if kind == "status":
                    self._set_status(payload["state"], payload["text"])
                elif kind == "log":
                    self._append_log(str(payload))
                elif kind == "running":
                    self._set_running_ui(bool(payload))
                elif kind == "activity":
                    state, text = payload
                    if not self._running:
                        self._set_status(state, text)
                    self._append_log(text)
                elif kind == "voice_state":
                    on, msg = payload
                    self._listening = bool(on)
                    if on:
                        self.btn_mic.set_style(bg=THEME["coral"], hover_bg="#FB7185", fg="white")
                        if msg:
                            self._set_status("listening", msg)
                    else:
                        self.btn_mic.set_style(bg=THEME["card"], hover_bg=THEME["hover"], fg=THEME["text"])
                        if msg:
                            self._set_status("error", msg)
                        elif not self._running:
                            self._hide_bubble()
                elif kind == "voice_partial":
                    self._set_status("listening", f"正在听：{payload}")
                elif kind == "voice_final":
                    self._append_log(f"🎙 语音指令：{payload}")
                    self._yield_focus_to_desktop()
                    self.service.push_instruction(payload)
                    self.bridge.submit(payload)
                elif kind == "voice_stop":
                    self.bridge.stop()
                    self.surface.stop("语音急停")
                    self._append_log(f"🎙 语音急停：{payload}")
        except queue.Empty:
            pass
        self.root.after(60, self._poll_events)

    def _cleanup_previous_instance(self):
        if os.name != "nt":
            return
        try:
            import json
            from pathlib import Path
            state_file = Path(__file__).resolve().parent / ".daemon.json"
            if not state_file.exists():
                return
            old_pid = int(json.loads(state_file.read_text(encoding="utf-8")).get("pid") or 0)
            if old_pid > 0 and old_pid != os.getpid():
                h = ctypes.windll.kernel32.OpenProcess(0x0001, False, old_pid)
                if h:
                    ctypes.windll.kernel32.TerminateProcess(h, 0)
                    ctypes.windll.kernel32.CloseHandle(h)
                    time.sleep(0.12)
        except Exception:
            pass

    def _quit(self):
        try:
            self.voice.stop()
        except Exception:
            pass
        try:
            self.bridge.close()
        except Exception:
            pass
        try:
            self.server.close()
        except Exception:
            pass
        try:
            self.surface.close()
        except Exception:
            pass
        self.root.destroy()

    def run(self):
        self.root.mainloop()


if __name__ == "__main__":
    try:
        DeskPilotDesktopApp().run()
    except Exception:
        import traceback
        from pathlib import Path
        err = traceback.format_exc()
        try:
            (Path(__file__).resolve().parent / ".crash.log").write_text(err, encoding="utf-8")
        except Exception:
            pass
        if os.name == "nt":
            ctypes.windll.user32.MessageBoxW(None, err[:1200], "DeskPilot 启动错误", 0x10)
