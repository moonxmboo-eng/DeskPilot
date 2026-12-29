"""Win32 bindings used only in live mode. Aligned with Skydive input-marker and LL-hook safety."""
from collections import deque
import ctypes as ct
from ctypes import wintypes as w
import os
import time

from PIL import Image

from control import Refused
from live import Target
from native import INJECT_MARKER, send


class BitmapInfo(ct.Structure):
    _fields_ = [("size", w.DWORD), ("width", w.LONG), ("height", w.LONG),
                ("planes", w.WORD), ("bits", w.WORD), ("compression", w.DWORD),
                ("bytes", w.DWORD), ("xppm", w.LONG), ("yppm", w.LONG),
                ("used", w.DWORD), ("important", w.DWORD)]


class Device(ct.Structure):
    _fields_ = [("page", w.USHORT), ("usage", w.USHORT),
                ("flags", w.DWORD), ("target", w.HWND)]


class MonitorInfo(ct.Structure):
    _fields_ = [("size", w.DWORD), ("monitor", w.RECT), ("work", w.RECT), ("flags", w.DWORD)]


class SidAndAttributes(ct.Structure):
    _fields_ = [("sid", ct.c_void_p), ("attributes", w.DWORD)]


def bind(lib, name, result, *arguments):
    proc = getattr(lib, name)
    proc.restype, proc.argtypes = result, arguments
    return proc


user = ct.WinDLL("user32", use_last_error=True)
gdi = ct.WinDLL("gdi32", use_last_error=True)
kernel = ct.WinDLL("kernel32", use_last_error=True)
advapi = ct.WinDLL("advapi32", use_last_error=True)
ptr = ct.c_void_p
handle, hwnd, uint, integer, boolean = w.HANDLE, w.HWND, w.UINT, ct.c_int, w.BOOL
dpi = bind(user, "SetThreadDpiAwarenessContext", handle, handle)
foreground = bind(user, "GetForegroundWindow", hwnd)
set_foreground = bind(user, "SetForegroundWindow", boolean, hwnd)
shell_window = bind(user, "GetShellWindow", hwnd)
get_window = bind(user, "GetWindow", hwnd, hwnd, uint)
owner = bind(user, "GetWindowThreadProcessId", w.DWORD, hwnd, ct.POINTER(w.DWORD))
client = bind(user, "GetClientRect", boolean, hwnd, ct.POINTER(w.RECT))
to_screen = bind(user, "ClientToScreen", boolean, hwnd, ct.POINTER(w.POINT))
find_child = bind(user, "FindWindowExW", hwnd, hwnd, hwnd, w.LPCWSTR, w.LPCWSTR)
window_rect = bind(user, "GetWindowRect", boolean, hwnd, ct.POINTER(w.RECT))
visible = bind(user, "IsWindowVisible", boolean, hwnd)
iconic = bind(user, "IsIconic", boolean, hwnd)
metric = bind(user, "GetSystemMetrics", integer, integer)
monitor_at = bind(user, "MonitorFromPoint", handle, w.POINT, w.DWORD)
monitor_for = bind(user, "MonitorFromWindow", handle, hwnd, w.DWORD)
monitor_info = bind(user, "GetMonitorInfoW", boolean, handle, ct.POINTER(MonitorInfo))
at = bind(user, "WindowFromPoint", hwnd, w.POINT)
ancestor = bind(user, "GetAncestor", hwnd, hwnd, uint)
open_process = bind(kernel, "OpenProcess", handle, w.DWORD, boolean, w.DWORD)
current_process = bind(kernel, "GetCurrentProcess", handle)
close_handle = bind(kernel, "CloseHandle", boolean, handle)
open_token = bind(advapi, "OpenProcessToken", boolean, handle, w.DWORD, ct.POINTER(handle))
token_info = bind(advapi, "GetTokenInformation", boolean, handle, uint, ptr, w.DWORD, ct.POINTER(w.DWORD))
sid_count = bind(advapi, "GetSidSubAuthorityCount", ct.POINTER(ct.c_ubyte), ptr)
sid_sub = bind(advapi, "GetSidSubAuthority", ct.POINTER(w.DWORD), ptr, w.DWORD)
get_dc = bind(user, "GetDC", w.HDC, hwnd)
release_dc = bind(user, "ReleaseDC", integer, hwnd, w.HDC)
new_dc = bind(gdi, "CreateCompatibleDC", w.HDC, w.HDC)
free_dc = bind(gdi, "DeleteDC", boolean, w.HDC)
bitmap = bind(gdi, "CreateDIBSection", handle, w.HDC, ct.POINTER(BitmapInfo),
              uint, ct.POINTER(ptr), handle, w.DWORD)
select = bind(gdi, "SelectObject", handle, w.HDC, handle)
free_object = bind(gdi, "DeleteObject", boolean, handle)
copy = bind(gdi, "BitBlt", boolean, w.HDC, integer, integer, integer, integer,
            w.HDC, integer, integer, w.DWORD)
flush = bind(gdi, "GdiFlush", boolean)
register = bind(user, "RegisterHotKey", boolean, hwnd, integer, uint, uint)
unregister = bind(user, "UnregisterHotKey", boolean, hwnd, integer)
key_state = bind(user, "GetAsyncKeyState", w.SHORT, integer)
create = bind(user, "CreateWindowExW", hwnd, w.DWORD, w.LPCWSTR, w.LPCWSTR, w.DWORD,
              integer, integer, integer, integer, hwnd, handle, handle, ptr)
destroy = bind(user, "DestroyWindow", boolean, hwnd)
notify_input = bind(user, "RegisterRawInputDevices", boolean, ct.POINTER(Device), uint, uint)
peek = bind(user, "PeekMessageW", boolean, ct.POINTER(w.MSG), hwnd, uint, uint, uint)
dispatch_message = bind(user, "DispatchMessageW", ct.c_ssize_t, ct.POINTER(w.MSG))
cursor_position = bind(user, "GetPhysicalCursorPos", boolean, ct.POINTER(w.POINT))
HOOKPROC = ct.WINFUNCTYPE(ct.c_ssize_t, integer, w.WPARAM, w.LPARAM)
set_hook = bind(user, "SetWindowsHookExW", handle, integer, HOOKPROC, handle, w.DWORD)
call_next_hook = bind(user, "CallNextHookEx", ct.c_ssize_t, handle, integer, w.WPARAM, w.LPARAM)
unhook = bind(user, "UnhookWindowsHookEx", boolean, handle)


class KbdLL(ct.Structure):
    _fields_ = [("vk", w.DWORD), ("scan", w.DWORD), ("flags", w.DWORD),
                ("time", w.DWORD), ("extra", ct.c_size_t)]


class MouseLL(ct.Structure):
    _fields_ = [("pt", w.POINT), ("data", w.DWORD), ("flags", w.DWORD),
                ("time", w.DWORD), ("extra", ct.c_size_t)]


class RawHeader(ct.Structure):
    _fields_ = [("kind", w.DWORD), ("size", w.DWORD), ("device", handle), ("param", w.WPARAM)]


class RawKey(ct.Structure):
    _fields_ = [("scan", w.USHORT), ("flags", w.USHORT), ("reserved", w.USHORT),
                ("vk", w.USHORT), ("message", uint), ("extra", w.DWORD)]


class KeyboardPacket(ct.Structure):
    _fields_ = [("header", RawHeader), ("key", RawKey)]


raw_data = bind(user, "GetRawInputData", uint, handle, uint, ptr, ct.POINTER(uint), uint)
window_title = bind(user, "GetWindowTextW", integer, hwnd, w.LPWSTR, integer)


def raw_control(raw_handle):
    """Classify F8/F9 and ignore software-injected (hDevice == NULL) raw input."""
    if not raw_handle:
        return "other"
    header = RawHeader()
    hsize = ct.sizeof(RawHeader)
    size = uint(hsize)
    if raw_data(raw_handle, 0x10000005, ct.byref(header), ct.byref(size), hsize) != hsize:
        return "other"
    if not header.device:
        return "injected"
    if header.kind != 1:
        return "other"
    packet = KeyboardPacket()
    size = uint(ct.sizeof(packet))
    count = raw_data(raw_handle, 0x10000003, ct.byref(packet), ct.byref(size), hsize)
    if count != ct.sizeof(packet) or packet.header.kind != 1 or packet.header.size != count:
        return "other"
    if packet.key.vk not in (119, 120):
        return "other"
    return ("f8" if packet.key.vk == 119 else "f9") + ("_up" if packet.key.flags & 1 else "_down")


def held_inputs():
    return any(down(vk) for vk in (1, 2, 4, 5, 6, 16, 17, 18, 27, 91, 92, 120))


def require(value, step=None):
    if not value:
        if step:
            err = ct.get_last_error()
            raise Refused(f"Win32 operation failed ({step}, err={err}). Check the foreground window and permissions.")
        raise Refused("Win32 operation failed. Check the foreground window and permissions.")
    return value


def _integrity_name(rid):
    if rid >= 0x4000:
        return f"System (0x{rid:x})"
    if rid >= 0x3000:
        return f"High (0x{rid:x})"
    if rid >= 0x2100:
        return f"MediumPlus (0x{rid:x})"
    if rid >= 0x2000:
        return f"Medium (0x{rid:x})"
    if rid >= 0x1000:
        return f"Low (0x{rid:x})"
    return f"Untrusted (0x{rid:x})"


def process_integrity(pid=None):
    proc = current_process() if pid is None else open_process(0x1000, False, pid)
    if not proc:
        return None, "access_denied" if ct.get_last_error() == 5 else f"open_err_{ct.get_last_error()}"
    token = handle()
    try:
        if not open_token(proc, 0x0008, ct.byref(token)):
            return None, "access_denied" if ct.get_last_error() == 5 else f"token_err_{ct.get_last_error()}"
        try:
            needed = w.DWORD()
            token_info(token, 25, None, 0, ct.byref(needed))
            if not needed.value:
                return None, "unknown"
            buf = (ct.c_ubyte * needed.value)()
            if not token_info(token, 25, ct.byref(buf), needed.value, ct.byref(needed)):
                return None, "unknown"
            sid = ct.cast(buf, ct.POINTER(SidAndAttributes)).contents.sid
            count = sid_count(sid).contents.value
            rid = sid_sub(sid, count - 1).contents.value
            return rid, _integrity_name(rid)
        finally:
            close_handle(token)
    finally:
        if pid is not None:
            close_handle(proc)


def uipi_status(target_pid=None):
    self_rid, self_name = process_integrity(None)
    info = {"self": self_name, "blocked": False}
    if target_pid is not None:
        target_rid, target_name = process_integrity(target_pid)
        info["target"] = target_name
        if self_rid is not None:
            if (target_rid is not None and target_rid > self_rid) or (target_name == "access_denied" and self_rid < 0x3000):
                info["blocked"] = True
    return info


def down(vk):
    return bool(key_state(vk) & 0x8000)


def _command_bars():
    """Physical screen rectangles of DeskPilot input bars, including other instances."""
    bars = set()
    previous = None
    while (previous := find_child(None, previous, "DeskPilotPillClass", None)):
        if visible(previous):
            r = w.RECT()
            require(window_rect(previous, ct.byref(r)), "GetWindowRect(DeskPilot)")
            bars.add((r.left, r.top, r.right, r.bottom))
    return bars


class Windows:
    def diagnostics(self, target=None):
        pid = target.pid if target is not None else None
        if pid is None:
            win = foreground()
            if win:
                owner_pid = w.DWORD()
                if owner(win, ct.byref(owner_pid)):
                    pid = owner_pid.value
        return {"uipi": uipi_status(pid)}

    def desktop_context(self, target=None):
        """Return live OS ground truth: foreground window title, normalized cursor (0..1000), and hovered window."""
        info = {"foreground_title": "", "cursor": None, "hover_title": ""}
        try:
            require(dpi(-4), "SetThreadDpiAwarenessContext")
            if target is None:
                target = self._active_display()
            fg = foreground()
            if fg:
                buf = ct.create_unicode_buffer(180)
                window_title(fg, buf, len(buf))
                info["foreground_title"] = buf.value.strip()
            pt = w.POINT()
            if cursor_position(ct.byref(pt)):
                left, top, width, height = target.rect
                if width > 1 and height > 1:
                    nx = max(0, min(1000, round((pt.x - left) * 1000 / (width - 1))))
                    ny = max(0, min(1000, round((pt.y - top) * 1000 / (height - 1))))
                    info["cursor"] = [nx, ny]
                hov = ancestor(at(pt), 2)
                if hov:
                    hbuf = ct.create_unicode_buffer(180)
                    window_title(hov, hbuf, len(hbuf))
                    info["hover_title"] = hbuf.value.strip()
        except Exception:
            pass
        return info

    def emit(self, events):
        send(events)
        event = events[0]
        if event.type != 0 or event.mi.dwFlags != 0xC001:
            return
        left, top, width, height = (metric(i) for i in (76, 77, 78, 79))
        x = left + round(event.mi.dx * (width - 1) / 65535)
        y = top + round(event.mi.dy * (height - 1) / 65535)
        point = w.POINT()
        for _ in range(8):
            require(cursor_position(ct.byref(point)), "GetPhysicalCursorPos")
            if abs(point.x - x) <= 2 and abs(point.y - y) <= 2:
                return
            time.sleep(0.005)
        raise Refused(f"Cursor did not reach the target ({x},{y}); stayed at ({point.x},{point.y}). No further input sent.")

    def __init__(self, region=None, *, scope="desktop"):
        self.region = region
        self.scope = "window" if region is not None else scope

    def _active_display(self):
        require(dpi(-4), "SetThreadDpiAwarenessContext")  # PER_MONITOR_AWARE_V2
        point = w.POINT()
        if cursor_position(ct.byref(point)):
            screen = monitor_at(point, 2)
        else:
            win = foreground()
            screen = monitor_for(win, 2) if win else monitor_at(w.POINT(0, 0), 2)
        screen = require(screen, "MonitorFromPoint")
        mi = MonitorInfo(size=ct.sizeof(MonitorInfo))
        require(monitor_info(screen, ct.byref(mi)), "GetMonitorInfoW")
        ml, mt, mr, mb = mi.monitor.left, mi.monitor.top, mi.monitor.right, mi.monitor.bottom
        bounds = tuple(metric(i) for i in (76, 77, 78, 79))
        return Target(0, 0, (ml, mt, mr - ml, mb - mt), bounds)

    def foreground(self):
        if self.scope == "desktop":
            return self._active_display()
        # Thread-local physical pixels, including workers created by the MCP SDK.
        require(dpi(-4), "SetThreadDpiAwarenessContext")  # PER_MONITOR_AWARE_V2
        window = require(foreground(), "GetForegroundWindow")
        if not visible(window) or iconic(window):
            raise Refused("Window is not visible")
        pid, rect, origin = w.DWORD(), w.RECT(), w.POINT()
        require(owner(window, ct.byref(pid)), "GetWindowThreadProcessId")
        require(client(window, ct.byref(rect)), "GetClientRect")
        require(to_screen(window, ct.byref(origin)), "ClientToScreen")
        x, y, width, height = origin.x, origin.y, rect.right, rect.bottom
        if self.region is not None:
            dx, dy, rw, rh = self.region
            if min(dx, dy) < 0 or min(rw, rh) < 2 or dx + rw > width or dy + rh > height:
                raise Refused("Requested region outside the client area")
            x, y, width, height = x + dx, y + dy, rw, rh
        if min(width, height) < 2 or width * height > 16_777_216:
            raise Refused("Resize the target window")
        screen = require(monitor_for(window, 2), "MonitorFromWindow")
        mi = MonitorInfo(size=ct.sizeof(MonitorInfo))
        require(monitor_info(screen, ct.byref(mi)), "GetMonitorInfoW")
        ml, mt, mr, mb = mi.monitor.left, mi.monitor.top, mi.monitor.right, mi.monitor.bottom
        # Allow small DWM maximized-border overhang (<= 16px) and clamp to the monitor.
        if x < ml - 16 or y < mt - 16 or x + width > mr + 16 or y + height > mb + 16:
            raise Refused("Keep the whole window on one monitor")
        cx1, cy1 = max(x, ml), max(y, mt)
        cx2, cy2 = min(x + width, mr), min(y + height, mb)
        width, height = cx2 - cx1, cy2 - cy1
        if min(width, height) < 2:
            raise Refused("Resize the target window")
        x, y = cx1, cy1
        bounds = tuple(metric(i) for i in (76, 77, 78, 79))
        return Target(window, pid.value, (x, y, width, height), bounds)

    def _window_pid(self, win):
        if not win:
            return 0
        pid = w.DWORD()
        return pid.value if owner(win, ct.byref(pid)) else 0

    def _yield_own_focus(self, own_win):
        # Walk Z-order to find the topmost visible non-DeskPilot window, or fall back to Shell.
        cur = get_window(own_win, 2)  # GW_HWNDNEXT
        for _ in range(40):
            if not cur:
                break
            if visible(cur) and not iconic(cur):
                pid = self._window_pid(cur)
                if pid and pid != os.getpid():
                    if set_foreground(cur):
                        time.sleep(0.03)
                        return True
            cur = get_window(cur, 2)
        sh = shell_window()
        if sh:
            set_foreground(sh)
            time.sleep(0.03)
            return True
        return False

    def _check_window_privilege(self, win, *, allow_own_focus=False):
        if not win:
            return
        pid = self._window_pid(win)
        if not pid:
            return
        if pid == os.getpid():
            if allow_own_focus:
                return
            raise Refused("DeskPilot cannot control its own window.")
        uipi = uipi_status(pid)
        if uipi["blocked"]:
            raise Refused(
                f"An elevated window blocked input (DeskPilot={uipi['self']}, target={uipi.get('target')}). "
                "Click a normal window or run DeskPilot via start_daemon.cmd."
            )

    def check(self, target, x, y, *, for_input=True):
        if self.scope == "desktop":
            if self._active_display() != target:
                raise Refused("The selected display changed.")
            if for_input:
                if x is not None:
                    left, top, width, height = target.rect
                    if not (left <= x < left + width and top <= y < top + height):
                        raise Refused("Point outside the authorized display")
                    self._check_window_privilege(ancestor(at(w.POINT(x, y)), 2))
                else:
                    fg = foreground()
                    if self._window_pid(fg) == os.getpid():
                        self._yield_own_focus(fg)
                        fg = foreground()
                    self._check_window_privilege(fg, allow_own_focus=True)
            if down(0x78) or down(0x1B):  # F9 / Escape
                raise Refused("Local stop")
            return
        if self.foreground() != target:
            raise Refused("Foreground window or layout changed")
        uipi = uipi_status(target.pid)
        if uipi["blocked"]:
            raise Refused(f"UIPI blocked: DeskPilot ({uipi['self']}) cannot control higher-privilege window ({uipi.get('target')})")
        if x is not None:
            left, top, width, height = target.rect
            if not (left <= x < left + width and top <= y < top + height):
                raise Refused("Point outside the authorized area")
            if ancestor(at(w.POINT(x, y)), 2) != target.hwnd:
                raise Refused("The target point is covered")
        if down(0x78) or down(0x1B):  # F9 / Escape
            raise Refused("Local stop")

    def grab(self, target):
        # GPU-composited windows may return an all-black bitmap from GetDC(hwnd).
        # Copy only the authorized client rectangle from the visible screen.
        left, top, width, height = target.rect
        info = BitmapInfo(ct.sizeof(BitmapInfo), width, -height, 1, 32)
        pixels = ptr()
        src = require(get_dc(None))
        dst = dib = old = None
        try:
            dst = require(new_dc(src))
            dib = require(bitmap(src, ct.byref(info), 0, ct.byref(pixels), None, 0))
            old = require(select(dst, dib))
            before = _command_bars()
            require(copy(dst, 0, 0, width, height, src, left, top, 0x40CC0020))
            require(flush())
            frame = Image.frombytes("RGB", (width, height),
                                    ct.string_at(require(pixels.value), width * height * 4),
                                    "raw", "BGRX")
            if not frame.getbbox():
                raise Refused("Black capture. Check window visibility.")
            # Redact only the model copy, never the user's desktop or recordings.
            for x1, y1, x2, y2 in before | _command_bars():
                a, b = max(0, x1 - left), max(0, y1 - top)
                c, d = min(width, x2 - left), min(height, y2 - top)
                if a < c and b < d:
                    frame.paste((0, 0, 0), (a, b, c, d))
            return frame
        finally:
            if old:
                select(dst, old)
            if dib:
                free_object(dib)
            if dst:
                free_dc(dst)
            release_dc(None, src)

    def confirm(self, target):
        box = bind(user, "MessageBoxTimeoutW", integer, hwnd, w.LPCWSTR, w.LPCWSTR,
                   uint, w.WORD, w.DWORD)
        if self.scope == "desktop":
            w_px, h_px = target.rect[2], target.rect[3]
            prompt = (f"允许 DeskPilot 在本次会话中观察并操作当前桌面吗？\n\n"
                      f"活动显示器 {w_px}×{h_px}（首次授权后跨窗口与重连保持有效）\n\n"
                      "安全保护：遇管理员窗口自动拒绝；移动鼠标、按键或连按两次 Esc 随时暂停。\n"
                      "20 秒无响应自动拒绝。")
            if box(None, prompt, "DeskPilot · 会话授权", 0x51134, 0, 20000) != 6:
                return False
            for _ in range(30):
                if not held_inputs():
                    time.sleep(0.08)
                    return not held_inputs()
                time.sleep(0.02)
            return False
        # The title is displayed to the local user only. No text comes from the agent.
        name = ct.create_unicode_buffer(180)
        window_title(target.hwnd, name, len(name))
        if self.foreground() != target:
            return False
        prompt = (f"允许当前 Agent 截取并操作这个窗口吗？\n\n"
                  f"{name.value or '未命名窗口'}\n进程 {target.pid} · 窗口 {target.hwnd}\n\n"
                  "仅在你发起请求且窗口正确时选“是”。允许后请松开鼠标和键盘。\n"
                  "切换窗口、手动操作或 60 秒空闲会暂停。20 秒无响应自动拒绝。")
        # YESNO, DEFBUTTON2, SETFOREGROUND, TOPMOST, ICONWARNING
        if box(None, prompt, "DeskPilot · 本机授权", 0x50134, 0, 20000) != 6:
            return False
        # The OS restores focus after dismissing the dialog. Never force a focus change.
        for _ in range(30):
            if foreground() == target.hwnd and not held_inputs():
                time.sleep(0.08)
                return foreground() == target.hwnd and not held_inputs()
            time.sleep(0.02)
        return False

    def monitor(self, surface, closed, ready):
        require(dpi(-4), "SetThreadDpiAwarenessContext")  # PER_MONITOR_AWARE_V2
        sink = require(create(0, "STATIC", None, 0, 0, 0, 0, 0, -3, None, None, None), "CreateWindowExW")
        registered = []
        devices = (Device * 2)(Device(1, 2, 0x100, sink), Device(1, 6, 0x100, sink))
        ll_events = deque(maxlen=64)
        last_mouse = [None]

        def on_kbd(code, wparam, lparam):
            if code == 0 and lparam:
                info = ct.cast(lparam, ct.POINTER(KbdLL)).contents
                if info.extra != INJECT_MARKER and not (info.flags & 0x10):
                    is_up = wparam in (0x0101, 0x0105)
                    if info.vk == 119:
                        ll_events.append("f8_up" if is_up else "f8_down")
                    elif info.vk == 120 and not is_up:
                        ll_events.append("f9_down")
                    elif info.vk == 27 and not is_up:
                        ll_events.append("esc_down")
                    elif not is_up and self._window_pid(foreground()) != os.getpid():
                        ll_events.append("manual")
            return call_next_hook(None, code, wparam, lparam)

        def on_mouse(code, wparam, lparam):
            if code == 0 and lparam:
                info = ct.cast(lparam, ct.POINTER(MouseLL)).contents
                if info.extra != INJECT_MARKER and not (info.flags & 0x01):
                    if self._window_pid(ancestor(at(info.pt), 2)) == os.getpid():
                        return call_next_hook(None, code, wparam, lparam)
                    if wparam == 0x0200:
                        pt = (info.pt.x, info.pt.y)
                        prev = last_mouse[0]
                        if prev is None:
                            last_mouse[0] = pt
                        elif abs(pt[0] - prev[0]) >= 24 or abs(pt[1] - prev[1]) >= 24:
                            last_mouse[0] = pt
                            ll_events.append("manual")
                    else:
                        ll_events.append("manual")
            return call_next_hook(None, code, wparam, lparam)

        kbd_proc = HOOKPROC(on_kbd)
        mouse_proc = HOOKPROC(on_mouse)
        kbd_hook = mouse_hook = None
        try:
            for key in (0x77, 0x78):  # F8 and F9, MOD_NOREPEAT (best-effort; LL hook + raw input cover keys too).
                if register(sink, key, 0x4000, key):
                    registered.append(key)
            require(notify_input(devices, 2, ct.sizeof(Device)), "RegisterRawInputDevices")
            kbd_hook = set_hook(13, kbd_proc, None, 0)  # WH_KEYBOARD_LL (optional if restricted)
            mouse_hook = set_hook(14, mouse_proc, None, 0)  # WH_MOUSE_LL
            ready.set()
            self._pump(surface, closed, sink, ll_events, bool(kbd_hook))
        finally:
            if kbd_hook:
                unhook(kbd_hook)
            if mouse_hook:
                unhook(mouse_hook)
            for key in registered:
                unregister(sink, key)
            for device in devices:
                device.flags, device.target = 1, None  # RIDEV_REMOVE
            notify_input(devices, 2, ct.sizeof(Device))
            destroy(sink)

    def _pump(self, surface, closed, sink=None, ll_events=None, has_ll_kbd=False):
        msg = w.MSG()
        pending = None
        raw_held = False
        f8_down = f9_down = escape_down = False
        last_escape = last_grant = float("-inf")
        while not closed.is_set():
            request = halt = False
            if ll_events:
                while ll_events:
                    ev = ll_events.popleft()
                    if ev == "f8_down":
                        if not raw_held:
                            surface.record_control("ll", "f8")
                            request = True
                        raw_held = True
                    elif ev == "f8_up":
                        raw_held = False
                    elif ev == "f9_down":
                        surface.record_control("ll", "f9")
                        halt = True
                    elif ev == "esc_down":
                        surface.record_control("ll", "esc")
                        now_ll = time.monotonic()
                        pending = None
                        raw_held = False
                        if self.scope == "desktop":
                            if now_ll - last_escape <= 0.8:
                                surface.stop("Double Escape")
                            else:
                                surface.on_manual_input()
                        else:
                            surface.stop("Double Escape" if now_ll - last_escape <= 1 else "Escape")
                        last_escape = now_ll
                    elif ev == "manual":
                        surface.record_raw_other()
                        if pending or request:
                            pending = None
                            request = False
                        surface.on_manual_input()
            # Bound draining so mouse traffic cannot starve the stop path.
            for _ in range(128):
                if not peek(ct.byref(msg), None, 0, 0, 1):
                    break
                if msg.hWnd != sink:
                    dispatch_message(ct.byref(msg))
                    continue
                if msg.message == 0x0312 and msg.wParam in (119, 120):
                    surface.record_control("wm", "f8" if msg.wParam == 119 else "f9")
                    request |= msg.wParam == 119
                    halt |= msg.wParam == 120
                elif msg.message == 0x00FF:
                    event = raw_control(msg.lParam)
                    if event == "f8_down":
                        if not raw_held:
                            surface.record_control("raw", "f8")
                            request = True
                        raw_held = True
                    elif event == "f8_up":
                        raw_held = False
                    elif event == "f9_down":
                        surface.record_control("raw", "f9")
                        halt = True
                    elif event == "injected":
                        pass
                    elif event == "other":
                        if self._window_pid(foreground()) != os.getpid():
                            surface.record_raw_other()
                            if surface.status()["armed"] or pending or request:
                                pending = None
                                request = False
                                surface.on_manual_input()
                dispatch_message(ct.byref(msg))

            now = time.monotonic()
            f8, f9 = down(119), down(120)
            escape = False if has_ll_kbd else down(27)
            if f8 and not f8_down:
                surface.record_control("poll", "f8")
                request = True
            if f9 and not f9_down:
                surface.record_control("poll", "f9")
                halt = True
            f8_down, f9_down = f8, f9
            if halt or f9 or escape:
                pending = None
                raw_held = False
                if halt:
                    surface.stop("F9")
                elif escape and not escape_down:
                    surface.record_control("poll", "esc")
                    if self.scope == "desktop":
                        if now - last_escape <= 0.8:
                            surface.stop("Double Escape")
                        else:
                            surface.on_manual_input()
                    else:
                        surface.stop("Double Escape" if now - last_escape <= 1 else "Escape")
                    last_escape = now
            elif (request and pending is None and not surface.status()["confirmation_pending"]
                  and (now - last_grant > 0.15 or not surface.status()["armed"])):
                epoch = surface.stop("Release F8 to authorize")
                try:
                    pending = self.foreground(), epoch, now
                except Refused as exc:
                    surface.stop(str(exc))
            escape_down = escape
            if pending and now - pending[2] > 5:
                pending = None
                raw_held = False
                surface.stop("F8 release timeout")
            if pending and not f8 and raw_held and now - pending[2] > 0.08:
                raw_held = False
            if pending and not f8 and not raw_held:
                try:
                    if held_inputs():
                        surface.stop("Release held inputs and try again")
                    else:
                        surface.arm(pending[0], pending[1])
                        last_grant = now
                except Refused as exc:
                    surface.stop(str(exc))
                pending = None
            surface.tick()
            closed.wait(0.01)
