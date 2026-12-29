# Myriad 执行与恢复指南

## 预算与配置文件

自适应路由、经验学习、共享预算和验证命令默认在 `~/.config/myriad/config.toml`（或 `MYRIAD_CONFIG`）中配置，无需每次启动设置环境变量。环境变量仅作为单进程临时覆盖，优先级高于配置文件。

```toml
[routing]
adaptive = true          # 默认开启，可用 MYRIAD_ADAPTIVE=0/1 覆盖

[memory]
enabled = true           # 默认开启项目记忆索引与 memory 工具
learn = true             # 默认开启本地经验记录（不额外调用模型），可用 MYRIAD_LEARN=0/1 覆盖
extraction = false       # 后台模型提取默认关闭（避免额外计费）

[budget]
max_workers = 9          # Swarm 与总并发上限（默认 9），0 或省略表示不限制
max_subagents = 4        # Subagent 并发上限（默认 4，同时占用 max_workers 名额）
# max_tool_calls = 120   # 建议仅在无人值守/CI 场景设置
# max_tokens = 1500000   # 累计输入+输出（含缓存读取），交互开发建议不限制或设 ≥ 500000
# max_seconds = 900      # 建议仅在无人值守/CI 场景设置

[verify]
# checks = ["cargo fmt --check", "cargo test --workspace"]
# timeout_secs = 300
```

如需单次运行临时覆盖，也可设置环境变量（如果使用守护进程，在启动 `myriadd` 时设置）：

```bash
MYRIAD_ADAPTIVE=1 MYRIAD_MAX_WORKERS=2 MYRIAD_MAX_TOOL_CALLS=100 \
MYRIAD_MAX_TOKENS=1000000 MYRIAD_MAX_SECONDS=900 myriad
```

预算按用户请求创建，在 Planner、Executor、子代理和本次请求派生的 Swarm 工作者之间共享。不同请求分别计数，独立 RPC 任务也有自己的预算。未设置或设为 `0` 时表示不限制。请使用非负整数，无法解析的值会沿用默认值。

| 配置 / 环境变量 | 生效方式 |
| --- | --- |
| `budget.max_workers` / `MYRIAD_MAX_WORKERS` | Swarm 工作者与子代理共用的总并发名额（默认 `9`），超出时拒绝新任务，退出后归还 |
| `budget.max_subagents` / `MYRIAD_MAX_SUBAGENTS` | 单独限制并发 Subagent 数量（默认 `4`），同时计入 `max_workers` 名额 |
| `budget.max_tool_calls` / `MYRIAD_MAX_TOOL_CALLS` | 整批预留。余额不足时整批跳过，每个调用获得对应错误结果 |
| `budget.max_tokens` / `MYRIAD_MAX_TOKENS` | 收到模型报告的输入（含缓存读取）和输出用量后扣减，耗尽时停止下一轮。已发出的并行请求可能超额，缺失的用量无法计入 |
| `budget.max_seconds` / `MYRIAD_MAX_SECONDS` | Agent 执行循环共享截止时间，各自更短的超时仍然有效 |

因为 `max_tokens` 会按每轮累计输入（包含 prompt cache 读取）扣减，一次多轮代码修改很容易超过 `60000`。交互式日常开发建议保持默认（`max_workers = 9`、`max_subagents = 4`），靠防卡死和错误保护机制兜底；无人值守/CI 或严格控成本时再加 `max_tool_calls`、`max_seconds` 或较大的 `max_tokens`（如 `500000`–`2000000`）。这些设置不提供货币账单上限，原有 `[limits]` 继续控制请求速率与 Provider 预算。

## 任务路由与经验

默认直接输入目标即可。Auto 根据中英文关键词、文本长度、工作者名额和近期验证结果决定起始策略，执行中根据实际工具结果调整。路由判断本身不调用模型，派遣工作者会消耗共享预算和额外的模型调用。

TUI 按 **F3** 或点击输入区上沿的工作方式，方向键选择，Enter 应用，Esc 保留原选择。Web 点击输入框下方的 **Auto**。选择只影响下一条普通消息，发送后恢复会话默认值。选择过程不会修改草稿。

| 工作方式 | 可选命令 | 行为 |
| --- | --- | --- |
| Auto | `/route auto <目标>` | 根据任务自动选择 |
| Solo | `/route solo <目标>` | 禁用 Subagent 和 Swarm，不再扩展团队 |
| Plan first | `/route plan <目标>` | 先只读规划，然后允许执行，按任务选择协作方式 |
| Parallel | `/route parallel <目标>` | 建议分工解决不同的子问题，复杂目标先规划 |
| Compare | `/route compare <目标>` | 在两个 Git 工作树中解决同一个问题并比较结果 |

只想分析时，Web 在 Session 下选择 Read only，TUI 用 Shift+Tab 切换到只读权限。手动只读和 Free 优先于任务选择。需要规划和执行分别使用不同模型时，启用 Web 的 Separate planner and executor 或 TUI 的 `/orch on`。此设置对整个会话生效，所有任务都从规划开始，Solo 仍禁止委派。关闭时临时规划沿用当前模型。

### 执行中自动调整

不再使用加号组合命令。除 Solo 和强制串行回退外，路由会在具备 Swarm 和写入权限的执行阶段根据工具结果调整分工。

- 主代理连续两次 Bash 返回非零退出码，有至少两个空位时，建议并行调查。成功的命令会清零计数。
- 并行阶段连续两次 Swarm check 或 verify 报告未通过，且工作区根目录有 Git、至少两个空位时，转入候选比较。条件不足则交给主代理收尾。
- 比较返回候选报告、启动工作者失败，或并行等待结果中有工作者失败且没有仍在运行的任务时，转入 Lead review。此时禁止新建工作者，保留等待、检查与验证已有工作的能力。不会自动合并或终止已有工作者。
- TUI 在对话里显示切换原因。Web 展开本轮策略可查看阶段、模型和原因，工具行可展开查看输出和差异。路由时间线只在实时对话显示，重载后仍可查看保存的工具记录。

名额少于两个、比较时缺少 Git 仓库，或自动路由遇到连续两次集成验证失败时，路由会说明原因并回退到串行。并行和比较通过动态提示引导工具调用，界面上的策略不代表已启动工作者。实际调用和检查结果见工具记录。可用 `adaptive = false` 或 `MYRIAD_ADAPTIVE=0` 关闭默认路由。

| 示例目标 | 路由 |
| --- | --- |
| 更改一个变量名 | 直接执行 |
| 重构跨模块接口 | 规划后执行 |
| 并行检查两个独立模块 | 建议并行 |
| 并行重构两个独立模块 | 规划并建议并行 |
| 为这个修复生成两个候选实现 | 建议隔离比较 |

项目记忆（`memory.enabled`）与经验记录（`memory.learn`）默认开启；会触发额外付费请求的后台提取（`memory.extraction`）默认关闭。如需关闭经验记录，可设置 `learn = false` 或 `MYRIAD_LEARN=0`：

```toml
[memory]
enabled = true
learn = true
extraction = false
```

有工作区的主会话在允许写入和记忆工具时，记录最近 32 次符合条件的结果。记录只包含固定标签和成败，保存在项目记忆目录的 `.outcomes.json`。支持 `cargo test`、`cargo test --workspace`、`cargo check --workspace`、`nix develop -c cargo test --workspace`、`npm test`、`pytest`、`go test ./...` 和模型发起的 `Swarm.verify` 报告。

同一命令最近两次成功后，动态上下文会提示该经验。最近两次 Swarm 验证均失败时，自适应路由偏向串行规划。可用 `memory(action="outcomes")` 查看，用 `clear_outcomes` 清除。明确要求记住的操作流程可用 `kind="procedure"` 存储。学习不额外请求模型，不修改代码、系统提示词文件或权限。已有的后台模型提取由 `extraction` 单独控制。

## 上下文与代码检索

- Web Hub 的 Context Folding 面板支持 Pin message 和 Unpin。也可让模型调用 `context(action="pin", start=0)` 或 `unpin`。索引从 0 开始，指当前可见消息。折叠标记需先展开。固定的原始消息不会被自动或手动折叠，过多固定可能导致窗口不足。回退或切换分支会重置位置索引。
- `ToolSearch(query="build")` 按名称和描述子串搜索当前模式允许的 MCP 工具，每次最多选择 8 个，下一轮在现有工具定义之后追加。空查询优先返回尚未加载的工具。服务器初始化仍在会话装配时进行。
- `Symbols(action="callers", symbol="apply_mode", path="crates/myriad-core")` 按需解析 Rust 文件。另有 `map`、`definitions`、`references` 和 `callees`。结果按语法标识符匹配，同名方法可能混在一起。未展开宏，也没有跨 crate 类型推断。单文件上限 1 MiB，每次约 8 MiB，最多 150 条。遇到截断可缩小路径。

## Swarm 候选与验证

对已完成的 Git 工作者可使用以下工具参数。仅在可信项目中启用构建和测试，检查命令会在隔离的 Git 工作目录中通过本机 Bash 运行，Git 工作目录本身不提供操作系统沙箱。

```json
{"action":"check","task_id":"a","target":"main"}
{"action":"compare","candidates":["a","b"],"target":"main"}
{"action":"verify","task_id":"a","target":"main"}
```

`check` 和 `compare` 会在工作者分支保存候选提交。比较接受 2 至 4 个不同任务，返回检查报告和差异统计，成功者在前。目标分支保持不变，未选中的 worktree 保留供审查。`verify` 对选中的版本重新验证并尝试合并。Plan 模式禁用以上操作。

目标分支必须已检出，默认 `main`。同仓库验证串行进行。在临时 worktree 中组合目标分支最新提交与候选，检查实际内容，包括新增文件。通过后再次核对树、目标提交和已跟踪文件状态，最后以快进方式发布。验证失败、合并冲突、目标变动时保留候选。已有同名 worktree 会阻止创建，避免覆盖旧改动。

所有项目默认运行 `git diff --check HEAD`。根目录存在 `Cargo.toml` 时额外运行 `cargo test --workspace`。其他项目需明确指定构建或测试命令。可在 `config.toml` 的 `[verify]` 中配置 `checks` 数组与 `timeout_secs`，或用非空 `MYRIAD_VERIFY_CHECKS`（逗号分隔命令）与 `MYRIAD_VERIFY_TIMEOUT_SECS` 临时覆盖。自定义命令替换自动选择的测试，始终保留 Git 检查。单条命令在环境变量模式下不能包含逗号。每项默认超时 300 秒，报告保留末尾 32 KiB 日志。

```toml
[verify]
checks = ["cargo fmt --check", "cargo test --workspace"]
timeout_secs = 600
```

```bash
export MYRIAD_VERIFY_CHECKS='cargo fmt --check,cargo test --workspace'
export MYRIAD_VERIFY_TIMEOUT_SECS=600
```

## 中断与恢复

打开会话时，写入端在文件锁内处理未写完的 JSONL 末行。若最后一条助手消息有工具调用却没有对应结果，下一次输入前会补齐“结果未知”的错误记录。先检查实际文件或外部状态，避免重复操作。

独立 daemon RPC 任务在重启后保留 SQLite 图和 worktree 路径。先确认原工作者已停止，再显式调用下列方法恢复等待中的候选。恢复会检查路径、Git 仓库和分支归属。之后可用 `swarm.diff` 审查，再用 `swarm.verify` 验证。恢复不会重跑原命令，也不会恢复内存中的模型请求或会话级 Swarm 工作者。

```json
{"jsonrpc":"2.0","id":1,"method":"swarm.recover","params":{"task_id":"a"}}
```

daemon 流式订阅落后时按序号从最近 4000 条事件中补发。游标过期时返回 `snapshot_required=true`，客户端应重新加载会话快照。
