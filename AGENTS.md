# AGENTS.md — Myriad Engineering Guide

> 完整架构设计与分阶段路线图见 `HANDBOOK.md`。本文件为所有 Coding Agent / Swarm Worker 的日常开发守则与外部参考索引。

---

## 1. 项目定位与 Crate 依赖纪律

Myriad 是原生高性能开源 **Coding & Cyber Swarm Agent**（Rust 2024 edition）：
- CLI：`myriad`（`crates/myriad-cli`）
- 后台守护进程：`myriadd`（`crates/myriad-daemon`）

**严格单向依赖（严禁循环依赖）**：
```text
myriad-wire → myriad-tools → myriad-core → myriad-swarm → myriad-daemon → myriad-tui / myriad-cli
```

---

## 2. 构建与验证命令

当前环境为 NixOS，编译和测试统一使用：
```bash
nix shell nixpkgs#rustc nixpkgs#cargo nixpkgs#gcc -c cargo test --workspace
```

**工程铁律**：
1. 任何代码改动交付前必须跑通 `cargo test --workspace` 且保持 **0 警告**。
2. 严禁把任何真实 API Key / Token / 本地临时配置提交到仓库。
3. 保护 Prompt Caching：静态系统提示词与工具 Schema 放前缀，动态状态（时间、Board Delta、`<plan_review>`）一律追加在末尾。
4. 写代码前先读对应模块与 `HANDBOOK.md`，优先做小步、可测试的垂直改动。
5. 前端（TUI / Web）统一消费 `myriad-core::stream::TurnEvent`，不要各自解析 `AgentEvent` 或自造事件形状；工具摘要、结果预览与内联 diff 由内核派生，两端只负责渲染。

---

## 3. 外部优秀项目参考索引（只读）

以下参考仓库均位于工作区外的 `~/refs/`（浅克隆）及本机已有原型目录。

**使用规范**：
- **定向查阅**：只读与当前子系统直接相关的具体目录/文件，**禁止对整个 `~/refs/` 做全盘扫描或大范围 Grep**，避免上下文爆窗。
- **先提炼后实现**：调研复杂子系统时，先用只读 Scout 提炼简短设计笔记到 `docs/`，再按 Myriad 自身模块边界自主实现。
- **保持只读**：不要修改 `~/refs/` 内的文件。

| 目标子系统 | 本地路径 | 许可证 | 重点参考内容 |
| :--- | :--- | :--- | :--- |
| 极客 TUI / Diff / Hooks / Cyber | `/home/yz/refs/alter-zero` | Apache-2.0 | `ratatui` 布局与按键事件循环、语法高亮 Diff、权限审批、Hooks |
| OS 沙箱 / JSON-RPC 协议 | `/home/yz/refs/codex` | Apache-2.0 | Linux `Landlock` / macOS `sandbox-exec`、`app-server` JSON-RPC (`thread/turn/item`)、SQLite 持久化 |
| Rust Swarm / Daemon / 自演进 | `/home/yz/refs/prime-agent` | MIT | 严格单向多 Crate 分层、Daemon 可重连 Session、Nuclear Family 拓扑、RLM 外置上下文、`/refine` |
| Rust Daemon / 多端解耦 / 跨会话 | `/home/yz/refs/miyu` | AGPL-3.0 | 轻量常驻守护进程、跨会话消息、TUI/Web/CLI 多客户端解耦 |
| 长程上下文可逆折叠（ACP） | `/home/yz/refs/billion-context` | MIT + 署名条款 | `paper/` 论文、`kernel/` LSM 式分层增量压缩、`compress`/`decompress`/`search_context`/`acp_status` 四工具、96–99% 前缀缓存保活、`SESSION-IDENTITY.md` / `MESSAGE-IDENTITY.md` |
| 垂直双模 Orchestrator 原型 | `/home/yz/opencode-agy-orchestrator` | MIT | 同会话 `Planner ↔ Executor` 状态机、三道硬护栏、`model:variant` 选择器、单测边界用例 |
| 水平 Swarm 团队原型 | `/home/yz/opencode-ensemble` | MIT | Swarm Board 游标增量、`family.ts`、`playbook.ts` 轨迹提炼、`preserved/*` 分支保护、`Hunt → Refute → Verify` |
| COUI 17 视觉设计语言 | `/home/yz/refs/coui` | Apache-2.0 | `coui17` 分支中性灰阶/表面层级、`container8` 半透明容器、圆角阶梯 (XS–XXL)、高斯模糊与亮暗双主题 Token |
| Claude Code 双胞胎 TUI 范本 | `/home/yz/refs/kimi-code` | Apache-2.0 | 极简融底 TUI 视觉、欢迎卡片、斜杠/模型/登录弹层与终端交互节奏 |
