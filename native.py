"""Direct Windows SendInput packets. No global input at import time."""
import ctypes as ct
from ctypes import wintypes as w
import secrets
import time
from control import Refused, chord

# Process-unique dwExtraInfo marker so low-level hooks ignore our own injected events.
INJECT_MARKER = secrets.randbits(31) | 0x44500000

class Mouse(ct.Structure):
    _fields_ = [("dx",w.LONG),("dy",w.LONG),("mouseData",w.DWORD),
                ("dwFlags",w.DWORD),("time",w.DWORD),("extra",ct.c_size_t)]

class Key(ct.Structure):
    _fields_ = [("wVk",w.WORD),("wScan",w.WORD),("dwFlags",w.DWORD),
                ("time",w.DWORD),("extra",ct.c_size_t)]

class Payload(ct.Union):
    _fields_ = [("mi",Mouse),("ki",Key)]

class Input(ct.Structure):
    _anonymous_ = ("payload",)
    _fields_ = [("type",w.DWORD),("payload",Payload)]

def mouse_event(flags, x=0, y=0, data=0):
    return Mouse(x,y,data,flags,0,INJECT_MARKER)

def _scan_code(vk):
    if not vk or not hasattr(ct, "WinDLL"):
        return 0
    try:
        return ct.WinDLL("user32", use_last_error=True).MapVirtualKeyW(vk, 0) & 0xFFFF
    except OSError:
        return 0

def key_event(vk, up=False, unit=0):
    flag = 4 if not vk else int(vk in {33,34,35,36,37,38,39,40,45,46,91,92})
    scan = unit if not vk else (unit or _scan_code(vk))
    return Key(vk,scan,flag | (2 if up else 0),0,INJECT_MARKER)

def packet(event):
    return Input(0,Payload(mi=event)) if isinstance(event,Mouse) else Input(1,Payload(ki=event))

def absolute(x,y,bounds):
    left,top,width,height = bounds
    if not (left <= x < left+width and top <= y < top+height) or min(width,height)<2:
        raise Refused("Point outside virtual screen")
    return round((x-left)*65535/(width-1)),round((y-top)*65535/(height-1))

def _cursor_pos():
    if not hasattr(ct, "WinDLL"):
        return None
    pt = w.POINT()
    try:
        if ct.WinDLL("user32", use_last_error=True).GetPhysicalCursorPos(ct.byref(pt)):
            return pt.x, pt.y
    except OSError:
        return None
    return None

def send(events):
    inject = ct.WinDLL("user32",use_last_error=True).SendInput
    inject.argtypes = (w.UINT,ct.POINTER(Input),ct.c_int)
    inject.restype = w.UINT
    def write(seq):
        return inject(len(seq),(Input*len(seq))(*seq),ct.sizeof(Input))
    count = write(events)
    if count != len(events):
        # Never replay a partial click or chord. Release only potentially held inputs.
        for item in reversed(events[:count]):
            if item.type == 1 and not item.ki.dwFlags & 2:
                write([packet(key_event(item.ki.wVk,True,item.ki.wScan))])
            elif item.type == 0 and item.mi.dwFlags in (2,8):
                write([packet(mouse_event(item.mi.dwFlags*2))])
        raise Refused("SendInput incomplete; paused. Verify state manually.")

def _paste_text_via_clipboard(text, put):
    """Instant, IME-proof text entry via Win32 Unicode clipboard + Ctrl+V, restoring prior text."""
    if not hasattr(ct, "WinDLL"):
        return False
    user32 = ct.WinDLL("user32", use_last_error=True)
    kernel32 = ct.WinDLL("kernel32", use_last_error=True)
    CF_UNICODETEXT = 13
    GMEM_MOVEABLE = 0x0002

    user32.OpenClipboard.argtypes = (w.HWND,)
    user32.OpenClipboard.restype = w.BOOL
    user32.CloseClipboard.argtypes = ()
    user32.CloseClipboard.restype = w.BOOL
    user32.EmptyClipboard.argtypes = ()
    user32.EmptyClipboard.restype = w.BOOL
    user32.GetClipboardData.argtypes = (w.UINT,)
    user32.GetClipboardData.restype = w.HANDLE
    user32.SetClipboardData.argtypes = (w.UINT, w.HANDLE)
    user32.SetClipboardData.restype = w.HANDLE
    kernel32.GlobalAlloc.argtypes = (w.UINT, ct.c_size_t)
    kernel32.GlobalAlloc.restype = w.HGLOBAL
    kernel32.GlobalLock.argtypes = (w.HGLOBAL,)
    kernel32.GlobalLock.restype = ct.c_void_p
    kernel32.GlobalUnlock.argtypes = (w.HGLOBAL,)
    kernel32.GlobalUnlock.restype = w.BOOL
    kernel32.GlobalFree.argtypes = (w.HGLOBAL,)
    kernel32.GlobalFree.restype = w.HGLOBAL

    def _set_clip(val):
        raw = (val + "\x00").encode("utf-16-le")
        hmem = kernel32.GlobalAlloc(GMEM_MOVEABLE, len(raw))
        if not hmem:
            return False
        ptr = kernel32.GlobalLock(hmem)
        if not ptr:
            kernel32.GlobalFree(hmem)
            return False
        try:
            ct.memmove(ptr, raw, len(raw))
        finally:
            kernel32.GlobalUnlock(hmem)
        user32.EmptyClipboard()
        if not user32.SetClipboardData(CF_UNICODETEXT, hmem):
            kernel32.GlobalFree(hmem)
            return False
        return True

    opened = False
    for _ in range(5):
        if user32.OpenClipboard(None):
            opened = True
            break
        time.sleep(0.01)
    if not opened:
        return False

    saved = None
    try:
        hprev = user32.GetClipboardData(CF_UNICODETEXT)
        if hprev:
            ptr = kernel32.GlobalLock(hprev)
            if ptr:
                try:
                    saved = ct.wstring_at(ptr)
                finally:
                    kernel32.GlobalUnlock(hprev)
        if not _set_clip(text):
            return False
    finally:
        user32.CloseClipboard()

    # Send Ctrl+V chord
    put(key_event(17))
    time.sleep(0.01)
    put(key_event(ord("V")))
    time.sleep(0.015)
    put(key_event(ord("V"), True))
    time.sleep(0.01)
    put(key_event(17, True))
    time.sleep(0.05)

    # Restore previous clipboard text if any
    if saved is not None:
        if user32.OpenClipboard(None):
            try:
                _set_clip(saved)
            finally:
                user32.CloseClipboard()
    return True


def dispatch(a,origin,bounds,emit,guard):
    """a is validated and in client pixels. guard receives global physical pixels."""
    def put(*events): emit([packet(e) for e in events])
    kind = a["kind"]
    if kind == "key":
        codes = chord(a["keys"])
        guard(None,None)
        if len(codes) == 1:
            put(key_event(codes[0]))
            time.sleep(0.02)
            put(key_event(codes[0], True))
        else:
            mods, main = codes[:-1], codes[-1]
            for m in mods:
                put(key_event(m))
                time.sleep(0.01)
            put(key_event(main))
            time.sleep(0.02)
            put(key_event(main, True))
            time.sleep(0.01)
            for m in reversed(mods):
                put(key_event(m, True))
        return
    if kind == "type":
        text = a["text"]
        guard(None, None)
        # Use instant IME-proof clipboard paste for multi-char or non-ASCII text
        if len(text) >= 4 or any(ord(c) > 127 for c in text):
            if _paste_text_via_clipboard(text, put):
                return
        # Fast single-batch Unicode SendInput fallback (no per-char sleep)
        events = []
        for ch in text:
            raw = ch.encode("utf-16-le")
            for unit in memoryview(raw).cast("H"):
                events.append(key_event(0, False, unit))
                events.append(key_event(0, True, unit))
        if events:
            put(*events)
        return
    x,y = origin[0]+a["x"],origin[1]+a["y"]
    def move(px,py): return mouse_event(0xC001,*absolute(px,py,bounds))
    start = _cursor_pos()
    if start is not None and (abs(start[0]-x) + abs(start[1]-y)) > 24:
        sx, sy = start
        steps = 3
        for n in range(1, steps + 1):
            px = sx + round((x - sx) * n / steps)
            py = sy + round((y - sy) * n / steps)
            if n == steps:
                guard(px, py)
            else:
                guard(None, None)
            put(move(px, py))
            if n < steps:
                time.sleep(0.004)
    else:
        guard(x,y)
        put(move(x,y))
    if kind == "move": return
    guard(x,y)
    if kind == "scroll": put(mouse_event(0x800,data=a["delta"]*120))
    elif kind in ("click","double_click","right_click"):
        down = 8 if kind == "right_click" else 2
        put(*([mouse_event(down),mouse_event(down*2)]*(2 if kind=="double_click" else 1)))
    elif kind == "drag":
        dx,dy = a["x2"]-a["x"],a["y2"]-a["y"]
        put(mouse_event(2))
        try:
            for n in range(1,13):
                time.sleep(0.012)
                px,py = x+round(dx*n/12),y+round(dy*n/12)
                guard(px,py)
                put(move(px,py))
        finally: put(mouse_event(4))
    else: raise Refused("Unknown action")
