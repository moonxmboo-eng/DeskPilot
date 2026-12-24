"""Exercise the normal MCP stdio entry point. No real input, screen or network."""
import asyncio
import base64
import io
import json
import sys
import threading
import unittest
from contextlib import asynccontextmanager
from datetime import timedelta
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.memory import create_connected_server_and_client_session
from PIL import Image

from demo import DemoSurface
from server import build_server


@asynccontextmanager
async def client(*args):
    server = Path(__file__).resolve().with_name("server.py")
    params = StdioServerParameters(command=sys.executable, args=["-B", str(server), *args])
    async with stdio_client(params) as streams:
        async with ClientSession(*streams, read_timeout_seconds=timedelta(seconds=10)) as session:
            await session.initialize()
            yield session


class StdioTests(unittest.IsolatedAsyncioTestCase):
    async def call(self, name, **args):
        result = await self.session.call_tool(name, args)
        self.assertFalse(result.isError, str(result.content)[:200])
        return json.loads(result.content[0].text)

    async def observe(self):
        result = await self.session.call_tool("desktop_observe", {})
        self.assertFalse(result.isError, str(result.content)[:200])
        meta, image = result.content
        frame = json.loads(meta.text)
        self.assertEqual(image.mimeType, "image/png")
        png = base64.b64decode(image.data, validate=True)
        with Image.open(io.BytesIO(png)) as screen:
            self.assertEqual(screen.size, (frame["width"], frame["height"]))
            screen.verify()
        return frame["frame_id"], png

    async def test_demo_roundtrip(self):
        async with client() as session:
            self.session = session
            names = {t.name for t in (await session.list_tools()).tools}
            self.assertEqual(names, {"desktop_observe", "desktop_status", "desktop_act", "desktop_stop"})
            self.assertEqual((await self.call("desktop_status"))["mode"], "demo")
            frame, initial = await self.observe()
            click = {"frame_id": frame, "action": {"kind": "click", "x": 500, "y": 500}}
            receipt = await self.call("desktop_act", **click)
            self.assertTrue(receipt["dispatched"])
            self.assertFalse(receipt["verified"])
            self.assertTrue((await session.call_tool("desktop_act", click)).isError)
            frame, focused = await self.observe()
            self.assertNotEqual(initial, focused)
            message = "你好，DeskPilot"
            await self.call("desktop_act", frame_id=frame, action={"kind": "type", "text": message})
            frame, written = await self.observe()
            self.assertNotEqual(focused, written)
            self.assertEqual((await self.call("desktop_status"))["text"], message)
            await self.call("desktop_act", frame_id=frame, action={"kind": "key", "keys": "enter"})
            self.assertEqual((await self.call("desktop_status"))["saved"], message)
            self.assertFalse((await self.call("desktop_stop"))["armed"])
            self.assertTrue((await session.call_tool("desktop_observe", {})).isError)

    async def test_vision_explicitly_enabled(self):
        async with client("--vision") as session:
            self.assertIn("desktop_suggest", {t.name for t in (await session.list_tools()).tools})

    async def test_stop_during_vision_request(self):
        started = threading.Event()
        release = threading.Event()

        def slow_model(png, goal):
            started.set()
            if not release.wait(5):
                raise TimeoutError("MCP stop blocked by model inference")
            return {"kind": "click", "x": 500, "y": 500}

        surface = DemoSurface()
        async with create_connected_server_and_client_session(build_server(surface, slow_model)) as session:
            self.session = session
            frame, _ = await self.observe()
            request = session.call_tool("desktop_suggest", {"frame_id": frame, "goal": "Focus the field"})
            pending = asyncio.create_task(request)
            try:
                self.assertTrue(await asyncio.to_thread(started.wait, 2))
                stopped = await asyncio.wait_for(self.call("desktop_stop"), timeout=2)
                self.assertFalse(stopped["armed"])
                self.assertFalse(pending.done())
            finally:
                release.set()
            self.assertTrue((await pending).isError)
            self.assertFalse(surface.status()["focused"])
