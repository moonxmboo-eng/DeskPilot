"""In-memory note editor for testing DeskPilot without access to any desktop."""
import os
import threading
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

from control import Refused

FIELD = (52, 184, 748, 256)
SAVE = (566, 288, 748, 344)


def font(size, bold=False):
    path = Path(os.environ.get("WINDIR", "C:/Windows")) / "Fonts"
    try:
        return ImageFont.truetype(str(path / ("msyhbd.ttc" if bold else "msyh.ttc")), size)
    except OSError:
        return ImageFont.load_default(size=size)


def inside(rect, x, y):
    left, top, right, bottom = rect
    return left <= x <= right and top <= y <= bottom


class DemoSurface:
    def __init__(self):
        self.lock = threading.RLock()
        self.armed = True
        self.focused = False
        self.text = ""
        self.saved = ""
        self.revision = 0
        self.small = font(16)
        self.body = font(21)
        self.heading = font(34, bold=True)

    def status(self):
        with self.lock:
            return {"mode": "demo", "armed": self.armed, "focused": self.focused,
                    "text": self.text, "saved": self.saved}

    def stop(self):
        with self.lock:
            self.armed = False
            self.focused = False

    close = stop

    def capture(self):
        with self.lock:
            if not self.armed:
                raise Refused("Demo stopped. Restart the server to reset.")
            canvas = Image.new("RGB", (800, 440), "#f4f6fb")
            draw = ImageDraw.Draw(canvas)
            ink, gray, blue = "#172844", "#50607a", "#2859ce"
            draw.text((52, 36), "DESKPILOT    /    LOCAL DEMO", font=self.small, fill=blue)
            draw.text((50, 75), "Quick note", font=self.heading, fill=ink)
            draw.text((52, 137), "Click the field, type a note, then press Enter or click Save.",
                      font=self.small, fill=gray)
            draw.rounded_rectangle(FIELD, 12, fill="white", width=3 if self.focused else 1,
                                   outline=blue if self.focused else "#bac6d8")
            label = self.text or ("|" if self.focused else "Type here")
            # Clip long values to the field and show the most recent characters.
            field = Image.new("RGB", (652, 42), "white")
            contents = ImageDraw.Draw(field)
            start = min(0, 648 - round(contents.textlength(label, font=self.body)))
            contents.text((start, 5), label, font=self.body, fill=ink if self.text else gray)
            canvas.paste(field, (74, 199))
            draw.rounded_rectangle(SAVE, 12, fill=blue)
            draw.text((657, 316), "Save", anchor="mm", font=self.body, fill="white")
            notice = "Saved in memory" if self.saved and self.text == self.saved else "Only in memory"
            draw.text((52, 305), notice, font=self.small, fill=gray)
            return self.revision, canvas

    def apply(self, identity, action):
        with self.lock:
            if not self.armed or identity != self.revision:
                raise Refused("Demo stopped or changed")
            kind = action["kind"]
            if kind in {"click", "double_click"}:
                x, y = action["x"], action["y"]
                self.focused = inside(FIELD, x, y)
                if inside(SAVE, x, y):
                    self.saved = self.text
            elif self.focused and kind == "type":
                if len(self.text) + len(action["text"]) > 256:
                    raise Refused("Demo note limit is 256 characters")
                self.text += action["text"]
            elif self.focused and kind == "key" and action["keys"].lower() == "enter":
                self.saved = self.text
                self.focused = False
            elif self.focused and kind == "key" and action["keys"].lower() == "backspace":
                self.text = self.text[:-1]
            else:
                raise Refused("Demo supports click, double_click, and focused type, Enter or Backspace")
            self.revision += 1
