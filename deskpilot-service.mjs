// Trusted node_repl RPC service for DeskPilot (zero overlay / zero ChatGPT banner).
// Runs in node_repl's main Node process and talks directly to DeskPilot's local
// 127.0.0.1 HTTP daemon (.daemon.json) with ~2ms loopback latency.

import { existsSync, readFileSync } from "node:fs";
import http from "node:http";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const HERE = dirname(fileURLToPath(import.meta.url));

let cachedDaemon = null;

function readDaemonState(forceReload = false) {
  if (cachedDaemon && !forceReload) {
    return cachedDaemon;
  }
  const candidates = [
    join(HERE, ".daemon.json"),
    join(process.env.LOCALAPPDATA || "", "DeskPilot", "daemon.json"),
  ];
  for (const path of candidates) {
    if (path && existsSync(path)) {
      const data = JSON.parse(readFileSync(path, "utf8"));
      if (data && data.url && data.token) {
        cachedDaemon = { url: String(data.url), token: String(data.token) };
        return cachedDaemon;
      }
    }
  }
  cachedDaemon = null;
  throw new Error("DeskPilot daemon is not running (.daemon.json not found).");
}

function normalizeAction(item) {
  const out = { ...item };
  if (!out.kind) {
    for (const alias of ["action", "type", "op"]) {
      if (typeof out[alias] === "string") {
        out.kind = out[alias];
        delete out[alias];
        break;
      }
    }
  }
  let kind = String(out.kind || "").trim().toLowerCase();
  const aliasMap = {
    dclick: "double_click",
    rclick: "right_click",
    press: "key",
    hotkey: "key",
    keys: "key",
    input: "type",
    write: "type",
    sleep: "wait",
  };
  if (aliasMap[kind]) kind = aliasMap[kind];
  out.kind = kind;
  if (kind === "key" && out.keys === undefined && out.key !== undefined) {
    out.keys = out.key;
    delete out.key;
  }
  if (kind === "wait" && out.seconds === undefined && out.duration !== undefined) {
    out.seconds = out.duration;
    delete out.duration;
  }
  if (kind === "drag") {
    if (out.x2 === undefined && out.to_x !== undefined) {
      out.x2 = out.to_x;
      delete out.to_x;
    }
    if (out.y2 === undefined && out.to_y !== undefined) {
      out.y2 = out.to_y;
      delete out.to_y;
    }
  }
  return out;
}

function postDaemonRpcOnce(tool, args, forceReload) {
  const { url, token } = readDaemonState(forceReload);
  const target = new URL("/rpc", url);
  const payload = Buffer.from(JSON.stringify({ tool, arguments: args || {} }), "utf8");

  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: target.hostname,
        port: Number(target.port),
        path: target.pathname,
        method: "POST",
        headers: {
          Authorization: `Bearer ${token}`,
          "Content-Type": "application/json; charset=utf-8",
          "Content-Length": payload.length,
        },
        timeout: 45000,
      },
      (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          if (res.statusCode === 401) {
            const err = new Error("Unauthorized");
            err.retryable = true;
            reject(err);
            return;
          }
          let parsed;
          try {
            parsed = JSON.parse(text);
          } catch (err) {
            reject(new Error(`Invalid JSON from DeskPilot daemon: ${text.slice(0, 200)}`));
            return;
          }
          if (!parsed.ok) {
            reject(new Error(parsed.error || "DeskPilot daemon call failed"));
            return;
          }
          resolve(parsed.result);
        });
      },
    );
    let timedOut = false;
    req.on("timeout", () => {
      timedOut = true;
      const err = new Error("DeskPilot daemon RPC timed out");
      err.retryable = false;
      req.destroy(err);
    });
    req.on("error", (err) => {
      if (!timedOut && (err.code === "ECONNREFUSED" || err.code === "ENOENT")) {
        err.retryable = true;
      }
      reject(err);
    });
    req.write(payload);
    req.end();
  });
}

async function postDaemonRpc(tool, args) {
  try {
    return await postDaemonRpcOnce(tool, args, false);
  } catch (err) {
    if (err && err.retryable) {
      cachedDaemon = null;
      return await postDaemonRpcOnce(tool, args, true);
    }
    throw err;
  }
}

export async function handleRpc(request) {
  const method = String(request?.method || "screen").trim().toLowerCase();
  const params = request?.params || {};

  if (method === "screen" || method === "observe") {
    const args = params.compact ? { compact: true } : {};
    return await postDaemonRpc("desktop_observe", args);
  }
  if (method === "roi") {
    const args = {};
    if (typeof params.x === "number") args.x = params.x;
    if (typeof params.y === "number") args.y = params.y;
    if (typeof params.width === "number") args.width = params.width;
    if (typeof params.height === "number") args.height = params.height;
    if (typeof params.quality === "number") args.quality = params.quality;
    if (params.overview === true || params.include_overview === true) {
      args.overview = true;
    }
    return await postDaemonRpc("desktop_observe_roi", args);
  }
  if (method === "burst" || method === "contact_sheet") {
    const args = {};
    if (typeof params.frames === "number") args.frames = params.frames;
    if (typeof params.duration_ms === "number") args.duration_ms = params.duration_ms;
    if (typeof params.quality === "number") args.quality = params.quality;
    return await postDaemonRpc("desktop_observe_burst", args);
  }
  if (method === "run" || method === "act") {
    const raw = Array.isArray(params.actions)
      ? params.actions
      : params.action
        ? [params.action]
        : [];
    if (!raw.length) {
      throw new Error("deskpilot.run requires a non-empty actions array");
    }
    const actions = raw.map(normalizeAction);
    const includeImage = params.include_image !== false;
    return await postDaemonRpc("desktop_act_batch", {
      actions,
      include_image: includeImage,
    });
  }
  if (method === "status") {
    return await postDaemonRpc("desktop_status", {});
  }
  if (method === "stop") {
    return await postDaemonRpc("desktop_stop", {});
  }
  if (method === "mem_list" || method === "memory_list") {
    return await postDaemonRpc("memory_list", {});
  }
  if (method === "mem_read" || method === "memory_read") {
    return await postDaemonRpc("memory_read", { key: String(params.key || "") });
  }
  if (method === "mem_save" || method === "memory_save") {
    const args = {
      key: String(params.key || ""),
      content: String(params.content ?? ""),
    };
    if (params.mode) args.mode = String(params.mode);
    if (params.append === true) args.append = true;
    return await postDaemonRpc("memory_save", args);
  }
  throw new Error(`Unknown deskpilot RPC method: ${method}`);
}
