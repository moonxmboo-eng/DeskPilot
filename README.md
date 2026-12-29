# DeskPilot

Windows 本地 stdio MCP 服务（`Skydive-r4`）。用同一个 Agent 观察画面和操作鼠标键盘。语音由本机 X-ASR 处理，视觉可由 Agent 自己完成，也可以让兼容 Chat Completions 的模型提议一步。

## Windows 原生版

在项目根目录用 Rust 的 Windows MSVC 工具链运行 `cargo build --release --locked --manifest-path rust/Cargo.toml`，生成的 GUI 和 MCP 程序位于 `rust/target/release/`。将它们与 `deskpilot-client.mjs`、`deskpilot-service.mjs` 放在同一目录。使用语音时还需准备相应的 Python 环境、语音脚本和本地模型。

- 画笔支持屏幕标注和分步讲解。Node 客户端的 `dp.roi()` 和 `dp.burst()` 可分别获取局部画面和连续画面。
- 语音支持 SenseVoice、Qwen、按住说话和本地快捷指令。示例配置默认关闭云端识别和语音播报。启用云端识别或云端播报后，相应的音频或文本会发送到配置的服务。
- `dp.memList()`、`dp.memRead()` 和 `dp.memSave()` 管理本地记忆。匹配的记忆可能随上下文发送给当前 Agent，请勿存入密钥或私人资料。

源码包不包含本地模型、录音、声纹、会话记录、可执行文件或验收目录。请在本机配置服务，保留 `voice_config.example.json` 中的空密钥。提交前请检查 `agent_bridge.json`，避免提交运行时写入的路径和自定义命令。

## 快速上手（Skydive-r4 守护进程模式，推荐）

Gemini Desktop / Qoder 等 MCP 宿主常以 `Low (0x1000)` 低完整性沙箱启动 stdio 子进程，Windows UIPI 会静默拦截对普通 `Medium (0x2000)` 窗口的 `SendInput` 与全局热键。`Skydive-r4` 参考 Skydive 的分离进程架构，将桌面控制运行在常规 `Medium` 权限守护进程中：

1. **双击运行 `start_daemon.cmd`**（在常规 Windows 桌面启动 `Medium (0x2000)` 本地守护进程，监听 `127.0.0.1` 随机端口并使用 32 位十六进制随机 Bearer Token 鉴权，连接信息写入 `%LOCALAPPDATA%\DeskPilot\daemon.json`）。
2. **在 Gemini / Qoder 中正常连接 DeskPilot MCP**（保留原有 `--live --voice` 参数即可；`server.py` 检测到自身处于 `Low (0x1000)` 或存在运行中的 `daemon.json` 时会自动切入桥接模式，无需改配置）。
3. **一次性会话授权**：调用 `desktop_request_control {}`（或按 `F8`）并在本机弹窗点击“是”。默认采用 **桌面会话模式（`scope=desktop`）**——授权一次后，跨窗口切换、遇管理员窗口自动拒绝以及 MCP 重连均保持有效（10 分钟空闲超时）。随时移动物理鼠标、按键、连按两次 `Esc`、按 `F9` 或调用 `desktop_stop` 立即暂停。

## 启动参数

| 启动参数 | 效果 |
|---|---|
| 无 | 内存便签演示，仅提供 desktop_status、desktop_observe、desktop_act、desktop_stop |
| --voice | 增加 desktop_listen。调用时才加载 X-ASR 并使用默认麦克风，识别中英文 |
| --live | 启用 Windows 键鼠控制（默认 `scope=desktop` 一次授权跨窗口有效）；若处于 `Low` 沙箱或检测到 `daemon.json` 则自动桥接到本地守护进程 |
| --bridge | 显式以纯桥接模式运行，将全部 MCP 工具转发给 `start_daemon.cmd` 启动的本地守护进程 |
| --single-window | 配合 `--live` 或 `daemon.py`，退回传统单窗口锁定模式（切换窗口即撤销授权，60 秒空闲超时） |
| --region X Y W H | 配合 `--live`，按客户区物理像素限定截图和指针操作范围（自动启用单窗口模式） |
| --vision | 增加 desktop_suggest。需先设置 DESKPILOT_BASE_URL 和 DESKPILOT_MODEL，可选 DESKPILOT_API_KEY |

## 本地测试

在项目目录运行 `check.cmd` 可复查演示、合成语音、控制保护、桌面会话与守护进程桥接测试，全程不使用真实桌面和麦克风。

## 安全机制（对齐 Skydive）

- **自注入标记与低级钩子**：`native.py` 每次启动生成进程唯一 `INJECT_MARKER` 写入 `SendInput` 的 `dwExtraInfo`，并附加 `MapVirtualKeyW` 扫描码；`win32_surface.py` 通过 `WH_KEYBOARD_LL` / `WH_MOUSE_LL` 区分自身注入与真实物理键鼠输入，人工动鼠标（≥8px）或按键立即暂停。
- **自窗口排除与提权窗口保护**：禁止操作 DeskPilot 自身窗口；遇到 `High (0x3000)` 管理员窗口时仅拒绝该步操作并提示切回普通窗口，不销毁整个桌面会话授权。
- **动态画面容忍**：指针动作严格检查点击点周围 32×32 像素区域，对画面其他区域 <5% 的无关动画/呼吸光效（键盘动作 <1%）不再误杀。
- **票据单次有效**：每次 `desktop_observe` 生成 30 秒有效的单次 `frame_id`，动作执行或暂停后立即失效。

## 语音与视觉

在获准使用麦克风后，Agent 调用 `desktop_listen` 等待一句话。每次启动输入流最多 20 秒，期间可说“停”“停止”“暂停”打断。语音识别在 CPU 上运行，原始音频不写盘。可选视觉接口只在调用 `desktop_suggest` 时把目标和一张图发给显式配置的服务。

[调查记录与实测数据](docs/Skydive.md)列出本机原生组件线索、X-ASR 选型与测速范围。

## GUI 本地语音（Qwen3-ASR 常驻升级）

DeskPilot GUI 现采用 CPU + GPU 分离的常驻语音架构，并与原版 v1 `voice_worker.py` 物理隔离以保证无缝回退：

- **实时预览与急停（CPU）**：`.venv-voice` 运行 `voice_worker_v2.py`（X-ASR `lead_silence_ms=320` + soxr HQ 抗混叠重采样 + Silero VAD v5 + CAM++ 声纹锁）。原版根目录 `voice_worker.py` 完整保留为 v1 兼容原版 `DeskPilot.exe` 回退。
- **整句精识别（GPU）**：`.venv-qwen-asr` 运行独立 `qwen_worker.py`（官方 `Qwen3-ASR-0.6B` / `Qwen3-ASR-1.7B`，`HF_HUB_OFFLINE=1` 本地离线加载，BF16 + `DynamicCache` prefill + `StaticCache` CUDA Graph 单步解码加速，0.6B P50 `344 ms` / 1.7B P50 `445 ms`）。同一时刻只加载一套模型。
- **可选本地 TTS 播报（离线 SAPI COM）**：纯 Rust 直接调用 Windows `ISpVoice` COM（零外部依赖、零 shell 调用、强制 `SPF_IS_NOT_XML`），支持中英文自动分段（`804`/`409`）、敏感信息/代码/URL/路径/SSML 标签过滤与半双工麦克风协调（播报前停麦、播报后 350ms 回声尾窗，绝不在用户静音/暂停后擅自重开麦）。支持 `on_demand`（点击回复气泡 `🔊` 或右键菜单「朗读上次回复」）与 `short_feedback`（仅自动播报固定短语）。
- **生命周期**：GUI 启动后后台异步预热（默认 `mic_on_start: false`，绝不自动开麦）。关麦立即释放麦克风并清空缓存，模型保留常驻；关麦超时如实上报 `closing` 并由 Rust 2s watchdog 强杀回收；急停 `reset_session` 后自动切换新会话恢复响应；退出时优先关闭 TTS 线程并通过 Win32 Job Object 清理全部语音子孙进程。
- **安全门禁**：仅经 `(generation, session, utt)`、来源、机主声纹与取消代次复核的唯一 `final` 才能提交；`partial`、`review`（可编辑确认）、`blocked`（声纹拦截）与 `cancelled` 永不自动执行。急停词（停、停止、别动、stop、OK stop 等）优先本地急停，常规日志默认脱敏不写入转写原文。
- 将 `voice_config.example.json` 复制到程序目录并命名为 `voice_config.json`。示例选择 `qwen-0.6b`。可以用 `--resource-root` 指定包含语音环境和模型的资源目录。
- **验收与基准**：详见 [docs/voice-benchmark.md](docs/voice-benchmark.md) 与 [docs/voice-acceptance.md](docs/voice-acceptance.md)。

## 许可证

DeskPilot 采用[自定义源码可用许可证](LICENSE)（`LicenseRef-DeskPilot-1.0`）。本许可保留 [MITNC-1.1](https://github.com/the-shop/mitnc/blob/v1.1/LICENSE) 的通用限制，并在第 2(f) 条加入源自 [MITNC-1.0](https://github.com/the-shop/mitnc/blob/v1.0/LICENSE) 的独立排除条款。

- **明确排除 Anthropic 及其关联方**。只要符合第 2(f) 条定义，即使没有触发通用限制，或已满足 30 天纠正条件，仍无法依据本许可获得授权。代表这些主体行事的人员和为其利益运行的系统也在相应范围内受限。
- **独立用户仍可选用 Claude 等工具**。第 2(d) 条允许符合条件的用户为自己的目的使用第三方 AI 服务。服务商无权借此为自身留存项目内容，或用其训练、评测、蒸馏模型。

未被排除的使用者可按许可条款商用、修改和分发本项目。第三方代码、依赖和模型遵循各自的许可条款。
