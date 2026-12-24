"""No global input, screenshots, hardware or authorization dialogs in these tests."""
import asyncio
import ctypes as ct
import json
import threading
import unittest
from ctypes import wintypes as w
from unittest.mock import patch

from mcp.shared.memory import create_connected_server_and_client_session

import win32_surface as api
from live import LiveSurface
from server import build_server
from test_live import Window


class Hotkeys(unittest.TestCase):
    def run_events(self, rows):
        window = Window()
        surface = LiveSurface(window)
        self.addCleanup(surface.close)
        states = []
        queue = []
        def peek(message, *args):
            if not queue:
                return 0
            code, param, data = queue.pop(0)
            msg = ct.cast(message, ct.POINTER(w.MSG)).contents
            msg.message, msg.wParam, msg.lParam = code, param, data
            return 1
        class Clock:
            def is_set(self):
                return len(states) >= len(rows)
            def wait(self, timeout):
                states.append(surface.status())
                if len(states) < len(rows):
                    queue.extend(rows[len(states)])
        queue.extend(rows[0])
        with patch.object(api, "peek", peek), patch.object(api, "dispatch_message"), \
                patch.object(api, "down", return_value=False), \
                patch.object(api, "raw_control", lambda handle: {1:"f8_down", 2:"f8_up",
                     3:"f9_down", 4:"other"}[handle]), \
                patch.object(api.Windows, "foreground", return_value=window.target):
            api.Windows()._pump(surface, Clock())
        self.assertEqual(window.reads, 0)
        self.assertFalse(window.packets)
        return states

    def test_raw_only_and_takeover(self):
        states = self.run_events([[(255, 0, 1)], [(255, 0, 2)], [(255, 0, 4)]])
        self.assertEqual([s["armed"] for s in states], [False, True, False])
        self.assertEqual(states[-1]["reason"], "Manual input")
        self.assertEqual(states[-1]["hotkeys"]["raw_f8"], 1)
        self.assertEqual(states[-1]["grants"], 1)

    def test_duplicate_and_delayed_release(self):
        states = self.run_events([[(786,119,0), (255,0,1)], [(255,0,2)], [(255,0,2)], [(255,0,3)]])
        self.assertTrue(states[2]["armed"])
        self.assertEqual(states[-1]["grants"], 1)
        self.assertFalse(states[-1]["armed"])
        self.assertEqual(states[-1]["reason"], "F9")

    def test_stop_wins_same_message_batch(self):
        states = self.run_events([[(255,0,1), (255,0,3), (786,119,0), (255,0,2)]])
        self.assertEqual(states[0]["grants"], 0)
        self.assertFalse(states[0]["armed"])

    def test_real_private_message_queue(self):
        # Post to an unregistered message-only sink. Never synthesize desktop input.
        # Only an isolated fake window can be selected and no capture thread is started.
        window = Window()
        surface = LiveSurface(window)
        self.addCleanup(surface.close)
        sink = api.require(api.create(0, "STATIC", None, 0, 0, 0, 0, 0, -3, None, None, None))
        self.addCleanup(api.destroy, sink)
        post = api.bind(api.user, "PostMessageW", w.BOOL, w.HWND, w.UINT, w.WPARAM, w.LPARAM)
        states = []
        class Clock:
            def is_set(self):
                return len(states) == 2
            def wait(self, timeout):
                states.append(surface.status())
                if len(states) == 1:
                    api.require(post(sink, 0x312, 120, 120 << 16))
        with patch.object(api, "down", return_value=False), \
                patch.object(api.Windows, "foreground", return_value=window.target):
            api.require(post(sink, 0x312, 119, 119 << 16))
            api.Windows()._pump(surface, Clock(), sink)
        self.assertEqual([s["armed"] for s in states], [True, False])
        self.assertEqual(states[-1]["hotkeys"]["wm_f9"], 1)
        self.assertEqual(states[-1]["hotkeys"]["wm_f8"], 1)
        self.assertEqual(states[-1]["reason"], "F9")
        self.assertFalse(window.packets)
        self.assertEqual(window.reads, 0)

    def test_dialog_decision_is_local_and_defaults_to_no(self):
        target = Window().target
        driver = api.Windows()
        for answer in (7, 32000, 0, 6):
            with self.subTest(answer=answer), patch.object(driver, "foreground", return_value=target), \
                    patch.object(api, "window_title"), patch.object(api, "foreground", return_value=target.hwnd), \
                    patch.object(api, "held_inputs", return_value=False), patch.object(api, "bind") as factory:
                box = factory.return_value
                box.return_value = answer
                self.assertEqual(driver.confirm(target), answer == 6)
                _, prompt, _, flags, _, timeout = box.call_args.args
                self.assertTrue(flags & 0x100)
                self.assertIn(str(target.hwnd), prompt)
                self.assertEqual(timeout, 20000)

    def test_raw_packet_parser(self):
        self.assertEqual(ct.sizeof(api.RawHeader), 24 if ct.sizeof(ct.c_void_p) == 8 else 16)
        def fill(handle, command, dst, size, header):
            packet = ct.cast(dst, ct.POINTER(api.KeyboardPacket)).contents
            packet.header.kind = 1
            packet.header.size = ct.sizeof(packet)
            packet.key.vk, packet.key.flags = handle
            return ct.sizeof(packet)
        with patch.object(api, "raw_data", fill):
            self.assertEqual(api.raw_control((119,0)), "f8_down")
            self.assertEqual(api.raw_control((119,1)), "f8_up")
            self.assertEqual(api.raw_control((120,0)), "f9_down")
            self.assertEqual(api.raw_control((65,0)), "other")


class LocalConsent(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.driver = Window()
        self.driver.confirm = lambda target: False
        self.surface = LiveSurface(self.driver)
        self.addCleanup(self.surface.close)

    async def test_mcp_local_decision(self):
        async with create_connected_server_and_client_session(build_server(self.surface, voice=True)) as session:
            tools = {t.name for t in (await session.list_tools()).tools}
            self.assertIn("desktop_request_control", tools)
            rejected = await session.call_tool("desktop_request_control", {"approve":True})
            self.assertTrue(rejected.isError)
            denied = await session.call_tool("desktop_request_control", {})
            self.assertFalse(json.loads(denied.content[0].text)["armed"])
            self.assertTrue((await session.call_tool("desktop_observe", {})).isError)
            self.assertTrue((await session.call_tool("desktop_listen", {})).isError)
            self.driver.confirm = lambda target: True
            granted = await session.call_tool("desktop_request_control", {})
            self.assertTrue(json.loads(granted.content[0].text)["armed"])
            self.assertFalse((await session.call_tool("desktop_observe", {})).isError)

    async def test_stop_while_waiting(self):
        shown, release = threading.Event(), threading.Event()
        def confirm(target):
            shown.set()
            return release.wait(3)
        self.driver.confirm = confirm
        async with create_connected_server_and_client_session(build_server(self.surface)) as session:
            task = asyncio.create_task(session.call_tool("desktop_request_control", {}))
            try:
                self.assertTrue(await asyncio.to_thread(shown.wait,1))
                other = await session.call_tool("desktop_request_control", {})
                self.assertTrue(other.isError)
                await asyncio.wait_for(session.call_tool("desktop_stop", {}), 1)
            finally:
                release.set()
            await task
        self.assertFalse(self.surface.status()["armed"])
        self.assertEqual(self.surface.status()["reason"], "Stopped")

    async def test_switched_window_never_authorized(self):
        def change(target):
            self.driver.target = target._replace(hwnd=99)
            return True
        self.driver.confirm = change
        await asyncio.to_thread(self.surface.request_control)
        self.assertFalse(self.surface.status()["armed"])
        self.assertEqual(self.surface.status()["grants"], 0)
