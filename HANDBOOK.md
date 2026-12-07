# Myriad Handbook — 原生高性能 Coding & Cyber Swarm Agent 工程手册

> **名称由来**：*Myriad*（万千协同之力）。CLI 二进制 `myriad`，后台守护进程 `myriadd`。  
> **定位**：个人极客向、性能优先、开源（推荐 **Apache-2.0 / MIT**）的 **Rust 原生多 Agent 编排与蜂群（Orchestrator & Swarm）开发平台**，专注软件工程（Coding）与网络安全研究（Cybersecurity）。

---

## 1. 核心设计原则（Design Pillars）

1. **Swarm 是一等公民，而非插件外挂**  
   异步 Mailbox、可分支会话树、Git Worktree 池、单点打断（Steer）、模型热切换与并发熔断全部内建于内核，不寄生于任何单会话 CLI 宿主。
2. **性能与极低内存占用优先**  
   采用 **Rust**（`tokio` + `ratatui` + SQLite）构建单二进制与轻量常驻守护进程，支持同时并发 5–10 个 Worker Session 而无明显内存与启动开销。
3. **内核与 UI 彻底解耦**  
   `myriadd` 守护进程通过 Unix Domain Socket / `stdio` 暴露 JSON-RPC 2.0 事件流；TUI、Web 看板、自动化脚本均为无状态客户端。
4. **多模型平等适配与异构混编**  
   原生一等支持 DeepSeek（完整处理 Thinking-while-tool-calling）、Claude、GPT 及本地模型；支持“强模型规划/审查 + 高性价比模型并行执行”的混合编排。
5. **单兵极简，复杂度留在编排层**  
   单兵工具克制精简（6 个核心工具 + MCP + 按需 LSP），避免在单兵雕花上消耗过多精力，把工程重心放在可靠性、隔离与多 Agent 协同体验上。

---

## 2. 三层总体架构

```text
+-------------------------------------------------------------------+
| L3: 无状态前端层 (Clients via JSON-RPC 2.0 / WebSocket)            |
|  - myriad-tui (ratatui 流式对话终端 + 可折叠 Swarm 侧栏 + Worker 检查器) |
|  - myriad-cli (无头批处理 / 脚本触发 / 监控命令)                    |
|  - myriad-web (桌面级 Web Hub：SSE 流式对话 + Swarm 控制 + Diff 审查) |
+-------------------------------------------------------------------+
                                 │ Unix Socket / stdio (JSON-RPC 2.0)
                                 ▼
+-------------------------------------------------------------------+
| L2: 原生双轴编排 Runtime & Daemon (myriadd)                       |
|  - Vertical Orchestrator (同会话 Plan↔Exec 双模接力 + 三道硬护栏)  |
|  - Horizontal Swarm (DAG + Swarm Board 游标增量 + Nuclear Family) |
|  - Branching Session Tree (JSONL 会话树、Context Fork、热切模型)   |
|  - Workspace Pool (Git Worktree + preserved/* 分支保护 + 合并)    |
|  - Verifier 门禁 (diff/test/lint + Hunt→Refute→Verify 审计闭环)   |
|  - Layered Prompt & Self-Optimizer (三层缓存提示词 + Playbook)    |
|  - Sandbox & Hooks (Linux Landlock / macOS sandbox-exec + Hooks)  |
|  - SQLite 状态持久化、指标采集与崩溃断点恢复                       |
+-------------------------------------------------------------------+
                                 │
                                 ▼
+-------------------------------------------------------------------+
| L1: 薄 Wire Provider & 资源治理层 (myriad-wire)                    |
|  - 统一核心线协议 (OpenAI Completions/Responses, Anthropic, Gemini)|
|  - DeepSeek reasoning_content & Tool Call 多轮状态衔接             |
|  - 全局 Token Bucket 限流 / 429 指数退避 / 成本预算熔断器          |
|  - Prompt Caching 前缀保护                                         |
+-------------------------------------------------------------------+
```

---

## 3. 核心原语设计

### 3.1 单兵最小工具集（对齐高胜率训练分布）
单兵默认只暴露 6 个清晰、低认知负担的核心工具，其余能力通过 **MCP** 与 **按需 LSP** 扩展：
- `Read`：按范围读取文件（附行号与截断保护）
- `Edit`：基于上下文片段的精确局部替换（避免整文件重写与行号错位）
- `Write`：新建或完整写入文件
- `Bash`：受沙箱与审批策略约束的终端命令执行（支持超时与流式输出）
- `Grep` / `Glob`：基于 `ripgrep` / `ignore` crate 的原生高速代码检索
- **大输出外置句柄（RLM 思路）**：超过阈值的命令输出、日志或大文件不直接灌入上下文，自动落盘为外部文件并仅返回摘要 + 句柄路径，由模型按需用 `Read` / `Grep` 或脚本切片读取，防止上下文污染与爆窗

### 3.2 垂直双模编排（Vertical Orchestrator — 继承自 opencode-agy-orchestrator）
- **同会话零损耗切换**：`Planner(strong:high)` ↔ `Executor(fast:low)` 共享同一上下文，支持 `provider/model:variant` 两步选择与持久化。
- **三道硬护栏**：
  1. **Plan 期只读隔离**：Plan Mode 下隐藏并硬拦截所有写工具（`Edit` / `Write` / `Patch` / `Delete` 等）。
  2. **显式双向交接**：`exit_plan_mode({ plan })` 同轮切到 Executor；`enter_plan_mode({ report })` 允许 Executor 遇阻主动交回控制权。
  3. **自动回退**：连续工具失败 `>= 2` 次熔断、定时步数复审（`reviewEverySteps`，默认 `12`），或用户发来新消息立即打断并切回 Planner（新轮进入 Plan 时清理陈旧 `<plan_review>` 防状态泄漏）。
- **与水平 Swarm 混合协同（阶段权限透传）**：Plan 与 Exec 均可调用 Swarm，但必须严格继承当前阶段权限，防止 Plan 期绕过只读护栏：

  | 阶段 | 允许的 Swarm 能力 | 硬约束 | 典型场景 |
  | :--- | :--- | :--- | :--- |
  | **Plan Mode（强脑）** | `swarm_spawn`（仅只读角色）、`swarm_message`、`swarm_status`、`swarm_kill` | 强制 `read_only = true`、`workspace = inherit`；禁止派生写 Worker 与合并 | 并行派 Scout/Hunter 测绘多模块、查文档、跑 Cyber `Hunt` / `Refute`，汇总证据产出 `<plan>` |
  | **Execute Mode（快手）** | 全部 Swarm 原语（含写 Worker、`worktree`、`swarm_steer`、`swarm_verify` 合并） | 写 Worker 强制独立 `worktree`；遇连续失败/卡点通过 `enter_plan_mode` 交回强脑决策 | 按 `<plan>` 并发拉起多个 Coder 编码，经 Verifier 验证后合并 |

  - **跨阶段上下文复用**：Plan 期只读 Scout/Hunter 的结论沉淀在 Swarm Board，或可通过 `fork_from` 直接交给 Exec 期 Coder 复用，避免重复读文件。
  - **Worker 默认不套娃**：默认 `root_sessions_only = true`（普通 Worker 专注单模型执行），但 `swarm_spawn` 保留 `orchestrate: true` 开关，可按需为重型子任务 Worker 独立开启 Plan↔Exec。

### 3.3 水平蜂群编排（Horizontal Swarm — 继承自 opencode-ensemble 与 prime-agent）
- **5 个原生编排原语**：
  - **`swarm_spawn`**：派生单个 Worker 或分片 Worker 组，显式指定 `model`（支持异构）、`workspace`（`inherit` 只读共享 / `worktree` 并行写强制隔离）与可选 `fork_from`（从会话树节点分叉上下文）。
  - **`swarm_message`**：异步写入共享 Mailbox，支持定向 `@worker` 唤醒，不阻塞发送方主循环；默认采用 **Nuclear Family 拓扑权限约束**（仅允许父节点、同父兄弟节点与直接子节点通信/观测，拒绝跨枝远亲互发，避免 `O(N^2)` 通信风暴与上下文串台）。
  - **`swarm_steer`**：对运行中的单个 Worker 实施**单点打断 / 注入纠偏指令 / 保留历史热切模型**。
  - **`swarm_verify`**：对指定 Worker 的 Worktree 执行结果门禁（真实 `git diff` 检查、编译/单测命令、可选异构 Reviewer 复核），通过后才合并回主分支。
  - **`swarm_status` / `swarm_kill`**：查看全局状态与 Token 消耗，或终止 Worker 并自动清理其临时 Worktree。
- **Swarm Board 与缓存友好的增量同步**：单调序列号 `seq` + 游标 `get_board_delta` + `@mention` 提取唤醒；支持 `team_state_mode = off | state-only | full`，避免高频动态状态刷新打穿 Provider Prefix Cache。
- **Worktree 隔离与强制分支保护**：写代码 Worker 强制独立 Worktree；任何中止/清理路径先将分支备份到 `myriad/preserved/*`，合并默认以 unstaged diff 回到主工作区方便审查。
- **Cyber / 审计内置模板（`Hunt → Refute → Verify`）**：先由 Scout/Hunter 并发挖掘疑点，再由独立 Refuter 对抗反证去误报，最后由 Verifier 实操复现/跑通验证。

### 3.4 三层 System Prompt 组装与自我优化闭环（Self-Optimization）
- **三层严格解耦（保护 Prefix Cache）**：
  - **Layer A — 静态基础人设层（缓存锚点）**：默认内置 `coding-cyber` 基线（源自 `deepseek-claude.md`：CLI 工具分布对齐、Coding & Cyber 专长、先读后改、极简改动、验证闭环、确认即干活无废话、被打断立即转向、禁“不是……而是……”对比句式）。
  - **Layer B — 协议与版本化经验层**：当前阶段协议（`<orchestrator_plan_mode>` / `<orchestrator_execute_mode>`）、Swarm 角色规范、以及当前激活版本的 **Playbook Lessons**。
  - **Layer C — 动态增量层（严格置于末尾/单次消费）**：当前 `<plan>`、单次消费即清空的 `<plan_review>`、Board Delta、大输出外置 Handle 摘要。
- **三线自我实现优化闭环**：
  1. **Orchestrator 自优化**：基于 SQLite 运行指标（`switch_count`、连续失败回退率、Executor 返工率、单次任务 Token/耗时），自动评估并建议调整 `review_every_steps` 与 Planner/Executor 模型档位配对。
  2. **Swarm 自优化（Playbook 演进）**：每次 Swarm 结束自动从真实轨迹（干净完成的 `agent + model` 配置、Provider 429/重试/卡顿告警、失败模式、被 Refuter 证伪的误报）提炼带版本号的 `PlaybookEntry`（evidence-backed lessons），按项目持久化、支持回滚并自动注入后续团队。
  3. **System Prompt 自优化（`/refine-prompt`）**：采集模型违纪与摩擦事件（Plan 期越权调用写工具、格式错乱、废话开场、过度触发工具、无故拒答、被打断后未转向），生成面向 `profiles/` 的最小 diff 补丁，通过回归用例验证后再升级激活版本。

### 3.5 通信协议（Daemon ↔ Client）
借鉴 Codex `app-server`，使用 newline-delimited **JSON-RPC 2.0** over Unix Domain Socket（本地）或 `stdio`（嵌入式）：
- 核心对象：`swarm` → `worker` → `thread` → `turn` → `item`（text / thinking / tool_call / tool_result / diff / mailbox_event）。
- 支持客户端随时 `attach` / `detach` 到任意正在后台运行的 Swarm，断开终端不影响任务执行。

### 3.6 前端事件契约（TurnEvent — TUI 与 Web 共用）
前端**不直接消费** `AgentEvent`，而是消费 `myriad-core::stream::TurnEvent`：
- 事件集：`Thinking` / `Text` / `ToolStarted{id,name,summary,arguments}` / `ToolFinished{id,name,summary,is_error,preview,diff,bytes}` / `Mode` / `Usage` / `Done` / `Error`，`serde` 以 `type` 字段打标（Web 直接作为 SSE `data:` 帧）。
- 内核统一派生 UI 数据：`tool_summary()` 产出 `Edit(path) +3 −1` 这类一行摘要，`result_preview()` 产出有界结果预览，`tool_diff()` 基于 `Edit`/`Write` 的参数用 LCS 生成真实行级 diff（因此**工具结果还没回读，前端已经能显示改动**）。
- 驱动层（CLI 会话任务 / Web SSE 处理器）负责补齐 `Mode` / `Usage` / `Done` / `Error` 等生命周期事件。
- 好处：两端渲染同一份事件流，任何一端新增能力都不会与内核脱节。

---

## 4. 推荐 Rust Workspace 目录结构

```text
myriad/
├── Cargo.toml                  # Rust workspace 根配置
├── README.md                   # 项目简介与快速入口
├── HANDBOOK.md                 # 本文档（架构设计与工程实施手册）
├── crates/
│   ├── myriad-wire/            # L1: 多协议 LLM 流式客户端、Thinking/Tool 适配、限流与熔断
│   ├── myriad-tools/           # 6 核心工具、精确 Edit/Diff、文件 Checkpoint、OS 沙箱、MCP、LSP
│   ├── myriad-core/            # 单兵 Turn Loop、JSONL Branching Session Tree、Compaction、Profile
│   ├── myriad-swarm/           # L2: Task DAG、Reactive Mailbox、Worktree 池、Verifier、Steer/Hot-Swap
│   ├── myriad-daemon/          # myriadd: Unix Socket JSON-RPC Server、SQLite 持久化、恢复引擎
│   ├── myriad-tui/             # L3: ratatui TUI（单兵 + Swarm 看板 + 单点切入打断）
│   └── myriad-cli/             # 统一命令行入口 `myriad`
├── profiles/                   # 内置角色与提示词模板（architect / coder / cyber / verifier）
└── docs/                       # 协议规范、ADR（架构决策记录）与基准测试记录
```

> **依赖纪律**：所有 crate 严格保持单向依赖（`myriad-wire` → `myriad-tools` → `myriad-core` → `myriad-swarm` → `myriad-daemon` → `myriad-tui` / `myriad-cli`），杜绝循环依赖，保证增量编译速度与模块边界清晰。

---

## 5. 开源参考矩阵（按模块精准借鉴）

| 子系统 | 标杆项目 | 借鉴重点 | 注意事项 |
| :--- | :--- | :--- | :--- |
| 自有原型：垂直双模编排 | `opencode-agy-orchestrator` (TS, MIT) | 同会话 Plan↔Execute 双模状态机、三道硬护栏、`model:variant` 两步选择器、`/orch` 交互菜单与单测用例 | 可直接翻译为 Rust 作为垂直编排内核 |
| 自有原型：水平蜂群团队 | `opencode-ensemble` fork (TS, MIT) | Swarm Board 游标增量、`family.ts` Nuclear Family、`playbook.ts` 轨迹提炼、`preserved/*` 分支保护、`Hunt → Refute → Verify` 审计模板、TUI 侧栏与面板 | 将宿主插件逻辑沉淀为原生 `myriad-swarm` 一等公民 |
| Rust Swarm 标杆 + 通信边界 + 自演进 | `PrimeIntellect-ai/prime-agent` (Rust, MIT) | 严格单向依赖的多 Crate 分层、Daemon 托管可重连 Session、**Nuclear Family** 通信权限边界、RLM 大上下文外置、Continual Harness (`/refine`) 与差分门禁 | 保留原生 6 工具轻量通道，不强制绑定 IPython REPL；预算熔断需更保守 |
| 内核协议 + OS 沙箱 | `openai/codex` (Rust) | `app-server` JSON-RPC (`thread/turn/item`)、`Landlock`/`sandbox-exec`、SQLite 持久化 | 保持精简，不照搬其重型桌面耦合层 |
| Coding & Cyber 单兵 TUI | `linuztx/alter-zero` (Rust, Apache-2.0) | `ratatui` 交互体验、语法高亮 Diff、文件 Checkpoint、权限审批与 Hooks | 单兵为主，Swarm 调度需自建 |
| 后台 Daemon + 跨会话 | `miyu-agent/miyu` (Rust, AGPL) | Daemon 常驻、跨会话通信与多端解耦思路 | **AGPL 协议，仅借鉴架构思想，勿直接复制源码** |
| 极简循环 + 会话树 | `badlogic/pi-mono` (`pi`, TS) | `<500` 行透明核心循环、`pi-ai` 线协议抽象、Branching JSONL Session Tree | 吸收极简反臃肿理念，用 Rust 重写 |
| Subagent 原语 + DeepSeek 适配 | `deepseek-ai/deepseek-harness` (`dsh`) | `subagent / control / report` 三件套拆分、DeepSeek Thinking + Tool 衔接 | 可参考其多后端桥接思路 |
| Swarm 调度 / LSP / 门禁 | `cosmix/loom`、`charmbracelet/crush`、`zai-org/ZCode` | 本地 Worktree 防踩踏、按需 LSP 诊断、`PreToolUse` Hook、`Plan/Build/Auto` 与 Verifier 闭环 | 按需引入，避免早期过重 |
| 长程上下文可逆折叠 | `ranxianglei/billion-context` (TS, MIT+署名条款) | ACP（Active Context Pruning）的 LSM-Tree 式分层渐进折叠、保证 `tool_call/result` 原子对不被拆断、可逆检索与展开思路 | **不直接引入 Node 代理与源码**；仅在 `myriad-core` 基于 JSONL Session Tree 用 Rust 原生实现 |

---

## 6. 分阶段实施路线图（防烂尾 MVP）

### Phase 0：最小高性能单兵闭环（第 1 周）
- [x] 初始化 Rust Workspace 与基础配置加载（`~/.config/myriad/config.toml`）。
- [x] 实现 `myriad-wire`：先打通 OpenAI Compatible（覆盖 DeepSeek）与 Anthropic Messages 两条流式协议，验证 DeepSeek 边思考边调工具无格式错乱（并已扩展支持 OpenAI Responses API 与动态 `/models` 目录发现 + 自动路由）。
- [x] 实现 `myriad-tools` 的 6 个核心工具 + 基础文件 Checkpoint。
- [x] 实现最简 CLI REPL，跑通端到端“读代码 → 局部改代码 → 跑测试验证”。

### Phase 1：会话树、垂直双模、三层提示词与限流熔断（第 2–3 周）
- [x] 实现 `myriad-core` 的 **Branching JSONL Session Tree**（支持会话持久化、回溯与 `fork`）与**大输出自动外置句柄（Handle）**。
- [x] 实现 **Vertical Orchestrator**（同会话 Plan↔Execute 双模接力 + 三道硬护栏 + `model:variant` 持久化）。
- [x] 实现 **三层 System Prompt 组装器**（内置 `coding-cyber` 基线、协议层、末尾动态增量层，保护 Prefix Cache）。
- [x] 在 `myriad-wire` 加入**全局并发限流（Token Bucket）、429/503 退避与 Token 预算熔断**。
- [x] 支持按角色加载简洁的 Profile（`architect` / `coder` / `cyber` / `verifier`）与项目级规则文件。

### Phase 2：原生 Swarm 内核 v1 — 核心价值里程碑（第 4–5 周）
- [x] 实现 `myriadd` 守护进程 + Unix Socket JSON-RPC 协议 + SQLite 任务状态持久化（支持断线后随时 `attach`）。
- [x] 实现带 **Nuclear Family 权限边界** 的 **Reactive Mailbox / Swarm Board 游标增量**（Worker 异步消息与事件唤醒）与 **单点 Steer / 模型热切换**。
- [x] 实现 **Git Worktree 池**（自动创建、隔离执行、`myriad/preserved/*` 分支保护、unstaged diff 合并与回收）+ **Outcome-based Verifier 门禁**（真实 diff/测试/协议与差分回归检查）。
- [x] 内置 **Playbook 轨迹自动提炼** 与 **`Hunt → Refute → Verify` Cyber 审计模板**。
- [x] 端到端验证目标场景：**强模型拆解规划 → 3 个 DeepSeek Worker 在独立 Worktree 并行编码 → Verifier 跑测试并交叉审查 → 自动合并主分支**。

### Phase 3：极客 TUI 看板、OS 沙箱与生态扩展（第 6–7 周）
- [x] 用 `ratatui` 打造 `myriad-tui`：**流式对话优先终端**（参考 pi / Claude Code 形态）——顶部状态条（workspace / PLAN·EXECUTE / 模型 / token）、流式 transcript（thinking 折叠、工具调用卡片 `● Edit(path) +3 −1`、内联彩色 diff、Markdown 渲染）、可折叠 Swarm 侧栏（任务列表 + Board 游标增量 + 单 Worker 检查器：worktree diff + 实时流 + steer/pause/model/verify/kill）、斜杠命令补全与历史回溯、按 `unicode-width` 处理中文双宽换行。
  - 架构：TUI 是纯视图，键盘 → `Effect`，会话驱动（异步任务）与 `myriadd` → `UiEvent`；UI 循环不再被一次 turn 阻塞，token 边生成边渲染。
- [x] 集成 Linux `Landlock` 沙箱与 `PreToolUse` Hooks（并已接通 `config.toml` 配置项）。
- [x] 接入 MCP Client 与按需 LSP 诊断（`Write`/`Edit` 后自动附加诊断）。

### Phase 4：进阶编排、三线自优化与异构兼容（长期演进）
- [x] 完整 Task DAG 自动依赖调度与失败自动重试/降级策略（`myriad-swarm::scheduler`）。
- [x] **原生可逆分层 Compaction（借鉴 ACP 思路）**：基于 JSONL Session Tree 的 LSM 式渐进折叠（保留 `tool_call/result` 原子对保护），提供 `fold` / `unfold` / `search` / `status` / `project` 无损回溯（`myriad-core::compaction`）。
- [x] **三线指标驱动的自优化闭环**：Orchestrator 护栏参数自动调优 + Playbook 版本持久化与回滚 + **`/refine-prompt`** 违纪摩擦最小补丁生成（`myriad-swarm::playbook` & `myriad-core::optimizer`）。
- [x] 增强 Cyber 安全研究工作流（`Hunt → Refute → Verify` 三阶段审计 DAG 模板与误报过滤，`myriad-swarm::cyber`）。
- [x] **桌面级 Web Hub（`myriad web`）**：标题栏 + 左栏（Sessions / Agents / Vault）+ 对话画布 + 右侧审查面板（Diff / Log / Board / Optimize / Compaction）；`POST /api/chat/stream` 以 SSE 真流式推送 `TurnEvent`；Swarm 全量控制经 REST 代理到 `myriadd`（steer / pause / resume / kill / model / verify / spawn / task）。离线（无 provider / 无 myriadd）时保持完整外壳与可操作状态。
- [ ] 可选：外部 CLI Worker Adapter（按需把 Claude Code / Codex / OpenCode 纳管为异构 Worker）。

---

## 7. 关键工程纪律与避坑清单

1. **不要在 Phase 0 雕花 UI**：先把 `myriad-wire` + 单兵闭环 + Swarm 内核跑稳，再打磨炫酷 TUI。
2. **禁止信任 Worker 的口头完工**：所有代码产出必须经过 Verifier（真实 `git diff` + 构建/测试命令返回码）验证，不靠解析模型自述判断成功。
3. **强制读写工作区隔离**：只读调研/审查 Worker 共享主目录（零拷贝），任何写代码 Worker 必须分配独立 `git worktree`。
4. **保护 Prompt Caching**：System Prompt 与工具 Schema 前缀保持静态稳定，时间、Git 状态、Mailbox 动态消息一律追加在后部，避免并发时缓存全部失效。
5. **保持协议与许可证纯净**：项目推荐采用 **Apache-2.0** 或 **MIT**；参考 AGPL 项目时只学习架构思想，确保核心代码自主编写。

---

## 8. 下一步启动命令建议

完成需求确认后，可直接在当前目录启动 Phase 0 骨架初始化：

```bash
cd ~/myriad
git init
# 随后创建 Cargo.toml workspace 与 crates/myriad-wire 最小原型
```
