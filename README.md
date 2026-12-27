# Myriad

原生高性能开源 **Coding & Cyber Swarm Agent**（Rust 2024）。

- **CLI / TUI（`myriad`）**：流式终端，支持 `Tab` 切换 Agent、`Shift+Tab` 切换权限、`Ctrl+M` 选择模型和思考强度、`/login` 加密登录、`@file` 文件引用与双击 `Esc` 中断。
- **Web Hub（`myriad web`）**：内置轻量本地桌面级控制台（SSE 真流式对话、Diff 审查、Swarm 看板、Prompt 优化与 Compaction 面板，自动唤起浏览器）。
- **后台守护进程（`myriadd`）**：Unix Domain Socket JSON-RPC 2.0 + SQLite 持久化 + Git Worktree 并发隔离调度，支持断线重连。

---

## 四象限编排拓扑（点 → 线 → 排 → 面）

| 拓扑 | 形态 | 触发方式 | 核心能力 |
| :--- | :--- | :--- | :--- |
| **`1 × 1` 单点** | 单模型 Agent + `Subagent` | 默认模式 | 日常编码秒级响应；`Tab` 热切 `.myriad/agents/*.md` 做提示词 A/B 对比；`Shift+Tab` 切换 `Plan ↔ Execute` 权限锁 |
| **`2 × 1` 垂直** | 强脑 Planner ↔ 快手 Executor | `/orch on` 或 `/orch <goal>` | 同会话无损交接、独立指定模型与思考档位（`provider/model` + effort）、代码级三道硬护栏 + `<plan_review>` 自动复盘 |
| **`1 × n` 水平** | Lead 并发调度 `n` 个隔离 Worker | `/swarm <goal>` · `/swarm-audit <goal>` | 独立 `git worktree` 并发开发、`Verifier` 真实构建测试门禁；支持异构模型与思考档位及角色 Profile |
| **`2 × n` 平面** | **`Orchestrator` × `Swarm` 协同** | `/orch` + `/swarm` | `Plan` 阶段强制只读 Scout/Hunter 并发侦察汇聚证据 → 强脑收口精确计划 → `Execute` 阶段并发 worktree 落地与验证（失败自动回退 Planner） |

---

## 核心能力与内置工具

[自适应编排、共享预算、项目学习、候选比较与恢复指南](docs/runtime.md)

- **10 个核心工作区工具**：
  - 文件读写与检索：`Read`、`Grep`、`Glob`、`Symbols`（Rust 语法树）
  - 代码修改：`Edit`（精确上下文替换）、`Write`（新建/覆盖）、`apply_patch`（多文件原子补丁 + 四级模糊定位）
  - 命令执行：`Bash`（支持 Linux Landlock / macOS sandbox-exec 沙箱）
  - 联网检索与抓取：`web_search`（零配置 DuckDuckGo 回退，支持 `TAVILY_API_KEY` / `BRAVE_API_KEY` / `SEARXNG_URL`）、`web_fetch`（HTML 正文提取与大小上限保护）
- **4 个编排与控制工具**：`Subagent`、`Swarm`、`enter_plan_mode`、`exit_plan_mode`
- **扩展与可靠性**：
  - **MCP & LSP 内核**：MCP 客户端/工具适配器与 LSP 诊断客户端已内置并覆盖协议测试；会话可从配置挂载扩展，`ToolSearch` 按需加载 MCP 工具定义
  - **加密凭证 Vault**：AES-256-GCM 本地密文保存 API Key（`~/.config/myriad/credentials.enc`）
  - **文件 Checkpoint 与上下文折叠**：每次写操作前自动保存快照；支持 LSM 式可逆分层 Compaction（`fold` / `unfold` / `search` / `pin` / `unpin`）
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

- **快捷键**：`Tab` 切换主 Agent、`Shift+Tab` 切换 `Plan ↔ Execute`、`Ctrl+M` 模型选择、`@` 引用工作区文件、连续两次 `Esc` 中断当前生成。
- **子会话**：`/subagents` 列出当前会话的子代理，`/subagent <id>` 查看历史，`/subagent <id> <任务>` 在原上下文中异步续聊，`/back` 回到父会话。
- **工具预算与防死循环护栏**：主 Agent 默认不限工具轮数（`[agent].max_tool_rounds` 省略或设为 `0` 时不限），改由内核级护栏自动止损——连续 3 次重复完全相同的工具调用（doom-loop）或连续 6 轮工具全部报错时优雅暂停并保留已完成工作；Subagent 默认 50 轮 / 10 分钟超时 / 连续 5 轮全错止损（支持续聊）；Swarm Worker 默认 80 轮 / 20 分钟超时 / 连续 5 轮全错止损（保留 worktree）。Orchestrator 的执行步数与连续失败限制独立计算。
- **斜杠命令**：`/orch`、`/swarm`、`/swarm-audit`、`/model`、`/login`、`/agent`、`/plan`、`/execute`、`/compact`、`/free`、`/subagent(s)`、`/back`

---

## 架构与 Crate 分层

依赖严格保持单向，无循环依赖：

```text
myriad-wire → myriad-tools → myriad-core → myriad-swarm → myriad-daemon → myriad-tui / myriad-web / myriad-cli
```

| Crate | 职责 |
| :--- | :--- |
| `myriad-wire` | 多协议 LLM 流式客户端（OpenAI Chat/Responses、Anthropic Messages、Google Gemini GenerateContent）、动态 `/models` 路由、Token Bucket 限流与预算熔断 |
| `myriad-tools` | 10 个核心工具、Checkpoint、Linux Landlock 沙箱、Hooks、MCP 与 LSP 客户端 |
| `myriad-core` | Agent Turn Loop、`TurnEvent` 事件流、双模 Orchestrator、JSONL 分支会话树、可逆 Compaction、Vault 与提示词组装 |
| `myriad-swarm` | Task DAG、Mailbox/Board 游标增量、Git Worktree 池、Verifier 门禁、`Hunt → Refute → Verify` 审计模板与 Playbook |
| `myriad-daemon` | `myriadd` 常驻守护进程、Unix Socket JSON-RPC 2.0、SQLite 持久化 |
| `myriad-tui` | 基于 `ratatui` 的终端界面、内联彩色 Diff、Swarm 侧栏与交互弹层 |
| `myriad-web` | 内置 HTTP/SSE 服务与轻量桌面级 Web Hub |
| `myriad-cli` | 统一 CLI 入口 `myriad` |

---

## 模式、思考强度与上下文折叠

- **模式与工具解耦**：`/orch` 的 Plan/Execute 是“模型槽位 + 权限”预设；`/free`（仅 CLI/TUI，Web 无此模式）是 shell-first 的自由模式——工具策略（Bash/文件/联网/fold 工具）与模型槽位解耦，不强制 handoff 流程。强模型可用 `/free`，弱模型保留预设护栏。Plan 模式在 schema 与调用两层硬拦截写工具。
- **模型协议**参考 [ZCode v4.2.0 的内置配置](https://github.com/zai-org/ZCode/blob/82a618d43999f50b22115cfba5d602ec2c6b9e8b/config/provider/zcode-builtin.json)。支持 OpenAI Chat、Responses、Anthropic Messages 和 Google GenerateContent。OpenCode Go 优先按目录路由，Gemini 若同时列出 Interactions 与 GenerateContent，使用后者。向量和决策模型不出现在聊天选择器中。
- **思考强度**优先使用供应商声明的档位，明确的空列表表示无可选档位。缺少声明时按已知模型规则补齐。TUI 和 Web 选择不同模型时默认选目录最后一档，仍可手动选择自动档。恢复旧会话时只校验已保存的档位。命令行可以用 `/model <id> [effort]` 显式指定，子代理与 Swarm 接受 `reasoning_effort`。协议适配器负责把选择转换为开关、预算或强度字段。
- **上下文**：模型可通过 `context` 执行 `fold`、`unfold` 和 `search`。已知模型窗口时，按约 4 字节/token 估算，投影超过窗口的 80% 或增长约 50k token 时尝试折叠。工具调用与结果成对保留；折叠索引随会话写入 JSONL，回退或切换分支时失效。
- **设计参考**：[Freehand](https://arxiv.org/abs/2612.02442) 讨论减少预设工作流；Myriad 保留可选的双模型交接和并发 Swarm。`/free` 是独立工具策略，不代表提升模型能力或自动解除系统权限。

## 项目记忆

用户和项目的 `AGENTS.md` 继续独立加载。项目记忆参考 ZCode 的 Markdown 索引设计，默认关闭。在主配置中可分别启用记忆工具和后台提取，重启运行实例后生效。

```toml
[memory]
enabled = true
extraction = false
```

有工作区的主会话可用 `memory` 工具读取索引和事实。执行模式下可以要求模型记住、更新或忘记一条事实。索引在会话加载和自动折叠后读取，最多 200 行、25,000 字符，事实正文按需读取。无工作区和普通子代理不使用主项目的记忆。记忆写入独立于会话回退，关闭开关会保留文件。

**费用提示**：仅当两个开关都为真时，符合条件的成功交互轮次才会使用当前模型在后台额外请求一次。提取只允许新增事实，已有同名文件会保留。模型可能误判，应定期检查索引。REPL 和 daemon 单次调用不启动后台提取。

## 配置与数据目录

会话、检查点和工作树统一放在 `$MYRIAD_HOME`（默认 `~/.myriad`）。主会话按工作区过滤，子会话从父会话进入。项目里的 `AGENTS.md`、`AGENTS.override.md`、`.myriad/agents/*.md` 和 `profiles/*.md` 仅用于读取项目约定。

TUI 默认使用启动目录，Web 和 REPL 默认无工作区。可用 `--workspace <dir>` 或 `-w <dir>` 指定项目，例如 `myriad web -w .`。主目录 `~` 视为无工作区。无工作区时在临时目录执行，Web 使用进程内 Agent；恢复聊天记录不会恢复上次临时目录里的文件。独立启动的 `myriadd` 默认使用启动目录，可通过 `--workspace` 或 `$MYRIAD_WORKSPACE` 指定。

| 用途 | 默认路径 | 覆盖方式 |
| :--- | :--- | :--- |
| 主配置 | `~/.config/myriad/config.toml` | `$MYRIAD_CONFIG`，或 `$XDG_CONFIG_HOME/myriad/config.toml` |
| 凭证 Vault 与本机密钥 | `~/.config/myriad/credentials.enc`、`~/.config/myriad/.vault.key` | 与主配置同目录，不应提交 |
| Orchestrator 模型槽 | `~/.config/myriad/orchestrator.json` | 与主配置同目录 |
| 全局/自定义 Agent 与规则 | `~/.config/myriad/AGENTS.md`、`~/.config/myriad/agents/*.md`、`~/.config/myriad/profiles/*.md` | 配置目录；项目内可覆盖 `AGENTS.md` 与 `.myriad/agents/*.md` |
| 会话（JSONL 会话树，含 subagent 子会话） | `~/.myriad/sessions/` | `$MYRIAD_HOME/sessions`（`$MYRIAD_HOME` 默认 `~/.myriad`） |
| 项目记忆 | `~/.myriad/memories/projects/<目录名>-<哈希>/memory/MEMORY.md` | `$MYRIAD_HOME/memories`，事实文件与索引同目录 |
| 大输出外置句柄 | `~/.myriad/artifacts/` | 同上（`$MYRIAD_HOME/artifacts`） |
| 文件/Git Turn Checkpoint | `~/.myriad/checkpoints/` | 同上（`$MYRIAD_HOME/checkpoints`） |
| 模型能力目录缓存 | `~/.myriad/models-cache/` | 同上（`$MYRIAD_HOME/models-cache`） |
| Swarm Playbook | `~/.myriad/playbook.jsonl` | 同上（`$MYRIAD_HOME/playbook.jsonl`） |
| Swarm 工作树 | `~/.myriad/worktrees/<仓库哈希>/` | `$MYRIAD_HOME/worktrees` 下按仓库隔离 |
| daemon 日志 | `~/.local/state/myriad/myriadd.log` | `$XDG_STATE_HOME/myriad/` |
| daemon 状态库 | `~/.local/state/myriad/myriadd.db` | `$MYRIAD_DB`，或 `$XDG_STATE_HOME/myriad/` |
| daemon Socket | `$XDG_RUNTIME_DIR/myriad/myriadd.sock`，回退 `/tmp/myriad/myriadd.sock` | `$MYRIAD_SOCKET` |
| 临时工作区 | `$TMPDIR/myriad-<唯一标识>/`（Linux 通常在 `/tmp`） | 仅用于无工作区时的文件操作，不放会话 |

## 许可证

本项目采用 [MIT License](./LICENSE) 开源。
