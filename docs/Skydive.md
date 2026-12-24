# Skydive 与 DeskPilot 的对应关系

调查范围为 DSH 会话 session-c9a09d9d-b8c6-481c-a289-c8f02391ef06 的原始事件和本机 Windows 安装包 OpenAI.Codex 26.1215.5372.0。复核时两份文件的 SHA-256 均与原会话相同。未启动目标程序或读取账号数据。

| 问题 | 能确认的证据 | 对 DeskPilot 的影响 |
|---|---|---|
| 如何启动 | 事件 378 的 AppxManifest 第 118 至 127 行指向 ChatGPT.exe --open-skydive 与 Skydive.exe 的任务栏别名 | 本项目提供独立 stdio 入口，不依赖原程序 |
| 如何看到画面 | 事件 357 和 368 中主程序静态导入 D3D11、DXGI 和 Media Foundation。二次定向读取发现 ModelCaptureStream、GraphicsCapture、IDirect3D11CaptureFramePool 与 IDXGIOutputDuplication 类型名 | 采用本地 GDI 窗口采样并丢弃旧帧，模型每次只看一张 |
| 如何传送语音 | 主程序含 AudioCapturePackets、IAudioCaptureClient、MicrophoneClockWindows 和 MicrophoneDelivery，并导入 skydive_rtc_audio_ready、skydive_rtc_audio_v2。RTC 动态库内有 WebRTC 屏幕共享与帧调度相关字符串 | 本地 X-ASR 流式解码后给 Agent 返回文字，语音与画面独立采集 |
| 如何操作和接管 | 主程序导入 SendInput、RegisterHotKey、GetPhysicalCursorPos、GetAsyncKeyState，存在 PhysicalInputMonitorWindows、UserInputInterruption、DoubleEscape。事件 242 的[官方文档](https://learn.chatgpt.com/docs/features/skydive.md)描述鼠标或键盘接管和一秒内双 Esc 停止 | 本项目使用 SendInput，检测用户操作即暂停，首次 Esc 已暂停，F8 才重新授权 |
| 可确认到哪一步 | 主程序静态导入 93 个 DLL 的 2246 项，20 个 RTC 名称全部匹配 25 项导出。新增的 RTC 导入核查为 19 个 DLL 的 274 项 | 导入表、资源和字符串无法证明实际运行的捕获路径、语音转写位置、模型、服务协议、帧率或延迟 |

原会话中 JavaScript 静态分析超时，另有八个 ASAR 原生条目声明不匹配。这些信息没有用来推断 Skydive 的行为。

REA 证据标识

- 主程序导入表 ev_3af8770c640dc207c8b6fc51cfdc7b6a884cbb8664787332c6b172999d62d798
- RTC 导出表 ev_82f29f6ceb109dcea611651cb303c57f45bea34e787033b9c89f4a82b89f6962
- 本次 REA 6.9.0 检查 RTC 导入表 ev_f277de414a383b70cabdfca6d21a31bd61002b0a9121753c1b9b185f84cc0f71
- Skydive.exe SHA-256 ab09d43ff8fad9bbf51a88c15612a996553191fd45f7c7cdb2a9dd2d5501cb6b
- SkydiveRTC.dll SHA-256 253560043cc23a5ce73326c6af060e117e9caa5cbdb5cbf60ada4057870a1ba3

# 为什么选 X-ASR

[模型卡](https://huggingface.co/GilgameshWind/X-ASR-zh-en)标记 Apache-2.0，支持中英混说与真正的流式解码。[sherpa-onnx 集成说明](https://k2-fsa.github.io/sherpa/onnx/x-asr/index.html)提供 160 / 480 / 960 / 1920 ms 版本。160 ms 版本优先响应速度，480 ms 版本在发布方 WenetSpeech net 测试中错误率较低，两者分别是 9.45% 和 7.38%。这些数字来自原模型卡，无法直接预测本机 INT8 的短指令准确率。

以 Windows CPU 和随时停止为条件，本项目选用 160 ms 免标点 INT8 版。[Qwen3-ASR](https://huggingface.co/Qwen/Qwen3-ASR-0.6B)同样可用于中文，模型卡所列流式路径依赖 vLLM。[Fun-ASR-Nano](https://huggingface.co/FunAudioLLM/Fun-ASR-Nano-2512)覆盖中文方言、口音与热词，可作为复杂语音的候选。仅 X-ASR 在本机执行了识别测试。

模型包来自 [k2-fsa 官方发布页](https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models)，文件名 sherpa-onnx-x-asr-160ms-streaming-zipformer-transducer-zh-en-int8-2026-06-05.tar.bz2，134370008 字节。已核验 SHA-256 bdf2c0f2474d34bf479871b0f298c74a6f6bf15f24a492dc5401aa3041811915。

# 本机语音复测

微软中文合成语音，16 kHz 单声道有符号 16 位 PCM，按 40 ms 实时送入预先加载的识别器，CPU 两线程。以绝对样本值大于 300 的首尾位置估计起止。首次加载一次记录为 10162 ms。同一进程复用模型。

| 识别结果 | 自起声至首个非空文本 | 自语音结束至断句 | 提前命中停止词 |
|---|---:|---:|---:|
| 点击保存 | 667 ms | 1869 ms | — |
| 向下滚动 | 853 ms | 2062 ms | — |
| 停止 | 847 ms | 1630 ms | 349 ms |

首轮断句阈值 0.48 秒时第一句被截短。改为 0.96 秒后得到上表。实用模式遇到停止词立即停止，测量模式继续解码才记录整句。一次小样本只表明合成指令路径跑通，未测真人、真实麦克风、混合口音、噪声、扬声器回声或最终操作延迟。
