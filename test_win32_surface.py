"""Exercise real GDI with private memory only. Never open a desktop DC or register hotkeys."""
import ctypes as ct
from ctypes import wintypes as w
import unittest
from unittest.mock import patch

import win32_surface as api
from control import Refused
from live import LiveSurface, Target
from test_live import Window


class GDITests(unittest.TestCase):
    def test_blocked_move_prevents_click(self):
        from native import dispatch
        driver = api.Windows()
        sent = []
        with patch.object(api, "metric", side_effect=[0, 0, 2560, 1600]), \
                patch.object(api, "send", sent.extend), patch.object(api, "cursor_position", return_value=True):
            with self.assertRaisesRegex(Refused, "Cursor did not reach"):
                dispatch({"kind": "click", "x": 30, "y": 27}, (0, 0), (0, 0, 2560, 1600),
                         driver.emit, lambda x,y: None)
        self.assertEqual([p.mi.dwFlags for p in sent], [0xC001])

    def test_color_orientation_and_size(self):
        # Synthetic top row red/green, bottom row blue/black, held in a private memory DC.
        src = api.require(api.new_dc(None))
        self.addCleanup(api.free_dc, src)
        info = api.BitmapInfo(40, 2, -2, 1, 32)
        bits = ct.c_void_p()
        dib = api.require(api.bitmap(src, ct.byref(info), 0, ct.byref(bits), None, 0))
        self.addCleanup(api.free_object, dib)
        old = api.require(api.select(src, dib))
        self.addCleanup(api.select, src, old)
        data = bytes.fromhex("0000FF00 00FF0000 FF000000 00000000")
        ct.memmove(bits, data, len(data))
        target = Target(117, 8, (0, 0, 2, 2), (0, 0, 2, 2))
        with patch.object(api, "get_dc", return_value=src), patch.object(api, "release_dc") as release:
            result = api.Windows().grab(target)
        release.assert_called_once_with(None, src)
        self.assertEqual(result.size, (2, 2))
        self.assertEqual(result.tobytes(), bytes.fromhex("FF0000 00FF00 0000FF 000000"))

    def test_hotkeys_and_physical_input(self):
        window = Window()
        live = LiveSurface(window)
        self.addCleanup(live.close)
        class Pump(api.Windows):
            def foreground(self):
                return window.target
        pump = Pump()
        states = []
        events = iter([(0x312, 119), (0xff, 0), (0x312, 119), (0x312, 120),
                       (0x312, 119), (0, 0), (0, 0), (0, 0)])
        current = None

        def peek(message, *unused):
            nonlocal current
            if current is None:
                current = next(events)
                record = ct.cast(message, ct.POINTER(w.MSG)).contents
                record.message, record.wParam = current
                return 1
            return 0

        class Clock:
            def is_set(self):
                return len(states) == 8

            def wait(self, timeout):
                nonlocal current
                states.append(live.status())
                current = None

        with patch.object(api, "peek", peek), patch.object(api, "dispatch_message"), \
                patch.object(api, "down", lambda vk: vk == 27 and len(states) in {5, 7}):
            pump._pump(live, Clock())
        self.assertEqual([s["armed"] for s in states], [True, False, True, False, True, False, False, False])
        self.assertEqual(states[-1]["reason"], "Double Escape")
        self.assertEqual(window.reads, 0)
        self.assertEqual(window.packets, [])

    def test_grab_releases_after_error(self):
        target = Target(117, 8, (0, 0, 2, 2), (0, 0, 2, 2))
        with patch.object(api, "get_dc", return_value=51), patch.object(api, "new_dc", return_value=None), \
                patch.object(api, "release_dc") as release, self.assertRaises(Refused):
            api.Windows().grab(target)
        release.assert_called_once_with(None, 51)

    def test_keyboard_state_when_no_hotkey_message_arrives(self):
        window = Window()
        live = LiveSurface(window)
        self.addCleanup(live.close)
        states = []
        class Clock:
            def is_set(self):
                return len(states) == 4
            def wait(self, timeout):
                states.append(live.status()["armed"])
        def pressed(vk):
            return vk == [0, 119, 0, 120][len(states)]
        with patch.object(api, "peek", return_value=False), patch.object(api, "down", pressed), \
                patch.object(api.Windows, "foreground", return_value=window.target):
            api.Windows()._pump(live, Clock())
        self.assertEqual(states, [False, False, True, False])

    def test_raw_control_ignores_injected_input(self):
        def injected_header(handle, command, buffer, size, header_size):
            if command == 0x10000005:
                header = ct.cast(buffer, ct.POINTER(api.RawHeader)).contents
                header.kind, header.size, header.device = 0, header_size, None
                return header_size
            return 0

        with patch.object(api, "raw_data", side_effect=injected_header):
            self.assertEqual(api.raw_control(123), "injected")

    def test_uipi_status_detects_higher_target(self):
        with patch.object(api, "process_integrity", side_effect=[(0x2000, "Medium (0x2000)"), (0x3000, "High (0x3000)")]):
            status = api.uipi_status(999)
        self.assertTrue(status["blocked"])
        self.assertEqual(status["self"], "Medium (0x2000)")
        self.assertEqual(status["target"], "High (0x3000)")
