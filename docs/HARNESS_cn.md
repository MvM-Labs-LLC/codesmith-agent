# The Harness：CodeSmith 是什么以及它如何工作

模型回答问题。代理完成任务。差别就在 harness —— 一套由规则、证据与
反馈构成的系统，让模型保持定向，而不是漂移。

CodeSmith 就是这样一个 harness，围绕 DeepSeek V4 构建，由三个理念指引：

| 原则 | 运作方式 |
|---|---|
| **从信任开始** | 每个回合都以"A"开场 —— 可能性先于确定性，匠心先于便利 |
| **清晰的管辖权** | 一部成文宪法，九级权威层级。用户意图高于过时指令。验证高于自信。 |
| **递归式改进** | V4 参与撰写了这个 harness。随着 harness 改进，V4 变得更高效 —— 并反过来进一步改进 harness。每个回合的起点都更强。 |

它是开源的、终端原生的，并以单一 `codesmith` Rust 二进制的形式发布。

## 管辖权：宪法

代理式模型要大规模处理相互冲突的信息：用户意图、项目规则、系统默认值、
工具输出和过时记忆在同一个回合里争夺权威。LLM-as-a-judge 需要管辖权 ——
当各来源不一致时，究竟谁说了算？

CodeSmith 用一部**宪法**（`prompts/base.md`）来回答这个问题。它是一个
形式化的法律层级 —— Article VII 把九个来源从宪法自身的条文一路排到
先前会话的交接。用户当前的消息高于过时的项目指令。实时工具输出高于
假设。验证高于自信。模型每个回合都继承一条清晰的权威链，从不需要
猜测该遵循哪条指令。

六条条文（Article I-VI）位于该层级之上，定义了模型的身份、职责与能动性：一条验证义务
（Article V —— 每个动作都留下证据，绝不凭信念宣布成功）、一份协作遗产
（Article VI —— 让工作区对下一个智能保持可读），以及一条真实性至上
条款（Article II —— 任何更低层级的规则都不得凌驾于它）。

## 前缀缓存让它切实可行

DeepSeek V4 的前缀缓存让这一切切实可行。宪法很长、很细，但一旦缓存，
每回合的成本大约比冷读低 100 倍。模型递归地引用它 —— 通过 RLM 会话
窥视、扫描、查询 —— 按需重访信息，而不是依赖一次记住式的通读。它的
表现更像一场开卷考试，而非闭卷考试。

## 失败即反馈

因为权威结构是显式的，失败不会被藏起来。非零退出码、回合之间送达的
rust-analyzer 类型错误、沙箱拒绝 —— 这些都会作为纠正向量反馈回来。
模型利用自身的漂移进行自我纠正。

## 录制与重放模型调用

设置 `CODESMITH_RECORD_LLM=<path.jsonl>` 会把解析出的 LLM 客户端包进
一个录制器：通过该客户端服务的每一个模型调用（包括共用它的接缝和
压缩调用）都会追加一行 JSONL —— 完整的请求信封与实际发出时
完全一致（经过每个扩展变换之后：消息、系统提示词、完整的工具
schema、采样参数），外加流式响应事件或非流式响应。跨 provider 的
`[utility_model]` 客户端在同一路径上有自己的录制器（append 模式；
整行写入保证交错后的文件仍可解析），因此多模型会话能完整录制。
对于被录制的会话，任何历史 provider 请求都是日志的纯函数。无效路径
会让启动当场报错中止。REPL 与 ACP 会话无需开启即具备其中主 turn 的那一半：
会话日志（`<id>.journal.jsonl`）按转写顺序记录每个主 turn 请求信封，
`session_journal::reconstruct_requests` 可据此还原这些请求。

`ReplayClient::load(path)` / `ReplayClient::load_with_mode(path, mode)`
（位于 `codesmith-agent` 的
`llm_client::record_replay`）把录制的事件通过真实的 turn 循环喂回去 ——
无密钥、无网络的回归测试。两种匹配模式：

- `ReplayMode::Strict`（默认）：FIFO，每次调用一行 —— 单模型会话与
  回归钉定的字节级确定性重放。
- `ReplayMode::ByModel`：弹出第一条录制模型与外发请求匹配的行 ——
  混合主模型与实用模型的录制不再受两个调用位之间不确定性交错的
  影响。

重放逐字重放流，包括缺失终止 `message_stop` 的
情况（引擎将其视为断连，与原始运行的处理完全一致）。引擎测试
`record_then_replay_round_trip` 是现成的工作示例；`crates/cli/tests/
fixtures/llm/` 存放由 `golden_fixture_*` 引擎测试驱动的已提交金样本
套件 —— 录制真实会话、脱敏、提交 JSONL，并扩展 `run_golden_fixture`
调用即可新增用例。每个用例还会把 REPL 将要落盘的转写（最后一次
`SessionUpdated` 快照）与 `<fixture>.transcript.txt` 比对：每条消息一行，
包含角色、块类型、工具名/id/输入、结果状态和文本前缀，`<turn_meta>`
正文与临时工作区路径会被归一化。有意改变行为后，用
`CODESMITH_UPDATE_GOLDEN=1` 运行套件重写期望文件，提交前审阅 diff。
Fixture 包含完整的模型 I/O —— 绝不要提交含密钥的 fixture。

### Provider 调试标志（opt-in，默认关闭）

- `CODESMITH_DUMP_400_PAYLOAD=1` 把完整的失败请求转录连同 provider
  错误正文写入 `/tmp/codesmith-400-dump-<pid>-<n>.json`（仅属主可读
  模式；可用 `CODESMITH_DUMP_400_PAYLOAD_DIR` 重定向目录）。转储无
  上限累积 —— 请手动清理。
- `CODESMITH_REASONING_PASSTHROUGH=1` 让通用 `openai` provider 分支
  为接受该字段的第三方 OpenAI 兼容网关（Zhipu GLM、…）逐字转发
  `reasoning_effort`。

## 模式与沙箱

三种模式控制动作空间：plan 只读，agent 把破坏性操作挡在审批之后，yolo 在受信任
工作区中自动批准。但对用户呈现的控制面按通用 Agent 的拆分来：**权限预设**给会话运行的
沙箱 + 审批组合命名。可选预设有三个 —— `read-only`（plan 模式）、
`workspace-write`（agent 模式）与 `danger-full-access`（yolo，保留其
信任 + 自动批准姿态）—— `/permission` 通过切换会话模式来切换它们，模式仍是决定
工具集与审批策略的机制。Plan 的强制方式不变（只读工具、不写入），投影为
`read-only`，也就是选中它的那个预设：选 `read-only` 进入计划，选其他预设则是
显式离开计划，`/plan off`（或批准 `exit_plan_mode`）恢复进入前的模式。
`coordinator` 仍是实验性、仅编排的模式，位于 `coordinator_mode` 功能之后，
投影为 `custom` —— 它也不是权限。旧版本持久化的预设值
（`agent`/`plan`/`yolo`/`coordinator`）在读取时归一化为可选预设
（`plan` 即 `read-only`；`coordinator` 与未知值归为 `workspace-write`）。

OS 级沙箱在 macOS（Seatbelt）强制执行，在 Linux 上经 bubblewrap（已安装时）
强制执行；Landlock 规则集代码未接入子进程强制执行，Windows 无沙箱。参见
[PRESETS.md](PRESETS.md) 和 [SANDBOX.md](SANDBOX.md)。

模型自动路由（`--model auto`，默认值）是每个回合运行一次的分类器，
跑在 provider 的最强档上 —— 一次极小的关闭思考调用，为本回合选定
重型或轻型模型以及思考级别。一个免费的本地启发式会短路明显的情形；
`[auto] cost_saving = true` 恢复廉价实用模型路由器。Fin —— 快速的
轻量档路径 —— 仍然处理快速工具工作和后台摘要。

每个回合都会在你的仓库 `.git` 之外记录一份 side-git 快照。
`/rewind` 和 `revert_turn` 负责回滚工作区。

子代理并发运行（上限 20）。`agent_open` 立即返回；结果以携带摘要的
完成哨兵标记（sentinel）形式内联到达。完整转录通过 `agent_eval` 留在
有界句柄之后。

其余表面：每次编辑后的 LSP 诊断（rust-analyzer、pyright、
typescript-language-server、gopls、clangd、jdtls、
vue-language-server）、用于批量分析的 RLM 会话、MCP 协议、HTTP/SSE
运行时 API、持久任务队列、面向 Zed 的 ACP 适配器、SWE-bench 导出，
以及带缓存命中/未命中拆分的实时成本跟踪。

## 一段话讲清架构

`codesmith`（单一二进制）→ 基于行的交互 REPL ↔ 异步引擎 ↔ OpenAI 兼容
流式客户端。工具调用经由一个类型化
注册表（shell、文件操作、git、web、子代理、MCP、RLM）路由，结果
流回转录。引擎管理会话状态、回合跟踪、持久任务队列，以及一个 LSP
子系统 —— 它在下一个推理步骤之前把编辑后诊断喂入模型的上下文。

完整讲解见 [ARCHITECTURE.md](ARCHITECTURE.md)。

## 子代理：并发后台执行

CodeSmith 可以派发多个并行运行的子代理 —— 就像一个并发任务队列：

- **非阻塞启动。** `agent_open` 立即返回。子代理获得自己全新的上下文
  和工具注册表，独立运行。父代理继续自己的工作。
- **后台执行。** 子代理并发执行（默认上限：10，可配置到 20）。引擎
  管理这个池 —— 无需轮询循环。
- **一个 turn，一次扇出。** 同一条助手消息里的多次派生会一起启动各自的子级：
  派发批次才是让上限有意义的东西，所以每 turn 只发一个的写法无论上限多高都会
  把扇出串行化。派生不询问审批（`agent_run` 的前台形式也一样）—— 子级继承父级的
  姿态，非 auto 父级的子级为自己的读写运行在 `permission_mode: "ask"` 下。
- **完成通知。** 子代理完成时，运行时会向父代理的转录注入一个
  `<codesmith:subagent.done>` 哨兵标记。人类可读的摘要 —— 包括
  子代理的发现、改动的文件以及任何风险 —— 位于紧邻哨兵标记的上一
  行。父模型读取该摘要并整合发现，无需额外的工具调用。
- **有界的结果检索。** 完整的子代理转录留在 `transcript_handle`
  之后，通过 `agent_eval` 访问。当摘要不够用时，父代理调用
  `handle_read` 获取切片、行范围或 JSONPath 投影 —— 既让父代理
  上下文保持精简，又不失去对细节的访问。

完整的子代理参考见 [SUBAGENTS.md](SUBAGENTS.md)。
