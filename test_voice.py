"""Feed real synthetic speech to the same decoder as the microphone, over MCP."""
import asyncio
import json
import unittest
from unittest.mock import patch

from mcp.shared.memory import create_connected_server_and_client_session

from demo import DemoSurface
from server import build_server


class SpeechTests(unittest.IsolatedAsyncioTestCase):
    async def test_audio_through_mcp(self):
        from asr import Decoder, HERE, np
        from voice import load_engine

        recognizer = await asyncio.to_thread(load_engine)
        resume = asyncio.Event()

        async def from_fixture():
            for name in ("save", "stop"):
                decoder = Decoder(recognizer)
                audio = np.fromfile(HERE / (name + ".pcm"), "<i2").astype("float32") / 32768
                audio = np.pad(audio, (0, 48000))
                for i in range(0, len(audio), 640):
                    for item in decoder.feed(audio[i:i+640]):
                        yield item
                        if item["stopped"]:
                            return
                await resume.wait()

        demo = DemoSurface()
        with patch("voice.speech", from_fixture):
            app = build_server(demo, voice=True)
        async with create_connected_server_and_client_session(app) as session:
            before = await session.call_tool("desktop_observe", {})
            frame = json.loads(before.content[0].text)["frame_id"]
            result = await session.call_tool("desktop_listen", {})
            self.assertFalse(result.isError)
            self.assertEqual(json.loads(result.content[0].text)["text"].replace(" ", ""), "点击保存")
            stale = await session.call_tool("desktop_act", {
                "frame_id": frame, "action": {"kind": "click", "x": 500, "y": 500}})
            self.assertTrue(stale.isError)
            self.assertFalse(demo.focused)
            resume.set()
            async with asyncio.timeout(6):
                while demo.armed:
                    await asyncio.sleep(0.02)
            self.assertTrue((await session.call_tool("desktop_observe", {})).isError)
            await session.call_tool("desktop_stop", {})
