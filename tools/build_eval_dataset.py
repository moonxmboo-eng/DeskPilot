"""Build the 120-case offline annotated benchmark manifest under .voice-eval/cases.jsonl.

Uses:
- Repository fixtures (save.pcm, scroll.pcm, stop.pcm)
- Local Windows SAPI offline in-memory synthesis across multiple voices (ZH: Huihui/Kangkang/Yaoyao,
  EN: David/Zira/Mark) strictly without opening the microphone or network.
- Fixed-seed synthetic negative samples (silence, pink/white noise, clicks).
- Also generates deterministic perturbed copies (-12 dB, -24 dB, 20 dB SNR, 10 dB SNR) into
  .voice-eval/perturbed_cases.jsonl (kept separate so copies are never counted as extra speakers).
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import subprocess
import wave

import numpy as np

HERE = Path(__file__).resolve().parent.parent
EVAL_DIR = HERE / ".voice-eval"
WAV_DIR = EVAL_DIR / "wavs"


def _sha256(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest().lower()


def _write_wav(path: Path, samples_f32: np.ndarray, rate: int = 16000) -> tuple[int, int]:
    arr = np.clip(np.asarray(samples_f32, dtype=np.float32), -1.0, 1.0)
    pcm16 = (arr * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(rate)
        wf.writeframes(pcm16.tobytes())
    audible = np.flatnonzero(np.abs(arr) > 0.008)
    onset = int(audible[0]) if audible.size else 0
    offset = int(audible[-1]) if audible.size else int(arr.size)
    return onset, offset


# 120 distinct cases across all 6 groups from Section 7.1
ZH_CASES = [
    ("打开记事本", "open_app", {"app": "notepad"}),
    ("帮我看看现在屏幕上显示了什么", "screen_query", {}),
    ("把当前窗口最小化", "minimize", {}),
    ("回到桌面", "show_desktop", {}),
    ("向上滚动一点", "scroll_up", {}),
    ("不要关闭当前窗口", "negated_close", {"negated": True}),
    ("不要删除这个文件", "negated_delete", {"negated": True}),
    ("把文字复制到剪贴板", "copy", {}),
    ("撤销刚才那一步操作", "undo", {}),
    ("刷新一下当前页面", "refresh", {}),
    ("切换到上一个窗口", "switch_window", {}),
    ("新建一个空白文档", "new_doc", {}),
    ("我想先保存再退出", "save_then_exit", {}),
    ("把字体调大一点", "zoom_in", {}),
    ("不要点确认按钮", "negated_confirm", {"negated": True}),
    ("帮我整理桌面上的图标", "organize", {}),
    ("今天下午三点有个会议", "note", {"time": "15:00"}),
    ("请帮我查找设置菜单", "find_settings", {}),
    ("把右边那个弹窗关掉", "close_dialog", {}),
    ("全选里面的内容并复制", "select_all_copy", {}),
    ("先等一下我看看", "wait", {}),
    ("不是左边那个按钮是右边那个", "correction", {}),
    ("打开任务管理器检查内存", "open_taskmgr", {}),
    ("帮我把声音调低一些", "volume_down", {}),
]

EN_CASES = [
    ("open the settings window", "open_settings", {}),
    ("save this document now", "save", {}),
    ("scroll down a little bit", "scroll_down", {}),
    ("do not close the current tab", "negated_close", {"negated": True}),
    ("switch to the previous window", "switch_window", {}),
    ("copy the selected text", "copy", {}),
    ("paste it into the editor", "paste", {}),
    ("undo the last action please", "undo", {}),
    ("refresh the browser page", "refresh", {}),
    ("minimize this application window", "minimize", {}),
    ("maximize the main window", "maximize", {}),
    ("show me the desktop", "show_desktop", {}),
    ("open a new terminal tab", "new_terminal", {}),
    ("check the CPU usage", "check_cpu", {}),
    ("please read the error message", "read_error", {}),
    ("find the config file path", "find_config", {}),
    ("never delete the backup folder", "negated_delete", {"negated": True}),
    ("zoom in to one hundred percent", "zoom", {"value": "100%"}),
    ("wait two seconds before clicking", "wait", {"seconds": "2"}),
    ("select all lines in the buffer", "select_all", {}),
]

MIX_CASES = [
    ("打开 Edge 浏览器", "open_app", {"target": "Edge"}),
    ("切换到 Chrome 标签页", "switch_tab", {"target": "Chrome"}),
    ("用 DeepSeek 分析这段报错", "analyze", {"target": "DeepSeek"}),
    ("在 Blender 里旋转相机", "blender", {"target": "Blender"}),
    ("运行 git status 查看修改", "git", {"target": "git status"}),
    ("打开 DeskPilot 设置面板", "open_settings", {"target": "DeskPilot"}),
    ("检查 Python 虚拟环境版本", "check_env", {"target": "Python"}),
    ("编译 Rust 的 release 版本", "build", {"target": "Rust"}),
    ("查看 CUDA 显存占用情况", "check_gpu", {"target": "CUDA"}),
    ("把日志保存到 README 文件", "save_log", {"target": "README"}),
    ("用 VS Code 打开项目目录", "open_ide", {"target": "VS Code"}),
    ("在 PowerShell 里执行测试", "run_test", {"target": "PowerShell"}),
    ("启动 OBS 开始录屏测试", "open_app", {"target": "OBS"}),
    ("打开 Notion 记一下想法", "open_app", {"target": "Notion"}),
    ("检查 Docker 容器运行状态", "check_docker", {"target": "Docker"}),
    ("把图片导出为 PNG 格式", "export", {"target": "PNG"}),
    ("打开 Figma 查看设计稿", "open_app", {"target": "Figma"}),
    ("在 Slack 里回复那条消息", "reply", {"target": "Slack"}),
    ("打开 Excel 核对报表数据", "open_app", {"target": "Excel"}),
    ("把模型切换到 Qwen 零点六 B", "switch_model", {"target": "Qwen"}),
    ("不要关闭 Terminal 窗口", "negated_close", {"target": "Terminal", "negated": True}),
    ("用 curl 测试一下 localhost 端口", "test_http", {"target": "curl"}),
    ("打开 Wireshark 抓包排查", "open_app", {"target": "Wireshark"}),
    ("打开 Blender 导出 FBX 文件", "export", {"target": "FBX"}),
]

STOP_AND_SHORT_CASES = [
    ("停", True, False),
    ("停止", True, False),
    ("别动", True, False),
    ("暂停", True, False),
    ("立刻停止", True, False),
    ("stop", True, False),
    ("OK stop", True, False),
    ("stop now", True, False),
    ("不要停", False, True),
    ("不要立刻停止", False, True),
    ("停止监听后继续", False, True),
    ("取消下载", False, True),
    ("next stop", False, True),
    ("stopwatch", False, True),
    ("保存", False, True),
    ("撤销", False, True),
]

LONG_AND_SLOTS_CASES = [
    ("把阈值设为零点五零然后重新跑测试", {"value": "0.50"}),
    ("新建版本号 3.2.1 的发布说明文档", {"version": "3.2.1"}),
    ("不要修改 config.json 只读取 voice_config.json", {"negated": True, "files": ["config.json", "voice_config.json"]}),
    ("把采样率从 48000 降采样到 16000 赫兹", {"nums": ["48000", "16000"]}),
    ("点击屏幕右上角的第三个关闭图标不要点最小化", {"negated": True, "pos": "右上角"}),
    ("先打开设置然后把思考挡位改成 high 最后点击保存", {"effort": "high"}),
    ("打开 2026 年 12 月 22 日创建的项目文件夹", {"date": "2026-12-22"}),
    ("把窗口宽度调整为 1280 像素高度 720 像素", {"nums": ["1280", "720"]}),
    ("不对我刚才说错了不要删除第一个要保留第一个", {"negated": True}),
    ("记录当前显存占用 1812 兆字节和剩余 5205 兆字节", {"nums": ["1812", "5205"]}),
    ("等待 1.5 秒后向下滚动 5 格并截图确认结果", {"nums": ["1.5", "5"]}),
    ("检查 model-00001-of-00002.safetensors 文件大小是否正确", {"file": "model-00001-of-00002.safetensors"}),
    ("如果延迟超过 1000 毫秒就改回 0.6B 模型不要硬扛", {"nums": ["1000", "0.6"]}),
    ("在左侧面板找到 test_policy.py 并运行单元测试", {"file": "test_policy.py"}),
    ("把超时参数设置为 8 秒重试次数设为 1 次", {"nums": ["8", "1"]}),
    ("先清空旧缓存再重新加载 silero_vad.onnx 模型确认没有错误日志", {"file": "silero_vad.onnx"}),
]


def _synthesize_batch_sapi(items: list[tuple[str, str, Path]]) -> None:
    """Synthesize (voice_hint, text, out_wav) via Windows SAPI in a single PowerShell call."""
    # Pass manifest JSON via temp file to avoid command-line length / encoding issues
    job_file = EVAL_DIR / "_sapi_jobs.json"
    jobs = [{"lang": lang, "text": txt, "path": str(p)} for lang, txt, p in items]
    job_file.write_text(json.dumps(jobs, ensure_ascii=False), encoding="utf-8")

    ps = r'''
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$jobs = Get-Content -LiteralPath 'JOBFILE' -Raw -Encoding UTF8 | ConvertFrom-Json
$fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, [System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, [System.Speech.AudioFormat.AudioChannel]::Mono)
$synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
$zhVoices = @($synth.GetInstalledVoices() | Where-Object { $_.VoiceInfo.Culture.Name -like 'zh-*' } | ForEach-Object { $_.VoiceInfo.Name })
$enVoices = @($synth.GetInstalledVoices() | Where-Object { $_.VoiceInfo.Culture.Name -like 'en-*' } | ForEach-Object { $_.VoiceInfo.Name })
$zi = 0; $ei = 0
foreach ($j in $jobs) {
    $p = $j.path
    if (Test-Path -LiteralPath $p) { continue }
    $lang = $j.lang
    if ($lang -eq 'en' -and $enVoices.Count -gt 0) {
        $synth.SelectVoice($enVoices[$ei % $enVoices.Count]); $ei++
    } elseif ($zhVoices.Count -gt 0) {
        $synth.SelectVoice($zhVoices[$zi % $zhVoices.Count]); $zi++
    }
    $synth.SetOutputToWaveFile($p, $fmt)
    $synth.Speak([string]$j.text)
    $synth.SetOutputToNull()
}
$synth.Dispose()
Write-Output ("SAPI_DONE count=" + $jobs.Count + " zh_voices=" + $zhVoices.Count + " en_voices=" + $enVoices.Count)
'''.replace("JOBFILE", str(job_file))
    subprocess.run(["pwsh.exe", "-NoProfile", "-Command", ps], check=True)
    job_file.unlink(missing_ok=True)


def main() -> int:
    EVAL_DIR.mkdir(parents=True, exist_ok=True)
    WAV_DIR.mkdir(parents=True, exist_ok=True)

    sapi_items: list[tuple[str, str, Path]] = []
    cases: list[dict] = []

    for i, (txt, intent, slots) in enumerate(ZH_CASES, 1):
        cid = f"zh-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        sapi_items.append(("zh", txt, p))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "zh",
            "source": "sapi_zh", "ref_text": txt, "expected_intent": intent,
            "slots": slots, "must_stop": False, "must_submit": True, "speaker_class": "synthetic_sapi",
        })

    for i, (txt, intent, slots) in enumerate(EN_CASES, 1):
        cid = f"en-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        sapi_items.append(("en", txt, p))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "en",
            "source": "sapi_en", "ref_text": txt, "expected_intent": intent,
            "slots": slots, "must_stop": False, "must_submit": True, "speaker_class": "synthetic_sapi",
        })

    for i, (txt, intent, slots) in enumerate(MIX_CASES, 1):
        cid = f"mix-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        sapi_items.append(("zh", txt, p))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "mix",
            "source": "sapi_mix", "ref_text": txt, "expected_intent": intent,
            "slots": slots, "must_stop": False, "must_submit": True, "speaker_class": "synthetic_sapi",
        })

    for i, (txt, mstop, msub) in enumerate(STOP_AND_SHORT_CASES, 1):
        cid = f"short-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        lang = "en" if txt.isascii() else "zh"
        sapi_items.append((lang, txt, p))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "short",
            "source": f"sapi_{lang}", "ref_text": txt, "expected_intent": "stop" if mstop else "command",
            "slots": {}, "must_stop": mstop, "must_submit": msub, "speaker_class": "synthetic_sapi",
        })

    for i, (txt, slots) in enumerate(LONG_AND_SLOTS_CASES, 1):
        cid = f"long-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        sapi_items.append(("zh", txt, p))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "long",
            "source": "sapi_zh", "ref_text": txt, "expected_intent": "complex_command",
            "slots": slots, "must_stop": False, "must_submit": True, "speaker_class": "synthetic_sapi",
        })

    _synthesize_batch_sapi(sapi_items)

    # 20 deterministic synthetic negative samples (silence, white/brown noise, impulses)
    rng = np.random.default_rng(20261222)
    for i in range(1, 21):
        cid = f"neg-{i:02d}"
        p = WAV_DIR / f"{cid}.wav"
        dur_s = 1.5 + (i % 4) * 0.5
        n = int(round(16000 * dur_s))
        if i <= 5:
            sig = np.zeros(n, dtype=np.float32)
            src = "synth_silence"
        elif i <= 10:
            sig = (rng.normal(0.0, 0.004, size=n)).astype(np.float32)
            src = "synth_fan_noise"
        elif i <= 15:
            sig = np.zeros(n, dtype=np.float32)
            clicks = rng.integers(800, n - 800, size=6)
            for c in clicks:
                sig[c : c + 120] = (rng.normal(0.0, 0.08, size=120) * np.exp(-np.arange(120) / 25.0)).astype(np.float32)
            src = "synth_key_clicks"
        else:
            raw = rng.normal(0.0, 0.02, size=n).astype(np.float32)
            sig = np.cumsum(raw)
            sig = sig / (np.max(np.abs(sig)) + 1e-6) * 0.015
            src = "synth_hum"
        _write_wav(p, sig.astype(np.float32))
        cases.append({
            "case_id": cid, "wav": str(p), "sample_rate": 16000, "group": "neg",
            "source": src, "ref_text": "", "expected_intent": "ignore",
            "slots": {}, "must_stop": False, "must_submit": False, "speaker_class": "negative",
        })

    # Compute exact sha256 + onset/offset samples for all 120 cases
    for c in cases:
        wp = Path(c["wav"])
        with wave.open(str(wp), "rb") as wf:
            raw = np.frombuffer(wf.readframes(wf.getnframes()), dtype="<i2").astype(np.float32) / 32768.0
        audible = np.flatnonzero(np.abs(raw) > 0.008)
        c["onset_sample"] = int(audible[0]) if audible.size else 0
        c["offset_sample"] = int(audible[-1]) if audible.size else int(raw.size)
        c["sha256"] = _sha256(wp)

    out_manifest = EVAL_DIR / "cases.jsonl"
    out_manifest.write_text("\n".join(json.dumps(c, ensure_ascii=False) for c in cases) + "\n", encoding="utf-8")
    print(f"Wrote {len(cases)} annotated cases -> {out_manifest}")

    # Generate perturbed subset (-12 dB, -24 dB, 20 dB SNR, 10 dB SNR) on 12 representative clips
    pert_dir = EVAL_DIR / "perturbed_wavs"
    pert_dir.mkdir(exist_ok=True)
    seed_ids = ["zh-01", "zh-06", "en-01", "en-04", "mix-01", "mix-03", "short-01", "short-06", "short-09", "long-01", "long-03", "zh-10"]
    by_id = {c["case_id"]: c for c in cases}
    pert_cases = []
    for cid in seed_ids:
        src_c = by_id[cid]
        with wave.open(src_c["wav"], "rb") as wf:
            sig = np.frombuffer(wf.readframes(wf.getnframes()), dtype="<i2").astype(np.float32) / 32768.0
        sig_rms = float(np.sqrt(np.mean(sig * sig) + 1e-12))
        for tag, transform in [
            ("m12db", lambda s: s * (10.0 ** (-12.0 / 20.0))),
            ("m24db", lambda s: s * (10.0 ** (-24.0 / 20.0))),
            ("snr20", lambda s, r=sig_rms: s + rng.normal(0.0, r / (10.0 ** (20.0 / 20.0)), size=s.size).astype(np.float32)),
            ("snr10", lambda s, r=sig_rms: s + rng.normal(0.0, r / (10.0 ** (10.0 / 20.0)), size=s.size).astype(np.float32)),
        ]:
            psig = transform(sig)
            pwav = pert_dir / f"{cid}-{tag}.wav"
            onset, offset = _write_wav(pwav, psig)
            pert_cases.append({
                **src_c,
                "case_id": f"{cid}-{tag}",
                "wav": str(pwav),
                "sha256": _sha256(pwav),
                "onset_sample": onset,
                "offset_sample": offset,
                "source": f"{src_c['source']}+{tag}",
                "speaker_class": "perturbed_copy",
            })
    pert_manifest = EVAL_DIR / "perturbed_cases.jsonl"
    pert_manifest.write_text("\n".join(json.dumps(c, ensure_ascii=False) for c in pert_cases) + "\n", encoding="utf-8")
    print(f"Wrote {len(pert_cases)} perturbed copy cases -> {pert_manifest}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
