"""Acceptance bundle integrity, Node ESM module check, and live read-only Agent bridge probe.

Guarantees:
- Never copies or leaves credential/runtime files in release-voice-acceptance/.
- Never opens real microphones, plays audio, or sends desktop input actions.
- `--live-readonly` launches release-voice-acceptance/DeskPilot.exe WITHOUT --diag-voice-recorder
  and WITHOUT --resource-root to verify normal startup, codex app-server injection,
  deskpilot-service.mjs read-only `status` RPC, voice_worker_v2.py, and qwen_worker.py.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time
from typing import Any

HERE = Path(__file__).resolve().parent.parent
ACC = HERE / "release-voice-acceptance"

ROOT_ORIG_EXE_SHA256 = "b1e448522c1ce25688e7e39346df23fc5774cf5b0efb2dfff4f203def38f9721"

SHARED_FILES = [
    "asr.py",
    "qwen_worker.py",
    "voice_audio.py",
    "voice_config.example.json",
    "voice_policy.py",
    "voice_qwen_client.py",
    "voice_worker_v2.py",
    "deskpilot-client.mjs",
    "deskpilot-service.mjs",
    "tools/__init__.py",
    "tools/voice_manifest.py",
]

REQUIRED_ONLY_ACC = [
    "DeskPilot.exe",
    "start_acceptance.cmd",
    "voice_config.json",
]

FORBIDDEN_FILES = [
    ".daemon.json",
    ".daemon.tmp",
    "agent_bridge.json",
    "agent_bridge.tmp",
    "config.json",
    ".run.log",
    ".crash.log",
    "voice_worker.py",
]


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest().lower()


def verify_static(root: Path = HERE, acc: Path = ACC) -> dict[str, Any]:
    errors: list[str] = []
    checked_hashes: dict[str, str] = {}

    # 1. Original root DeskPilot.exe intact
    root_exe = root / "DeskPilot.exe"
    if not root_exe.is_file():
        errors.append("missing root DeskPilot.exe")
    else:
        rsha = sha256_file(root_exe)
        if rsha != ROOT_ORIG_EXE_SHA256:
            errors.append(f"root DeskPilot.exe SHA mismatch: {rsha}")

    # 2. Required acceptance-only files
    for rel in REQUIRED_ONLY_ACC:
        if not (acc / rel).is_file():
            errors.append(f"missing acceptance file: {rel}")

    # 3. Shared files exist and match root byte-for-byte
    for rel in SHARED_FILES:
        rp = root / rel
        ap = acc / rel
        if not rp.is_file():
            errors.append(f"missing root shared file: {rel}")
            continue
        if not ap.is_file():
            errors.append(f"missing acceptance shared file: {rel}")
            continue
        rsha = sha256_file(rp)
        asha = sha256_file(ap)
        if rsha != asha:
            errors.append(f"hash mismatch for {rel}: root={rsha[:12]} acc={asha[:12]}")
        checked_hashes[rel] = asha

    # 4. Forbidden credential/state/legacy files absent in acceptance dir
    for rel in FORBIDDEN_FILES:
        if (acc / rel).exists():
            errors.append(f"forbidden file present in acceptance dir: {rel}")

    # 5. Config delivery boundary checks
    cfg_path = acc / "voice_config.json"
    if cfg_path.is_file():
        cfg = json.loads(cfg_path.read_text(encoding="utf-8"))
        if cfg.get("profile") != "qwen-1.7b":
            errors.append(f"acceptance profile expected qwen-1.7b, got {cfg.get('profile')!r}")
        if cfg.get("preload") is not True:
            errors.append("acceptance preload must be true")
        if cfg.get("mic_on_start") is not False:
            errors.append("acceptance mic_on_start must be false")
        if cfg.get("vad", {}).get("silence_ms") != 384:
            errors.append(f"acceptance vad.silence_ms expected 384, got {cfg.get('vad', {}).get('silence_ms')!r}")
        tts = cfg.get("tts", {})
        if tts.get("enabled") is not True or tts.get("mode") != "on_demand":
            errors.append(f"acceptance tts expected enabled=true mode=on_demand, got {tts!r}")

    return {"ok": len(errors) == 0, "errors": errors, "shared_count": len(checked_hashes)}


def verify_node_esm(acc: Path = ACC) -> dict[str, Any]:
    client_uri = (acc / "deskpilot-client.mjs").resolve().as_uri()
    svc_uri = (acc / "deskpilot-service.mjs").resolve().as_uri()
    script = f"""
import assert from "node:assert/strict";
const svc = await import({json.dumps(svc_uri)});
const cli = await import({json.dumps(client_uri)});
assert.equal(typeof svc.handleRpc, "function");
assert.equal(typeof cli.dp?.screen, "function");
assert.equal(typeof cli.dp?.run, "function");
assert.equal(typeof cli.dp?.status, "function");
assert.equal(typeof cli.dp?.stop, "function");
// Pure in-memory mock RPC check (no daemon / desktop access)
globalThis.nodeRepl = {{
  async rpc(name, payload) {{
    assert.equal(name, "deskpilot");
    assert.equal(payload.method, "status");
    return {{ ok: true, mode: "mock" }};
  }},
}};
const st = await cli.dp.status();
assert.equal(st.mode, "mock");
console.log(JSON.stringify({{ ok: true, exports: ["dp", "handleRpc"] }}));
"""
    proc = subprocess.run(
        ["node", "--input-type=module", "-e", script],
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=15,
    )
    if proc.returncode != 0:
        return {"ok": False, "error": proc.stderr.strip() or proc.stdout.strip()}
    try:
        return json.loads(proc.stdout.strip().splitlines()[-1])
    except Exception:
        return {"ok": False, "error": f"unexpected node output: {proc.stdout!r}"}


def _query_processes() -> list[dict[str, Any]]:
    cmd = (
        "Get-CimInstance Win32_Process | "
        "Where-Object { $_.ProcessId -ne $PID -and ($_.CommandLine -like '*DeskPilot*' -or $_.Name -eq 'codex.exe' "
        "-or $_.CommandLine -like '*voice_worker_v2.py*' -or $_.CommandLine -like '*qwen_worker.py*') } | "
        "Select-Object ProcessId,ParentProcessId,Name,CommandLine | ConvertTo-Json -Compress"
    )
    p = subprocess.run(
        ["powershell", "-NoProfile", "-Command", cmd],
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=20,
    )
    raw = p.stdout.strip()
    if not raw:
        return []
    data = json.loads(raw)
    return data if isinstance(data, list) else [data]


def _gpu_vram_mb() -> float:
    p = subprocess.run(
        ["nvidia-smi", "--query-gpu=memory.used", "--format=csv,noheader,nounits"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    try:
        return float(p.stdout.strip().splitlines()[0])
    except Exception:
        return -1.0


def verify_live_readonly(acc: Path = ACC) -> dict[str, Any]:
    """Launch acceptance DeskPilot.exe in NORMAL mode (no diag flag, no --resource-root)."""
    exe = acc / "DeskPilot.exe"
    daemon_json = acc / ".daemon.json"
    run_log = acc / ".run.log"
    for f in (daemon_json, run_log, acc / ".crash.log"):
        if f.exists():
            f.unlink()

    vram_before = _gpu_vram_mb()
    proc = subprocess.Popen(
        [str(exe)],
        cwd=str(acc),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    result: dict[str, Any] = {"ok": False, "pid": proc.pid, "vram_before_mb": vram_before}
    try:
        # Wait up to 18s for .daemon.json + codex app-server + voice_worker_v2 + qwen_worker
        deadline = time.monotonic() + 18.0
        daemon_ready = False
        while time.monotonic() < deadline:
            if daemon_json.is_file():
                daemon_ready = True
                break
            time.sleep(0.25)
        result["daemon_json_created"] = daemon_ready
        if not daemon_ready:
            result["error"] = ".daemon.json was not created in normal mode"
            return result

        # Give background codex app-server + voice prewarm a few seconds to spawn
        found_codex = False
        codex_has_service = False
        codex_has_codepath = False
        found_v2 = False
        found_qwen = False
        spawn_deadline = time.monotonic() + 15.0
        while time.monotonic() < spawn_deadline:
            procs = _query_processes()
            for pr in procs:
                cl = str(pr.get("CommandLine") or "")
                if "app-server" in cl and "codex" in cl.lower():
                    found_codex = True
                    if "deskpilot-service.mjs" in cl and "NODE_REPL_TRUSTED_SERVICES" in cl:
                        codex_has_service = True
                    if "NODE_REPL_TRUSTED_CODE_PATHS" in cl and "release-voice-acceptance" in cl:
                        codex_has_codepath = True
                if "voice_worker_v2.py" in cl:
                    found_v2 = True
                if "qwen_worker.py" in cl:
                    found_qwen = True
            if found_codex and codex_has_service and codex_has_codepath and found_v2 and found_qwen:
                break
            time.sleep(0.5)

        result.update({
            "found_codex": found_codex,
            "codex_has_trusted_service": codex_has_service,
            "codex_has_trusted_codepath": codex_has_codepath,
            "found_voice_worker_v2": found_v2,
            "found_qwen_worker": found_qwen,
        })

        # Perform REAL read-only `status` RPC via release-voice-acceptance/deskpilot-service.mjs
        svc_uri = (acc / "deskpilot-service.mjs").resolve().as_uri()
        node_script = f"""
const svc = await import({json.dumps(svc_uri)});
const res = await svc.handleRpc({{ method: "status", params: {{}} }});
console.log(JSON.stringify(res));
"""
        rpc_proc = subprocess.run(
            ["node", "--input-type=module", "-e", node_script],
            cwd=str(acc),
            capture_output=True,
            text=True,
            encoding="utf-8",
            timeout=15,
        )
        if rpc_proc.returncode != 0:
            result["rpc_error"] = rpc_proc.stderr.strip() or rpc_proc.stdout.strip()
        else:
            rpc_out = json.loads(rpc_proc.stdout.strip().splitlines()[-1])
            result["rpc_status"] = rpc_out
            result["rpc_pid_matches"] = (rpc_out.get("pid") == proc.pid)

        if run_log.is_file():
            log_txt = run_log.read_text(encoding="utf-8", errors="replace")
            result["run_log_missing_mjs_warning"] = (
                "缺少 deskpilot-service.mjs" in log_txt or "缺少 deskpilot-client.mjs" in log_txt
            )
            result["run_log_codex_ready"] = ("常驻会话已就绪" in log_txt)
        else:
            result["run_log_missing_mjs_warning"] = False
            result["run_log_codex_ready"] = False

        result["ok"] = bool(
            daemon_ready
            and found_codex
            and codex_has_service
            and codex_has_codepath
            and found_v2
            and found_qwen
            and result.get("rpc_pid_matches")
            and result.get("rpc_status", {}).get("mode") == "live"
            and result.get("rpc_status", {}).get("bridge") == "rust-daemon"
            and not result.get("run_log_missing_mjs_warning")
        )
    finally:
        # Cleanly terminate DeskPilot.exe (Job Object cleans child trees)
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
        time.sleep(3.0)
        leftovers = [
            pr for pr in _query_processes()
            if pr.get("ProcessId") == proc.pid
            or "voice_worker_v2.py" in str(pr.get("CommandLine") or "")
            or "qwen_worker.py" in str(pr.get("CommandLine") or "")
        ]
        result["leftover_procs"] = len(leftovers)
        result["vram_after_mb"] = _gpu_vram_mb()
        if leftovers:
            result["ok"] = False
        # Clean runtime files created during verification so acceptance dir stays clean.
        for f in (daemon_json, acc / ".daemon.tmp", run_log, acc / ".crash.log"):
            try:
                if f.exists():
                    f.unlink()
            except OSError:
                pass
    return result


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--live-readonly", action="store_true")
    args = ap.parse_args(argv)
    out = {
        "static": verify_static(),
        "node_esm": verify_node_esm(),
    }
    ok = out["static"]["ok"] and out["node_esm"]["ok"]
    if args.live_readonly and ok:
        out["live_readonly"] = verify_live_readonly()
        ok = ok and out["live_readonly"]["ok"]
    out["ok"] = ok
    print(json.dumps(out, ensure_ascii=False, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
