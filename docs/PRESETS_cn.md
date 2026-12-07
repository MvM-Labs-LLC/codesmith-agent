# 预设与审批

codesmith 有两个相关概念：

- **应用模式**：你当前所处的可见交互类型（Plan/Agent/YOLO）。
- **审批模式**：运行时在执行工具前要求确认的严格程度。

在这两者之上是**配置预设层**：一个键（`preset = "full"`）、一条命令
（`/preset <name>`）把下述所有旋钮——工具面、思考深度、记忆持久化、审批
姿态、子代理上限、模型，以及一组资源开关（代码索引、LSP 诊断、快照、后台
检查）——打包进一个可分享的 TOML 文件。内置三个层层递进的档位，出厂默认为
`full`。

模型选择是独立的。`--model auto` 和 `/model auto` 会把每个对话轮路由到具体的模型和思考级别；它们不是应用模式，也不属于 `/mode` 循环。

## 配置预设（`/preset <name>`）

*预设*是单个 TOML 文件里的旋钮包。预设值是**基线而非覆盖**：只有你在
config.toml 中留空的键才会被档位填充，因此 `preset = "simple"` 加上
`[lsp] enabled = true` 仍会保留 LSP 开启。当任何显式键与所选档位不同时，
生效档位会显示为 **`diy`**（派生状态——不可被选择），标签永远不会撒谎。

```bash
codesmith --preset simple    # Pi 式极简：9 个工具，无索引/LSP/记忆
codesmith --preset full       # 稳定功能全开（出厂默认）
/preset list                 # 查看当前工作区可见的所有预设
/preset experiment           # 会话中热切换（现场旋钮即时生效，其余给出重启提示）
codesmith preset show         # 档位矩阵 + 你的生效预设
```

内置档位，由轻到重层层递进：

| 档位 | 思考 | 工具 | 记忆 | 子代理 | 资源开关 |
|---|---|---|---|---|---|
| `simple` | medium | 仅核心文件 + shell（`tools.include`），全部常驻 | goldfish（无） | 关闭 | 索引/LSP/快照/记忆/审计全关 |
| `full`（默认） | 继承 | 全量 − 声明延迟长尾（`tool_search`） | notebook（记忆开、KOD 关） | 20 | 稳定功能全开（索引、LSP 含警告、快照、沙箱运行时、强脑自动路由）；预览旗标仍关闭 |
| `experiment` | 继承 | 全量 − 声明延迟长尾（`tool_search`） | elephant + Knowledge On Demand | 20 | 全部开启（视觉、agent teams、coordinator、上下文管理器、容量控制器、strict tool mode） |

Plan 是应用模式而非预设：用 `/plan` 或 `/mode plan` 进入（见[应用模式](#应用模式)），`/preset plan` 不是可选项。

**`middle` 是 `full` 的旧名。** 出厂默认档位于 2026-12-07 改名。仍写着它的
配置——`preset = "middle"`、`--preset middle`、`/preset middle`——会以
`full` 启动并报告为 `full`（启动日志每次启动提示一次）。应用不会替你改写
任何文件：把键名改掉即可不再提示。仍叫 `middle.toml` 的预设文件继续解析到
该文件本身，而不是这个档位。

**`all` 选中的就是 `full` 的那一套开关**，本身不再是独立档位（矩阵里没有
它的一列）。保留这个名字，一是因为已有配置在用它，二是因为它是把终端 REPL
换成桌面 UI 的那个名字（`--preset all`，见
[docs/CLI_cn.md](CLI_cn.md) 的「桌面 UI」一节）。2026-12-07 之前 `all` 是
叠在更轻默认档之上的一档（10 个子代理、LSP 只报 error、沙箱运行时关闭），
随后被并入 `middle`——即如今改名为 `full` 的档位；那套更轻的姿态已退役——
显式写一个配置键即可恢复其中任意一项（例如 `[sandbox] enabled = false`），
并像其他偏离一样显示为 `diy`。

治理开关矩阵（`codesmith preset show` 会打印带生效值的版本）：

| 键 | simple | full | experiment |
|---|---|---|---|
| `[tools].progressive_disclosure` | 关 | 开 | 开 |
| `[index].enabled` | 关 | 开 | 开 |
| `[lsp].enabled` | 关 | 开 | 开 |
| `[lsp].include_warnings` | 关 | 开 | 开 |
| `[snapshots].enabled` | 关 | 开 | 开 |
| `[memory].enabled` | 关 | 开 | 开 |
| `[memory].kod_enabled` | 关 | 关 | 开 |
| `[context].project_pack` | 关 | 开 | 开 |
| `[context].enabled` | 关 | 关 | 开 |
| `[capacity].enabled` | 关 | 关 | 开 |
| `[auto].cost_saving` | 关 | 关 | 关 |
| `[network].audit` | 关 | 开 | 开 |
| `[sandbox].enabled` | 关 | 开 | 开 |
| `strict_tool_mode` | 关 | 关 | 开 |
| 特性：`subagents` / `web_search` / `mcp` | 关 | 开 | 开 |
| 特性：`vision_model` / `knowledge_on_demand` / `agent_teams` / `coordinator_mode` | 关 | 关 | 开 |

任何档位都不会治理：安全键（`yolo`、`approval_policy`、`sandbox_mode`）、
隐私 opt-in（`telemetry`）、用户内容（提示词、`personality`、
`instructions`）、provider 凭据和工具覆盖。安全相关的键永远由你掌控。
（`sandbox_mode` 是审批姿态策略；上面的沙箱**运行时**开关
`[sandbox].enabled` 受档位治理——自 `full` 起开启，见
[docs/SANDBOX_cn.md](SANDBOX_cn.md)。）

预设文件放在两个扫描目录，后层按名字覆盖内置（旧版 `modes/` 目录仍会被
扫描，并给出一次性迁移警告）：

1. `~/.codesmith/presets/*.toml` — 你的全局预设
2. `<workspace>/.codesmith/presets/*.toml` — 项目预设（建议提交进仓库）

预设文件完整 schema（所有字段均可省略）：

```toml
name = "review"
description = "只读代码评审姿态"
app_mode = "agent"              # agent | yolo | plan | coordinator
reasoning_effort = "high"       # off | low | medium | high | max | auto
approval_policy = "never"       # suggest | auto | never
sandbox_mode = "read-only"      # read-only | workspace-write | danger-full-access
memory_level = "notebook"       # goldfish | notebook | elephant
max_subagents = 2
model = "deepseek-v4-pro"
provider = "deepseek"           # 仅启动时生效；切换需重启

# 资源开关基线（填充式，与 config.toml 同名词表）
tools_progressive_disclosure = false  # 隐藏声明延迟的工具（经 tool_search 取回）
index_enabled = false
lsp_enabled = false
lsp_include_warnings = false
snapshots_enabled = false
memory_enabled = false
memory_kod_enabled = false
context_enabled = false
context_project_pack = false
capacity_enabled = false
auto_cost_saving = false
network_audit = false
sandbox_enabled = false        # OS 沙箱运行时 + 换世界后端（自 `full` 档起开启）
strict_tool_mode = false

[tools]
include = ["read_file", "grep_files", "list_dir"]  # 设置后即为白名单
exclude = ["exec_shell"]                            # 在 include 之后再剔除

[features]
subagents = false
web_search = false
```

**记忆旋钮**（`memory_level`）映射到既有的多层记忆系统
（[docs/MEMORY_cn.md](MEMORY_cn.md)）：`goldfish` 关闭跨会话记忆，`notebook`
只保留你显式保存的内容（`# note`、`/remember`），`elephant` 开启带预算与
衰减的 Knowledge On Demand。

**热切换 vs 需重启。** 应用模式、思考、审批、工具白/黑名单、子代理上限和模型
下一轮即生效。资源开关（索引、LSP、快照、沙箱运行时、context/capacity 接缝）、
工具目录拨盘（`tools_progressive_disclosure`）、Provider、
feature 开关和记忆注入在引擎启动时读取——切换到包含这些字段的预设时，会明确
提示哪些将在重启后生效。

**活动预设的优先级：** `--preset name`（CLI；弃用的 `--mode` 写法仍有效）>
config.toml 里的 `preset = "name"`（旧版 `mode` 键仍作为弃用别名有效）>
REPL 中最近一次选择的预设（持久化在 settings.toml）> 出厂默认 `full`。
取消预设：不再传递 `--preset`、删除 config.toml 中的 `preset`，并运行
`/preset off`（清除持久化的 `active_preset` 选择、保留当前旋钮）——任何
位置都没有选择时，`full` 生效。

**分享：** `/preset export <name>` 把当前旋钮快照为用户层预设文件
（`~/.codesmith/presets/<name>.toml`）——以活动定义为基础，叠加当前的
模式与工具清单——随后它会出现在 `/preset list` 中，可以提交或拷贝。
`/preset <name>` 像其他预设一样应用它。

**弃用名称。** 改名前的写法仍有效并映射（带警告）：`minimal` → `simple`、
`balanced` → `full`、`maximal` → `all`（`all` 本身不算弃用；`middle` 是
`full` 的旧名，也不属于弃用写法）；`--mode` 是 `--preset` 的别名。

## 应用模式

使用 `/mode <name>` 切换可见模式——**agent | yolo | plan | coordinator**——
或使用 `/yolo` 快捷方式（不带参数的 `/mode` 打印当前模式）。运行
`/preset` 打开预设视图，或使用 `/preset <name>` 直接切换（`/preset list`
查看当前工作区可见的所有预设；`/preset export <name>` 把当前旋钮快照为
可分享的文件；`/preset off` 去掉预设层、保留当前旋钮）。

- **Plan**：设计优先的提示模式。只读调查工具保持可用；shell 与补丁执行保持关闭。当你想边思考边表达、产出一份交给真人（未来的自己或评审者）的计划时使用它。
- **Agent**：多步工具使用。Shell 执行（`exec_shell`、`task_shell_start`、`task_shell_wait`）要求配置中 `allow_shell = true`；每次调用都由审批提示把关。文件写入无需提示即可进行。唯一的例外是 `task_gate_run` 里只读的命令（`git diff`、`ls`、`cat`）：不弹提示直接运行（见 `TOOL_SURFACE_cn.md`）。
- **YOLO**：启用 shell + 信任模式并自动批准所有工具。仅在受信任的仓库中使用。
- **Coordinator**（实验性）：Router/Worker 姿态——会话负责路由与综合，后台 worker 负责执行；每个 worker 自动获得带状态看板的 ticket（见 `docs/SUBAGENTS_cn.md`）。进入该模式需 `coordinator_mode` feature（`experiment` 预设开启该 flag 并把模式加进 Shift+Tab 环，但会话仍从 Agent 启动——用 `/mode coordinator` 进入）。

所有具备执行能力的模式都可以通过 `rlm_open`、`rlm_eval`、`rlm_configure` 和 `rlm_close` 访问持久的 RLM 会话。在 RLM Python REPL 中，`sub_query_batch` 可以并发发出 1-16 个走 provider 轻量档模型（DeepSeek 上是 `deepseek-v4-flash`）的廉价并行子调用。当工作对于父对话来说过于庞大或重复时，模型会主动使用它。

快速的轻量档路径（DeepSeek 端点上的 `deepseek-v4-flash`）+ 关闭思考，在产品
语言中称为 Fin。Fin 是快速工具调用、摘要和廉价子调用的接缝；它不会改变审批
行为。模型路由由路由器而非 Fin 负责——路由分类器运行在最强档上（见
下文[自动模型路由](#自动模型路由)一节）。

`/goal` 设置一个带可选 token 预算的会话目标，并将该目标作为 Work 上下文保持
可见。它不会改变当前活跃的应用模式、审批模式或模型路由。它与 `--model auto`
保持区分，后者只控制模型与思考选择。

## 自动模型路由

当你希望 codesmith 自行决定一轮对话需要多少模型与推理能力时，使用
`codesmith --model auto` 或 `/model auto`。

auto 模式同时控制两项设置：

- 模型档位：`light`（快/便宜）或 `heavy`（最强）——会解析为你的 provider 下的具体模型 ID
- 思考：`off`、`high` 或 `max`

在真正的请求发出之前，应用会**在 provider 的最强档上**、以关闭思考的方式发起
一次很小的路由调用。路由是整轮中杠杆最大的决策——一次误路由浪费的是整个请求
——因此由最强的可用大脑、在一个刻意极小的输入（最近几行上下文）上做出。路由
器查看最新请求，然后为真正的请求选择档位和思考级别。短小/简单的请求留在
light 档、关闭思考；编码、调试、发布工作、架构、安全评审或不明确的多步任务
则升到 heavy 档和/或更高的思考级别。

档位解析因 provider 而异：在 DeepSeek 端点上，`light`/`heavy` 映射到
`deepseek-v4-flash`/`deepseek-v4-pro`；在 OpenRouter 上映射到该 provider 的
flash/pro 对；在透传 provider（OpenAI 兼容网关、Ollama、自定义端点）上回落到
你配置的模型，除非你显式钉住它们：

```toml
[auto]
# heavy_model = "your-strongest-model"
# light_model = "your-cheapest-model"
# router_model = "override the classifier brain itself"
```

`auto` 是 codesmith 的本地概念。上游 API 永远不会收到 `model: "auto"`；它收
到的是为该轮选定的具体模型和思考设置。REPL 会显示选中的路由，成本核算记在实
际运行的模型上。如果路由调用失败或返回无效答案，应用会回落到一个免费的本地
启发式（它也会短路显而易见的情况，让琐碎请求从不为路由付费）。子代理的任务
分配路由使用同一个强脑分类器和同一套档位词汇。

`[auto] cost_saving = true` 会把整个路由器翻回最初的廉价优先设计：分类器运行
在配置的 `[utility_model]`（便宜大脑）上，不明确的请求解析到 light 档。出厂预
置默认关闭省钱模式（质量优先）；曾显式设置过 `auto.cost_saving` 的用户保留其
取值。

当你需要可重复的基准测试、严格的成本上限，或特定的 provider/模型映射时，请
使用固定模型或固定思考级别。

## 兼容性说明

- 带有 `default_mode = "normal"` 的旧设置文件仍按 `agent` 加载；保存时会写入规范化后的值。

## 中断行为

在基于行的 REPL 中，`Ctrl+C` 是取消操作，而不是模式切换。

- 如果有对话轮正在运行，取消当前请求（再按一次 `Ctrl+C` 退出）。
- 否则不做任何操作。

## 审批模式

你可以在运行时覆盖审批行为：

```text
/config
# edit the approval_mode row to: suggest | auto | never
```

- `suggest`（默认）：使用上述各模式的规则。
- `auto`：自动批准所有工具（类似 YOLO 的审批行为，但不强制进入 YOLO 模式）。
  它不会关闭沙箱。被沙箱拒绝的命令会交回来做一次决定：灾难性命令（`rm -rf /`、
  fork bomb、shell `eval`、管道接 shell）直接拒绝、绝不重跑；其它命令只有在
  trust / YOLO 的显式选择下才会用更宽的沙箱重跑——否则拒绝维持原样，模型读到的
  就是这次拒绝。这道检查是被动的：沙箱**没有**拒绝的危险命令仍会不经审查地运行，
  因为 `auto` 下 shell 工具会跳过自己的危险命令拦截。
- `never`：阻止任何不被视为安全/只读的工具。

## 状态行行为

REPL 的状态行是固定的一行——运行状态、预设档位、上下文窗口占用、模式、
子代理数量、模型、思考档位（`reasoning_effort`）和版本——因此不会随终端
高度自适应。`/queue` 列出上一回合结束后仍在提示符处等待的消息：在空提示符按 `Up`
把最新一条取回编辑器，下一次提交会先按序发出其余的。

## 工作区边界与信任模式

默认情况下，文件工具被限制在 `--workspace` 目录内。启用信任模式可允许访问工作区之外的文件：

```text
/trust
```

YOLO 模式会自动启用信任模式。

## MCP 行为

MCP 工具以 `mcp__<server>__<tool>` 的形式暴露（双下划线；旧的单下划线写法 `mcp_<server>_<tool>` 仍作为兼容别名被接受），并使用与内置工具相同的审批流程。在建议型审批模式下，只读 MCP 助手可以自动运行；可能产生副作用的 MCP 工具需要审批。

参见 `MCP.md`。

## 桌面端暴露

桌面应用的设置弹窗有「Presets」区（见 `DESKTOP.md`），暴露档位与其管辖的
全部 config.toml 键：档位卡片切换选择，每个拨盘显示生效值、来源
（基线 / 显式配置 / 默认）与各档基线，修改经 `toml_edit` 外科手术式写入
`~/.codesmith/config.toml`（注释与未知键保留）。桌面端写的是 config.toml
中的 `preset` 键，优先级高于 REPL `/preset` 命令持久化在 settings.toml 的
选择——从桌面切换档位后，REPL 跟随 config.toml 键，直到该键被清除。任何
显式值偏离都会像启动时一样把有效档位报告为 `diy`，并有横幅与一键
“恢复基线”（仅文件层覆盖可恢复）。修改在下次启动应用后生效；运行中的
会话保持其启动时的折叠结果。

## 相关 CLI 参数

运行 `codesmith --help` 获取权威列表。常见参数：

- `-p, --prompt <TEXT>`：一次性提示模式（打印后退出）
- `codesmith exec --auto --output-format stream-json <PROMPT>`：运行带工具的非交互智能体，并为 harness 和后端封装逐行输出一个 JSON 对象
- `codesmith exec --resume <ID|PREFIX> <PROMPT>` / `--session-id <ID|PREFIX>`：以非交互方式继续一个已保存的会话
- `codesmith exec --continue <PROMPT>`：以非交互方式继续该工作区最近保存的会话
- `codesmith swebench run --instance-id <ID> --issue-file <PATH>`：在一个 SWE-bench 任务上运行带工具的智能体，并写入/更新一行预测 JSONL
- `codesmith fork <ID|PREFIX>` / `codesmith fork --last`：把已保存的会话复制为新的同级会话；fork 出的会话保留可叠加的父会话元数据，并在会话列表中显示该谱系
- `--model <MODEL>`：会话的模型覆盖
- `--workspace <DIR>`：文件工具的工作区根目录
- `--yolo`：以 YOLO 模式启动
- `-r, --resume <ID|PREFIX|latest>`：恢复一个已保存的会话
- `-c, --continue`：恢复该工作区最近的会话
- `--max-subagents <N>`：限制为 `1..=20`
- `--profile <NAME>`：选择配置 profile
- `--preset <NAME>`：选择配置预设（simple | full | experiment | 自定义名；`all` 选中的开关与 `full` 相同，`middle` 是它的旧名）；见上文[配置预设](#配置预设preset-name)一节。改名前的 `--mode` 写法仍有效。
- `--config <PATH>`：配置文件路径
- `-v, --verbose`：详细日志；`--verbose` 同时把本次运行的文件日志（`~/.codesmith/logs/codesmith.log`）提到 `debug` 级

## 分支与回滚

CodeSmith 有三条相关但刻意分开的恢复路径：

- `codesmith fork <ID>` 从一个已保存的对话创建新的已保存会话，并记录源会话 id。
  这是在不覆盖原会话的情况下探索另一条答案路径的安全方式。
- `/undo` 删除对话记录中的最后一次交换；`/retry` 删除后重发同一条用户消息。
- `revert_turn` 工具从 side-git 快照恢复工作区文件。它不会改写
  对话历史。

Pi 风格的文件内树状浏览器是一个更大的 UI/数据模型项目。v0.8.40 提供的是
有边界的 fork/回退原语和显式谱系元数据。
