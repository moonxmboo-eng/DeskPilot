# DeskPilot 本地语音升级验收与回滚文档

> 验收日期：2026-12-23（开关麦排序、播报互斥和实时计时已完成离线验收，真人验证待做） · 分支：`feat/voice-qwen-asr`（基于 `master@bc94948`）

## 1. 交付产物与二进制校验

| 项目 | 路径 | 大小 | SHA-256 |
|---|---|---:|---|
| 原版可执行文件（**原位保留，未覆盖**） | `<repo>\DeskPilot.exe` | 551,424 B | `b1e448522c1ce25688e7e39346df23fc5774cf5b0efb2dfff4f203def38f9721` |
| 原版 v1 语音脚本（**原位还原，与 `master` 零 diff**） | `<repo>\voice_worker.py` | — | `git diff master -- voice_worker.py` 为空 |
| 新版验收可执行文件（独立目录） | `<repo>\release-voice-acceptance\DeskPilot.exe` | 735,744 B | `a552598d18a123d84a7ec5354d82a133154b0e594a507e7c4dbcfdca5934847d` |
| 验收版 Agent 桥接脚本 | `release-voice-acceptance\deskpilot-client.mjs` / `deskpilot-service.mjs` | 已与根目录逐字节一致 | SHA-256 `8111aaa2…` / `b970c309…` |
| 验收版正式启动脚本 | `<repo>\release-voice-acceptance\start_acceptance.cmd` | 71 B | 显式传 `--resource-root "%~dp0.."` |
| 验收版默认配置文件 | `<repo>\release-voice-acceptance\voice_config.json` | 542 B | `profile: "qwen-1.7b"`, `tts: enabled=true, mode="on_demand"` |
| 新版 v2 持久化语音脚本 | `release-voice-acceptance\voice_worker_v2.py` | 已与根目录同步 | SHA-256 `a7b552fc263780a6a8c11e34c70c07659ccf79479a0542f3881717de70ad67ed` |

独立验收目录 `release-voice-acceptance\` 通过 `--resource-root "<repo>"` 只读引用模型与隔离 Python 环境（`.venv-voice`、`.venv-qwen-asr`），不复制 6.58 GiB 权重，不与旧版 `DeskPilot.exe` 混装。

### 模型与依赖锁定

- `models\Qwen3-ASR-0.6B\`（rev `5eb144179a02acc5e5ba31e748d22b0cf3e303b0`，8 文件，1,880,560,703 B）
- `models\Qwen3-ASR-1.7B\`（rev `7278e1e70fe206f11671096ffdd38061171dd6e5`，10 文件，4,703,055,333 B）
- `models\vad\silero_vad.onnx`（v5.0，2,313,101 B，Git blob `d0ccd9d7fc1f98033c04b4a2b03ed0e07e842a13`）
- 锁文件：`requirements-voice.txt`（CPU 7 包）、`requirements-qwen-asr.txt`（GPU 95 包，`torch==2.11.0+cu128`）
- 本地 TTS：直接调用 Windows 内置离线 SAPI COM `ISpVoice`（零额外 Cargo 依赖、零额外模型下载、零 shell/PowerShell 调用）。

## 2. 本轮 P0 / P1 审阅问题修复闭环

1. **P0-1 · 急停 `reset_session` 后丧失语音响应（`voice_worker_v2.py`）**：
   - 根因：`_mic_loop` 将开麦时的旧 `session` 作为固定参数永久传给 `_process_audio_block`。
   - 修复：新增 `_get_live_session()`，`_process_audio_block` 按实时会话处理 `frame`/`utterance`/`gap` 并把快照 `utt_sess` 传入 `_finalize_utterance`；急停前的在途语句仍会被丢弃，急停后的新语音正常携带新 `session`。
   - 验证：`tests/voice/test_lifecycle.py::test_reset_session_resumes_speech_and_drops_inflight_old_session`。
2. **P0-2 · 关麦超时状态错报（`voice_worker_v2.py` + `rust/src/voice.rs`）**：
   - 根因：`_close_mic` 中 `join` 超时后内部为 `"closing"`，对外却硬编码上报 `"closed"`，破坏 Rust 2s mute watchdog。
   - 修复：超时不再阻塞 `_engine_lock`，如实上报 `state: "closing"`、`reason: "mic_close_timeout"` 及不带 `state:"error"` 的错误消息；音频线程事后退出时补发 `reason: "late_close"`；Rust `"mic"` 分支收到 `"closing"` 时保持 `MicState::Closing`。
   - 验证：`test_close_mic_timeout_reports_closing_and_error` 与 `voice_mic_closing_does_not_disarm_watchdog`。
3. **P0-3 · 原版 `DeskPilot.exe` 回退不完整（v1/v2 物理拆分）**：
   - 根因：根目录 `voice_worker.py` 原先被原地升级为 v2 stdin 协议，原版 `DeskPilot.exe` 以 `Stdio::null()` 启动后会立即 EOF 退出。
   - 修复：根目录 `voice_worker.py` 完整还原为 `master` 原版 v1，新持久化协议拆分为 `voice_worker_v2.py`，Rust `voice.rs` 与验收目录统一指向 `voice_worker_v2.py` 并删除验收目录旧 `voice_worker.py`。
   - 验证：`test_v1_voice_worker_compatible_with_null_stdin`（`stdin=DEVNULL` 实测发射 v1 `active: true` 状态）+ `git diff master -- voice_worker.py` 为空 + 原版 `DeskPilot.exe` SHA-256 不变。
4. **P0-4 · 负样本评测存在 `is_neg` 特判（`tools/voice_bench_paired.py` + `tools/voice_bench.py`）**：
   - 修复：彻底删除 `is_neg` 与一切对 `case["group"]` 的读取，改用真实生产策略 `voice_policy.decide`；`compare_runs` 新增 `Stop FP` 与 `Neg Text`，并将负样本误触发 `stop` 一并计入 `Neg False`。
   - 验证：`test_qwen_pipeline_group_blind_and_honest_neg_false` + 重跑 120×11 全矩阵后全部 Qwen 路次 `Neg False = 0/20`（`Q0-0.6b` `neg-20` `"嗯。"` 经真实 `NOISE_1CHAR` 拦为 `cancelled`）。
5. **P1-2 · X-ASR 实时流式急停召回率 6/8 → 8/8（`asr.py` + `voice_worker_v2.py`）**：
   - 修复：`Decoder.__init__(recognizer, lead_silence_ms=0)` 支持在初始化与每次 reset/端点后预填静音；生产 v2 与 `B1` 统一使用 `lead_silence_ms=320`（v1 默认保持 `0` 兼容旧测试）。
   - 验证：`B1` 主集急停召回 **8/8 (100%)**、扰动集 **7/8 (87.5%)**，并在基准报告中与 Qwen 整句急停严格分列及披露 2 条流式早停误报。
6. **P1-1 / P1-3 · Qwen `StaticCache` + CUDA Graph 推理加速与预热优化（`qwen_worker.py`）**：
   - 修复：新增 `_FastQwenDecoder`（`DynamicCache` prefill 逐位等价 + `StaticCache(640)` CUDA Graph 单步解码，超长或异常自动回退，保持官方 BF16 权重零量化）。
   - 效果：`0.6B` P50 **`1780 → 343 ms`** / P95 **`3530 → 451 ms`**（预热 `17.6s → 4.2–4.6s`）；`1.7B` P50 **`1895 → 430 ms`** / P95 **`3716 → 608 ms`**（预热 `25.3s → 4.8–5.0s`）；60s 压测 `0.6B` **166/166**、`1.7B` **133/133**，均 0 err / 0 OOM。

## 3. 本地 TTS 播报实现与验收（第 9 节）

- **架构**：纯 Rust Win32 COM `ISpVoice` FFI（`rust/src/win32.rs` + `rust/src/tts.rs`），零外部 Cargo crate、零 shell/PowerShell 执行。独占单一后台 MTA 线程初始化 COM，退出时释放全部 COM 对象并调用 `CoUninitialize()`；`shutdown_all` 中优先 `tts.shutdown()` 再关闭语音与桥接进程。
- **安全脱敏与反注入**：`Speak` 强制附加 `SPF_IS_NOT_XML`（永不解析 XML/SSML）；`sanitize_for_tts` 过滤围栏/行内代码、`<...>` 标签、URL、Windows/Unix 路径、`sk-`/`ghp_`/JWT/`Bearer`/键值密钥、Markdown 与控制字符，单次上限 260 字符；中英文自动按 `Language=804` / `Language=409` 分段切换。
- **半双工防自触发**：`VoiceController` 新增 `user_intent_epoch`；TTS 播报前暂停麦克风并等待确认 `MicState::Closed`（≤600ms，超时则拒绝发声），播报结束后等待 350ms 回声尾窗，仅当 `user_intent_epoch` 未变化且未暂停/未退出、模型处于 `Ready | Degraded` 时才恢复开麦；`allow_while_listening=false` 时开麦期间直接跳过播报。
- **配置与交互**：
  - 仓库示例 `voice_config.example.json` 保持默认关闭（`enabled: false`, `backend: "sapi"`, `mode: "on_demand"`, `rate: 0`, `volume: 100`, `allow_while_listening: true`）；`release-voice-acceptance\voice_config.json` 已开启 `enabled: true, mode: "on_demand"` 便于实机体验。
  - `BridgeEvent::TurnSucceeded` 仅在 `status == "completed"` 与本机快通道 `Ok(_)` 发射；`on_demand` 模式绝不自动朗读，点击 `done` 气泡右上 `🔊` / `⏹` 或右键菜单「朗读上次回复」才显式朗读；`short_feedback` 模式仅自动播报固定短语（如 `"已完成"` 或快通道确认词）。
  - F9/双击 Esc、停止按钮、语音急停词、新建会话/重置会话均立即调用 `tts.cancel()`。
- **静音真实 SAPI 探针（`--diag-tts-probe`，`volume = 0`）**：
  - 退出码：`0`，`ok: true`
  - 枚举语音：`Microsoft Huihui Desktop - Chinese (Simplified)`、`Microsoft Zira Desktop - English (United States)`、`Microsoft David Desktop - English (United States)`
  - 匹配语音：中文 `Microsoft Huihui Desktop - Chinese (Simplified)`、英文 `Microsoft David Desktop - English (United States)`
  - 实测 15 句（5 中文 + 5 英文 + 5 中英混合）：首响应均值 **29 ms** / 最大 **196 ms**（冷启动首句）
  - 中途打断：`cancel_triggered: true`，`cancel_to_silence_ms: 200 ms`（包含 `SPF_PURGEBEFORESPEAK` + `WaitUntilDone(150)` 及 ≤20ms 轮询步进）
  - 连续半双工 20 轮：`half_duplex_cycles: 20`，`half_duplex_overlaps: 0`

## 3.5 第二轮复核问题修复闭环（基于 `fbf2298` / `f2af840` 复核）

1. **P0-1 · 连续关麦误报 `closed` 与 `closing` 重开风险（`voice_worker_v2.py` + `rust/src/voice.rs`）**：
   - 修复：保留 `_mic_thread` 引用直至确认线程真正退出；每个录音线程持有独立 `threading.Event`（绝不对旧 event 调用 `.clear()`）；Python 与 Rust 双侧拦截 `closing` 状态下的重新开麦，返回 `mic_closing_in_progress` 且不破坏 2s watchdog。
   - 验证：`tests/voice/test_lifecycle.py::test_consecutive_close_mic_retains_hung_thread_and_blocks_reopen` 与 `rust/src/voice.rs::voice_forbids_reopen_while_mic_closing`。
2. **P0-2 · `reset_session` 竞态导致旧音频被改派新会话（`voice_worker_v2.py`）**：
   - 修复：采集块入队时绑定诞生 `session` 四元组；`reset_session` 在 `_engine_lock + _state_lock` 内同步排空旧队列；`_process_audio_block` 全程持有 `_engine_lock` 并沿用诞生 `block_session`，严禁重新贴上新会话号。
   - 验证：`tests/voice/test_lifecycle.py::test_reset_session_does_not_retag_pre_reset_utterance_or_queued_blocks`。
3. **TTS 播报期间点击麦克风按钮回声竞态（`rust/src/tts.rs` + `rust/src/ui.rs`）**：
   - 修复：新增 `speaking_cv` + `cancel_and_wait` 与 `VoiceController::set_listening_if_epoch`；播报期间点击开麦采用显式 barge-in：立即 `tts.cancel()` + `bump_user_intent_epoch()`，后台等待静音确认与 150ms 衰减尾窗后才按 epoch 校验开麦。
   - 验证：`rust/src/tts.rs::tts_barge_in_waits_for_silence_before_open_mic`。
4. **验收版自动资源定位与启动入口（`rust/src/main.rs` + `release-voice-acceptance\start_acceptance.cmd`）**：
   - 修复：未显式传 `--resource-root` 且同级目录缺少 `.venv-voice` 时自动回退到同时含 `.venv-voice` 与 `models` 的上一级目录；新增 `start_acceptance.cmd`；将 `release-voice-acceptance\voice_config.json` 默认模型改为 `qwen-1.7b`（仓库 `voice_config.example.json` 保持 `qwen-0.6b` 与 `tts.enabled: false`）。
   - 验证：不传 `--resource-root` 直接启动 `release-voice-acceptance\DeskPilot.exe` → `FOUND_V2=True FOUND_QWEN=True`、`DIAG_EMPTY (NO_AUTOSUBMIT)`、强杀后 `LEFTOVER_PROCS=0`、`VRAM_AFTER=1745 MiB`；单测 `resolve_resource_root_falls_back_to_parent_for_acceptance_dir`。
5. **补齐 `after_speech_ms` 真实尾延迟统计（`tools/voice_bench_paired.py` + `tools/voice_bench.py`）**：
   - 实测 100 条有声样本：`P0-0.6b` VAD 等待 P50/P95 `488.2/515.1 ms` + 纯推理 `361.8/486.8 ms` → 离线 `after_speech_ms` **853.0 / 984.3 ms**；`P1-1.7b` VAD 等待 `488.2/515.1 ms` + 纯推理 `471.2/713.7 ms` → 离线 `after_speech_ms` **959.0 / 1203.6 ms**（不含 ~15ms CPU 声纹与桌面 RPC）。
   - 验证：`tests/voice/test_review_fixes.py::test_qwen_pipeline_populates_after_speech_ms_and_compare_runs_reports_it`。

## 3.6 第三轮定向修复与普通模式验收闭环（基于 `5cf31c3`）

1. **P0 · 主动关麦后 TTS 不误恢复麦克风（`rust/src/voice.rs` + `rust/src/tts.rs`）**：
   - 将原模糊元组拆分为显式 `TtsMicSnapshot` / `TtsPausePlan`（严格分离 `need_wait_for_closed` 与 `should_resume`）。
   - `MicState::Closing` 或 `desired_listening == false` 时仅允许等待关闭，**严禁**赋予自动恢复权限；用户主动关麦意图绝对优先于 TTS 恢复逻辑。
   - 回归测试：`tts_explicit_mute_closing_then_speak_stays_muted`。
2. **P1 · 独立验收目录 Agent 桥接资源补齐与非诊断只读验证（`tools/verify_acceptance_bundle.py` + `rust/src/codex_bridge.rs`）**：
   - 已向 `release-voice-acceptance\` 补齐与根目录 SHA-256 完全一致的 `deskpilot-client.mjs`、`deskpilot-service.mjs`（及 `voice_config.example.json`），未复制任何 `.daemon.json` / `agent_bridge.json` / `config.json` / `.run.log` 凭据或运行状态文件。
   - `codex_bridge.rs` 新增缺失 `.mjs` 显式日志与状态告警（杜绝静默丢失 `NODE_REPL_TRUSTED_SERVICES`）。
   - 实测 `tools/verify_acceptance_bundle.py --live-readonly`（**普通模式，不传 `--diag-voice-recorder` 与 `--resource-root`**）：`static.ok=true`（11 项共享文件校验通过）、`node_esm.ok=true`（`dp` / `handleRpc` 导出及 mock RPC 通过）、`daemon_json_created=true`、`found_codex=true`、`codex_has_trusted_service=true`、`codex_has_trusted_codepath=true`、`found_voice_worker_v2=true`、`found_qwen_worker=true`、真实只读 `status` RPC 返回 `mode="live", bridge="rust-daemon", pid 匹配`、`run_log_missing_mjs_warning=false`、`run_log_codex_ready=true`、退出后 **`leftover_procs=0`**、显存 `1955 → 1955 MiB`。
3. **P1 · SAPI 静音确认与全局回声衰减窗（`rust/src/tts.rs` + `rust/src/voice.rs` + `rust/src/ui.rs`）**：
   - `SapiTtsBackend::purge_and_wait` 检查 `Speak(PURGE)` 与 `WaitUntilDone(250)` 返回值，明确区分 `TtsStopStatus::{ConfirmedSilent, CancelTimeout, BackendError}`。
   - 静音未确认（超时或后端故障）时禁止自动恢复开麦并在 barge-in 场景提示错误；静音确认或异常均在释放 `tts_active` 前先写入 `echo_guard_until`。
   - 全部开麦入口统一路由至单管理线程 `send_open_mic_if_desired`，强制检查 `tts_active` 与 `echo_guard_remaining()`，连续点击也无法绕过衰减窗口。
   - 回归测试：`tts_backend_error_forbids_auto_resume`、`tts_cancel_timeout_forbids_auto_resume`、`tts_rapid_clicks_cannot_bypass_echo_guard`。
   - 静音真实 SAPI 探针（`--diag-tts-probe`，`volume=0`）：`ok: true`、`cancel_stop_status: "confirmed_silent"`、`cancel_to_silence_ms: 247`、`half_duplex_overlaps: 0`。
4. **实时链路计时点与 `after_speech_ms` 分桶口径**：
   - 已在 `voice_audio.py`、`voice_qwen_client.py`、`voice_worker_v2.py`、`rust/src/voice.rs` 埋入 `vad_ms`、`vad_silence_ms`、`denoise_ms`、`speaker_ms`、`queue_ms`、`infer_ms`、`ipc_ms`、`worker_total_ms`、`rust_ipc_ms`（无转写原文）。
   - 已在 `docs/voice-benchmark.md` 中修正“全面达标”措辞，按 `≤2s` 与 `2–8s` 分列纯推理与 `after_speech_ms`。
5. **独立 VAD `silence_ms` 实验（默认 `384 ms` 未改动）**：
   - 详见 `docs/voice-benchmark.md`；`160 ms` 出现 1% 误分段，`288 / 224 ms` 零误分段但合成语料无真人呼吸停顿，故保持默认 `384 ms` 待真人实测 A/B 验证。

## 3.7 本次交付检查（基于 `bd14bcf`）

- Rust 在同一把状态锁下处理开麦意图和播报许可，并按顺序发送开关麦命令。Python 收到带 `listen_epoch` 的命令后，忽略同一进程内过期、重复或缺少序号的命令。Rust 也检查带序号的麦克风状态回执。
- 用同步通道在开麦写入前暂停，分别插入用户关麦和 TTS 暂停。放行旧命令后，模拟设备未收到开麦，回调数为零，界面保持关闭。验收目录的 `voice_worker_v2.py --stub` 经标准输入输出跑了 20 轮，拒绝 40 条过期或重复命令，20 次有效开麦后均正常关闭。
- 回声保护测试检查了窗口内禁止开麦、窗口到期只开一次、等待中取消，以及 TTS 和开麦互斥。单独编译的反向对照版禁用了回声窗口，连续点击测试按预期捕获一次提前开麦。交付版保留保护。
- Rust 34/34、Python 语音 61/61、旧版兼容 5/5 通过。验收 EXE 和 Release 产物 SHA-256 一致，11 个共享文件与根目录逐字节一致。模块加载、模拟 RPC 及诊断 JSONL 脱敏检查通过。
- `save.pcm` 和 `stop.pcm` 在 20 ms 音频块下经 Silero VAD 实际处理，384 / 288 / 224 ms 三档的估算端点等待分别为 420 / 320 / 260 ms 和 424 / 324 / 264 ms。这里的起点是检测器估计的语音末端，详见 [计时口径](voice-benchmark.md)。分段决策新增统计已通过模拟推理测试。
- 下表中的 GPU、普通模式 Agent 桥接及外设启动观测来自此前版本。本次未重新执行 Qwen 推理、GPU 压测、真实 Agent 调用或真人麦克风、外放测试。

## 4. 第 8.1 节历史验证与本次回归

| 门槛 | 验证方法与证据 | 状态 |
|---|---|---|
| 启动和关麦 | `release-voice-acceptance\DeskPilot.exe` 在 `--diag-voice-recorder` 下启动，异步拉起 `voice_worker_v2.py` 与 `qwen_worker.py`（`FOUND_V2=True FOUND_QWEN=True`），默认 `mic_on_start=false`，零自动提交（`DIAG_EMPTY (NO_AUTOSUBMIT)`） | 通过 |
| 会话边界 | 本次 Rust 34/34、Python `tests\voice` 61/61 通过，详见第 3.7 节 | 通过 |
| 进程与 GPU | 强杀 `release-voice-acceptance\DeskPilot.exe` 后，`voice_worker_v2.py` 与 `qwen_worker.py` 残留数为 **0**，GPU 显存回落至 `1,745 MiB`；两套 `--probe` 与 60s 压测退出后显存均完整回落至 `1,607–1,614 MiB` | 通过 |
| 持续压测 | CUDA Graph 60s 稳态压测：`0.6B` **166/166**（≤59.1°C）与 `1.7B` **133/133**（≤63.5°C）零错误、零 OOM、`load_count=1`（历史 eager 600s 压测：`0.6B` 319/319、`1.7B` 308/308 亦零错误） | 通过 |
| 回归与隐私 | 旧版 `test_asr_stop.py` 4/4、真实 X-ASR MCP `test_voice.py` 1/1；日志默认脱敏不写原始转写；`HF_HUB_OFFLINE=1` 强制离线；剥离敏感 API 密钥；`agent_bridge.json` 与用户 `.blend`/`.blend1` 文件未被修改 | 通过 |

## 5. 回滚方式（已实测验证）

1. 退出 `release-voice-acceptance\DeskPilot.exe` 并确认无 `DeskPilot.exe`、`voice_worker_v2.py`、`qwen_worker.py` 残留进程。
2. 直接启动原目录 `<repo>\DeskPilot.exe`（SHA-256 仍为 `b1e448522c1ce25688e7e39346df23fc5774cf5b0efb2dfff4f203def38f9721`）。
3. 原目录保留了与 `master` 完全一致的 v1 `voice_worker.py`（`git diff master -- voice_worker.py` 为空），且已在 `stdin=DEVNULL` 条件下通过兼容性测试，无需改动任何用户文件或执行 `git reset`。

## 6. 可复现命令

```powershell
Set-Location -LiteralPath '<repo>'
$voicePy = '.\.venv-voice\Scripts\python.exe'
$qwenPy  = '.\.venv-qwen-asr\Scripts\python.exe'

# 1. GPU 探测（含 CUDA Graph 校验）
& $qwenPy -B -X utf8 .\qwen_worker.py --probe --profile qwen-0.6b
& $qwenPy -B -X utf8 .\qwen_worker.py --probe --profile qwen-1.7b

# 2. 静音真实 SAPI TTS 探针（volume=0，不打扰扬声器）
.\release-voice-acceptance\DeskPilot.exe --diag-tts-probe --diag-tts-out ".\.voice-eval\tts_probe.json"

# 3. 全套离线测试
& $voicePy -B -m unittest discover -s tests\voice -p "test_*.py" -v
& '.\.venv\Scripts\python.exe' -B -m unittest test_asr_stop test_voice -v
cargo test --manifest-path rust\Cargo.toml --bin deskpilot

# 4. 首次真人验收。确认有足够的可用内存和显存后单独运行这一段。
# 预加载模型，保持麦克风关闭，语音提交仅进入本地诊断记录器。
$root = '<repo>'
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
$rec = Join-Path $root ".voice-eval\gui-diag-$stamp.jsonl"
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $rec) | Out-Null
& (Join-Path $root 'release-voice-acceptance\DeskPilot.exe') --resource-root $root --diag-voice-recorder $rec
```

## 7. 真人验收

### 7.1 操作步骤

1. 退出其他 DeskPilot 实例。首次试用只运行第 6 节第 4 段，普通双击会启用正常提交。诊断模式只拦截语音指令的提交，避免在此期间手动提交真实任务。模型就绪后确认麦克风仍关闭。
2. 手动开麦，用正常语速说 Edge、Chrome、DeepSeek，再换成不在样例中的软件名称、纯中文句子、字母数字组合和中英混合长句。每句说三遍，观察屏幕识别结果，并单独记录漏字、错词和误分段。诊断 JSONL 不保存转写原文或音频。
3. 在一句话中间自然停顿再继续，观察是否错误拆成两条。按开麦后立刻关麦，确认麦克风保持关闭。关麦过程中点击朗读，播报结束后麦克风应继续关闭。播报中主动开麦，确认先停播再开麦，不能把设备自己的声音识别为新命令。朗读测试需要可朗读的完成气泡，诊断模式没有可用气泡时单独在普通模式下使用已完成的无害任务。
4. 先测试默认 384 ms。需要对比时，退出验收版，仅修改 `release-voice-acceptance\voice_config.json` 内的 `vad.silence_ms`，依次测试 288、224 ms。每档重新运行第 4 段并复用相同语句、设备和环境。完成后退出并恢复 384 ms。任何误触发、提前截断或重复提交都要单独计数。
5. 关麦并退出。下列命令读取本轮有效提交，若没有文件，先确认是否产生过可提交的识别结果或存在写入错误。拒绝、复核和急停等路径可能不产生 `accepted` 记录，不能仅凭文件行数推算准确率。

```powershell
Get-Content -LiteralPath $rec -Encoding UTF8 |
    ForEach-Object { $_ | ConvertFrom-Json } |
    Where-Object { $_.outcome -eq 'accepted' -and $_.timings } |
    ForEach-Object { $_.timings } |
    Format-Table vad_silence_cfg_ms, vad_endpoint_wait_estimated_ms, speaker_ms, queue_ms, infer_ms, rust_ipc_ms, after_speech_estimated_ms
```

### 7.2 待人工实机验收项

- **真人麦克风实时录音与自然停顿表现**：待用户授权并实测（含验证 VAD `384 / 288 / 224 ms` A/B 体验与真实 `VoiceTimings` 链路数据）。
- **外放听感与真实扬声器→麦克风声学回声隔离**：`--diag-tts-probe` 全程在 `volume = 0` 下完成，不可替代真实外放与回声验收。
- **非机主真人反例声纹拦截**：未测，需获准的非机主真人语音配合。
- **100% / 150% DPI 视觉核验**：待实机打开设置窗与 `done` 气泡确认 `🔊` 按钮布局。
- **长期 GPU 压测与真人录音**：仍按既有授权要求执行。
