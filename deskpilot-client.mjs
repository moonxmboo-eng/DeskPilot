// Lightweight node_repl client for DeskPilot (zero overlay / inline screenshots).
// Uses nodeRepl.rpc("deskpilot", ...) + nodeRepl.emitImage(Uint8Array).

function b64ToBytes(b64) {
  if (typeof Buffer !== "undefined") {
    const buf = Buffer.from(b64, "base64");
    return new Uint8Array(buf.buffer, buf.byteOffset, buf.byteLength);
  }
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i += 1) {
    out[i] = bin.charCodeAt(i);
  }
  return out;
}

function getRepl() {
  const repl = globalThis.nodeRepl;
  if (!repl || typeof repl.rpc !== "function") {
    throw new Error("DeskPilot client requires nodeRepl.rpc(\"deskpilot\", ...)");
  }
  return repl;
}

async function maybeEmit(res, showImage) {
  if (showImage !== false && res && typeof res.png_b64 === "string" && res.png_b64.length > 0) {
    const repl = getRepl();
    if (typeof repl.emitImage === "function") {
      await repl.emitImage(b64ToBytes(res.png_b64));
    }
  }
}

function compactMeta(meta) {
  if (!meta || typeof meta !== "object") return {};
  const out = {
    width: meta.width,
    height: meta.height,
    os_context: meta.os_context,
  };
  if (meta.user_instructions && meta.user_instructions.length) {
    out.user_instructions = meta.user_instructions;
  }
  return out;
}

export const dp = {
  async screen(opts = {}) {
    const res = await getRepl().rpc("deskpilot", { method: "screen", params: {} });
    await maybeEmit(res, opts.image !== false);
    return compactMeta(res.meta);
  },

  async run(actions, opts = {}) {
    const list = Array.isArray(actions) ? actions : [actions];
    const includeImage = opts.image !== false;
    const res = await getRepl().rpc("deskpilot", {
      method: "run",
      params: { actions: list, include_image: includeImage },
    });
    await maybeEmit(res, includeImage);
    return {
      ok: Boolean(res.ok),
      steps: res.steps,
      ...compactMeta(res.after),
    };
  },

  click(x, y, opts) {
    return this.run([{ kind: "click", x, y }], opts);
  },
  dclick(x, y, opts) {
    return this.run([{ kind: "double_click", x, y }], opts);
  },
  rclick(x, y, opts) {
    return this.run([{ kind: "right_click", x, y }], opts);
  },
  move(x, y, opts) {
    return this.run([{ kind: "move", x, y }], opts);
  },
  drag(x, y, x2, y2, opts) {
    return this.run([{ kind: "drag", x, y, x2, y2 }], opts);
  },
  scroll(x, y, delta, opts) {
    return this.run([{ kind: "scroll", x, y, delta }], opts);
  },
  key(keys, opts) {
    return this.run([{ kind: "key", keys }], opts);
  },
  type(text, opts) {
    return this.run([{ kind: "type", text }], opts);
  },
  wait(seconds = 0.5, opts) {
    return this.run([{ kind: "wait", seconds }], opts);
  },

  async status() {
    return await getRepl().rpc("deskpilot", { method: "status", params: {} });
  },
  async stop() {
    return await getRepl().rpc("deskpilot", { method: "stop", params: {} });
  },
};

export default dp;
