# Myriad

原生高性能开源 **Coding & Cyber Swarm Agent**（Rust 2024）。

- **CLI / TUI**：`myriad`（Claude Code / Codex 风格透明融底终端，支持 `Tab` 提示词 A/B 切换、`Shift+Tab` 只读/执行权限切换、`Ctrl+M` 模糊切模型、`/login` 密文登录、鼠标滚轮与 `@file`）
- **Web Hub**：`myriad web`（Codex / Antigravity Hub 骨架 + COUI 17 亮暗双主题，自动唤起浏览器）
- **Daemon**：`myriadd`（Unix Socket JSON-RPC 2.0 + SQLite 持久化 + 真实 LLM `AgentWorker`）

---

## 四象限编排拓扑（点 → 线 → 排 → 面）

| 拓扑 | 形态 | 触发方式 | 核心能力 |
| :--- | :--- | :--- | :--- |
| **`1 × 1` 单点** | 普通单模型 Agent + `Subagent` | 默认模式 | 日常编码秒级响应；`Tab` 热切自定义 `.myriad/agents/*.md` 做提示词 A/B 对比；`Shift+Tab` 切换 `Plan ↔ Execute` 权限锁 |
| **`2 × 1` 垂直** | 强脑 Planner ↔ 快手 Executor | `/orch on` 或 `/orch <goal>` | 同会话无损交接、独立指定 `provider/model:effort` 思考深度、代码级三道硬护栏 + `<plan_review>` 自动复盘 |
| **`1 × n` 水平** | Lead 并发调度 `n` 个隔离 Worker | `/swarm <goal>` · `/swarm-audit <goal>` | 独立 `git worktree` 并发开发、`Verifier` 真跑构建测试才合并；Leader 可为每个 Worker 随意指定异构 `provider/model:effort` 与角色 Profile |
| **`2 × n` 平面** | **`Orchestrator` × `Swarm` 协同** | `/orch` + `/swarm` | `Plan` 阶段强制只读 Scout/Hunter 并发侦察汇聚证据 → 强脑收口精确计划 → `Execute` 阶段并发 worktree 落地与验证（失败自动回退 Planner） |

---

## 快速开始

```bash
# 1. 启动 TUI（内置 opencode-go / deepseek / anthropic 预设与 AES-256-GCM 本地加密 Vault）
myriad

# 2. 或直接保存加密 API Key（无需环境变量）
myriad auth set opencode-go
myriad auth set deepseek

# 3. 启动 Web Hub（自动打开浏览器）
myriad web
```

---

## 文档

完整的三层架构设计、核心原语、Rust Workspace 规划、开源参考矩阵与分阶段路线图见：[HANDBOOK.md](./HANDBOOK.md)。
