"""Synchronous console CLI client for DeskPilot daemon.

Always runs inside a real Console subsystem (`python.exe`), so PowerShell / Codex / Claude
ALWAYS wait for completion and capture 100% of stdout/stderr (unlike GUI `/target:winexe`).
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import sys
import urllib.error
import urllib.request


APP_DIR = Path(__file__).resolve().parent


def _find_state() -> tuple[str, str]:
    candidates = [
        APP_DIR / ".daemon.json",
        Path(os.environ.get("LOCALAPPDATA") or "") / "DeskPilot" / "daemon.json",
    ]
    for path in candidates:
        if path.exists():
            data = json.loads(path.read_text(encoding="utf-8"))
            url = str(data.get("url") or "").strip()
            token = str(data.get("token") or "").strip()
            if url and token:
                return url, token
    raise RuntimeError("DeskPilot.exe 未运行，请先双击启动 DeskPilot.exe。")


def _rpc(tool: str, arguments: dict) -> dict:
    url, token = _find_state()
    body = json.dumps({"tool": tool, "arguments": arguments}, ensure_ascii=False).encode("utf-8")
    req = urllib.request.Request(
        url.rstrip("/") + "/rpc",
        data=body,
        method="POST",
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json; charset=utf-8",
        },
    )
    # Bypass system HTTP proxy for 127.0.0.1 loopback.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=45) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return json.loads(raw)
    except urllib.error.HTTPError as exc:
        err_body = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(err_body)
            return {"ok": False, "http_status": exc.code, **parsed}
        except Exception:
            return {"ok": False, "http_status": exc.code, "error": err_body or str(exc)}


def _normalize_action(item: dict) -> dict:
    out = dict(item)
    if "kind" not in out:
        for alias in ("action", "type", "op"):
            if alias in out and isinstance(out[alias], str):
                out["kind"] = out.pop(alias)
                break
    kind = str(out.get("kind") or "").strip().lower()
    alias_map = {
        "dclick": "double_click",
        "rclick": "right_click",
        "press": "key",
        "hotkey": "key",
        "keys": "key",
        "input": "type",
        "write": "type",
        "sleep": "wait",
    }
    if kind in alias_map:
        kind = alias_map[kind]
    out["kind"] = kind
    if kind == "key" and "keys" not in out and "key" in out:
        out["keys"] = out.pop("key")
    if kind == "wait" and "seconds" not in out and "duration" in out:
        out["seconds"] = out.pop("duration")
    if kind == "drag":
        if "x2" not in out and "to_x" in out:
            out["x2"] = out.pop("to_x")
        if "y2" not in out and "to_y" in out:
            out["y2"] = out.pop("to_y")
    return out


def _num(val: str) -> float:
    f = float(val)
    return int(f) if f.is_integer() else f


def main(argv: list[str]) -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")

    if not argv:
        print(json.dumps({
            "ok": False,
            "usage": [
                "dp.py screen",
                "dp.py click <x> <y>",
                "dp.py dclick <x> <y>",
                "dp.py rclick <x> <y>",
                "dp.py move <x> <y>",
                "dp.py drag <x1> <y1> <x2> <y2>",
                "dp.py scroll <x> <y> <delta>",
                "dp.py key <keys>",
                "dp.py type <text>",
                "dp.py wait <seconds>",
                "dp.py run <json_or_file_or_->",
            ],
        }, ensure_ascii=False))
        return 2

    cmd = argv[0].strip().lower()
    args = argv[1:]

    try:
        if cmd in ("screen", "observe"):
            res = _rpc("desktop_observe", {})
            res.pop("png_b64", None)
            print(json.dumps(res, ensure_ascii=False))
            return 0 if "error" not in res else 1

        if cmd == "status":
            res = _rpc("desktop_status", {})
            print(json.dumps(res, ensure_ascii=False))
            return 0

        if cmd == "stop":
            res = _rpc("desktop_stop", {})
            print(json.dumps(res, ensure_ascii=False))
            return 0

        if cmd == "arm":
            res = _rpc("desktop_request_control", {})
            print(json.dumps(res, ensure_ascii=False))
            return 0

        actions: list[dict]
        if cmd in ("click", "dclick", "double_click", "rclick", "right_click", "move"):
            if len(args) < 2:
                raise ValueError(f"用法：dp.py {cmd} <x> <y>（0..1000）")
            kind = {"dclick": "double_click", "rclick": "right_click"}.get(cmd, cmd)
            actions = [{"kind": kind, "x": _num(args[0]), "y": _num(args[1])}]
        elif cmd == "drag":
            if len(args) < 4:
                raise ValueError("用法：dp.py drag <x1> <y1> <x2> <y2>（0..1000）")
            actions = [{
                "kind": "drag",
                "x": _num(args[0]),
                "y": _num(args[1]),
                "x2": _num(args[2]),
                "y2": _num(args[3]),
            }]
        elif cmd == "scroll":
            if len(args) < 3:
                raise ValueError("用法：dp.py scroll <x> <y> <delta>")
            actions = [{"kind": "scroll", "x": _num(args[0]), "y": _num(args[1]), "delta": _num(args[2])}]
        elif cmd == "key":
            if not args:
                raise ValueError("用法：dp.py key <keys>（如 win / enter / ctrl+s / shift+a）")
            actions = [{"kind": "key", "keys": " ".join(args)}]
        elif cmd == "type":
            if not args:
                raise ValueError("用法：dp.py type <text>")
            actions = [{"kind": "type", "text": " ".join(args)}]
        elif cmd == "wait":
            secs = float(args[0]) if args else 0.5
            actions = [{"kind": "wait", "seconds": secs}]
        elif cmd == "run":
            if not args:
                raise ValueError("用法：dp.py run <json数组 | json文件路径 | ->")
            raw_arg = args[0]
            if raw_arg == "-":
                raw_json = sys.stdin.read()
            elif Path(raw_arg).exists():
                raw_json = Path(raw_arg).read_text(encoding="utf-8")
            else:
                raw_json = " ".join(args)
            parsed = json.loads(raw_json)
            if isinstance(parsed, dict):
                parsed = parsed.get("actions") if isinstance(parsed.get("actions"), list) else [parsed]
            if not isinstance(parsed, list) or not parsed:
                raise ValueError("actions 必须是非空 JSON 数组")
            actions = [_normalize_action(a) for a in parsed]
        else:
            raise ValueError(f"未知命令：{cmd}")

        res = _rpc("desktop_act_batch", {"actions": actions})
        print(json.dumps(res, ensure_ascii=False))
        return 0 if res.get("ok") else 1
    except Exception as exc:
        print(json.dumps({"ok": False, "error": str(exc)}, ensure_ascii=False))
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
