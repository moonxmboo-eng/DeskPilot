# DeskPilot 本地语音升级实施方案 · Implementation Plan

> **For agentic workers:** 交由 Antigravity 按任务顺序实施。有 Superpowers 时可用 `superpowers:executing-plans` 逐项执行。`- [ ]` 标记待完成项。本文自带设计、验收与文件清单，单独转交即可使用。

**Goal:** 在 Windows 的 DeskPilot.exe 里改善普通中文、英文和中英混说的听写与指令识别。开关麦克风时复用已加载的模型，随时能停止，经过同一套实测后再选默认模型。

**Architecture:** CPU 上的 X-ASR 负责实时字幕和急停，GPU 上的 Qwen3-ASR 对完整语音生成唯一终稿。0.6B 和 1.7B 均需实现并分别实测，同一时刻只加载一个 Qwen。播报可选，独立于识别。

**Tech Stack:** Windows x64、Rust Win32、Python、sherpa-onnx、WASAPI、soxr、Silero VAD、CAM++、Qwen 官方 qwen-asr、PyTorch CUDA，可选 Windows SAPI。

**Spec:** 本文第 1–5 节。项目根目录 `<repo>`，基线为 `master@bc94948`。文档日期 2026-12-22。所有任务、配置和性能目标均待实施与验证。

## Global Constraints

- **用户手动下载两套 Qwen 权重及配套文件。** 只从下述本地目录加载，不自动下载、覆盖、转格式或把目录上传。缺件时列出精确文件名。首轮只测官方原版，不混入社区量化结果。
- **常驻属于 DeskPilot 生命周期。** GUI 启动后异步预热，默认不开麦。关麦立即释放录音设备，清掉本轮音频和未提交结果，模型保留到显式切换、卸载、故障或程序退出。禁止闲置超时卸载、开机自启、额外网络服务。
- 现有 F9、双击 Esc、停止按钮和原有授权规则保留。诊断和回放只接收记录器，绝不能调用真实桌面动作、向 Agent 发指令或消费线上会话。真人录音与实机交互均由用户主动开启。
- 音频、声纹和识别上下文留在本机。只允许通过现有提交入口传递经验证的最终文字。无云端 ASR/TTS，无额外截图、剪贴板读取、浏览器历史、账号或凭据访问。禁写原始转写和 PCM 到常规日志。
- 保留现有 `.venv`、`agent_bridge.json`、`config.json`、模型、声纹、用户作品及既有修改。遵循当前 AGENTS 规则。安装大型依赖、持续负载、删除或批量移动文件按用户授权执行。不可为腾资源关闭虚拟机、Basalt、DSH 或其他工作负载。
- 主交付是语音识别。第 9 节播报为独立可选项，默认关闭。用户目前仅询问可行性，未要求下载 TTS 模型、克隆音色或启用自动朗读。

## Review Focus

1. 低音量起声、英文首辅音与 44.1/48 kHz 切换不会截掉开头、重复拼帧或让前一句尾音串入下一句。
2. 开关麦连点、退出和旧进程迟到的事件不会释放新进程，也不会让已取消的指令执行。
3. GPU 忙、缺文件或显存不足时，用户看到实际状态，急停仍工作，未确认的文字绝不自动执行。
4. 有人说“不要停”“停止监听后继续”或说话人不明时，错误预览、短音和迟到终稿不能触发危险操作。
5. 有扬声器回声、音频设备断开或用户在播报中急停时，系统不会把自己说的话再交给 Agent。

---

## 1. 交付范围与已知证据

### 1.1 给实施者的第一条指令

先核对当前 Git 状态和实际运行入口，建立离线回放与资源监测，再动前端、识别和生命周期。两套模型必须用同一个后端、同一批有标注的样本、同样的参数分别跑。最终交付可回滚的 Windows 构建、两份实测记录、一张对比表和结论。凡未实测的指标写“未测”及原因。不得用公开榜单或演示样本代替本机结论。

| 本次核对的位置 | 观察 | 应解决的问题 |
|---|---|---|
| `rust/src/voice.rs` 的 `start/stop` | 启动 Python 时 stdin 为空，关麦直接终止 Job 和子进程。25 次成功启动日志中 21 次间隔约 3 秒，4 次约 2 秒 | 支持双向控制，服务生命周期和设备生命周期分开。日志时间精度为秒，不含完整的点击到录音延迟 |
| `asr.py:21–50` | X-ASR 160 ms INT8、CPU 4 线程、贪心解码。有文字时断句规则为 0.85 秒，另有 18 秒规则。重采样为逐块线性插值 | 流式预览与整句断句分开。原 48→16 kHz 路径中，12 kHz 测试音混叠到 4 kHz，需抗混叠 |
| `voice_worker.py:199–280` | 静音门限把弱音换成零。预卷只进入声纹缓存。部分短句额外等待 0.50 秒。队列满会静默丢块 | 低音量合成“点击保存”在约 600 ms 处已有降噪输出，至约 960 ms 才打开门限。360 ms 是该样本的信号间隔，不能推成真人固定损失。旧项目还记录过简单缩短断句造成截断 |
| `asr.py:144–258`、`enroll_voice.py`、`.voice.log` | X-ASR 阶段 117 个声纹判定中拦截 23 个，其中小于 1 秒为 16/48，至少 1 秒为 7/69。日志曾出现已转成 STOP 的文字被拦截 | 拦截率不能当作机主误拒率。区分识别错误、拒绝、没有出声和执行耗时。补齐中英文急停 |
| `rust/src/ui.rs:1076–1119`、`rust/src/codex_bridge.rs:1147–1231` | 临时文字只显示，终稿经 `submit`，其中部分指令能直接执行。进行中补充指令的 RPC 最长可等 6 秒 | 临时、拒绝、过期、失败的结果不进入提交入口。读线线程和本地急停不能等 RPC |
| `test_asr_stop.py`、`voice.py`、`agent_loop.py` | 测试仍导入现版未定义的 `is_stop_word`，多个入口共享 `engine()` 与 `Decoder.feed()` | 记录基线失败，补回兼容接口并回归。独立 MCP 和旧 Python 入口不得因 GUI 升级而常驻或自动开麦 |

观察基于本机代码、已有日志和小规模音频前处理实验。未读取机主声纹向量、未录制真人、未下载或运行 Qwen 权重。示例中的 Edge、Chrome、DeepSeek 仅是测试样本。禁止用固定错词替换表冒充通用识别提升。

### 1.2 下载分工

| 本地目录，相对项目根 | 文件数与大小 | 选择 |
|---|---|---|
| `models\Qwen3-ASR-0.6B\` | 8 个，1,880,560,703 字节 | [Hugging Face](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/tree/main) 或 [魔搭](https://modelscope.cn/models/Qwen/Qwen3-ASR-0.6B/files) |
| `models\Qwen3-ASR-1.7B\` | 10 个，4,703,055,333 字节 | [Hugging Face](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/tree/main) 或 [魔搭](https://modelscope.cn/models/Qwen/Qwen3-ASR-1.7B/files) |

Hugging Face 各页跳过 `.gitattributes` 和 `README.md`，其余全部保留。魔搭多出的 `configuration.json` 不在本方案加载清单中。两套模型分别建目录，目录内直接看见 `config.json`。禁用带 `(1)` 后缀、被保存为网页的 JSON、Git LFS 指针和未完成的临时下载。附录 A 给出逐文件链接与校验值。

使用 Silero VAD 时另需一个约 2.3 MB 的 [官方 v5.0 ONNX 文件](https://github.com/snakers4/silero-vad/raw/refs/tags/v5.0/files/silero_vad.onnx)，放在 `models\vad\silero_vad.onnx`。这是人声检测组件，独立于两套 Qwen。缺件可先完成离线整句测试。现有 X-ASR、GTCRN 和 CAM++ 继续复用。无需下载 Qwen 强制对齐模型。

## 2. 运行架构与边界

```text
DeskPilot.exe（Rust）
  ├─ VoiceController  持有语音 Job、代次、设备意图、事件校验与唯一提交权
  │    └─ voice_worker.py  常驻，CPU，stdin/stdout 双向 JSONL
  │          ├─ 采集线程 → 有界缓存 → 有状态重采样 → 连续的 16 kHz 原声
  │          ├─ X-ASR → 预览 / 急停 ──────────────────────→ Rust 优先通道
  │          ├─ Silero VAD → 按采样序号切出完整原声 → CAM++ 验证
  │          └─ qwen_worker.py  常驻，GPU，单独的解释器与子进程
  │                 └─ 整句终稿 → 合并声纹判定 → Rust 校验 → 现有 submit
  └─ 可选本地播报  只订阅允许播报的已完成事件，独立停止
```

### 2.1 进程归属与常驻

- Rust 在全局 UI 已初始化、主窗口可交互后后台预热。`VoiceController::prewarm()` 幂等。保留 `toggle()` 给麦克风按钮，新增 `set_listening(bool)`、`switch_model(profile)`、`unload()` 和 `shutdown()`，删除用同一个 `stop()` 表示关麦与退出的歧义。`bridge.stop()` 仍为停止 Agent。
- 现有 `.venv` 是 Python 3.14。将新版 CPU 音频环境和 GPU 环境隔离，例如 `.venv-voice\Scripts\python.exe` 与 `.venv-qwen-asr\Scripts\python.exe`，优先使用本机已有的 Python 3.12 x64。首轮先核实每个依赖的 Windows wheel。CPU 环境仅装音频及 ONNX 所需依赖。子进程不得继承 Agent API 密钥或为 CUDA 修改全局 PATH。
- 启动时先绑定 `ProcessJob` 并检查 `assign_child` 返回值，成功后才通过 stdin 发 `init`，Python 收到前不能加载模型、派生子进程或开麦。保留 `CREATE_NO_WINDOW`，禁止脱离 Job。绑定失败即终止自己的新子进程并显式报错。父进程异常退出应由 Job 清理包括 Python 启动器在内的整棵树。
- Rust 使用单一管理线程处理进程切换。每次创建 worker 分配新 `generation`，旧 reader 只可收尾自己的管道和进程。不能让旧 reader 的 EOF 直接 `take()` 新的全局 child/job。不要在 UI 锁内等待管道、推理或进程退出。
- 麦克风关闭时终止输入流、清缓存、重置解码器/VAD/重采样状态、取消尚未提交的轮次，保留权重和 CUDA 上下文。禁止后台继续录音、静音采样或以定时假推理维持常驻。已提交的 Agent 任务不会因单独关麦被停止。
- 切换 Qwen 时暂停接收新轮次，旧代作废，回收旧 GPU 子进程并核实显存回落后再加载另一套。CPU worker 和急停可保留。切换失败允许用户显式恢复原规格，禁止自动双开、静默改模型或循环重启。显式卸载后保持休眠直到用户重新加载。
- 退出菜单、`WM_CLOSE` 的已授权退出分支、`WM_ENDSESSION`、消息循环结束共用幂等退出逻辑。先阻断新提交、关麦和停止播报，发 `shutdown`，正常退出最多等 2 秒，超时只终止本语音 Job，核实所有子孙 PID 消失。不要改现有窗口关闭语义。

### 2.2 状态与控制协议

模型状态 `unloaded → loading → ready | degraded | error → unloading`，麦克风状态 `closed → opening → listening → closing → closed`，两者独立。 UI 同时显示模型规格、实际设备、是否可提交、麦克风状态。仅在设备成功打开且收到首个有效回调后显示“正在聆听”。预热不能抢占 Agent 工作状态。加载期间点击开麦记录最后一次意图，若用户取消则永不开麦。故障或设备重连后默认关麦，等待明确操作。

Rust 与 CPU worker 使用 UTF-8 无 BOM 的逐行 JSON。stdout 只走协议，stderr 独立排空并脱敏。控制消息和文字事件每行上限 64 KiB，严格校验版本、字段类型、ID、枚举、长度与单调顺序。超限行有界丢弃并报告，错误行不得进入提交。示例为不同阶段的消息节选。

```jsonl
{"v":2,"kind":"init","generation":3,"request_id":1,"profile":"qwen-0.6b","device":"cuda:0"}
{"v":2,"kind":"ready","generation":3,"request_id":1,"profile":"qwen-0.6b","device":"cuda:0","mic":"closed","load_count":1}
{"v":2,"kind":"listen","generation":3,"request_id":2,"session":8,"enabled":true}
{"v":2,"kind":"mic","generation":3,"request_id":2,"session":8,"state":"listening"}
{"v":2,"kind":"partial","generation":3,"session":8,"utt":12,"seq":1,"text":"切换到"}
{"v":2,"kind":"final","generation":3,"session":8,"utt":12,"seq":2,"text":"切换到编辑器","speaker":"pass","source":"qwen-0.6b"}
{"v":2,"kind":"stop","generation":3,"session":8,"utt":13,"seq":1,"text":"停"}
{"v":2,"kind":"listen","generation":3,"request_id":3,"session":8,"enabled":false}
{"v":2,"kind":"shutdown","generation":3,"request_id":4}
```

- 控制请求使用 `request_id` 匹配应答。每次开麦使用新的 `session`，每句一个 `utt`。`seq` 在句内递增。`stop` 优先处理并按句去重，不受普通事件排序队列阻塞。`cancelled`、`blocked`、`review`、`error` 均为不可提交结果，携带可枚举的 `reason`，如 `audio_gap`、`speaker_uncertain`、`gpu_oom`。
- Rust 在关麦请求发出时立即作废旧 session，随后才等设备关闭确认。未收到确认显示“关闭中”，超时终止该代以保证释放。急停先本地置暂停、释放修饰键、停止播报、使待执行票据失效，再异步发 Agent interrupt。保留监听时发 `reset_session` 分配新 session，清空旧缓存，等待确认后才接受新句子。
- 一句只有经 `generation/session/utt`、来源、声纹、授权和取消状态复核的一个 `final` 能交给 `submit`。所有异步边界和本地快捷动作执行前再次核对取消代次，避免旧线程把 `paused` 清回 false。`turn/steer` 超时或结果不确定时禁止自动重发相同语音指令。文本手输原行为单独回归。
- CPU 和 GPU 进程之间走私有 stdin/stdout。`transcribe` 含相同的三元 ID、`sample_rate=16000`、`n_samples`、受限 `context` 与单声道小端 float32 的 Base64 音频。单句 ≤18 秒，解码前整行 ≤2 MiB，验证总字节数、有限值与时长。回复只含匹配 ID、文字、耗时或错误码。禁止接收任意文件路径、URL、命令行和控制台输入作为音频。GPU 只处理一条，另可排队两条，超过则显示忙碌并取消新句，绝不阻塞录音和急停。

## 3. 音频、识别与安全策略

### 3.1 连续音频与断句

| 节点 | 初始设置 | 实现约束与对照 |
|---|---|---|
| 输入 | WASAPI 设备原生采样率，单声道 float32，建议 20 ms 回调 | 枚举设备并允许用户选择，使用主机 API 和设备标识，不写死索引 17。回调只复制及计时。队列容量按 500 ms 有界，记录溢出和设备错误，断档整句标为无效，不拼接残缺指令 |
| 重采样 | [soxr.ResampleStream](https://python-soxr.readthedocs.io/en/latest/soxr.html)，HQ，单声道输出 16 kHz | 每条活动流一个实例，持续保留滤波状态。输出按实际样本数累积，不能假设每次等长。报告滤波延迟。切换采样率重新创建，关麦丢弃尾巴 |
| 人声检测 | [Silero VAD v5](https://k2-fsa.github.io/sherpa/onnx/vad/silero-vad.html)，16 kHz，512 样本一窗，起始阈值 0.50，最短语音 96 ms | 原声环形缓冲至少 2 秒。按 VAD 起止样本坐标取前 384 ms、后 128 ms，包含边界且不重复。流式 X-ASR 接收连续音频，不再用音量判断替换为零。不要把 VAD 已有的 padding 重复累加 |
| 断句 | 初始静音 384 ms；疑似未说完延至 608 ms，完整短指令可试 288 ms | 这些是单次总静音预算。VAD 直接发整句给 Qwen，X-ASR 端点只用于预览重置。取消 GUI 链路里的固定 500 ms 短句拼接。以 288/384/480/608 ms 回放比较短停顿误切和连句误粘。不得依据字符数直接执行 |
| 长句 | 单次送入 Qwen 的音频含前后沿最多 18 秒 | 优先在自然停顿处分段。无停顿到上限时保留分段预览、提示用户分句，禁止把半句自动执行。12 秒声纹缓存不得裁掉送往 Qwen 的句首 |
| 降噪 | 原声为首个精识别基准，GTCRN 为独立对照 | 用相同时间窗比较原声、降噪、低信噪比。GTCRN 每次输出长度实测有 256/512/768 样本，按真实长度对齐，不能在空输出时回填原声再重复拼接。录入与校验声纹使用同一种前处理 |

以采样序号为音频时间线。若当前 VAD 封装仅在静音结束时返回片段，就以其已包含的最短静音为准，只补足剩余预算。调参时保留原声对照，尤其复测旧项目在 0.48 秒断句下发生的截断。激进配置若减少延迟却增加误执行，不得发布。

### 3.2 双模型分工与上下文

- X-ASR 继续使用现有 `models\sherpa-onnx-x-asr-160ms-streaming-zipformer-transducer-zh-en-int8-2026-06-05`。保留贪心解码作为基线。单独评估 `modified_beam_search` 与兼容的分词热词，必须实测首字、急停和 CPU 开销。不能在既有贪心模式下只加一个热词文件就宣称生效。
- Qwen 接收实际音频，默认 `language=None`，不强制中文，直接输出原语种文字。基准组不传上下文。实验组仅可使用经用户允许、从现有应用状态获得的程序名或用户维护的本地词表，最多 24 项、每项 32 字符、合计 256 字符。去除控制符、路径、URL、指令式文本和敏感值。默认禁用抓取整窗标题、文件名和历史对话。不得拿参考答案或测试清单作上下文。
- 名称只做候选引导。必须有新软件名、普通名词和相近音的负样本，测错误强行替换率。禁止把 “ID”“地址” 固定改成 Edge，禁止用通用大语言模型补写未听到的动作或删除否定词。
- 若两路在否定、动作、数字、目标等关键字段上发生冲突，或整句识别不可用、无语音却出文字、重复循环、超时截断，转为可编辑预览，禁止自动提交。不要把模型自报语言或单个 token 概率当作已校准置信度。保持已有高风险操作确认流程，不降低权限边界。

### 3.3 声纹与急停

1. 声纹验证只约束普通指令。机主锁配置启用时，模型或声纹缺失、音频过短、维度不符、提取出错一律显式标识，要求手动确认，不能静默关闭验证。原有短词白名单与峰值音量不能替代身份验证。默认保存原机主阈值，不因一次失败自动降低。
2. 短句、正常句使用相互独立的注册与验证样本，按 <0.6 秒、0.6–1.2 秒、>1.2 秒分组。机主样本测误拒，获准的非机主样本测误放。没有反例数据时不允许宣称声纹安全提升。保留原声纹和阈值文件，重录由用户明确触发并另存新版本。禁止在生产中自动学习未知说话人。
3. `asr.is_stop_word(text: str) -> bool` 统一处理空格、大小写与标点。明确孤立的“停、别动、停止、暂停、立刻停止、stop、OK stop、stop now”等优先走本地急停。兼容现有中英文测试及中文同义词。要求匹配完整命令，禁止无条件后缀命中“不要立刻停止”。单独验证“不要停、停止监听后继续、next stop、stopwatch、non-stop、取消下载”等近似语句。
4. 对独立短命令可在稳定预览或极短尾静音时触发，不等 Qwen、声纹或远端。短前缀与后续长句存在不可消除的歧义。对已触发的急停只允许暂停一次，丢弃同句后续终稿，禁止推测用户想恢复。记录漏停与误停，不承诺两者同时为零。任一已启用入口命中急停均取消播报和待发指令。
5. `rust/src/codex_bridge.rs` 当前 `stop` 可能等待最长 4 秒的 RPC。暂停输入和释放修饰键先同步完成，发起远端中断移至独立路径，绑定旧 turn ID。回调不能清除新 turn 的运行标记。原有实体快捷键在 GPU 忙、设备异常和语音进程死亡时始终可用。

## 4. GPU 部署与常驻预算

### 4.1 已确认和待验证项

本机检查为 RTX 5060 Laptop GPU，计算能力 12.0，驱动 621.47，独显总显存 8,151 MiB，当时可用 5,832 MiB。物理内存约 16 GB，检查时只剩约 0.5 GB，另有虚拟机运行。这些都是瞬时值。驱动显示的 CUDA 版本不能证明 PyTorch 已安装或 CUDA 算子可运行。现有 `.venv` 中未发现 PyTorch 或 CUDA 版 ONNX Runtime。

[官方 Qwen3-ASR](https://github.com/QwenLM/Qwen3-ASR) 提供 Transformers CUDA 整句推理。其官方流式示例走 vLLM，第一版无需该依赖。优先使用 Windows 原生 PyTorch CUDA，X-ASR、VAD、声纹继续用 CPU。官方 safetensors 不能直接交给 `sherpa_onnx.OfflineRecognizer.from_qwen3_asr`，后者需要不同的前端、编码器、解码器 ONNX 文件。不要混用模型格式。

| 规格 | 权重文件合计 | 以文件大小换算的量级 | 首轮策略 |
|---|---:|---:|---|
| 0.6B | 1,876,091,704 字节 | 约 1.75 GiB | 首先做加载、单句、连续短测。作为启动默认候选 |
| 1.7B | 4,698,521,512 字节 | 约 4.38 GiB | 上一套进程退出且内存回落后单独测。当前空闲显存扣除权重量级只余约 1.32 GiB，存在显存不足风险 |

以上没有计入运行时、缓存、激活和桌面占用，不等于显存峰值。运行时检查资源，避免在 0.5 GB 可用 RAM 状态下强行加载。大依赖安装前说明来源、版本、目标、预计大小、耗时和停止办法。授权不足时继续代码、离线回放及核验，不要悄悄安装 CPU 版代替 GPU 测试。

### 4.2 依赖与加载约定

- 首选 Python 3.12 x64。[PyTorch 官方安装选择器](https://pytorch.org/get-started/locally/) 选择 Windows + Pip + CUDA，选包含 Blackwell `sm_120` 支持且与驱动、Python 版本兼容的稳定 wheel。禁止照抄仅适用 Linux 的安装命令或为此升级驱动。先检查依赖解析，再将通过验证的 torch 版本、索引、wheel 校验值写入锁定清单。
- [qwen-asr 发行信息](https://pypi.org/project/qwen-asr/0.0.6/) 和 [官方依赖清单](https://github.com/QwenLM/Qwen3-ASR/blob/main/pyproject.toml) 对应候选 `qwen-asr==0.0.6`、`transformers==4.57.6`、`accelerate==1.12.0`。解析全部传递依赖，核对可用 Win64 wheel，运行 `pip check` 或等价工具。不要借用已有服务的环境。首版不依赖 FlashAttention、强制对齐器、WSL 或网络 API。
- GPU 子进程限定本地模型目录，设置进程级 `HF_HUB_OFFLINE=1`、`TRANSFORMERS_OFFLINE=1`。严格对照附录 A 验证文件、分片与索引。校验结果按版本和文件标识、大小、修改时间缓存，首次部署或变化时全量校验，禁止每次开麦读取数 GB 权重。禁止下载回退和执行模型目录中的代码。
- GPU 自检要记录 `torch.__version__`、`torch.version.cuda`、`torch.cuda.is_available()`、设备名、能力、`get_arch_list()`、`is_bf16_supported()`、`mem_get_info()`，执行小矩阵运算和同步，再做一次真正的 Qwen 转写。检查所有参数设备、显存增量、实际运行 PID 和输出。仅从任务管理器看到 GPU 占用不能判定模型已在 CUDA 推理。
- 下面为适配器核心契约，参照[模型卡](https://huggingface.co/Qwen/Qwen3-ASR-1.7B)与[推理实现](https://github.com/QwenLM/Qwen3-ASR/blob/main/qwen_asr/inference/qwen3_asr.py)。`local_dir` 必须是已校验的绝对本地目录。`wave16` 为单声道、有限值的 float32 数组。两套模型保持相同推理参数。

```python
model = Qwen3ASRModel.from_pretrained(
    str(local_dir), dtype=torch.bfloat16, device_map="cuda:0",
    max_inference_batch_size=1, max_new_tokens=128,
)
with torch.inference_mode():
    result = model.transcribe(
        audio=(wave16, 16000), language=None,
        context=context, return_time_stamps=False,
    )[0]
text = result.text.strip()
```

加载只执行一次，随后用非私人短样音预热，结果永不提交。首先用 BF16；若本机不支持，独立标记 FP16 对照并重测两套。测量时在 GPU 工作前后同步，记录分配、保留和系统剩余显存，生产循环不要每帧强制同步。若超时、推理报错或 OOM，取消本句并记录，禁止自动降档或重放。GPU 进程重启应经资源复核，最多一次，失败转为明确的“仅预览，可手动提交”。0.6B、1.7B 均有可见手动切换入口。

## 5. 配置与用户体验

建议以项目目录下 `voice_config.json` 存模型选择、设备和播报偏好，仓库提供 `voice_config.example.json`。解析前检查文件大小、版本和允许字段。值非法时显示具体字段，禁止回退到无声纹模式。保留已有偏好，写入使用原子替换。模型目录由 profile 白名单映射，不接受任意命令行或外部路径。示例是待实现的接口。

```json
{
  "schema": 1,
  "preload": true,
  "profile": "qwen-0.6b",
  "device": "cuda:0",
  "mic_on_start": false,
  "input_device": "wasapi-default",
  "vad": {"threshold": 0.50, "preroll_ms": 384, "silence_ms": 384, "tail_ms": 128},
  "asr_denoise": false,
  "speaker_policy": "preserve_owner_lock",
  "context_mode": "off",
  "log_text": false,
  "tts": {"enabled": false, "backend": "sapi", "mode": "on_demand"}
}
```

支持 `qwen-0.6b`、`qwen-1.7b`。保留现有识别链路作为独立回滚版本，不静默启用。`preload` 决定首次加载时间，关闭预热时改为首次手动启用后常驻。`mic_on_start` 首版固定为 false。临时文字与待确认文字要有明确视觉差异。界面可见“正在加载 / GPU 就绪·麦克风关闭 / 正在聆听 / 正在识别 / 声纹未通过 / 请确认 / 设备断开 / 仅预览”。同时显示当前模型、实际设备、切换、重试和释放模型按钮。

默认诊断仅记匿名 ID、阶段时间、音频时长、队列峰值、丢帧、失败类别、资源与计数，禁止沿用 `raw=...`。不要把原始语音文本写入新建日志。核对现有 Bridge 对用户提交文字的日志路径，标识语音来源并对语音请求隐去原文，不改手动输入协议。原日志保留，禁止为本次改造擅自删除。

## 6. 按依赖顺序实施

以下路径均相对于项目根。新增文件、测试名称和命令是实施契约，当前尚未创建。每项先提交一个能复现问题的测试用例到工作区，运行并记录失败原因；完成实现后重跑同一命令至通过。每项保留独立可复核的差异，授权提交时仅包含所列相关文件。不要执行全仓格式化、`git add .`、重置或清理用户文件。

### 任务 1 · 建立无副作用基线和离线样本入口

**文件** 新增 `tools/voice_bench.py`、`tools/voice_manifest.py`、`tests/voice/test_bench.py`、`tests/voice/test_manifest.py`、`docs/voice-benchmark.md`。扩充 `.gitignore`，仅忽略新虚拟环境、语音本地配置、授权录音目录和原始测试数据。旧的 `models/` 已忽略。

**接口** `verify_model(root: Path, profile: str) -> list[str]` 返回全部缺失、大小、校验或索引错误。`run_case(case, pipeline, sink) -> CaseResult` 仅接收离线样本和记录器。CLI 提供 `verify`、`replay`、`compare`，任何命令都不建立真实 Agent 连接。

- [ ] 先测 `test_missing_second_shard`、`test_wrong_config_same_filename`、`test_lfs_pointer`、`test_replay_never_opens_mic_or_submit`。预期缺少实现时失败。小型单测用临时测试清单，禁止构造伪造的真实权重。
- [ ] 按附录 A 生成版本化校验清单。解析 1.7B 的 `weight_map`，其值集合必须恰为两片文件名，不接受绝对路径或上级目录。拒绝重名后缀和越界路径，不移动下载文件。
- [ ] 把旧版 X-ASR 直接识别、旧版完整前处理与新前处理分开记录。用 `save.pcm`、`scroll.pcm`、`stop.pcm` 和自带中英文 WAV 验证回放，记录旧代码无法通过的用例。基线不开放桌面输入。
- [ ] 运行 `.\.venv\Scripts\python.exe -B -m unittest discover -s tests\voice -p "test_b*.py" -v` 和相同命令的 `test_manifest.py`，预期无真实设备调用，缺文件可读、退出码非零，完整校验退出码为零。

### 任务 2 · 修复音频完整性与断句

**文件** 新增 `voice_audio.py`、`tests/voice/test_audio.py`、`requirements-voice.txt`。修改 `asr.py`、`voice_worker.py`、`enroll_voice.py`。旧版 `voice.py`、`agent_loop.py` 的公开签名保持不变。

**接口** `AudioFrontEnd.push(block, rate, sample_index) -> list[AudioEvent]` 产生连续 `frame`、带起止采样序号的 `utterance` 或 `gap`。`reset()` 清状态。`resample_to_16k` 的整段版本用于录入与回放，流式版本在录音线程之外运行。

- [ ] 先测 `test_48k_alias`、`test_chunk_boundaries`、`test_quiet_onset`、`test_preroll_once`、`test_gap_blocks_final`、`test_stop_then_reopen_clean`，用旧实现验证 12 kHz 混叠、弱音被置零及断档问题。
- [ ] 按第 3 节实现连续音频、VAD、预卷和单一断句。用固定种子覆盖 16/44.1/48 kHz、随机分块、安静背景、自然停顿、低音量与 GTCRN 可变输出。保存用于声纹的单独视图，不从限长声纹缓冲重建整句。
- [ ] 用 CPU 音频环境运行 `python -B -m unittest discover -s tests\voice -p "test_audio.py" -v`。同样长度的连续输入与分块输入统一 flush 后长度一致或差 ≤1 个样本。去除边缘瞬态后，48 kHz 输入的 12 kHz 混叠幅度相对同幅 1 kHz 通带至少压低 40 dB。弱音首部与原声对应，边界不重复。

### 任务 3 · 急停、声纹与旧入口兼容

**文件** 修改 `asr.py`、`voice_worker.py`、`test_asr_stop.py`，新增 `voice_policy.py`、`tests/voice/test_policy.py`。兼容回归 `test_voice.py`。

**接口** `is_stop_word(text: str) -> bool`、`verify_speaker(audio16, policy) -> SpeakerDecision`、`decide(utterance, speaker, result) -> Decision`。结果只有 `stop / final / review / blocked / cancelled`。`Decoder.feed` 保持原有事件字段。

- [ ] 从 `.\.venv\Scripts\python.exe -B -m unittest test_asr_stop -v` 开始，记录缺失接口。新增 `test_stop_once_until_endpoint`、`test_negated_stop`、`test_missing_owner_lock`、`test_no_fastpath_for_weak_speaker`。保留原有正反例，不能删失败断言。
- [ ] 将中英文停止词归一、去重和终点前抑制逻辑集中到一处。测试部分结果“停”随后增长为完整长句时不会把该轮再次提交。机主锁已启用但提取失败时禁止普通自动提交。
- [ ] 重跑急停及 `test_policy.py`。资源允许时用原环境跑 `.\.venv\Scripts\python.exe -B -m unittest test_voice -v`，确认模拟 MCP 回放、旧帧失效与急停仍正确。该测试真实加载 X-ASR，不能算作无模型单测。

### 任务 4 · 实现独立 Qwen GPU 引擎

**文件** 新增 `qwen_worker.py`、`voice_qwen_client.py`、`requirements-qwen-asr.txt`、`tests/voice/test_qwen_protocol.py`。修改 `voice_worker.py` 和 `tools/voice_bench.py`。

**接口** `QwenClient.start(profile)`、`transcribe(key, audio16, context)`、`cancel(key)`、`shutdown()`。`key=(generation, session, utt)`。CPU worker 是唯一的录音所有者。GPU 进程不导入麦克风、桌面操作或 Agent 模块。

- [ ] 红测 `test_no_download`、`test_wrong_generation`、`test_invalid_pcm`、`test_oom_no_silent_fallback`、`test_busy_does_not_delay_stop`。协议测试可模拟错误；模型成绩必须用真实推理。
- [ ] 加入 `--probe`、`--profile` 和单实例协议。预热后报告型号、真实设备、精度、进程号、加载次数及耗时。输入为空、越界或含非有限值时拒绝推理。异常、超时、管道 EOF 必须唤醒所有等待者并回收资源。硬超时初值 8 秒，取消后结果立即失效，不能用超时无限重试。
- [ ] 先跑 `test_qwen_protocol.py`。依赖及资源就绪后，分别对两套执行第 7 节的真机探测和短测，每次退出后核实释放。未通过 GPU 验证的规格不得标为 CUDA 可用。

### 任务 5 · 接通 Rust 常驻、UI 与唯一提交

**文件** 修改 `rust/src/voice.rs`、`rust/src/ui.rs`、`rust/src/codex_bridge.rs`、`rust/src/main.rs`、`voice_worker.py`。复用 `rust/src/win32.rs` 的 ProcessJob。新增 `voice_config.example.json`、`tests/voice/test_lifecycle.py`，Rust 测试置于相应模块的 `#[cfg(test)]` 中。

**接口** 按第 2 节实现 `VoiceController`。新增带来源与取消票据的语音提交入口 `submit_voice`，复用原 `submit` 的路由逻辑，手动输入不依赖语音状态。测试模式只注入本地记录器，默认生产构建不能从不可信消息切换到模拟授权。

- [ ] 先测 `voice_old_eof_cannot_kill_new_worker`、`voice_late_final_after_mute`、`voice_duplicate_final`、`voice_stop_during_steer`、`voice_stop_during_local_dispatch`、`voice_no_mic_on_prewarm`。覆盖 Job 分配失败、快速切换与退出中途。
- [ ] 用 `Stdio::piped()` 替换空 stdin，独立读写管道。UI 按钮只发切换意图；预热、切换、停止、退出、崩溃恢复按第 2 节实现。对没有事件 ID 的旧进程明确提示版本不兼容。只有诊断模式可以绕过提交，不能绕过授权。
- [ ] 运行 `cargo test --manifest-path rust\Cargo.toml --bin deskpilot voice_` 和 `test_lifecycle.py`。再跑 `cargo test --manifest-path rust\Cargo.toml --bin deskpilot`。正常入口按第 8 节做可见状态和所有权检查，验证手动输入、正常中途补充、普通关闭与急停不回归。

### 任务 6 · 两套模型实测、决策和可回滚交付

**文件** 完成 `tools/voice_bench.py`、`docs/voice-benchmark.md`、`docs/voice-acceptance.md` 和 `README.md` 的 GUI 语音章节，补充 `tests/voice/test_metrics.py`。原始私有结果放在已忽略的 `.voice-eval\`，仅将匿名汇总写入文档。

- [ ] 先测 `test_cer_insert_delete`、`test_mixed_units`、`test_failures_in_denominator`、`test_unpaired_cases_rejected`。同一 case 必须有一致音频哈希和标注；失败、空白、超时不能从分母消失。
- [ ] 执行第 7 节，再核对第 8 节所有硬门槛。两套比较报告同时列错误样本类别、速度、常驻稳定性、GPU 证据与资源峰值。未达标项分别归因到前处理、识别、声纹、提交或外部 Agent，不用一个总分掩盖失败。
- [ ] 在 `docs/voice-acceptance.md` 中附上可复现命令、实际目录、回滚验证、未测项、建议默认配置与另一套的切换方式。记录旧版与新版二进制 SHA-256、模型版本、运行库和最后的 Git 差异。仅交付审阅通过的改动。

## 7. 两套模型的公平实测

### 7.1 样本、真值与测试顺序

**测试分三层。** 第一层只把同一完整 WAV 喂给各个识别器，隔离模型能力。第二层按真实节拍回放连续流，包含重采样、VAD、预卷、声纹、排队和 Rust 事件传递。第三层由用户授权后通过正常麦克风入口做真人验收，输出到诊断记录器。标明哪些是真人、公开样音、合成或人工扰动。未取得真人授权时照常完成前两层，单列未覆盖的机主效果。

建议准备 120 条有参考文本的独立样本，按组去重。先用另外的调试集选参数，冻结后跑盲测，禁止按测试结果逐项加热词。真人样本要在本地授权后一次采集、两套复用，不能让人对两台模型分开重复朗读来计算差异。

| 样本组 | 建议数量 | 覆盖内容 |
|---|---:|---|
| 普通中文 | 24 | 日常自然句、同音词、否定、语速变化、短暂停顿，不限于桌面命令 |
| 纯英文 | 20 | 短词、完整指令、自然句、字母缩写、不同口音 |
| 中英混说 | 24 | 句首、句中、句尾切换。包含 Edge、Chrome、DeepSeek、Blender、Git、项目名和至少一半未给过提示的名称 |
| 短句与急停 | 16 | 一至四字、单个词、抢话、重复停止、英文 stop、相近音和包含 stop 的普通句 |
| 长句和关键字段 | 16 | 多步骤、数字、小数、版本、单位、日期、方位、否定、纠正前半句、18 秒边界 |
| 负样本 | 20 | 无声、键盘、风扇、背景电视、旁人、有授权的扬声器回放、近似命令、系统播报 |

为相同录音额外生成低音量、远场或加噪副本，保存增益、噪声来源、信噪比和随机种子。可先试 -12 dB、-24 dB 与 20/10 dB SNR。不可把副本算作更多独立说话人。测试清单字段至少含 `case_id, sha256, wav, sample_rate, group, source, ref_text, expected_intent, slots, must_stop, must_submit, onset_sample, offset_sample, speaker_class`。标注关键动词、否定、数字、目标名称和边界。未标注不能报告准确率。

| 轮次 | 固定条件 | 唯一变化和目标 |
|---|---|---|
| B0 | 同一 WAV，旧参数 | 旧版 X-ASR 直接解码和旧版完整链路分别留基线 |
| B1 | X-ASR、同一设备和样音 | 只换重采样、预卷和 VAD，逐项揭示收益或退化 |
| Q0 / Q1 | 同样切好的原声、BF16、单批、无上下文 | 0.6B / 1.7B 整句识别，隔离模型差异 |
| P0 / P1 | 同样连续音频、同一 VAD 与声纹策略、同一预览模型 | 两套端到端效果、排队与急停 |
| D / C | 各自固定前面条件 | 分别单独开 GTCRN、单独加许可上下文，再测二者组合；记录 C 组错误引导 |
| S | 最终候选配置 | 关麦驻留、快速切换、冷启动、故障恢复、资源压力与用户批准的真人验收 |

先短测每套 6 条，含中文、英语、混合、短词、急停和静音。通过后每套跑同一完整集。先 0.6B 再 1.7B，性能复测换序；每轮先退出前一规格，确认无残留再开始。每套至少 3 次独立进程加载计启动时间，区分系统文件缓存已热与真正冷启动。预热 2 次不计入稳态。重复集用同一随机顺序，至少 3 轮计时，报告样本数和中位数。资源紧张时停止扩测并给出已有结果。

### 7.2 未来实现必须提供的命令

以下命令为 Antigravity 编写工具后的调用规范。项目根目录下执行。`verify` 只查本地文件，`--probe` 加载一套并在跑完后退出，`replay` 只走记录器。每个命令失败应停止该阶段，不能把上一条失败后的输出混入下一组。路径含空格时仍按参数数组传递。

```powershell
Set-Location -LiteralPath '<repo>'
$voicePy = '.\.venv-voice\Scripts\python.exe'
$qwenPy = '.\.venv-qwen-asr\Scripts\python.exe'
& $voicePy -B .\tools\voice_bench.py verify --profiles all
& $qwenPy -B .\qwen_worker.py --probe --profile qwen-0.6b
& $qwenPy -B .\qwen_worker.py --probe --profile qwen-1.7b
& $voicePy -B .\tools\voice_bench.py replay --manifest .\.voice-eval\cases.jsonl --matrix smoke --sink recorder
& $voicePy -B .\tools\voice_bench.py replay --manifest .\.voice-eval\cases.jsonl --matrix paired --sink recorder
& $voicePy -B .\tools\voice_bench.py compare --input .\.voice-eval\runs --report .\.voice-eval\summary.md
```

`paired` 运行 B0/B1/Q0/Q1/P0/P1 和 D/C 对照。S 组由 `docs/voice-acceptance.md` 单列操作与资源预算。每次 run 的输出写独立子目录，以实验 ID、Git 版本、依赖锁哈希、模型哈希、输入清单哈希、配置哈希和时钟来源区分。`compare` 不混用未配对或不同设备精度的记录。通过原始数据复算一组 CER、一组 WER 和一个 P95 确认实现。

### 7.3 指标与建议目标

- 中文 CER 按字符、英文 WER 按词、中英混合 MER 按汉字及英文单词计算编辑距离总和除以参考单位总数。统一 Unicode NFKC、英文大小写和非语义标点。保留原始文本的严格比较。数字、小数点、否定、文件扩展名另做精确命中，不靠归一化隐藏错误。分别汇总短词、未见专名与普通句。负样本单独统计每分钟误触发，不进入空分母。
- 分开报告原始转写、动作与目标均正确的指令率、最终可用率、机主误拒、非机主误放、急停召回与误停、重复提交、截断、误分段和无声幻觉。已拒绝的正确文字要同时记作识别成功与未提交，不能算模型错词。失败、超时、OOM、丢帧均计数。
- 统一单调时钟。跨进程优先在同一观察端取起止点，或先校准时间基准。离线跑满速只算推理耗时和 RTF；按真实节拍回放才算起声到首字、尾音到断句、尾音到 Rust 收到终稿、尾音到实际提交、急停到本地暂停。另记远端中断确认与 Agent 首次响应，不能混入 ASR。实时测试用人工标注的音频边界，不能拿 VAD 结束时刻当实际尾音。
- `RTF = 整句推理墙钟秒数 / 音频秒数`。短句另报绝对毫秒数。CPU 与 GPU 资源采样建议 200 ms 一次，合计整个语音进程树，记录 CPU、私有内存、工作集、CUDA 已分配与保留峰值、显存余量、温度、频率、峰值队列、音频断档和加载次数。WDDM 进程显存不可用时注明来源和缺失。系统显存差值不能单独归因给模型。

| 项目 | 建议工程目标，均待验证 | 判读 |
|---|---|---|
| 已预热开麦至有效音频 | P50 ≤100 ms，P95 ≤200 ms | 与加载时间分开 |
| 起声至首次有意义的字幕 | P50 ≤400 ms，P95 ≤700 ms | 排除空串和状态提示 |
| 说完至可提交，短句 ≤2 秒 | P50 ≤600 ms，P95 ≤1,000 ms | 声纹通过且含 IPC 和排队 |
| 说完至可提交，2–8 秒句子 | P50 ≤1,000 ms，P95 ≤1,500 ms | 更长句另报 |
| 独立急停词尾音至本地暂停 | P50 ≤300 ms，P95 ≤500 ms | 同时报告漏停数、带长句前缀的误停数 |
| 常驻开关 | 连续 20 次开关，模型每代只加载一次；关麦后回调数不再增长 | 核对模型实例、CPU/GPU PID、权重打开次数、麦克风句柄与内存趋势 |
| 数据质量 | 相比旧版分别给 CER、WER、MER、关键字段与最终可用率的绝对变化 | 不预设一定提升。按样本报告两套各自胜、负、平和明显退化案例 |

**选型规则。** 先排除违反第 8 节安全或生命周期硬门槛的版本。在同样可用的条件下优先满足延迟与资源预算，再比较中文、英文、混说及指令正确率。若 1.7B 的混说 MER 相对下降至少 10% 或指令完全正确率提升至少 3 个百分点，且中文和英文错误率各未恶化超过 1 个百分点、P95 达标、无 OOM，则推荐 1.7B。其余优先评估 0.6B。相对变化遇到零基线改报绝对差；样本太少或两套均未达标须明确披露，保留双档手动选择。以上是建议决策阈值，不是用户已经给出的硬性指标。

## 8. 出厂验收、回滚与报告

### 8.1 不通过就不能自动执行的硬门槛

| 测试 | 观察方法 | 通过条件 |
|---|---|---|
| 启动和关麦 | 从打包目录启动真实 `DeskPilot.exe`，在诊断模式核对设备、回调计数与状态 | 启动预热不开麦。关麦释放设备且不再读取数据，单独开关不重载权重。休眠唤醒不自行开麦 |
| 会话边界 | 在 Qwen 返回前关麦、切换、急停、退出，注入旧 reader EOF、重排和重复事件 | 旧结果提交 0 次，正常句最多 1 次。急停后旧任务不会恢复输入。仍保留已有控制权限和手动输入 |
| 拒绝与错误 | 设备消失、音频缺帧、锁不可用、非机主、GPU 超时、OOM、损坏分片、离线缺文件 | 显示可操作的具体原因，普通指令未经许可执行 0 次。无静默联网、无死循环重试、无自动切换规格 |
| 进程与 GPU | 记录整棵进程树及创建时间。模拟子进程崩溃、关闭 GUI 和父进程异常终止 | 没有遗留语音 worker、播报线程和新增监听端口，GPU 进程退出。显存全机变化需结合其他应用说明 |
| 持续与布局 | 授权后先试 60 秒，观察无积压后每规格再试 10 分钟。在 100% / 150% 缩放检查状态、长文本和按钮 | 无持续增长的队列、权重重载、音频断档或阻塞 UI。资源超过用户预算、异常温升、明显换页或用户要求停止就结束并记录 |
| 回归与隐私 | 对照原 MCP、快捷键、文本提交流程，检查新增文件和日志字段 | 未新增外部上传、音频明文、原始声纹、逐字转写、热词文本或进程命令行敏感内容。既有用户文件未变 |

### 8.2 打包与恢复

1. 记录原 EXE、Python 文件、环境和模型清单的绝对路径、修改时间及哈希。`cargo build --manifest-path rust\Cargo.toml --release --bin deskpilot` 仅在构建获准后执行。新构建放在独立验收目录，保留旧版原位。`app_dir()` 由 EXE 所在目录决定，必须同时确认 worker、配置及模型资源解析，禁止只运行 `rust\target\release` 里的裸 EXE 就宣称成功。
2. 验收目录通过受控的相对资源布局或明确记录的本地资源根引用已有模型，不复制两套大文件，不依赖当前工作目录。若使用外部资源根，必须限定只读模型清单，不能让其替换可执行文件、脚本或网络端点。不要把新 worker 与旧 EXE 混装。
3. 使用测试记录器验证 GUI→CPU→GPU→Rust 往返，包含中文、英文、混合、关麦、急停、切换、退出。真实桌面与真人录音另需用户授权。旧版回滚先退出试验版并核实无残留，再从原目录启动旧版。不得通过删除用户文件或 Git 重置实现。
4. 交付表格至少列 `B0 / B1 / Q0 / Q1 / P0 / P1`、实际 GPU/CPU、精度、样本数、CER/WER/MER、指令正确率、急停召回、P50/P95、RTF、RAM/显存峰值、冷启动、开关耗时、加载次数、错误数及未测原因。附匿名失败案例、版本、重现步骤与回滚验证。安全门槛未过时只交付诊断版，明确缺口。

## 9. 可选语音合成的可行性与实施界限

**建议先做用户点击朗读，自动播报留到回声和打断测试通过后。** 本机 SAPI 已枚举中文 Huihui、英文 David/Zira。使用 `SAPI.SpMemoryStream` 单次生成中文 85,440 字节、英文 78,880 字节，分别约 32 / 12 ms。它证明本机能合成到内存，不代表出声延迟、音质、双讲或回声消除已经验证。

| 选项 | 用途 | 边界 |
|---|---|---|
| [Windows 本地语音](https://learn.microsoft.com/en-us/dotnet/api/system.speech.synthesis.speechsynthesizer) | 首选，现成中文和英文音色，系统 CPU 合成，可离线 | 先听测读音、数字和中英混读，支持切分语言片段。现有 `DeskPilotSpeech.cs` 只生成固定测试样音 |
| [sherpa-onnx Kokoro 中英版](https://k2-fsa.github.io/sherpa/onnx/tts/pretrained_models/kokoro.html) | 如果系统音色不满足要求，另评估 CPU 神经合成 | 需新模型、词典和音色许可核查。与 ASR 分开授权、安装和验收 |
| 双工语音助手 | 可边播边说，打断回答 | 必须能取得实际播放参考、完成时延对齐和回声消除，在扬声器及耳机上验证。现有 GTCRN 降噪不能替代回声消除 |

若用户确认加入播报，再按下列独立任务执行。

- [ ] 在 `rust/src/tts.rs` 新增独立播放队列与 `speak(turn_id, text) / cancel() / shutdown()`。修改 `rust/src/main.rs`、`ui.rs`、`codex_bridge.rs`。只订阅绑定到真实 turn、明确成功完成并允许朗读的最终回复。不要监听全部 `Bubble` 或用 `kind=done` 代替成功状态。默认只播固定短反馈，完整回答由用户主动点读，过滤代码、密钥、路径和敏感值。禁止执行 SSML 或拼接 shell 命令。
- [ ] 首版扬声器采用半双工。用户主动朗读前明确提示语音输入会暂停，停止采集、取消未交付旧句，播完清理回声尾部。仅当播放前已在聆听且期间没有关麦、切换、断连或急停时，才恢复同一用户意图。半双工时不能承诺语音打断，F9、双击 Esc、停止按钮和“停止朗读”始终可用。若用户要求持续语音急停，聆听期间禁用半双工播报。
- [ ] 增加 `tts_no_self_submit`、`tts_cancel_mid_sentence`、`tts_no_reopen_after_mute`、`tts_no_private_output`。有授权后播放并听检中英文各 5 句、混读 5 句，连续 20 次播报必须无自触发。记录音频首响与取消至静音延迟、误识别、播放错误和回声样本的时间点。播报失败不得影响文字回复或关闭 ASR。

## 附录 A · 手动下载与校验清单

每个文件名都链接到固定版本的 Hugging Face 下载地址。大小使用字节。表中 SHA-256 取自同名 Qwen 魔搭仓库元数据，已与 Hugging Face 逐项核对文件名和大小，三份权重另逐项核对了 Hugging Face 的 LFS SHA-256。这里校验的是发布方元数据，用户下载到磁盘的内容仍需实施者复核。小文件与权重应来自同一版本，版本更新须重新核对清单。

### Qwen3-ASR-0.6B · 8 个文件

目标目录 `<repo>\models\Qwen3-ASR-0.6B\`

[固定版本 5eb144179a02acc5e5ba31e748d22b0cf3e303b0](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/tree/5eb144179a02acc5e5ba31e748d22b0cf3e303b0) · [Hugging Face 元数据](https://huggingface.co/api/models/Qwen/Qwen3-ASR-0.6B?blobs=true) · [魔搭元数据](https://modelscope.cn/api/v1/models/Qwen/Qwen3-ASR-0.6B/repo/files?Revision=master&Recursive=true)

| 文件名 | 字节 | SHA-256 |
|---|---:|---|
| [chat_template.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/chat_template.json?download=true) | 1161 | `75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff` |
| [config.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/config.json?download=true) | 6193 | `76d3ae4601ce939830b2517f4a6cadb86cc51316c3900af6b020b051c21a478c` |
| [generation_config.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/generation_config.json?download=true) | 142 | `1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c` |
| [merges.txt](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/merges.txt?download=true) | 1671853 | `8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5` |
| [model.safetensors](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/model.safetensors?download=true) | 1876091704 | `79d6cbd4c98c7bbffe9db2edac07f56cd6637d0d5944b27f6c2b8353840323ea` |
| [preprocessor_config.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/preprocessor_config.json?download=true) | 330 | `45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d` |
| [tokenizer_config.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/tokenizer_config.json?download=true) | 12487 | `4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c` |
| [vocab.json](https://huggingface.co/Qwen/Qwen3-ASR-0.6B/resolve/5eb144179a02acc5e5ba31e748d22b0cf3e303b0/vocab.json?download=true) | 2776833 | `ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910` |

### Qwen3-ASR-1.7B · 10 个文件

目标目录 `<repo>\models\Qwen3-ASR-1.7B\`

[固定版本 7278e1e70fe206f11671096ffdd38061171dd6e5](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/tree/7278e1e70fe206f11671096ffdd38061171dd6e5) · [Hugging Face 元数据](https://huggingface.co/api/models/Qwen/Qwen3-ASR-1.7B?blobs=true) · [魔搭元数据](https://modelscope.cn/api/v1/models/Qwen/Qwen3-ASR-1.7B/repo/files?Revision=master&Recursive=true)

| 文件名 | 字节 | SHA-256 |
|---|---:|---|
| [chat_template.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/chat_template.json?download=true) | 1161 | `75a8cfca24f00de72d796fbfed6858fc9614ef3dabd8696684cc3bc03a9c58ff` |
| [config.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/config.json?download=true) | 6194 | `2e74a751548b8ad7d7526d29365ad8144c345d8b412b1152d25dc6698452712f` |
| [generation_config.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/generation_config.json?download=true) | 142 | `1da527824d81e07118facff437e03f2e24a23311e3bdeb2368973fe77e5f275c` |
| [merges.txt](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/merges.txt?download=true) | 1671853 | `8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5` |
| [model-00001-of-00002.safetensors](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/model-00001-of-00002.safetensors?download=true) | 4220320824 | `a4cd1f1a04d90b757dc7f7dd26254e69a013b19e80efe590a83c6a3bde8608d6` |
| [model-00002-of-00002.safetensors](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/model-00002-of-00002.safetensors?download=true) | 478200688 | `6e0b9d9e09e2e0238e7ef3cc8a484ab387e91b90f1900bedf88bc92d7929ccfc` |
| [model.safetensors.index.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/model.safetensors.index.json?download=true) | 64821 | `f994739fe38e5210b9e3e8ce6c6307315e2ceac3cb630e7b7414d69dce520f60` |
| [preprocessor_config.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/preprocessor_config.json?download=true) | 330 | `45e120a4eda2c20c5d7f2ea9354e63536bf35e27aa573fb7cdf78017b378770d` |
| [tokenizer_config.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/tokenizer_config.json?download=true) | 12487 | `4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c` |
| [vocab.json](https://huggingface.co/Qwen/Qwen3-ASR-1.7B/resolve/7278e1e70fe206f11671096ffdd38061171dd6e5/vocab.json?download=true) | 2776833 | `ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910` |

### Silero VAD · 独立小文件

[上游 v5.0 源文件](https://github.com/snakers4/silero-vad/blob/v5.0/files/silero_vad.onnx) 对应 `files/silero_vad.onnx`，共 2,313,101 字节。[上游目录树](https://api.github.com/repos/snakers4/silero-vad/git/trees/v5.0?recursive=1) 的 Git blob ID 为 `d0ccd9d7fc1f98033c04b4a2b03ed0e07e842a13`。这是 Git 对象标识，与文件 SHA-256 不同。可用 `git hash-object --no-filters -- models/vad/silero_vad.onnx` 比对，另记录本地 SHA-256。

### 只读核验示例

以下 PowerShell 示例在项目根目录只读取两套本地文件。全量计算约 6.58 GB 的哈希可由实施者在测试准备阶段一次完成，用户只负责下载。核验时逐行比对表格，不能只比总大小。

```powershell
foreach ($name in @('Qwen3-ASR-0.6B', 'Qwen3-ASR-1.7B')) {
    $dir = Join-Path -Path '.\models' -ChildPath $name
    Get-ChildItem -LiteralPath $dir -File -ErrorAction Stop |
        Sort-Object -Property Name |
        ForEach-Object {
            [pscustomobject]@{
                Model = $name
                File = $_.Name
                Bytes = $_.Length
                SHA256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
            }
        } | Format-List
}
```

## 附录 B · 交付状态

本文是实施与验收依据。已做代码和日志核对、GPU 与本机环境清点、公开样音的前处理短测、两套模型发布清单核对、Windows 中英文 SAPI 内存合成。未下载模型、未安装依赖、未改应用代码、未构建、未执行两套 Qwen 实测、未开启麦克风、未用扬声器试听。后续报告必须把真实完成的步骤和剩余缺口逐项标明。
