"""Live safety and capture behavior with an in-memory window and a packet recorder."""
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

from PIL import Image

from control import Controller, Refused
from daemon import DaemonServer, DaemonService, discover_daemon
from live import LiveSurface, Target


class Window:
    def __init__(self, scope="window"):
        self.scope = scope
        self.target = Target(17, 42, (-100, 40, 101, 81), (-1920, 0, 3840, 1080))
        self.image = Image.new("RGB", (101, 81), "white")
        self.reads = 0
        self.packets = []
        self.covered = False
        self.elevated = False
        self.takeover = None

    def foreground(self):
        return self.target

    def grab(self, target):
        self.reads += 1
        return self.image.copy()

    def check(self, target, x, y):
        if self.elevated:
            raise Refused("An elevated window blocked input (DeskPilot=Medium (0x2000), target=High (0x3000)).")
        if target != self.target or self.covered:
            raise Refused("wrong destination")

    def emit(self, packets):
        self.packets.extend(packets)
        if self.takeover:
            self.takeover()


class LiveTests(unittest.TestCase):
    click = {"kind": "click", "x": 500, "y": 500}

    def setUp(self):
        self.window = Window()
        self.surface = LiveSurface(self.window)
        self.addCleanup(self.surface.close)
        self.c = Controller(self.surface)

    def observe(self):
        return self.c.observe()[0]["frame_id"]

    def test_explicit_local_arm(self):
        with self.assertRaises(Refused):
            self.observe()
        self.assertEqual(self.window.reads, 0)
        self.surface.arm()
        self.c.act(self.observe(), self.click)
        self.assertEqual([p.mi.dwFlags for p in self.window.packets], [0xc001, 2, 4])
        self.c.stop()
        self.assertFalse(self.surface.status()["armed"])
        with self.assertRaises(Refused):
            self.observe()

    def test_focus_loss_disarms_even_after_return(self):
        self.surface.arm()
        ticket = self.observe()
        target = self.window.target
        self.window.target = target._replace(hwnd=18)
        self.surface.tick()
        self.window.target = target
        with self.assertRaises(Refused):
            self.c.act(ticket, self.click)
        self.assertFalse(self.surface.status()["armed"])
        self.assertFalse(self.window.packets)

    def test_user_input_then_rearm_invalidates_ticket(self):
        self.surface.arm()
        ticket = self.observe()
        self.surface.stop("user input")
        self.surface.arm()
        with self.assertRaises(Refused):
            self.c.act(ticket, self.click)
        self.assertFalse(self.window.packets)

    def test_observed_transient_invalidates_even_if_pixels_return(self):
        self.surface.arm()
        ticket = self.observe()
        for color in ("blue", "white"):
            self.window.image.paste(color, (0, 0, 10, 10))
            self.surface.sample()
        with self.assertRaises(Refused):
            self.c.act(ticket, self.click)
        self.assertFalse(self.window.packets)

    def test_covered_point_refused(self):
        self.surface.arm()
        ticket = self.observe()
        self.window.covered = True
        with self.assertRaises(Refused):
            self.c.act(ticket, self.click)
        self.assertFalse(self.window.packets)

    def test_takeover_between_text_chunks(self):
        self.surface.arm()
        self.window.takeover = self.surface.stop
        with self.assertRaises(Refused):
            self.c.act(self.observe(), {"kind": "type", "text": "abcdefghijk"})
        self.assertEqual(len(self.window.packets), 16)

    def test_stop_during_capture_discards_pixels(self):
        self.surface.arm()
        entered, resume = threading.Event(), threading.Event()
        def delayed(_):
            entered.set()
            resume.wait(2)
            return self.window.image.copy()
        with patch.object(self.window, "grab", delayed):
            def sample():
                with self.assertRaises(Refused):
                    self.surface.capture()
            from concurrent.futures import ThreadPoolExecutor
            with ThreadPoolExecutor(max_workers=1) as pool:
                future = pool.submit(sample)
                self.assertTrue(entered.wait(1))
                self.surface.stop()
                resume.set()
                future.result(2)
        self.assertFalse(self.surface.status()["armed"])

    def test_keeps_latest_while_model_runs(self):
        self.surface.arm()
        ticket = self.observe()
        def changed(png, goal):
            self.window.image.paste("red", (0, 0, 10, 10))
            self.surface.sample()
            return self.click
        with self.assertRaises(Refused):
            self.c.suggest(ticket, "go", changed)
        self.assertFalse(self.window.packets)

    def test_desktop_scope_survives_window_switch_and_elevated_refusal(self):
        desktop = Window(scope="desktop")
        surface = LiveSurface(desktop)
        self.addCleanup(surface.close)
        ctrl = Controller(surface)
        surface.arm()
        desktop.target = desktop.target._replace(hwnd=99)
        surface.tick()
        self.assertTrue(surface.status()["armed"])
        desktop.elevated = True
        with self.assertRaises(Refused):
            ctrl.observe()
        self.assertTrue(surface.status()["armed"])
        desktop.elevated = False
        meta, _ = ctrl.observe()
        self.assertIn("frame_id", meta)

    def test_daemon_bridge_roundtrip(self):
        desktop = Window(scope="desktop")
        surface = LiveSurface(desktop)
        service = DaemonService(surface)
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "daemon.json"
            server = DaemonServer(service, port=0, state_file=state)
            server.write_state()
            thread = threading.Thread(target=server.httpd.serve_forever, daemon=True)
            thread.start()
            try:
                client = discover_daemon(state_file=state)
                self.assertIsNotNone(client)
                status = client.call("desktop_status")
                self.assertEqual(status["build"], "Skydive-r4")
                self.assertEqual(status["bridge"], "daemon")
                surface.arm()
                obs = client.call("desktop_observe")
                self.assertIn("frame_id", obs["meta"])
                self.assertTrue(obs["png_b64"])
            finally:
                server.shutdown()
                service.close()
                thread.join(2)
