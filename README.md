# Myriad

原生高性能开源 **Coding & Cyber Swarm Agent**（Rust 2024）。

- **CLI / TUI（`myriad`）**：透明融底流式终端，支持 `Tab` 提示词 A/B 切换、`Shift+Tab` 只读/执行权限切换、`Ctrl+M` 模糊切模型、`/login` 加密登录、`@file` 文件引用、鼠标滚轮与 `Esc` 中断。
- **Web Hub（`myriad web`）**：内置轻量本地桌面级控制台（SSE 真流式对话、Diff 审查、Swarm 看板、Prompt 优化与 Compaction 面板，自动唤起浏览器）。
- **后台守护进程（`myriadd`）**：Unix Domain Socket JSON-RPC 2.0 + SQLite 持久化 + Git Worktree 并发隔离调度，支持断线重连。

---

## 四象限编排拓扑（点 → 线 → 排 → 面）

| 拓扑 | 形态 | 触发方式 | 核心能力 |
| :--- | :--- | :--- | :--- |
| **`1 × 1` 单点** | 单模型 Agent + `Subagent` | 默认模式 | 日常编码秒级响应；`Tab` 热切 `.myriad/agents/*.md` 做提示词 A/B 对比；`Shift+Tab` 切换 `Plan ↔ Execute` 权限锁 |
| **`2 × 1` 垂直** | 强脑 Planner ↔ 快手 Executor | `/orch on` 或 `/orch <goal>` | 同会话无损交接、独立指定 `provider/model[:effort]` 思考深度、代码级三道硬护栏 + `<plan_review>` 自动复盘 |
| **`1 × n` 水平** | Lead 并发调度 `n` 个隔离 Worker | `/swarm <goal>` · `/swarm-audit <goal>` | 独立 `git worktree` 并发开发、`Verifier` 真实构建测试门禁；支持异构 `provider/model[:effort]` 与角色 Profile |
| **`2 × n` 平面** | **`Orchestrator` × `Swarm` 协同** | `/orch` + `/swarm` | `Plan` 阶段强制只读 Scout/Hunter 并发侦察汇聚证据 → 强脑收口精确计划 → `Execute` 阶段并发 worktree 落地与验证（失败自动回退 Planner） |

---

## 核心能力与内置工具

- **9 个核心工作区工具**：
  - 文件读写与检索：`Read`、`Grep`、`Glob`
  - 代码修改：`Edit`（精确上下文替换）、`Write`（新建/覆盖）、`apply_patch`（多文件原子补丁 + 四级模糊定位）
  - 命令执行：`Bash`（支持 Linux Landlock / macOS sandbox-exec 沙箱）
  - 联网检索与抓取：`web_search`（零配置 DuckDuckGo 回退，支持 `TAVILY_API_KEY` / `BRAVE_API_KEY` / `SEARXNG_URL`）、`web_fetch`（HTML 正文提取与大小上限保护）
- **4 个编排与控制工具**：`Subagent`、`Swarm`、`enter_plan_mode`、`exit_plan_mode`
- **扩展与可靠性**：
  - **MCP & LSP**：支持挂载外部 MCP 工具，并在 `Edit` / `Write` / `apply_patch` 后自动附带 LSP 诊断
  - **加密凭证 Vault**：AES-256-GCM 本地密文保存 API Key（`~/.config/myriad/credentials.enc`）
  - **文件 Checkpoint 与上下文折叠**：每次写操作前自动保存快照；支持 LSM 式可逆分层 Compaction（`fold` / `unfold` / `search`）
  - **层级规则与自定义 Agent**：自动发现 `~/.config/myriad/AGENTS.md` 到项目目录的层级 `AGENTS.md` / `AGENTS.override.md`，以及 `.myriad/agents/*.md`

---

## 安装与构建

### Cargo

```bash
cargo build --release --workspace
# 产物位于 target/release/myriad 与 target/release/myriadd
```

### Nix Flake

```bash
# 直接运行
nix run

# 构建二进制（输出到 ./result/bin/myriad 与 ./result/bin/myriadd）
nix build

# 进入开发环境并运行全量测试
nix develop -c cargo test --workspace
```

---

## 快速开始

```bash
# 1. 启动 TUI
myriad

# 2. 保存加密 API Key（或在 TUI 内执行 /login）
myriad auth set deepseek
myriad auth set anthropic
myriad auth set opencode-go

# 3. 启动 Web Hub（自动打开浏览器，可加 --no-open）
myriad web

# 4. 启动后台 Swarm Daemon（Unix Socket JSON-RPC）
myriadd
```

配置文件示例见 [docs/config.example.toml](./docs/config.example.toml)（复制到 `~/.config/myriad/config.toml` 或通过 `MYRIAD_CONFIG` 指定）。

---

## 常用快捷键与斜杠命令

- **快捷键**：`Tab` 切换主 Agent、`Shift+Tab` 切换 `Plan ↔ Execute`、`Ctrl+M` 模型选择、`@` 模糊引用工作区文件、`Esc` 中断当前生成
- **斜杠命令**：`/orch`、`/swarm`、`/swarm-audit`、`/model`、`/login`、`/agent`、`/plan`、`/execute`、`/compact`

---

## 架构与 Crate 分层

依赖严格保持单向，无循环依赖：

```text
myriad-wire → myriad-tools → myriad-core → myriad-swarm → myriad-daemon → myriad-tui / myriad-web / myriad-cli
```

| Crate | 职责 |
| :--- | :--- |
| `myriad-wire` | 多协议 LLM 流式客户端（OpenAI Chat/Responses、Anthropic Messages）、动态 `/models` 路由、Token Bucket 限流与预算熔断 |
| `myriad-tools` | 9 个核心工具、Checkpoint、Linux Landlock 沙箱、Hooks、MCP 与 LSP 客户端 |
| `myriad-core` | Agent Turn Loop、`TurnEvent` 事件流、双模 Orchestrator、JSONL 分支会话树、可逆 Compaction、Vault 与提示词组装 |
| `myriad-swarm` | Task DAG、Mailbox/Board 游标增量、Git Worktree 池、Verifier 门禁、`Hunt → Refute → Verify` 审计模板与 Playbook |
| `myriad-daemon` | `myriadd` 常驻守护进程、Unix Socket JSON-RPC 2.0、SQLite 持久化 |
| `myriad-tui` | 基于 `ratatui` 的终端界面、内联彩色 Diff、Swarm 侧栏与交互弹层 |
| `myriad-web` | 内置 HTTP/SSE 服务与轻量桌面级 Web Hub |
| `myriad-cli` | 统一 CLI 入口 `myriad` |

---

## 许可证

本项目采用 [MIT License](./LICENSE) 开源。
