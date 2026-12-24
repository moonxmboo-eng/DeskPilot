"""One observed frame permits at most one direct action."""
import io
import secrets
import threading
import time
from PIL import Image, ImageChops

class Refused(ValueError):
    pass

MODS = {"ctrl":17, "control":17, "shift":16, "alt":18, "win":91}
KEYS = {**{ch.lower():ord(ch) for ch in "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"},
        **{f"f{i}":111+i for i in range(1,13)},
        **{f"numpad{i}":96+i for i in range(10)},
        "enter":13, "return":13, "tab":9, "space":32,
        "esc":27, "escape":27, "backspace":8, "delete":46, "del":46, "home":36, "end":35, "pageup":33,
        "pagedown":34, "left":37, "up":38, "right":39, "down":40, "insert":45,
        "win":91, "shift":16, "ctrl":17, "control":17, "alt":18,
        "-":189, "minus":189, "=":187, "equal":187, ".":190, "period":190,
        ",":188, "comma":188, "/":191, "slash":191, ";":186, "'":222,
        "[":219, "]":221, "\\":220, "`":192}
FIELDS = {k: {"x","y"} for k in ("move","click","double_click","right_click")}
FIELDS.update(drag={"x","y","x2","y2"},scroll={"x","y","delta"},key={"keys"},type={"text"})

def chord(keys):
    if not isinstance(keys, str) or len(keys)>32: raise Refused("Invalid chord")
    parts = [p.strip() for p in keys.lower().split("+") if p.strip()]
    if not parts: raise Refused("Invalid chord")
    *mods, key = parts
    if key not in KEYS or len(set(mods)) != len(mods) or not set(mods) <= MODS.keys():
        raise Refused("Unsupported chord")
    if key in {"f8","f9"} or ("alt" in mods and key in {"tab","esc","escape"}):
        raise Refused("Reserved key")
    return [MODS[m] for m in mods] + [KEYS[key]]

def validate(a):
    if not isinstance(a,dict) or type(a.get("kind")) is not str:
        raise Refused("Expected an action object")
    kind = a["kind"]
    if kind not in FIELDS or set(a) != {"kind"} | FIELDS[kind]:
        raise Refused("Unknown action or invalid fields")
    for name in FIELDS[kind] & {"x","y","x2","y2"}:
        if type(a[name]) is not int or not 0 <= a[name] <= 1000:
            raise Refused("Expected integer coordinates 0..1000")
    if kind == "scroll" and (type(a["delta"]) is not int or not 1 <= abs(a["delta"]) <= 10):
        raise Refused("Scroll by 1..10 notches, positive up")
    if kind == "key": chord(a["keys"])
    if kind == "type":
        text = a["text"]
        if not isinstance(text,str) or not 1 <= len(text) <= 256 or not text.isprintable():
            raise Refused("Use 1..256 printable characters; send Enter separately")
    return a.copy()

def pixel(coord, size):
    return round(coord * (size-1) / 1000)

def changed_ratio(before, after):
    if before.size != after.size:
        return 1.0
    diff = ImageChops.difference(before, after).convert("L")
    if not diff.getbbox():
        return 0.0
    total = before.width * before.height
    return (total - diff.histogram()[0]) / total if total else 0.0

def patch_changed(before, after, x, y, radius=16):
    box = (max(0, x - radius), max(0, y - radius),
           min(before.width, x + radius + 1), min(before.height, y + radius + 1))
    return bool(ImageChops.difference(before.crop(box), after.crop(box)).getbbox())

class Controller:
    def __init__(self, surface, clock=time.monotonic):
        self.surface, self.clock = surface, clock
        self.current = None
        self.lock = threading.RLock()

    def observe(self):
        with self.lock:
            self.current = None
            identity, image = self.surface.capture()
            w, h = image.size
            shown = image.copy()
            shown.thumbnail((1440, 1080), Image.Resampling.LANCZOS)
            buf = io.BytesIO()
            shown.save(buf,"PNG",compress_level=2)
            token = secrets.token_hex(12)
            self.current = (token,self.clock(),identity,image,buf.getvalue())
            return {"frame_id":token,"width":shown.width,"height":shown.height,
                    "original_size":[w,h],"coordinates":"normalized 0..1000","ttl_s":30},buf.getvalue()

    def _ticket(self, token):
        f = self.current
        if not f or token != f[0] or self.clock()-f[1] >= 30:
            raise Refused("Stale or consumed frame; observe again")
        return f

    def _verify(self, frame, action=None):
        identity, picture = self.surface.capture()
        same_grant = (identity[:2] == frame[2][:2]) if (isinstance(identity, tuple) and isinstance(frame[2], tuple) and len(identity) >= 2 and len(frame[2]) >= 2) else (identity == frame[2])
        if not same_grant or picture.size != frame[3].size or self.clock()-frame[1] >= 30:
            raise Refused("Window or pixels changed, or frame expired; observe again")
        if picture.tobytes() == frame[3].tobytes():
            return
        if action is not None and "x" in action:
            if patch_changed(frame[3], picture, action["x"], action["y"]):
                raise Refused("Target area changed; observe again")
            if "x2" in action and patch_changed(frame[3], picture, action["x2"], action["y2"]):
                raise Refused("Target area changed; observe again")
            if changed_ratio(frame[3], picture) >= 0.20:
                raise Refused("Window or pixels changed, or frame expired; observe again")
            return
        # Keyboard / type actions: allow live animations, cursor blink, or newly opened dialogs.
        return

    def act(self, frame_id, action):
        a = validate(action)
        with self.lock:
            f = self._ticket(frame_id)
            self.current = None  # also consume on uncertain dispatch
            for k in ("x","y","x2","y2"):
                if k in a: a[k] = pixel(a[k], f[3].width if k.startswith("x") else f[3].height)
            self._verify(f, a)
            self.surface.apply(f[2],a)

    def act_direct(self, action):
        """Fast-path action execution for batches without redundant per-step full-screen captures."""
        a = validate(action)
        with self.lock:
            self.current = None
            direct_fn = getattr(self.surface, "direct_identity", None)
            if callable(direct_fn):
                identity, (width, height) = direct_fn()
            else:
                identity, img = self.surface.capture()
                width, height = img.size
            for k in ("x","y","x2","y2"):
                if k in a: a[k] = pixel(a[k], width if k.startswith("x") else height)
            self.surface.apply(identity, a)
            return {"ok": True, "kind": a["kind"]}
            return {"dispatched":True,"kind":a["kind"],"verified":False}

    def suggest(self, frame_id, goal, model):
        with self.lock:
            f = self._ticket(frame_id)
            self._verify(f)
        action = model(f[4],goal)
        with self.lock:
            self._verify(self._ticket(frame_id))
            if action != {"kind":"done"}: validate(action)
            return {"frame_id":frame_id,"action":action,"dispatched":False}

    def invalidate(self):
        with self.lock:
            self.current = None

    def stop(self):
        self.surface.stop()  # never wait for model/dispatch lock to cancel
        self.invalidate()
