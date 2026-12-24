// No desktop or network access. Only exercise the service's pure request builder.
import assert from "node:assert/strict";
import test from "node:test";
import { buildBatch } from "./deskpilot-service.mjs";

let sequence = 0;
const frame = (n, r = 0) => ({ frame_id: "f" + n, revision: String(r), width: 100, height: 60 });
const shot = n => ({ meta: frame(n), png_b64: "AQI=" });
const done = (n, r = 0, steps = 1) => ({
  ok: true, steps, batch_id: "b1", elapsed_ms: 23, after: frame(n, r),
  ...(r === 0 && { png_b64: "AwQ=" }),
});

async function isolated(t, ...responses) {
  const previous = globalThis.nodeRepl;
  const calls = [], images = [];
  globalThis.nodeRepl = {
    async rpc(service, { method, params }) {
      assert.equal(service, "deskpilot");
      const data = method === "run" ? buildBatch(params) : params;
      calls.push({ method, data });
      assert.ok(responses.length, "unexpected RPC");
      const value = responses.shift();
      if (value instanceof Error) throw value;
      return value;
    },
    async emitImage(data) {
      images.push([...data]);
    },
  };
  t.after(() => {
    if (previous === undefined) delete globalThis.nodeRepl;
    else globalThis.nodeRepl = previous;
    assert.equal(responses.length, 0, "unconsumed response");
  });
  const { dp } = await import("./deskpilot-client.mjs?test=" + ++sequence);
  return { dp, calls, images };
}

test("live uses the active feed with no extra screenshot request or stale frame", async t => {
  const { dp, calls, images } = await isolated(t, done(2, 0, 4), done(3));
  const r = await dp.run("click 500 500\nkey CTRL+L\ntype https://github.com\nkey enter");
  assert.equal(r.frame, "f2.0");
  assert.equal(r.batch_id, "b1");
  assert.equal(r.elapsed_ms, 23);
  assert.equal(r.steps, 4);
  assert.equal("png_b64" in r, false);
  assert.deepEqual(calls[0], {
    method: "run", data: { live: true, include_image: true, actions: [
      { kind: "click", x: 500, y: 500 }, { kind: "key", keys: "CTRL+L" },
      { kind: "type", text: "https://github.com" }, { kind: "key", keys: "enter" },
    ] },
  });
  await dp.key(["ctrl", "l"]);
  assert.deepEqual(calls[1].data, {
    live: true, include_image: true, actions: [{ kind: "key", keys: ["ctrl", "l"] }],
  });
  assert.deepEqual(images, [[3, 4], [3, 4]]);
});

test("manual observations are fresh and no-image responses advance revision", async t => {
  const { dp, calls, images } = await isolated(t, shot(1), shot(2), done(2, 1), done(3), done(4));
  await dp.screen();
  await dp.screen();
  await dp.click(3, 9, { image: false });
  await dp.key(["enter"]);
  await dp.move(6, 7);
  assert.deepEqual(calls.map(c => [c.method, c.data.frame_id, c.data.revision]), [
    ["screen", undefined, undefined], ["screen", undefined, undefined],
    ["run", "f2", "0"], ["run", "f2", "1"], ["run", "f3", "0"],
  ]);
  assert.equal(calls[2].data.include_image, false);
  assert.deepEqual(images, [[1, 2], [1, 2], [3, 4], [3, 4]]);
});

test("an explicit frame pins actions and live:true selects the current feed again", async t => {
  const { dp, calls } = await isolated(t, done(8), done(9), done(10), done(11));
  await dp.run({ action: "hotkey", key: ["ctrl", "a"] }, { frame: "f7.3" });
  await dp.key("enter");
  await dp.key("esc", { live: true });
  await dp.key("esc");
  assert.deepEqual(calls.map(({ data }) => [data.frame_id, data.revision, data.live]), [
    ["f7", "3", undefined], ["f8", "0", undefined],
    [undefined, undefined, true], [undefined, undefined, true],
  ]);
  assert.deepEqual(calls[0].data.actions, [{ kind: "key", keys: ["ctrl", "a"] }]);
});

test("short commands handle CRLF, fractional waits and literal text", async t => {
  const { dp, calls } = await isolated(t, done(5, 0, 6));
  await dp.run("  dclick 1 99\r\nrclick 3 5\n type  中文 ; .  \nwait .3\nscroll 15 10 -3\ndrag 1 2 3 4\n");
  assert.deepEqual(calls[0].data.actions, [
    { kind: "double_click", x: 1, y: 99 }, { kind: "right_click", x: 3, y: 5 },
    { kind: "type", text: " 中文 ; .  " }, { kind: "wait", seconds: 0.3 },
    { kind: "scroll", x: 15, y: 10, delta: -3 }, { kind: "drag", x: 1, y: 2, x2: 3, y2: 4 },
  ]);
});

test("array aliases are retained and object text can contain command-like lines", async t => {
  const { dp, calls } = await isolated(t, done(1, 0, 4));
  await dp.run([
    { op: "sleep", duration: 0.25 }, { type: "drag", x: 1, y: 2, to_x: 3, to_y: 4 },
    { action: "input", text: "text\nkey enter" }, { op: "press", key: "esc" },
  ]);
  assert.deepEqual(calls[0].data.actions, [
    { kind: "wait", seconds: 0.25 }, { kind: "drag", x: 1, y: 2, x2: 3, y2: 4 },
    { kind: "type", text: "text\nkey enter" }, { kind: "key", keys: "esc" },
  ]);
});

test("malformed commands and conflicting frames fail before dispatch", async t => {
  const { dp, calls } = await isolated(t);
  for (const text of ["click 1 2\nunknown 1", "key", "scroll 5 6", "drag 1 2 3 x", "wait NaN", " "]) {
    await assert.rejects(dp.run(text), /Invalid|at least one/);
  }
  await assert.rejects(dp.run([]), /at least one/);
  await assert.rejects(dp.key("a", { frame: "" }), /frame/);
  await assert.rejects(dp.key("a", { frame: "f1.0", live: true }), /either/);
  assert.equal(calls.length, 0);
  const action = { kind: "key", keys: "esc" };
  assert.throws(() => buildBatch({ action }), /frame_id/);
  assert.throws(() => buildBatch({ action, live: true, frame_id: "f7" }), /frame_id/);
  assert.throws(() => buildBatch({ action: { kind: "wait", seconds: 12000 }, live: true }), /seconds/);
});

test("failure reports the completed prefix, blocks replay, and accepts a fresh frame", async t => {
  const partial = { ok: false, steps: 1, failed_index: 1, batch_id: "b7", error: "focus changed" };
  const { dp, calls } = await isolated(t, partial, shot(8), done(9));
  await assert.rejects(dp.run("click 1 2\nkey enter"), /focus changed.*steps=1 failed_index=1 batch_id=b7/);
  await assert.rejects(dp.key("enter"), /Refresh/);
  assert.equal(calls.length, 1);
  await dp.screen();
  await dp.key("enter");
  assert.equal(calls[2].data.frame_id, "f8");
});

test("transport failure does not silently resubmit or reuse the previous frame", async t => {
  const { dp, calls } = await isolated(t, shot(5), new Error("expired"), done(11));
  await dp.screen();
  await assert.rejects(dp.click(1, 2), /expired.*steps=unknown/);
  await assert.rejects(dp.click(1, 2), /Refresh/);
  await dp.key("esc", { live: true });
  assert.equal(calls.length, 3);
  assert.equal(calls[2].data.live, true);
});

test("overlapping input is rejected, stop is immediate and discards late success", async t => {
  const pending = Promise.withResolvers();
  const { dp, calls, images } = await isolated(t, pending.promise, { armed: false });
  const running = dp.key("a");
  await assert.rejects(dp.click(1, 2), /Await/);
  assert.deepEqual(await dp.stop(), { armed: false });
  pending.resolve(done(55));
  await assert.rejects(running, /stopped/);
  await assert.rejects(dp.key("b"), /Refresh/);
  assert.deepEqual(calls.map(c => c.method), ["run", "stop"]);
  assert.equal(images.length, 0);
});
