# DeskPilot Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use subagent-driven-development or executing-plans to implement this plan task-by-task.
**Goal:** 同一个通用 MCP 接口提供最新截图、真实 Windows 键鼠和可选视觉建议。
**Architecture:** stdio + 用户主动授权的单窗口会话。直接调用 SendInput，以合成桌面和原生事件记录器做无副作用验证。
**Tech Stack:** Python 3.11+, Pillow, ctypes, MCP Python SDK, unittest.
**Spec:** docs/superpowers/specs/2026-12-20-deskpilot-design.md

## Global Constraints
无 DSH 依赖，不改客户端配置，不自动向模型传图，--live 才能发系统输入。
## Review Focus
窗口切换或画面更新后不得使用旧坐标。
超时和已消费的票据不能复用。
用户接管或急停期间不得继续输入。
负屏幕原点、缩放和 Unicode 不能错位。
模型必须只收到最新图，拒绝任意命令与重定向。
---
### Task 1: 单帧控制器和真实输入
Files: control.py, native.py, test_control.py. Controller.observe() → (metadata, PNG); act(frame_id, action) → receipt.
- [ ] 先运行 python -m unittest test_control，确认过期、重放、切窗、用户接管、Unicode 和负坐标测试因实现缺失失败。
- [ ] 实现帧校验和 Windows 键鼠、热键授权/停止；仅测试发送记录器，重跑至绿。
### Task 2: 单模型建议
Files: vision.py, test_vision.py. propose(png: bytes, goal: str) -> dict.
- [ ] 先验证本地假服务输入、非法响应和重定向会因实现缺失失败，再实现单图 JSON，重跑。
### Task 3: 通用入口与交付
Files: server.py, demo.py, test_mcp.py, README.md.
- [ ] 先用 SDK 测试 stdio 握手与模拟点击输入，确认入口尚不可用。
- [ ] 实现工具、模拟桌面和启动配置；python -m unittest discover -v 全绿后打包。
