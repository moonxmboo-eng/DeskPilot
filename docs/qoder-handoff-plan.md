# DeskPilot 后续优化交接方案（给 Qoder）

## 1. 当前基线与环境说明
- **仓库路径**：`<repo>`
- **当前分支**：`feat/voice-qwen-asr`（HEAD `a90d733`）
- **稳定基线分支**：`master`（HEAD `bc94948`，含 `v3.0-baseline` ~ `v3.10-fix` 标签）
- **回滚点**：
  - Git 标签：`backup-voice-asr-stable-20261222`（指向接入云端 TTS 前的提交 `89bcb9d`）
  - 本机验收目录：`release-voice-acceptance\`（已同步最新版 `DeskPilot.exe` 与全部 11 个共享文件）
- **已完成的关键提交（`feat/voice-qwen-asr`）**：
  - `56fad3b`：消除误报 `speaker_uncertain`、增加可点击的 **发送/取消** 审阅按钮、修复 PortAudio 重开异常
  - `926bed4`：捕获 `stream.start()` 的 `WDM-KS -9999` 异常，按 `WASAPI -> DirectSound -> MME` 自动回退
  - `89bcb9d`：在 CAM++ 声纹校验前增加轻声 RMS 增益归一化（并微调 `models\voiceprint_threshold.txt` 为 `0.34`）
  - `e7c6321`：接入小米 **MiMo-V2.5-TTS** 云端流式实时播报（纯 Rust WinHTTP + WinMM `waveOut`，失败自动回退本地 SAPI，支持 `"mode": "auto"`）
  - `a90d733`：将 `codex_bridge.rs` 中 `CTX_ROTATE_DELTA` 从 `80_000` 降为 `36_000`、`CTX_ROTATE_FLOOR` 从 `100_000` 降为 `96_000`

## 2. 安全与部署约束（务必遵守）
- **不要改动**根目录原版 `DeskPilot.exe` 与 `DeskPilot.backup-before-opt.exe`。
- **不要提交** `release-voice-acceptance\voice_config.json`（含小米 MiMo API Key，已在 `.gitignore` 中忽略）。
- **保持同步**：修改共享文件后同步到 `release-voice-acceptance\`（11 个共享文件：`asr.py`、`qwen_worker.py`、`voice_audio.py`、`voice_config.example.json`、`voice_policy.py`、`voice_qwen_client.py`、`voice_worker_v2.py`、`deskpilot-client.mjs`、`deskpilot-service.mjs`、`tools/__init__.py`、`tools/voice_manifest.py`）。
- **验证命令**：
  - Rust：`cargo test --manifest-path rust/Cargo.toml`（当前基线 39/39 通过）
  - 构建：`cargo build --release --manifest-path rust/Cargo.toml --bin deskpilot`
  - 若验收版 `DeskPilot.exe` 正在运行，采用“重命名为 `.old` 再复制新版”的方式热替换。
- **交互原则**：普通日常语音指令应直接自动发送执行；**只有高危/敏感操作**才需要人工确认。

## 3. 待实现优化任务（按优先级）

### P1-A：自动压缩窗口内的中途语音指令排队补发
- **问题现象**（来自 `release-voice-acceptance\.run.log`）：
  - `18:13:03–18:13:18` 压缩期间，18:13:16 语音 `utt=21` 被丢弃：`⚠ 语音中途补充指令结果不确定，已跳过自动重发`
  - `18:43:47` 在回合结束边界语音 `utt=18` 同样触发该警告被丢弃
- **涉及文件**：`rust/src/codex_bridge.rs`
- **实现思路**：
  1. 在 `steer` 发送前检查 `self.compacting.load(Ordering::SeqCst)` 或回合结束竞态窗口。
  2. 若正在压缩或回合刚收尾导致 `steer` 结果不确定，不要直接丢弃，而是将指令写入受 `Mutex` 保护的待补发队列（仅保留最近 1–3 条，带时间戳与 `cancel_epoch` / `pause_epoch` 校验）。
  3. 压缩完成回调（`compact_turn_id` 清空且未被急停/暂停）后，自动将队列内容合并为下一轮或补发指令。
  4. 补充单元测试覆盖：`compacting=true` 时语音插话排队、急停时清空队列、压缩完成后按序触发。

### P1-B：收紧 `preview_conflict` 的人工审阅范围
- **问题现象**（来自 `release-voice-acceptance\.voice.log`）：
  - 正常非高危语句出现多次 `action=review reason=preview_conflict`（如 `utt=17`、`utt=22`、`utt=23`、`utt=40`），打断连续语音体验。
- **涉及文件**：`voice_policy.py`（及对应测试 `tests/voice/test_policy.py`）
- **实现思路**：
  1. 仅当预览文本或 Qwen 最终文本命中高危/敏感动作词表（如删除、清空、格式化、重启、关机、支付、密码、管理员权限、卸载等）且存在冲突时，才返回 `action=review reason=preview_conflict`。
  2. 普通桌面控制/查询语句出现轻微 preview 与 final 差异时，直接信任 `qwen-1.7b` 最终结果，返回 `action=final`。
  3. 保持声纹拒识（`speaker_mismatch`）与过短片段（`< 0.32s`）的原有安全边界不变。

### P2-A：超长单轮任务内的上下文控制（按需评估）
- **现状依据**（来自 `.run.log`）：
  - `a90d733` 后，普通多步任务在 `19:57:14` 达到 `105k tokens`（基准 `65k`）即完成自动压缩，耗时仅 `5s`。
  - 但超长单轮任务（如 `19:29:24–19:50:14` 的 Blender 建模，`1250s`、注满 `40` 帧）由于 `compact_thread_if_bloated()` 仅在回合结束后执行，回合内仍会涨到 `203k tokens`。
- **可选方案**：
  - 仅对**非高速动画场景**将 `feed_live_frames` 的 `PERIOD_MS` 从 `4000` 调到 `6000`；或
  - 在 `feed_live_frames` 中按任务类型限制被动注入上限（不改默认 `MAX_TURN_FRAMES=40` 也可先观察实测）。

### P2-B：切换模型/重置会话时的瞬态提示收敛
- **现状依据**：`09:59:42` 重置常驻会话时出现一次瞬态提示 `⚠ 预热常驻会话失败（将在首条指令时重试）：codex app-server 未运行`，1 秒后 `09:59:43` 即自动就绪。
- **涉及文件**：`rust/src/codex_bridge.rs`
- **实现思路**：预热失败时先做 1 次短延迟重试（如 `300ms`），仍失败再记录日志。

## 4. 验收标准
1. `cargo test --manifest-path rust/Cargo.toml` 全部通过（含新增的单测）。
2. `release-voice-acceptance\DeskPilot.exe` 与 `rust/target/release/deskpilot.exe` SHA-256 一致，11/11 共享文件一致。
3. 实测验证：
   - 普通连续语音指令自动发送无误拦；
   - 自动压缩窗口内插话不再丢失；
   - 小米 MiMo 云端流式播报正常，断网或填错 Key 时可自动回退本地 SAPI。
