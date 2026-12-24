"""Opt-in local streaming speech. Only desktop_listen can open an input device."""
import asyncio
from contextlib import aclosing
from functools import lru_cache

from control import Refused


@lru_cache(maxsize=1)
def load_engine():
    from asr import engine
    return engine()


async def speech():
    import sounddevice as sd
    from asr import Decoder

    decoder = Decoder(await asyncio.to_thread(load_engine))
    loop = asyncio.get_running_loop()
    blocks = asyncio.Queue(maxsize=12)
    overflow = asyncio.Event()

    def offer(block):
        if block is None or blocks.full():
            overflow.set()
        else:
            blocks.put_nowait(block)

    def on_audio(samples, count, timer, status):
        loop.call_soon_threadsafe(offer, None if status else samples[:, 0].copy())

    rate = int(sd.query_devices(kind="input")["default_samplerate"])
    with sd.InputStream(channels=1, dtype="float32", samplerate=rate,
                        blocksize=round(rate * 0.04), callback=on_audio):
        async with asyncio.timeout(20):
            while True:
                block = await blocks.get()
                if overflow.is_set():
                    raise Refused("Speech interrupted by an audio gap")
                for item in await asyncio.to_thread(list, decoder.feed(block, rate)):
                    yield item
                    if item["stopped"]:
                        return


class Voice:
    def __init__(self, controller, source=None):
        self.control = controller
        self.source = source or speech
        self.task = self.pending = None
        self.changed = asyncio.Event()
        self.waiting = self.error = self.speaking = False

    @property
    def active(self):
        return self.task is not None and not self.task.done()

    async def _run(self):
        try:
            async with aclosing(self.source()) as stream:
                async for item in stream:
                    if not self.control.surface.status()["armed"]:
                        return
                    self.speaking = True
                    if item["stopped"]:
                        await asyncio.to_thread(self.control.stop)
                        self.pending = item
                        self.changed.set()
                        return
                    await asyncio.to_thread(self.control.invalidate)
                    if item["final"]:
                        self.pending = item
                        self.speaking = False
                        self.changed.set()
        except TimeoutError:
            pass
        except Exception:
            self.error = True
        finally:
            self.speaking = False
            self.changed.set()

    async def _watch(self):
        try:
            async with asyncio.TaskGroup() as group:
                reader = group.create_task(self._run())
                while not reader.done():
                    await asyncio.sleep(0.05)
                    if not self.control.surface.status()["armed"]:
                        reader.cancel()
                        break
        finally:
            self.changed.set()

    async def close(self):
        if self.active:
            self.task.cancel()
            await asyncio.gather(self.task, return_exceptions=True)
        self.pending = None
        self.changed.set()

    async def listen(self):
        if self.waiting:
            raise Refused("A voice request is already waiting")
        if not self.control.surface.status()["armed"]:
            raise Refused("Desktop is paused")
        self.waiting = True
        try:
            if self.pending is None:
                self.changed.clear()
                if not self.active:
                    self.error = False
                    self.task = asyncio.create_task(self._watch())
                await self.changed.wait()
            if self.error:
                raise Refused("Check the X-ASR model files, audio stream and microphone access.")
            result, self.pending = self.pending, None
            if result is None:
                raise Refused("Listening ended without an instruction")
            return result
        except asyncio.CancelledError:
            await self.close()
            raise
        finally:
            self.waiting = False
