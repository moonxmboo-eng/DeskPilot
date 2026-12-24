"""Desktop or single-window live surface. True Skydive-style one-time desktop consent."""
import json
import os
from pathlib import Path
import tempfile
import threading
import time
from typing import NamedTuple

from control import Refused, changed_ratio
from native import dispatch


class Target(NamedTuple):
    hwnd: int
    pid: int
    rect: tuple[int, int, int, int]  # screen/client left, top, width, height
    bounds: tuple[int, int, int, int]  # virtual screen


_KEEP_GRANT_PREFIXES = (
    "An elevated window blocked input",
    "DeskPilot cannot control its own window",
    "Interrupted by manual input",
)


def _consent_path():
    base = os.environ.get("LOCALAPPDATA") or tempfile.gettempdir()
    return Path(base) / "DeskPilot" / "consent.json"


class LiveSurface:
    """A separate monitor can interrupt in-flight actions or stop on F9 / Double Escape."""

    def __init__(self, driver=None, *, region=None, scope="desktop"):
        self._state = threading.RLock()
        self._sampling = threading.Lock()
        self._closed = threading.Event()
        self._threads = []
        self._target = self._latest = None
        self._epoch = self._revision = 0
        self._reason = "Press F8 or use desktop_request_control"
        self._deadline = 0
        self._grants = 0
        self._acting = False
        self._aborted = False
        self._dialog = threading.Lock()
        self._heartbeat = None
        self._raw_other = 0
        self._hotkeys = {source + "_" + key: 0 for source in ("wm", "raw", "poll", "ll")
                         for key in ("f8", "f9")}
        self._hotkeys["poll_esc"] = 0
        self._hotkeys["ll_esc"] = 0
        self._mock = driver is not None
        if driver is not None:  # explicitly driven by deterministic tests
            self.driver = driver
            self._scope = getattr(driver, "scope", "window")
            return
        self._scope = "window" if region is not None else scope
        from win32_surface import Windows
        self.driver = Windows(region, scope=self._scope)
        ready = threading.Event()
        self._start(self._monitor, ready)
        if not ready.wait(5) or self._closed.is_set():
            self.close()
            raise RuntimeError("Live controls unavailable. Check F8/F9 and other live instances.")
        if self._scope == "desktop" and self._has_saved_consent():
            try:
                self.arm()
            except Exception:
                pass
        self._start(self._stream)

    def _has_saved_consent(self):
        try:
            path = _consent_path()
            if path.exists():
                data = json.loads(path.read_text(encoding="utf-8"))
                return bool(data.get("approved"))
        except Exception:
            pass
        return False

    def _save_consent(self):
        if self._mock or self._scope != "desktop":
            return
        try:
            path = _consent_path()
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps({"approved": True, "build": "Skydive-r5"}, indent=2), encoding="utf-8")
        except Exception:
            pass

    def _idle_seconds(self):
        return None if self._scope == "desktop" else 60

    def _start(self, fn, *args):
        thread = threading.Thread(target=fn, args=args, daemon=True)
        self._threads.append(thread)
        thread.start()

    def _monitor(self, ready):
        try:
            self.driver.monitor(self, self._closed, ready)
        finally:
            self._closed.set()
            self.stop("Local input monitor closed")
            ready.set()

    def arm(self, expected=None, generation=None):
        target = self.driver.foreground()
        with self._state:
            if self._closed.is_set() or (generation is not None and generation != self._epoch):
                return
            if expected is not None and expected != target:
                self.stop("Window changed before authorization")
                return
            self._epoch += 1
            self._grants += 1
            self._target, self._latest = target, None
            self._revision = 0
            self._reason = "Armed"
            idle = self._idle_seconds()
            self._deadline = 0 if idle is None else time.monotonic() + idle
        self._save_consent()

    def record_control(self, source, key):
        with self._state:
            name = source + "_" + key
            self._hotkeys[name] = self._hotkeys.get(name, 0) + 1

    def record_raw_other(self):
        with self._state:
            self._raw_other += 1

    def on_manual_input(self):
        """In desktop mode, only interrupt an in-flight action without revoking one-time consent."""
        with self._state:
            if self._target is None:
                return
            if self._scope != "desktop":
                self.stop("Manual input")
                return
            if self._acting:
                self._aborted = True
                self._latest = None
                self._revision += 1

    def request_control(self):
        if not self._dialog.acquire(blocking=False):
            raise Refused("A local confirmation is already pending")
        try:
            with self._state:
                if self._closed.is_set() or self._target is not None:
                    raise Refused("Check desktop_status before requesting control")
                epoch = self.stop("Waiting for local confirmation")
            try:
                expected = None
                for attempt in range(5):
                    try:
                        expected = self.driver.foreground()
                        break
                    except Refused as exc:
                        if attempt == 4 or "GetForegroundWindow" not in str(exc):
                            raise
                        time.sleep(0.1)
                if self.driver.confirm(expected):
                    self.arm(expected, epoch)
                else:
                    self._cancel(epoch, "Local confirmation declined or timed out")
            except Exception:
                self._cancel(epoch, "Local confirmation unavailable or target changed")
                raise
        finally:
            self._dialog.release()
        return self.status()

    def status(self):
        with self._state:
            if self._scope == "desktop":
                controls = (
                    "One-time persistent desktop approval (saved after first consent). "
                    "Normal mouse/keyboard use between actions never revokes consent; physical input "
                    "during an action interrupts only that step. F9, Double Escape or desktop_stop pauses."
                )
            else:
                controls = (
                    "F8 or desktop_request_control with local approval. "
                    "F9, Esc or desktop_stop to stop. Manual input, focus loss or "
                    "60s idle requires a new grant."
                )
            info = {"mode": "live", "scope": self._scope, "armed": self._target is not None,
                    "reason": self._reason, "revision": self._revision,
                    "build": "Skydive-r5", "pid": os.getpid(), "grants": self._grants,
                    "hotkeys": self._hotkeys.copy(), "raw_other": self._raw_other,
                    "confirmation_pending": self._dialog.locked(),
                    "monitor_age_ms": None if self._heartbeat is None else
                        round((time.monotonic() - self._heartbeat) * 1000),
                    "controls": controls}
            target = self._target
        diag = getattr(self.driver, "diagnostics", None)
        if callable(diag):
            try:
                info.update(diag(target))
            except Exception:
                pass
        return info

    def stop(self, reason="Stopped"):
        with self._state:
            self._epoch += 1
            self._target = self._latest = None
            self._aborted = True
            self._reason = reason
            return self._epoch

    def close(self):
        self._closed.set()
        self.stop()
        for thread in self._threads:
            thread.join(2)

    def _session(self):
        with self._state:
            idle = self._idle_seconds()
            if idle is not None and self._target is not None and time.monotonic() >= self._deadline:
                self.stop("Idle timeout")
            if self._target is None or self._closed.is_set():
                raise Refused("Paused. Use F8 or desktop_request_control for local confirmation.")
            return self._epoch, self._target

    def _cancel(self, epoch, reason):
        with self._state:
            if epoch == self._epoch:
                self.stop(reason)

    def _keeps_grant(self, exc):
        if self._scope != "desktop" or not isinstance(exc, Refused):
            return False
        msg = str(exc)
        return any(msg.startswith(prefix) for prefix in _KEEP_GRANT_PREFIXES)

    def tick(self):
        with self._state:
            self._heartbeat = time.monotonic()
            if self._target is None:
                return
            epoch = self._epoch
        try:
            _, target = self._session()
            if self._scope == "desktop":
                return
            if self.driver.foreground() != target:
                self._cancel(epoch, "Window changed")
        except (Refused, OSError):
            self._cancel(epoch, "Window unavailable")

    def _stream(self):
        while not self._closed.wait(0.125):
            if self._target is None:
                continue
            try:
                self.sample()
            except Refused:
                continue
            except Exception:
                self.stop("Capture unavailable")

    def sample(self):
        """Keep only the latest version, including changes that later revert."""
        with self._sampling:
            epoch, target = self._session()
            try:
                self.driver.check(target, None, None, for_input=False)
                image = self.driver.grab(target)
                if image.size != target.rect[2:]:
                    raise Refused("Wrong capture size")
                self.driver.check(target, None, None, for_input=False)
                previous = self._latest
                changed = previous is None or changed_ratio(previous, image) >= 0.01
                with self._state:
                    if self._session() != (epoch, target):
                        raise Refused("Grant changed")
                    if changed:
                        self._revision += 1
                        self._latest = image
                    return (epoch, target, self._revision), self._latest
            except Exception as exc:
                if self._keeps_grant(exc):
                    raise
                self._cancel(epoch, "Check target, focus and visibility")
                if isinstance(exc, Refused):
                    raise
                raise Refused("Window capture failed. Check focus and visibility.") from None

    def direct_identity(self):
        """Return (identity, (width, height)) without grabbing a full-screen frame."""
        epoch, target = self._session()
        with self._state:
            rev = self._revision
        return (epoch, target, rev), target.rect[2:]

    def capture(self):
        identity, image = self.sample()
        with self._state:
            if self._session() != identity[:2]:
                raise Refused("Grant changed")
            idle = self._idle_seconds()
            if idle is not None:
                self._deadline = time.monotonic() + idle
        return identity, image

    def apply(self, identity, action):
        epoch, target, revision = identity
        first = True

        def guard(x, y):
            nonlocal first
            self.driver.check(target, x, y)
            with self._state:
                if self._aborted:
                    raise Refused("Interrupted by manual input")
                if self._session() != (epoch, target):
                    raise Refused("Interrupted")
                if self._scope != "desktop" and first and self._revision != revision:
                    raise Refused("Screen changed before dispatch")
                first = False

        with self._state:
            self._acting = True
            self._aborted = False
        try:
            # Serialize against background frame publication, never against stop().
            with self._sampling:
                dispatch(action, target.rect[:2], target.bounds, self.driver.emit, guard)
        except Exception as exc:
            if not self._keeps_grant(exc):
                self._cancel(epoch, "Input interrupted. Check the result before retrying.")
            raise
        finally:
            with self._state:
                self._acting = False
