# 配置

codesmith 从一个 TOML 文件加上环境变量中读取配置。
进程启动时，如果存在工作区本地的 `.env` 文件，也会将其加载。
请使用纳入版本控制的 `.env.example` 作为模板；将其复制为 `.env`，
然后只编辑你需要的 provider 和安全相关选项。

## 配置预设（Configuration Presets）—— 从这里开始

刚接触 codesmith？你只需要一个键。`preset` 选择一个层层递进的档位，
为本文档中的大部分开关提供基线值：

```toml
preset = "simple"      # Pi 式极简：9 个核心工具，无任何后台消耗
preset = "full"        # 出厂默认：稳定功能全开（20 子代理、LSP 警告、沙箱运行时等）
preset = "experiment"  # 全部开启，含预览特性与侵入式机制
```

- **基线而非覆盖**：档位只填充你未显式设置的键。`preset = "simple"`
  加上 `[lsp] enabled = true` 仍会保留 LSP 开启。显式配置、CLI 旗标
  与环境变量永远优先。
- **`diy`**：当任何显式键与所选档位的值不同时，生效档位会显示为
  `diy`（可在 `doctor`、启动日志与 `/preset list` 中看到）。`diy`
  不可被选择——它是派生状态。
- `all` 选中的开关与 `full` 相同，并且是把终端 REPL 换成桌面 UI 的那个
  选择。`middle` 是 `full` 的旧名（2026-12-07 改名）：仍写着它的配置会以
  `full` 启动。
- 选择优先级：`--preset`（或 `CODESMITH_PRESET`）> config.toml 的
  `preset` 键 > settings.toml 中持久化的上次 `/preset` 选择 > `full`。
- 用 `codesmith preset show` 查看治理开关矩阵；完整档位文档
  （含自定义预设文件）见
  [PRESETS_cn.md](PRESETS_cn.md)。改名前的写法（`mode` 键、`--mode`、
  `minimal`/`balanced`/`maximal`）仍作为弃用别名有效。

## 配置查找位置

默认配置路径：`~/.codesmith/config.toml`


覆盖方式：

- CLI：`codesmith --config /path/to/config.toml`
- 环境变量：`CODESMITH_CONFIG_PATH=/path/to/config.toml`

如果两者都设置了，`--config` 优先。环境变量覆盖在文件加载之后应用。

当 `CODESMITH_CONFIG_PATH` 指向的文件不存在、而 `~/.codesmith/config.toml`
存在时，会改为加载家目录的这份配置。`--config` 不会这样回退：文件不存在就加载
默认值。该回退只影响读取。各自独立解析路径的写入方——首次运行模板、工作区信任
存储、`codesmith auth set`——仍然指向 `CODESMITH_CONFIG_PATH` 指定的文件：交互式
启动会在那里创建文件，信任决定也记录在那里，而不是记录在被读取的家目录配置里。

统一的解析顺序（优先级从高到低）：

1. CLI 参数（`--provider`、`--model`、`--approval-policy` 等）
2. 配置文件值——先应用选中的 `[profiles.<name>]` 档案覆盖文件顶层键，
   再在其上合并项目级 overlay
3. API 密钥回退链（在任何显式 CLI `--api-key` 之后，按调用方区分）：
   运行时客户端构造（REPL、`exec`、`serve`）按 `config -> env -> store`；
   `codesmith auth status` 与库级 runtime-options 解析器按
   `config -> store -> env`
4. 托管配置（`managed_config_path`，默认
   `/etc/codesmith/managed_config.toml`），在用户 + 环境变量值之后应用
5. requirements 校验（`requirements_path`，默认
   `/etc/codesmith/requirements.toml`），可在启动时拒绝最终结果

base URL 与 API 密钥一样以配置文件优先：CLI 参数 → 配置文件 →
`<PROVIDER>_BASE_URL` → 内置默认值。环境里残留的旧 `<PROVIDER>_BASE_URL`
不再覆盖配置文件里写明的地址。`CODESMITH_BASE_URL` 是例外：它仍优先于配置
文件，因为它是启动器转发顶层 `--base-url` 的通道。在 shell 里 export 了它的
DeepSeek 用户，配置文件里的 `base_url` 仍会被它覆盖。

`codesmith config dump` 打印当前工作区下整套叠加后的结果，密钥已脱敏。

`docs/schemas/config.schema.json` 是 CLI 从 `config.toml` 读取的键（含档案）
的 JSON Schema（draft 2020-12），由配置模型生成——可让编辑器的 TOML schema
支持据此补全与校验。它落后于模型时会有测试失败。只有 app server 读取的键
（`log_level`、`[hook_sinks]` 等）与工作区信任表 `[projects]` 不在其中。

没人读取的键会被点名，而不是被静默丢弃：加载的文件（顶层、任一表或
`[profiles.<name>]` 条目）里若有 CodeSmith 任何部分都不读取的键——例如拼写
错误的 `aproval_mode`，或新旧版本使用过的键——启动时会在 stderr 输出一行
`warning: config.toml has keys CodeSmith does not read …`，`codesmith doctor`
也会列出这些键（`doctor --json` 中为 `config_unknown_keys`）。这些键被忽略，
运行照常继续；目前是告警，尚不拒绝。

### 按项目叠加

当 codesmith 在包含 `<workspace>/.codesmith/config.toml` 文件的工作区中启动时，
该文件中声明的值会合并到全局配置之上。overlay 只在工作区通过启动
信任边界**之后**才会读取——与放行工作区 `.env` 文件的是同一道门——
因此不可信的克隆无法操纵初始化。传入 `--no-project-config` 可在单次
启动时跳过该叠加。

项目叠加中支持的键（仅限顶层字段）：

| 键 | 作用 |
|---|---|
| `model` | 覆盖 `default_text_model` |
| `reasoning_effort` | 为复杂仓库强制使用 `"high"` / `"max"` |
| `approval_policy` | 只能收紧——见下文 |
| `sandbox_mode` | 只能收紧——见下文 |
| `notes_path` | 将笔记保留在仓库内 |
| `personality` | 按仓库的语气/风格叠加（`"calm"` / `"playful"`） |
| `max_subagents` | 为受限仓库钳制并发数（钳制在 1..=20） |
| `allow_shell` | 设为 `false` 以关闭 shell 工具访问 |
| `instructions` | **整体替换**用户数组；`instructions = []` 为该仓库清空列表 |

`approval_policy` 与 `sandbox_mode` 只允许朝收紧方向移动：项目可以把
`on-request` 收成 `never`、把 `workspace-write` 收成 `read-only`，但绝不
能放宽用户的设置；`external-sandbox` 仅在用户配置已经使用它时才被接受。
非收紧方向的值会被忽略并在 stderr 给出警告。无头（headless）子命令
对自己的文件读取应用同样的规则，并额外接受项目文件中的 `output_mode`、
`log_level`、`[tools]` 表以及各 provider 的 `model` 覆盖。

项目作用域中被拒绝的键：`provider`、`api_key`、`base_url` 和
`mcp_config_path` 会被忽略并在 stderr 给出警告。否则一个恶意项目文件
可以通过替换用户的凭据和目标主机把提示词外传到仿冒端点，或让 MCP
加载器指向一个以用户身份启动任意 stdio 服务器的配置。其余一切
（凭据、端点、`custom_provider`、遥测、`[network]`、`[skills]`、
`[lsp].servers`、`[edit]`、`[snapshots]` 等）保持为用户全局配置。
如果你的仓库需要更多，请提交一个 issue 描述具体使用场景。

`codesmith` 二进制使用同一个配置文件，
用于 provider 认证和模型默认值。`codesmith auth set --provider <id>`
将密钥保存到 `~/.codesmith/config.toml`，而 `codesmith --model <model>`
会解析为会话的 `CODESMITH_MODEL`。

凭证查找在任何显式 CLI `--api-key` 之后按调用方区分：运行时客户端构造
（REPL、`exec`、`serve`）按 `config -> env -> store` 解析
（`[[providers.custom]]` 路由没有按 id 的环境变量槽位，按
`config -> store` 解析），而 `codesmith auth status` 与库级
runtime-options 解析器按 `config -> store -> env` 探测。运行
`codesmith auth status` 可以查看当前活跃 provider 的配置文件、凭据存储
后端、环境变量、胜出来源以及末四位标签，而不会打印密钥本身。该命令只
探测当前活跃 provider 的存储条目。

对于托管型、通用 OpenAI 兼容型或自托管 provider，可以设置
`provider = "nvidia-nim"`、`"openai"`、`"atlascloud"`、`"wanjie-ark"`、
`"volcengine"`、`"openrouter"`、`"xiaomi-mimo"`、`"novita"`、`"fireworks"`、
`"siliconflow"`、`"moonshot"`、`"sglang"`、`"vllm"`、`"ollama"` 或
`"anthropic"`，或者传递 `codesmith --provider <name>`。
关于逐个 provider 的注册信息（包括认证变量、默认 base URL、模型 ID
和能力元数据），请参阅 [PROVIDERS.md](PROVIDERS.md)。
`codesmith auth set` 将 provider 凭证保存到共享的用户配置中；解析出的密钥、
base URL、provider 和模型会在会话启动时从中读取。使用
`codesmith auth set --provider nvidia-nim --api-key "YOUR_NVIDIA_API_KEY"` 或
`codesmith auth set --provider openai --api-key "YOUR_OPENAI_COMPATIBLE_API_KEY"` 或
`codesmith auth set --provider atlascloud --api-key "YOUR_ATLASCLOUD_API_KEY"` 或
`codesmith auth set --provider wanjie-ark --api-key "YOUR_WANJIE_API_KEY"` 或
`codesmith auth set --provider xiaomi-mimo --api-key "YOUR_XIAOMI_KEY"` 或
`codesmith auth set --provider fireworks --api-key "YOUR_FIREWORKS_API_KEY"` 或
`codesmith auth set --provider siliconflow --api-key "YOUR_SILICONFLOW_API_KEY"`
保存 provider 密钥。通用 `openai` provider 默认使用
`https://api.openai.com/v1`，接受 `OPENAI_BASE_URL`，默认模型为
`gpt-5`。将 `OPENAI_BASE_URL` 指向第三方网关时需要显式指定模型
（`OPENAI_MODEL`、`--model` 或 `[providers.openai].model`）；
否则启动会快速失败，而不是将 provider 默认模型发送给无法提供
该模型的网关。`atlascloud` 默认使用
`https://api.atlascloud.ai/v1`，接受 `ATLASCLOUD_BASE_URL`，并使用
`deepseek-ai/deepseek-v4-flash` 作为默认模型。`wanjie-ark` 指向
Wanjie Ark 的 OpenAI 兼容端点
`https://maas-openapi.wanjiedata.com/api/v1`，默认使用 `deepseek-reasoner`，
并且模型 ID 原样透传，因为 Wanjie 的模型访问是账户作用域的。
SGLang、vLLM 和 Ollama 是自托管的，默认可以在没有 API 密钥的情况下
运行。Ollama 默认使用 `http://localhost:11434/v1`，并原样发送诸如
`codesmith-coder:1.3b` 或 `qwen2.5-coder:7b` 的模型标签。自托管 provider
和环回自定义 URL（`localhost`、`127.0.0.1`、`[::1]`、`0.0.0.0`）不会
读取密钥存储，除非显式要求 API 密钥认证；当本地服务器确实需要
bearer 认证时，请使用环境变量或配置文件中的密钥。
SiliconFlow 默认使用 `https://api.siliconflow.com/v1`，接受
`SILICONFLOW_BASE_URL`，并默认使用 `deepseek-ai/DeepSeek-V4-Pro`。
当用户需要区域端点时，仍可显式配置
`https://api.siliconflow.cn/v1`。

### 自定义 OpenAI 兼容网关

对于实现了 OpenAI Chat Completions API 的第三方服务，使用内置的
`openai` provider 名称，并将其 provider 表指向该网关：

```toml
provider = "openai"
default_text_model = "your-model-id"

[providers.openai]
api_key = "YOUR_OPENAI_COMPATIBLE_API_KEY"
base_url = "https://your-gateway.example/v1"
```

不要发明自定义 provider 名称；`provider` 必须是上面列出的已知
provider 之一。将端点放在 `[providers.openai]` 之下，而不是顶层
`base_url`（顶层键只作用于 `deepseek` provider），这样 OpenAI 兼容
provider 才能收到它。
`default_text_model` 是发送给网关的模型 ID；如果在一个配置中保留
多个 provider 表，可以使用 `[providers.openai].model` 作为 OpenAI
provider 专属的覆盖值。

当网关背后的模型与模型名所暗示的不一致时（静态表看不穿的别名），
有两个可选键可以如实描述它：

```toml
[providers.openai]
display_model = "GLM-4.6 (BigModel)"   # REPL 原样打印的名称
context_window = 131072                # 后端真正接受的 token 数
```

`display_model` 只影响呈现：banner、状态行、`/status`、`/model` 打印该
字符串，而请求载荷、会话元数据和日志仍保留真实模型 id。`context_window`
是唯一的有效窗口：它驱动 `🧭` 分母、`/context`、`/tokens`、
`doctor --json` 的 `capability.context_window`、自动压缩阈值，以及引擎的
容量预检与压缩限额。未设置时按 provider 能力（Anthropic 200,000、
Ollama 8,192 等）→ 静态模型名表（例如任何 `claude-*` id 都会解析为
200,000）→ 128K 兜底的顺序解析。两个键都属于 provider，因此在该 provider
上 `/model` 切换到别的 id 后依然生效。

#### 自定义 provider 注册表（`[[providers.custom]]`）

当网关需要自己的 provider 身份而不是借用 `openai` 时，可以在
`[[providers.custom]]` 下声明它，并用顶层 `custom_provider` 选择器选中：

```toml
custom_provider = "my-gateway"

[[providers.custom]]
id = "my-gateway"
api_key = "YOUR_GATEWAY_KEY"
base_url = "https://gw.internal.example/v1"
model = "glm-5"
# auth_mode = "bearer"                    # 可选
# http_headers = { "X-Gateway-Route" = "dev" }
# vision = true                           # 可选；默认 false
# display_model = "GLM-4.6 (BigModel)"    # 可选；REPL 原样打印
# context_window = 131072                 # 可选；后端真正接受的 token 数
```

规则：`id` 必填且唯一；不得与内置 provider 名冲突——内置选择器保持
权威。每个条目自包含（自己的凭据、端点、模型、请求头），设置
`custom_provider` 后对该进程覆盖 `provider`。自定义网关在静态视觉
矩阵中没有条目，因此内联图片需要显式 `vision = true`。可通过
`codesmith config set providers.custom.<id>.<field> <value>` 逐字段
写入；不支持整表重写。

当 Ollama、SGLang 和 vLLM 等本地 HTTP 端点使用 localhost 或环回地址时，
默认是允许的。面向自托管或局域网运行时的非本地 `http://` base URL
（例如局域网内的 vLLM 主机 `http://192.168.0.110:8000/v1`）也会直接
接受——不存在 insecure-HTTP 的开关环境变量。面向互联网的网关请使用
`https://`。

#### Turn 执行器选择（`turn_executor`）

一个循环实现驱动所有 agent（主 turn 与每个进程内子代理）：引擎在每个
turn 从 turn-executor 注册表
（`crates/agent-runtime/src/engine/executor_composition.rs`）解析选定的
factory。顶层选择键为

```toml
turn_executor = "builtin"   # 默认值；生产的 HostAgentExecutor 循环
turn_executor = "rhai"      # 运行某个 mod 的 loop 脚本（register_loop）
```

子代理可按 agent 类型覆盖循环（键为类型名，值同一 id 空间）：

```toml
[subagents.executors]
explore = "rhai"   # explore 子代理跑脚本循环
# 没有条目的类型跑会话的 turn_executor
```

主 turn 恒跑会话的 `turn_executor`（它没有 agent 类型）。覆盖在 CLI
spawn 路径生效；脚本循环自己的 `spawn_child` 子代理无论如何都留在脚本
循环上。未知 id 在子代理 turn 装配处报与未知 `turn_executor` 相同的响亮
解析错误——从不在配置装载时校验，因为 dylib 贡献的 id 要等其扩展装载后
才可解析。

只有进程内已注册的 id 才有效——常驻的 `builtin` 与 `rhai`，加上任何
host 注册或 dylib 贡献的 id；注册表的存在让替代循环能以注册条目落地，
而不是分叉引擎或第二条子代理循环。未知 id 在 turn 装配时响亮报错
（`turn_executor: no turn executor registered for '…'`，带已注册 id 与
补救说明）——配置值错误时是首个 turn 报错，从不在配置装载时，因为
dylib 贡献的 id 要等其扩展装载后才可解析；会话中途注册消失同样在
turn 装配时报错，子代理的 turn 按其既有的失败契约失败（什么都不跑）。

`"rhai"` 是脚本驱动的循环：turn 运行某个 mod 经 `register_loop("main")`
声明的入口（见 MODS_cn.md "编写 loop 脚本"）；脚本的每次能力调用执行的
都是宿主的步骤服务，因此流式、审批、沙箱与事件瀑布全部继承。其设置在
`[rhai_loop]` 表：

```toml
[rhai_loop]
mod = "react-min"   # 固定承载 loop 的 mod id（默认：第一个 register_loop 的 mod）
timeout_secs = 3600 # 单个 turn 脚本执行的墙钟预算
```

选中 `"rhai"` 而没有已装载的 loop mod 时，在 turn 装配处响亮失败。
从 Rust 扩展侧包裹 run 是组合半边
`register_around_turn`（`docs/EXTENSIONS_cn.md`，主 turn 与每个子代理
turn 都会被包裹），不是这个键。

#### 压缩策略选择（`[compaction] strategy`）

自动压缩的决策可插拔：`"builtin"`（默认——编译内建算法）或某个 mod
经 `register_compaction_strategy` 注册的名称（见 MODS_cn.md "编写压缩
策略"）。mod 拥有纯决策（触发公式、保留多少、摘要指令）；宿主拥有
效果与免疫区（配对不变量、append-only 存储、摘要 LLM 调用、断路器）。

```toml
[mods]
builtin = ["compact-pi"]   # 按 id 装载 opt-in 内置策略 mod

[compaction]
strategy = "compact-pi"    # 选中它（默认 "builtin"）
```

#### 摘要模型（`[compaction] summary_model`）

摘要 LLM 调用可走独立的（通常更便宜的）模型，会话模型继续驱动对话
——dsh 的 `summarizationModel` 姿态。默认不设（会话模型自己写摘要）。
模型不同时，摘要输入限额按摘要模型自己的上下文窗口预算。

```toml
[compaction]
summary_model = "deepseek-v3.2-128k"
```

名称在压缩时对已装载 mod 解析——策略集是会话状态（mod 围绕配置装载与
重载），因此不同于 `turn_executor`，无法在配置装载时校验。未知名是
每次尝试的大声错误并回落内建算法：压缩是安全机制，配置笔误不能卡死
它。opt-in 内置 mod（改变行为的移植实现：策略、替换、loop）仅在
`[mods] builtin` 列名时装载——列出的 id 匹配不到 opt-in 内置 mod 会让
启动审计大声失败。


需要额外请求头的第三方 OpenAI 兼容网关，可以在顶层或 provider 表
（如 `[providers.deepseek]`）下设置
`http_headers = { "X-Model-Provider-Id" = "your-model-provider" }`。
配置后，codesmith 会在模型 API 请求中发送这些自定义请求头。等价的
环境变量覆盖是 `CODESMITH_HTTP_HEADERS`，使用逗号分隔的 `name=value`
对，例如 `X-Model-Provider-Id=your-model-provider,X-Gateway-Route=dev`。
`Authorization` 和 `Content-Type` 由客户端管理，不会被此设置覆盖。

### 视觉模型

CodeSmith 的聊天 provider 和 `image_analyze` 工具是分开配置的。
主聊天路径仍然是所选的文本/工具 provider；当启用 `vision_model`
功能时，图像分析通过 `[vision_model]` 运行。

小米当前的图像理解文档中包含用于图像输入的 `mimo-v2.5`。
要在 `image_analyze` 中使用 MiMo，请显式配置视觉模型：

```toml
[features]
vision_model = true

[vision_model]
model = "mimo-v2.5"
api_key = "YOUR_XIAOMI_KEY"
base_url = "https://api.xiaomimimo.com/v1"
```

### 辅助模型

`[utility_model]` 指定一个廉价/快速的次级 LLM 用于后台辅助，
让主模型的预算花在实际对话上：

- Workshop 大输出综合：超过 `large_output_threshold_tokens`
  阈值的工具结果由该模型压缩；只有综合结果进入父上下文——原始文本不再
  保留，需要原文的调用方以 `raw = true` 重跑该调用（可绕过路由）
- 自动路由分类（`/model auto` 和子代理路由）
- Flash seam 默认值（`[context] seam_model`，当该键未设置时）

当该表缺失时，每个辅助任务都使用主模型——对单模型配置而言
行为不变。

```toml
[utility_model]
model = "deepseek-v4-flash"        # required: setting the table enables it
# provider = "openai"              # optional: defaults to the main provider
# api_key = "YOUR_API_KEY"         # optional: defaults to the main api_key
# base_url = "https://..."         # optional: defaults to the main base_url
```

相同 provider 的配置会复用主客户端并按请求覆盖模型；不同的
`provider` 则会构建一个专门的第二个客户端（例如主模型 = anthropic，
辅助模型 = deepseek），此时需要自己的 `api_key`——一家厂商的密钥
永远不会被发送给另一家。模型 id 也可以通过 `CODESMITH_UTILITY_MODEL`
环境变量设置。

### 代码索引

`[index]` 配置按工作区持久化的代码索引，它支撑 `symbol_search` 和
`find_references` 工具（参见 `docs/INDEX.md`）。该表是可选的——
缺失时表示启用，使用内置的 `tree-sitter` 后端支持 rust/python/js/ts/go，
SQLite 存储位于 `~/.codesmith/index/<workspace>/`，并在每次查询时进行
惰性增量刷新（没有文件监视器）：

```toml
[index]
enabled = true              # master switch (CODESMITH_INDEX_ENABLED)
refresh_budget_ms = 2000    # per-query incremental refresh budget

[index.symbols]
backend = "tree-sitter"     # backend id (CODESMITH_INDEX_SYMBOLS_BACKEND)
[index.symbols.languages]   # per-language switches, absent = enabled
python = false              # e.g. skip python
```

设置 `enabled = false`（或 `[index.symbols] enabled = false`）会将
这两个工具从会话目录中完全移除。`[index.semantic]` 是为基于嵌入的
搜索预留的接缝（seam），但尚无内置后端——请保持禁用。

要在解析出的路径上初始化 MCP 和 skills 目录，请运行 `codesmith setup`。
只搭建 MCP，请运行 `codesmith mcp init`。

注意：setup、doctor、mcp、features、sessions、resume/fork、exec、review、
eval、auth、config、model、thread、sandbox、app-server、mcp-server 和
completion 都是同一个 `codesmith` 二进制文件的子命令；不带子命令运行
`codesmith`（可选地带 `--prompt`）会启动交互式 REPL。

### 更新

CodeSmith 不会自行检查新版本；需要时运行 `codesmith update`
（或 `codesmith update --check`）。`CODESMITH_RELEASE_BASE_URL`
可让该命令指向发布镜像（见下文环境变量列表）。

## 配置档案（Profiles）

你可以在同一个文件中定义多个 profile：

```toml
api_key = "PERSONAL_KEY"
default_text_model = "deepseek-v4-pro"

[profiles.work]
api_key = "WORK_KEY"
base_url = "https://api.deepseek.com/beta"

[profiles.nvidia-nim]
provider = "nvidia-nim"
api_key = "NVIDIA_KEY"
base_url = "https://integrate.api.nvidia.com/v1"
default_text_model = "deepseek-ai/deepseek-v4-pro"

[profiles.fireworks]
provider = "fireworks"
default_text_model = "accounts/fireworks/models/deepseek-v4-pro"

[profiles.siliconflow]
provider = "siliconflow"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.siliconflow.providers.siliconflow]
base_url = "https://api.siliconflow.com/v1"

[profiles.openai-compatible]
provider = "openai"

[profiles.openai-compatible.providers.openai]
base_url = "https://openai-compatible.example/v4"
model = "glm-5"

[profiles.atlascloud]
provider = "atlascloud"

[profiles.atlascloud.providers.atlascloud]
base_url = "https://api.atlascloud.ai/v1"
model = "deepseek-ai/deepseek-v4-flash"

[profiles.sglang]
provider = "sglang"
base_url = "http://localhost:30000/v1"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.vllm]
provider = "vllm"
base_url = "http://localhost:8000/v1"
default_text_model = "deepseek-ai/DeepSeek-V4-Pro"

[profiles.ollama]
provider = "ollama"
base_url = "http://localhost:11434/v1"
default_text_model = "codesmith-coder:1.3b"
```

通过以下方式选择 profile：

- CLI：`codesmith --profile work`
- 环境变量：`CODESMITH_PROFILE=work`

如果选择了不存在的 profile，codesmith 会报错退出并列出可用的 profile。

## 环境变量

大多数运行时环境变量会覆盖配置值。API 密钥变量排在已保存配置之后，provider 的
`<PROVIDER>_BASE_URL` 也是如此，`CODESMITH_BASE_URL` 是例外（见上文解析顺序）。
运行时客户端构造先于凭据存储查询 API 密钥变量（`config -> env -> store`），而
`auth status` 与库级解析器先探测存储、再探测环境变量。

应用级变量统一使用 `CODESMITH_*` 前缀：

- `CODESMITH_PROVIDER` —
  `deepseek|nvidia-nim|openai|atlascloud|wanjie-ark|volcengine|openrouter|xiaomi-mimo|novita|fireworks|siliconflow|moonshot|sglang|vllm|ollama|anthropic`
- `CODESMITH_MODEL` — 当前活跃 provider 的默认模型
- `CODESMITH_BASE_URL` — 当前活跃 provider 的 base URL；先于 config.toml
  读取（它转发顶层 `--base-url`）

其余应用级变量：

- `CODESMITH_API_KEY`
- `CODESMITH_CUSTOM_PROVIDER`（按 id 选择一个 `[[providers.custom]]` 条目；覆盖 `CODESMITH_PROVIDER`）
- `CODESMITH_AUTH_MODE`（`api_key` | `bearer` | `none` | `off` | `kimi_oauth`；对应 `auth_mode` 配置键，并接受与其相同的备选拼写）
- `CODESMITH_PROFILE`（选择一个 `[profiles.<name>]` 档案）
- `CODESMITH_PRESET`（选择配置预设档位；取值同 `preset` 键）
- `CODESMITH_OUTPUT_MODE`
- `CODESMITH_TELEMETRY`（`1`/`true` 开启仅本地遥测）
- `CODESMITH_YOLO`（`1`/`true` 自动批准全部工具调用）
- `CODESMITH_HTTP_HEADERS`（自定义模型请求头，逗号分隔的 `name=value` 对）
- `NVIDIA_API_KEY` 或 `NVIDIA_NIM_API_KEY`（当 provider 为 `nvidia-nim` 时首选；回退到 `CODESMITH_API_KEY`。刻意不复用 `DEEPSEEK_API_KEY`——DeepSeek 签发的凭据不应被发送到 NVIDIA 端点）
- `NVIDIA_NIM_BASE_URL`、`NIM_BASE_URL` 或 `NVIDIA_BASE_URL`
- `NVIDIA_NIM_MODEL`
- `OPENAI_API_KEY`
- `OPENAI_BASE_URL`
- `OPENAI_MODEL`
- `ATLASCLOUD_API_KEY`
- `ATLASCLOUD_BASE_URL`
- `ATLASCLOUD_MODEL`
- `WANJIE_ARK_API_KEY`、`WANJIE_API_KEY` 或 `WANJIE_MAAS_API_KEY`
- `WANJIE_ARK_BASE_URL`、`WANJIE_BASE_URL` 或 `WANJIE_MAAS_BASE_URL`
- `WANJIE_ARK_MODEL`、`WANJIE_MODEL` 或 `WANJIE_MAAS_MODEL`
- `VOLCENGINE_API_KEY`、`VOLCENGINE_ARK_API_KEY` 或 `ARK_API_KEY`
- `VOLCENGINE_BASE_URL`、`VOLCENGINE_ARK_BASE_URL` 或 `ARK_BASE_URL`
- `VOLCENGINE_MODEL` 或 `VOLCENGINE_ARK_MODEL`
- `OPENROUTER_API_KEY`
- `OPENROUTER_BASE_URL`
- `XIAOMI_MIMO_API_KEY`、`XIAOMI_API_KEY` 或 `MIMO_API_KEY`
- `XIAOMI_MIMO_BASE_URL` 或 `MIMO_BASE_URL`
- `XIAOMI_MIMO_MODEL` 或 `MIMO_MODEL`
- `NOVITA_API_KEY`
- `NOVITA_BASE_URL`
- `FIREWORKS_API_KEY`
- `FIREWORKS_BASE_URL`
- `SILICONFLOW_API_KEY`
- `SILICONFLOW_BASE_URL`
- `SILICONFLOW_MODEL`
- `MOONSHOT_API_KEY` 或 `KIMI_API_KEY`
- `MOONSHOT_BASE_URL` 或 `KIMI_BASE_URL`
- `MOONSHOT_MODEL`、`KIMI_MODEL_NAME` 或 `KIMI_MODEL`
- `SGLANG_BASE_URL`
- `SGLANG_MODEL`
- `SGLANG_API_KEY`（可选；许多 localhost SGLang 服务器不需要认证）
- `VLLM_BASE_URL`
- `VLLM_MODEL`
- `VLLM_API_KEY`（可选；许多 localhost vLLM 服务器不需要认证）
- `OLLAMA_BASE_URL`
- `OLLAMA_MODEL`
- `OLLAMA_API_KEY`（可选；许多 localhost Ollama 服务器不需要认证）
- `ANTHROPIC_API_KEY`（别名 `CLAUDE_API_KEY`）
- `ANTHROPIC_BASE_URL`
- `CODESMITH_LOG_LEVEL`（`info`/`debug`/`trace` 启用轻量详细控制台输出；该值同时也是 `~/.codesmith/logs/` 下文件日志的级别——RUST_LOG 风格的指令，默认 `info`，`--verbose` 会把它提到 `debug`。仅在未设置 `CODESMITH_LOG_LEVEL` 时才参考 `RUST_LOG`；`CODESMITH_FILE_LOG=off` 关闭文件日志。见 `docs/OPERATIONS_RUNBOOK.md`。）
- `CODESMITH_SKILLS_DIR`
- `CODESMITH_MCP_CONFIG`
- `CODESMITH_NOTES_PATH`
- `CODESMITH_MEMORY`（`1|on|true|yes|y|enabled` 开启用户记忆）
- `CODESMITH_MEMORY_PATH`
- `CODESMITH_DISABLE_AUTO_MEMORY`（`1`/`true` 退出默认开启的用户记忆；记忆级联中优先级最高的一步）
- `CODESMITH_SIMPLE`（`1`/`true` 精简模式——裁剪功能并关闭记忆）
- `CODESMITH_REMOTE` / `CODESMITH_REMOTE_MEMORY_DIR`（远程模式；只有显式设置记忆目录时记忆才保持开启）
- `CODESMITH_ALLOW_SHELL`（`1`/`true` 启用）
- `CODESMITH_APPROVAL_POLICY`（`on-request|untrusted|never|auto|suggest`）
- `CODESMITH_SANDBOX_MODE`（`read-only|workspace-write|danger-full-access|external-sandbox`）
- `CODESMITH_SANDBOX_BACKEND` / `CODESMITH_SANDBOX_URL` / `CODESMITH_SANDBOX_API_KEY`
  （外部沙箱后端：`none` | `opensandbox`；URL 默认 `http://localhost:8080`，
  密钥以 Bearer token 发送）
- `CODESMITH_SANDBOX_ENABLED`、`CODESMITH_SANDBOX_FAIL_IF_UNAVAILABLE`、
  `CODESMITH_SANDBOX_ENABLED_PLATFORMS`、`CODESMITH_SANDBOX_EXCLUDED_COMMANDS`、
  `CODESMITH_AUTO_ALLOW_BASH_IF_SANDBOXED`、`CODESMITH_PREFER_BWRAP`
  （`[sandbox]` 表的字段级覆盖；参见 [SANDBOX_cn.md](SANDBOX_cn.md)）
- `CODESMITH_SEARCH_PROVIDER` / `CODESMITH_SEARCH_API_KEY`（覆盖 `[search]` 表）
- `CODESMITH_CORS_ORIGINS`（逗号分隔的额外 CORS origin，用于 `serve --http`；
  优先级介于 `--cors-origin` 与 `[runtime_api].cors_origins` 之间）
- `CODESMITH_PROVIDERS_MANIFEST`（覆盖内置 `providers.toml` 清单的路径）
- `CODESMITH_MANAGED_CONFIG_PATH`
- `CODESMITH_REQUIREMENTS_PATH`
- `CODESMITH_MAX_SUBAGENTS`（钳制在 `1..=20`）
- `CODESMITH_TASKS_DIR`（运行时任务队列/产物存储，默认为
  `~/.codesmith/tasks`；v0.10–v0.12 写在 `~/.codesmith/.codesmith/` 下的
  snapshots/、tasks/、clipboard-images/ 会在下一次启动时上移到
  `~/.codesmith/`——只到默认位置，不参考 `CODESMITH_TASKS_DIR`）
- `CODESMITH_HOME`（覆盖基础数据目录；默认为 `~/.codesmith`）
- `CODESMITH_RELEASE_BASE_URL`（发布资源镜像，供 `codesmith update` 使用）
- `CODESMITH_AUTOMATIONS_DIR`（覆盖 automations 存储目录；默认使用
  `~/.codesmith/automations`）
- `CODESMITH_CAPACITY_ENABLED`
- `CODESMITH_CAPACITY_LOW_RISK_MAX`
- `CODESMITH_CAPACITY_MEDIUM_RISK_MAX`
- `CODESMITH_CAPACITY_SEVERE_MIN_SLACK`
- `CODESMITH_CAPACITY_SEVERE_VIOLATION_RATIO`
- `CODESMITH_CAPACITY_REFRESH_COOLDOWN_TURNS`
- `CODESMITH_CAPACITY_REPLAN_COOLDOWN_TURNS`
- `CODESMITH_CAPACITY_MAX_REPLAY_PER_TURN`
- `CODESMITH_CAPACITY_MIN_TURNS_BEFORE_GUARDRAIL`
- `CODESMITH_CAPACITY_PROFILE_WINDOW`
- `CODESMITH_CAPACITY_PRIOR_CHAT`
- `CODESMITH_CAPACITY_PRIOR_REASONER`
- `CODESMITH_CAPACITY_PRIOR_V4_PRO`
- `CODESMITH_CAPACITY_PRIOR_V4_FLASH`
- `CODESMITH_CAPACITY_PRIOR_FALLBACK`
- `SSL_CERT_FILE` — 企业代理 / TLS 检测 MITM 用户将其指向一个
  PEM 捆绑包（或单个 DER 证书），这些证书会被添加到平台系统信任库
  旁边。失败会记录警告并继续——现有的系统根证书仍然适用。

### 指令来源（`instructions = [...]`）

添加一组额外的系统提示词来源，它们会按声明顺序与自动加载的
`AGENTS.md` 拼接在一起：

```toml
instructions = [
    "./AGENTS.md",
    "~/.codesmith/global.md",
    "~/team/agents-shared.md",
]
```

规则：

- 路径会经过 `expand_path` 处理，因此 `~` 和环境变量都可用。
- 每个文件上限为 100 KiB；超限的文件会被截断并加上 `[…elided]`
  标记，而不是被跳过。
- 缺失的文件会被跳过并记录一条 tracing 警告，因此过期的条目
  不会导致启动失败。
- 项目配置（`<workspace>/.codesmith/config.toml`）
  会整体**替换**用户数组而不是合并。如果两者都想要，请在项目数组中列出 `~/global.md`。在项目
  中设置 `instructions = []` 可为该仓库清空用户列表。

### 系统提示词自定义

系统提示词由可组合的层装配而成：工具分类法 → CodeSmith 宪法
（`base.md`）→ 个性叠加层 → 模式增量 → 审批策略，外加运行时小节
（项目上下文、skills、环境、instructions、memory）。其中三层可以在
`config.toml` 中由用户调整，这里按从最安全到最具侵入性的顺序排列：

```toml
# Voice and tone overlay: "calm" (default) or "playful".
# Presentation-only — it changes how the agent speaks, never
# what it does. Case-insensitive; invalid values fail startup
# validation. Project config may override it.
personality = "calm"

# Additional prompt sections appended after the assembled
# prompt. Entries are file paths (~ and env vars expanded),
# rendered in declared order.
append_system_prompt = ["~/.codesmith/extra-prompt.md"]

# Full system prompt override. Inline `system_prompt` wins over
# `system_prompt_file`. Replaces the built-in prompt entirely —
# append sections are still rendered after it.
# system_prompt = "You are a release engineering assistant..."
# system_prompt_file = "~/.codesmith/prompt.md"
```

优先使用 `instructions = [...]` 和 `append_system_prompt` 而不是完全
覆盖：它们能保持宪法（真实性、验证纪律、工具使用强制要求）、
工具分类法以及模式/审批层不变。设置 `system_prompt` /
`system_prompt_file` 会丢弃所有这些，模型因此失去根基——只在你确实
需要从头构建一个角色时才使用。在 REPL 中运行 `/system`（或
`/xitong`）可以查看最终装配的提示词并确认你的层已生效。

exec 模式 CLI 也接受一次性等价参数：
`--system-prompt` / `--system-prompt-file` 和
`--append-system-prompt` / `--append-system-prompt-file`。CLI 内联值
优先于文件值，文件值优先于配置。

### `/hooks` 列表

在 REPL 中运行 `/hooks`（或 `/hooks list`）可以查看每个已配置的
生命周期钩子（按事件分组），包括每个钩子的名称、命令预览、超时和
条件。`[hooks].enabled` 标志的状态会显示在顶部，因此当钩子被全局
禁用时一目了然。钩子在 `[[hooks.hooks]]` 条目下配置——完整的
schema、事件列表、条件和 I/O 契约请参阅
[docs/HOOKS.md](HOOKS.md)。

### 可变的 `message_submit` 钩子

`message_submit` 钩子在提交的消息被加入历史或发送给模型之前运行。
与仅观察的生命周期钩子不同，非后台的 `message_submit` 钩子可以
替换或阻止提交的文本。

```toml
[[hooks.hooks]]
event = "message_submit"
command = "~/.codesmith/hooks/inject-context.sh"
timeout_secs = 2
continue_on_error = true
```

钩子在 stdin 上接收 JSON：

```json
{
  "event": "message_submit",
  "text": "original user text",
  "session_id": "sess_12345678",
  "workspace": "/path/to/workspace",
  "mode": "agent",
  "model": "deepseek-chat",
  "total_tokens": 1234
}
```

如果钩子以退出码 `0` 退出并输出带有非空字符串 `text` 字段的 JSON，
该值会替换提交的文本：

```json
{ "text": "replacement user text" }
```

以 `0` 退出但 stdout 为空，或 stdout JSON 中没有 `text`，则保持当前
文本不变。JSON 的 `text` 字段不得为空；`{"text":""}` 会被视为无效
stdout 并被忽略。以 `2` 退出会在该轮开始前阻止提交；`reason` 字段、
stderr 或 stdout 可以提供在 REPL 中显示的状态消息。其他非零退出遵循
钩子的 `continue_on_error` 设置。当 `continue_on_error = true` 允许
提交继续时，超时和启动失败也会作为短暂的 REPL 状态消息显示。

多个 `message_submit` 钩子按配置顺序运行，每个钩子接收上一个钩子
产生的文本。标记为 `background = true` 的钩子仅用于观察，不能转换或
阻止消息。现有环境变量仍然可用。`shell_env` 钩子保持其现有的
`KEY=VALUE` stdout 契约；JSON stdout 契约仅适用于 `message_submit`。

`session_id` 字段（以及 `CODESMITH_SESSION_ID` 环境变量）携带的是
**临时性**的按构建遥测 id——它在每次会话启动时都会变化，不会跨
重启关联。要跨重启关联（resume、capacity 记忆连续性），请使用
`CODESMITH_THREAD_ID`，它携带持久线程 id，并且在结构化钩子载荷中也
以 `thread_id` 字段提供。

### 输入框暂存（`/stash`）

输入框暂存（Ctrl+S 存入 `~/.codesmith/composer_stash.jsonl`、
`/stash list`/`pop`/`clear`）是 ratatui 输入框的功能，已随 TUI 在
v0.10.0 中移除。在基于行的 REPL 中，`/stash` 会打印一条提示，
说明目前尚无行模式等价物。

## 设置文件（持久化 UI 偏好）

codesmith 还将用户偏好存储在：

- 平台配置目录下的 `deepseek/settings.toml`（Linux：`~/.config/deepseek/settings.toml`；macOS：`~/Library/Application Support/deepseek/settings.toml`）

值得注意的设置包括 `auto_compact`（默认 `true`，provider 中立）：
接近当前模型上限时会自动进行替换式压缩。触发点由唯一的有效上下文窗口
推出，并压在引擎容量预检放行的量之下——窗口减去预留输出、headroom 与
13K token 的缓冲，再除以保守估算的 3/2——因此在任何窗口大小上，干净的
自动压缩都先于强制紧急路径触发（1M 窗口在 482,554 token 触发，500K 在
149,221；128K 维持收紧后的 63,333）。需要保留稳定消息前缀以复用缓存的缓存优先
工作流可设置 `auto_compact = off`；手动 `/compact` 始终可用。你可以在
REPL 中使用 `/settings` 和 `/config`（交互式编辑器）查看或更新这些设置。

常用设置键：

基于行的 REPL 使用终端自身的颜色渲染；`theme` 和 `prompt_color` 只决定
强调色，`[status_icons]` 决定四个片段的图标。

- `theme`（`terminal`、`system`、`dark`、`light`、`grayscale`、
  `catppuccin-mocha`、`tokyo-night`、`dracula`、`gruvbox-dark`、`claude`、
  `matrix`、`solarized-light`；默认 `terminal`）：`terminal` 不自行绘制
  背景——各表面使用终端默认色，强调色使用 ANSI 命名色，因此 UI 会像
  CLI 输出一样继承终端正在使用的调色板（Solarized、Nord、自定义配色
  等）。`system` 跟随终端背景检测（`COLORFGBG`，其次 macOS 外观），
  `dark`/`light` 使用内置深色调色板，`grayscale`
  是极简的黑/白主题，具名社区预设则应用于整个 UI。接受诸如
  `mono`、`black-white`、`tokyonight` 和 `gruvbox` 之类的别名。
- `[status_icons]`（表；默认即内置 emoji）：状态行四个片段前缀的图标 ——
  `context`（`🧭`，上下文窗口占用百分比）、`mode`（`🚥`，运行模式）、
  `agents`（`🤖`，运行中的子 agent 数）、`effort`（`🧠`，推理档位）。
  可以填任意短字符串（例如不支持 emoji 的终端用 `ctx` 或 `[ctx]`），
  空字符串表示隐藏该图标。状态行的其余部分 —— 状态点、文字标签、`│`
  分隔符、`v` 版本号与 `❯` 提示符 —— 保持不变。用
  `/config status_icons.<槽位> <值>` 即时修改（加 `--save` 持久化，
  `off` 表示隐藏）；直接改文件则下次启动生效。
- `[sandbox] auto_allow`（config.toml 键，非 settings.toml；shell 命令前缀数组，默认空）：永不弹出审批的命令。
  在启动时读取并按会话授权应用，因此改列表在下次启动生效；`/permissions`
  展示当前生效项，`/permissions allow` 则把授权写进
  `~/.codesmith/approvals.toml`。条目按 arity 词典匹配
  （`"git status"` 覆盖 `git status -s`，不覆盖 `git push`）。
- `auto_compact`（开/关，默认开）
- `mention_menu_limit`（整数，默认 `128`）：从工作区索引保留的
  `@`-提及补全候选的最大数量。`Tab` 候选列表按终端高度分页显示。
- `mention_walk_depth`（整数，默认 `6`）：`@`-提及补全遍历的最大
  工作区深度。在深度嵌套的工作区中可设为 `0` 以获得无限深度；在超大
  仓库中除非必要否则保持默认值。遍历遵循 `.gitignore`、跳过隐藏文件，
  并缓存 10 秒，因此刚创建的文件要在下一次重建后才会出现在补全中。
- `show_thinking`（开/关）
- `is_simple`（开/关，默认关）：以最大压缩的"简单"（caveman）会话
  风格作答——短句，没有填充词或客套话——同时代码、命令和错误消息
  保持字节级精确，并保留用户的语言。安全警告和破坏性操作通知会自动
  切换回完全清晰的表达。通过 `/config is_simple on` 切换；从下一轮
  开始生效。
- `locale`（`auto`、`en`、`zh-Hans`、`zh-Hant`、`hi`、`es-419`；默认 `auto`）：
  UI 界面语言。`auto` 依次检查 `LC_ALL`、`LC_MESSAGES`、`LANG`；
  不支持或缺失的语言回退为英语。运行时还会把解析出的语言写入系统
  提示词，作为 V4 推理和回复在最新用户消息有歧义时的回退自然语言。
  明确的用户语言仍然优先；即使解析出的语言是英语，中文对话也应当
  产生中文 `reasoning_content` 和中文最终回复。
- `default_mode`（agent、plan、yolo；接受旧版 `normal` 并归一化为 `agent`）
- `respond_to_shell_commands`（on/off，默认 on）：`!命令`（shell 模式）
  是否启动一轮、让模型基于命令输出作答。`off` 只把这次运行记进对话，不询问模型。
- `prompt_color`（`red`、`blue`、`green`、`yellow`、`purple`、`orange`、
  `pink`、`cyan` 之一；默认未设置）：提示符颜色，覆盖主题强调色。用
  `/color <name>` 设置，`/color default` 清除。
- `statusline_command`（shell 命令，默认未设置）：其 stdout 首行会追加到状态行，
  最多每 5 秒刷新一次，1.5 秒后终止。它**不经沙箱、不做询问**地运行，因为那是
  你自己的命令 —— 与 shell 模式同一条规则。用 `/statusline <命令>` 设置，
  `/statusline off` 清除。
- `composer_vim_mode`（`normal`、`vim`；默认 `normal`）：`vim` 把提示符切换到
  vi 键位。用 `/config editor_mode vim` 设置；切换在下一个提示符生效
  （提示符会重建）。
- `max_input_history`（保存的已提交输入历史条目数，默认 `500`）。历史按
  **工作区**保存（`~/.codesmith/history/<workspace>`）；该文件还没有条目时，
  只读回退三种旧的 `$HOME/history` 布局——搬家前的工作区文件、FNV 之前的键、
  按工作区分开之前那个单一共享文件 `~/history`——旧文件不搬不删。
- `default_model`（模型名称覆盖）

### 附属文件

- `providers.toml` — 内置 provider 清单（每个 provider 一条：id、
  backend、base URL、默认模型），进程内只读一次。可用
  `CODESMITH_PROVIDERS_MANIFEST` 覆盖其路径以测试备用注册表。

UI 中只有 `agent`、`plan` 和 `yolo` 是可见模式。使用 `/mode`（或
`/yolo` 快捷方式）在它们之间切换。为兼容起见，带有
`default_mode = "normal"` 的旧设置文件仍会
加载为 `agent`。

本地化范围记录在 [LOCALIZATION.md](LOCALIZATION.md) 中。v0.7.6 核心
包仅覆盖高可见度的 UI 界面；provider/工具 schema、个性提示词和完整
文档保持英语，除非以后显式翻译。

### Token 数量与驱动项

DeepSeek V4 前缀缓存使得 token 标签很重要。这些数量是分开维护的：

| 数量 | 含义 | 允许驱动 |
|---|---|---|
| 活跃请求输入估算 | 对下一次请求的实时系统提示词和会话记录载荷的保守估算。 | 页眉/页脚上下文百分比、硬循环触发器、可选的 Flash seam 触发器，以及紧急溢出预检。 |
| 预留响应余量 | 内部轮次预算加上安全余量。v0.8.16 将普通轮次的预留输出 token 保持为 `262144`，并为上下文窗口检查额外加上 `1024` 个安全 token，即使 V4 能力元数据报告的官方最大输出为 `384000`。 | 仅用于硬循环和紧急溢出预算检查，作为下文按模型输入预算的一项。 |
| 累计 API 用量 | 各次已完成 API 调用的 provider 报告输入与输出 token 之和；多工具轮次可能会多次计入同一稳定前缀。 | 仅用于会话用量和近似成本遥测。 |
| 提示词缓存命中/未命中 | 最近一次调用的 provider 缓存遥测（如果可用）。 | 仅用于缓存命中显示和成本估算；绝不用于压缩、seam 或循环触发。 |
| 上下文百分比 | 活跃请求输入估算除以模型上下文窗口。 | 仅用于显示；它反映了上下文防护所使用的活跃输入基准。 |
| 成本估算 | 基于 provider 用量和已配置 DeepSeek 费率的近似花费。 | 仅用于显示。 |

对于默认的 V4 路径，当活跃输入达到已配置的循环阈值（`768000`）与
模型输入预算两者中较小的那个时，会触发硬循环。该预算
（`context_input_budget_for_provider`，与紧急溢出预检共用）等于上下文窗口
减去响应预留：窗口在 500K 及以上时预留完整的 `262144` 加 `1024` 余量，
更小的窗口则按其有效输出上限加余量预留——否则预留完整的 V4 级预算会
什么都留不下，或塌成每轮都触发的零触发线。替换压缩
默认开启（`auto_compact = true`，provider 中立），Flash seam 管理器仍为可选
（`[context].enabled = false`），容量控制器除非配置否则保持禁用。

## 配置键参考

### 核心键（供 REPL/引擎使用）

- `provider`（字符串，可选）：`deepseek`（默认）、`nvidia-nim`、`openai`、`atlascloud`、`wanjie-ark`、`openrouter`、`xiaomi-mimo`、`novita`、`fireworks`、`siliconflow`、`moonshot`、`sglang`、`vllm`、`ollama`、`volcengine` 或 `anthropic`。`volcengine` 指向 Volcengine Ark 的 OpenAI 兼容端点（环境变量别名 `VOLCENGINE_API_KEY` / `VOLCENGINE_ARK_API_KEY` / `ARK_API_KEY`）；`anthropic` 指向 Anthropic Messages API（环境变量别名 `ANTHROPIC_API_KEY` / `CLAUDE_API_KEY`）。旧版 `deepseek-cn` 配置仍被接受，作为 `deepseek` 的别名；DeepSeek 在全球使用相同的官方主机 [`https://api.deepseek.com`](https://api-docs.deepseek.com/)。`nvidia-nim` 通过 `https://integrate.api.nvidia.com/v1` 指向 NVIDIA NIM 托管的 DeepSeek 端点；`openai` 指向通用 OpenAI 兼容端点，默认为 `https://api.openai.com/v1`；`atlascloud` 指向 AtlasCloud 的 OpenAI 兼容端点 `https://api.atlascloud.ai/v1`；`wanjie-ark` 指向 Wanjie Ark 的 OpenAI 兼容端点 `https://maas-openapi.wanjiedata.com/api/v1`；`openrouter` 指向 `https://openrouter.ai/api/v1`；`xiaomi-mimo` 指向小米 MiMo 的 OpenAI 兼容端点 `https://api.xiaomimimo.com/v1`；`novita` 指向 `https://api.novita.ai/v1`；`fireworks` 指向 `https://api.fireworks.ai/inference/v1`；`siliconflow` 指向 SiliconFlow，默认为 `https://api.siliconflow.com/v1`；`moonshot` 指向 Moonshot/Kimi，默认为 `https://api.moonshot.ai/v1`；`sglang` 指向自托管的 OpenAI 兼容端点，默认为 `http://localhost:30000/v1`；`vllm` 指向自托管的 vLLM OpenAI 兼容端点，默认为 `http://localhost:8000/v1`；`ollama` 指向 Ollama 的 OpenAI 兼容端点，默认为 `http://localhost:11434/v1`。
- `api_key`（字符串，托管 provider 必填）：对 DeepSeek/托管 provider 必须非空（或设置该 provider 的 API 密钥环境变量）。自托管的 SGLang、vLLM 和 Ollama 可以省略。
- `custom_provider`（字符串，可选）：某个 `[[providers.custom]]` 条目的
  id。设置后覆盖 `provider`，并让会话走该自包含的网关定义——参见
  [自定义 provider 注册表](#自定义-provider-注册表providerscustom)。
- `auth_mode`（字符串，可选）：当前活跃 provider 的认证方式。
  `api_key` / `api-key` / `apikey` / `bearer` / `bearer-token`
  强制带密钥认证，即使对环回端点也一样；`none` / `off` /
  `disabled` / `no_auth` / `anonymous` 禁用认证；`kimi` / `kimi_oauth` /
  `kimi_cli` / `oauth` 让 Moonshot/Kimi 改用 OAuth 而非静态密钥。
  未设置时保持 provider 默认——
  自托管和环回端点不会读取密钥存储，除非显式要求密钥。各 provider 表
  （`[providers.<name>].auth_mode`）接受相同的值；环境变量
  `CODESMITH_AUTH_MODE` 可覆盖。
- `base_url`（字符串，可选）：对 DeepSeek 的 OpenAI 兼容 Chat Completions API 默认为 `https://api.deepseek.com/beta`，包括旧版 `provider = "deepseek-cn"` 配置。其他默认值：`nvidia-nim` 为 `https://integrate.api.nvidia.com/v1`，`openai` 为 `https://api.openai.com/v1`，`atlascloud` 为 `https://api.atlascloud.ai/v1`，`wanjie-ark` 为 `https://maas-openapi.wanjiedata.com/api/v1`，`openrouter` 为 `https://openrouter.ai/api/v1`，`xiaomi-mimo` 为 `https://api.xiaomimimo.com/v1`，`novita` 为 `https://api.novita.ai/v1`，`fireworks` 为 `https://api.fireworks.ai/inference/v1`，`siliconflow` 为 `https://api.siliconflow.com/v1`，`moonshot` 为 `https://api.moonshot.ai/v1`，`sglang` 为 `http://localhost:30000/v1`，`vllm` 为 `http://localhost:8000/v1`，`ollama` 为 `http://localhost:11434/v1`，`volcengine` 为 `https://ark.cn-beijing.volces.com/api/coding/v3`。显式设置 `https://api.deepseek.com` 或 `https://api.deepseek.com/v1` 可退出 DeepSeek beta 功能。
- `default_text_model`（字符串，可选）：DeepSeek 默认为 `deepseek-v4-pro`，`openai` 为 `gpt-5`，`[[providers.custom]]` 条目以 `deepseek-v4-pro` 作为通用回退（带自定义 `base_url` 且未显式指定模型的 `openai` provider 会启动失败），NVIDIA NIM 为 `deepseek-ai/deepseek-v4-pro`，AtlasCloud 为 `deepseek-ai/deepseek-v4-flash`，Wanjie Ark 为 `deepseek-reasoner`，OpenRouter 和 Novita 为 `deepseek/deepseek-v4-pro`，小米 MiMo 为 `mimo-v2.5-pro`，Fireworks 为 `accounts/fireworks/models/deepseek-v4-pro`，SiliconFlow 为 `deepseek-ai/DeepSeek-V4-Pro`，Moonshot 为 `kimi-k2.6`，SGLang/vLLM 为 `deepseek-ai/DeepSeek-V4-Pro`，Ollama 为 `deepseek-coder:1.3b`，Volcengine 为 `DeepSeek-V4-Pro`。当前公开的 DeepSeek ID 是 `deepseek-v4-pro` 和 `deepseek-v4-flash`，两者都具有 1M 上下文窗口、384K 最大输出，并且默认启用思考模式。`deepseek-chat` 和 `deepseek-reasoner` 是 `deepseek-v4-flash` 的兼容别名，但 SiliconFlow 除外：它将 `deepseek-reasoner` 和 `deepseek-r1` 映射到其 Pro 模型，而 `deepseek-chat` 和 `deepseek-v3` 映射到 Flash。Provider 专属映射会在支持的情况下将 `deepseek-v4-pro` / `deepseek-v4-flash` 转换为各 provider 的模型 ID。OpenRouter 还识别较新的大型 ID，如 `arcee-ai/trinity-large-thinking`、`qwen/qwen3.7-max`、`xiaomi/mimo-v2.5-pro`、`qwen/qwen3.6-35b-a3b`、`google/gemma-4-31b-it` 和 `moonshotai/kimi-k2.6`。通用 `openai`、`atlascloud`、`wanjie-ark`、`xiaomi-mimo` 以及 Ollama 的模型 ID 会原样透传。带有自定义 `base_url` 的 OpenRouter 和 SiliconFlow provider 配置也会保留显式模型值，这使得 OpenAI 兼容网关可以接受裸模型 ID。使用 `/models` 或 `codesmith models` 从你配置的端点发现可用 ID。`CODESMITH_MODEL` 可为单个进程覆盖此项。
- `model`（字符串，可选）：通用模型覆盖槽位，由项目
  overlay 消费；其环境变量等价物是 `CODESMITH_MODEL`。
  手写配置中优先使用明确的 `default_text_model` 或
  `[providers.<name>].model` 槽位。
- `output_mode` / `log_level`（字符串，可选）：输出与日志开关，
  保存在同一文件中；运行时从环境变量读取（`CODESMITH_OUTPUT_MODE`、
  `CODESMITH_LOG_LEVEL`）。两者都允许在项目 overlay 中设置。
- `strict_tool_mode`（布尔，可选）：为 `true` 时发送
  `tool_choice: "required"`，并让兼容的函数 schema 启用 DeepSeek beta
  严格模式。带根级备选的 schema 保持非严格，以免改变 optional/one-of
  工具语义。
- `reasoning_effort`（字符串，可选）：`off`、`low`、`medium`、`high`、`max` 或 `auto`；默认为已配置的 UI 档位。DeepSeek 平台通过顶层 `thinking` / `reasoning_effort` 字段接收。NVIDIA NIM 通过 `chat_template_kwargs` 接收等价设置。
- `allow_shell`（布尔，可选）：默认为 `false`——shell 执行必须显式开启。
- `telemetry`（布尔，可选，默认 `false`）：可选择加入的**仅本地**遥测。当为 `true` 时，容量决策分析事件会在通过工作区信任边界后写入 `~/.codesmith/telemetry/events.jsonl`。绝不联网；接收器在信任前在内存中排队，仅在信任后才附加（写入），因此在获得同意之前不会有任何工作区控制的数据落盘。事件携带临时的按会话 id，而不是持久线程 id。
- `telemetry_otlp`（表，可选）：可选择加入的 OTLP/HTTP 导出——本地接收器的联网对应物。表不存在（或 `url` 为空）意味着导出器从不构造：关闭时零网络是有测试保障的合同。

  ```toml
  [telemetry_otlp]
  url = "https://collector.example.com:4318"  # 收集器基地址；必填
  events = true       # 事件通道（容量决策等）；默认 true
  session_log = false # 字节封顶的按回合会话摘要；默认 false
  ```

  记录为 OTLP/HTTP-JSON logs（`<url>/v1/logs`），每条记录一个 POST，
  即发即忘（导出失败直接丢弃，不重试）。session-log 通道有字节上限
  （每进程 256 KiB）；超预算的记录整条丢弃。导出只在通过工作区信任
  边界后开始——信任前的记录有界地在内存中排队。每条记录携带稳定的
  **匿名安装 id**（`~/.codesmith/anonymous-id`，只生成一次的随机
  UUID）：它让收集器能按安装分组记录，只被导出器读取，绝不进入模型
  请求、会话文件或提示词。收集器侧的预期见
  `docs/OPERATIONS_RUNBOOK.md`。
- `approval_policy`（字符串，可选）：`on-request`、`untrusted`、`never`、`auto` 或 `suggest`。在 `/config` 中运行时编辑 `approval_mode` 时也接受 `on-request` 和 `untrusted` 别名。
- `yolo`（布尔，可选，默认 `false`）：YOLO 模式——为会话自动批准全部
  工具调用。等价于 CLI 的 `--yolo` 或环境变量 `CODESMITH_YOLO=1`。
- `preset`（字符串，可选）：启动时激活的配置预设档位（`simple`、
  `full`、`experiment`，或
  `~/.codesmith/presets/*.toml` 中的自定义预设；`all` 选中的开关与
  `full` 相同，`middle`——该档位在 2026-12-07 之前的名字——仍会解析到
  它）。未设置时默认
  `full`。预设值是基线——显式键永远优先；偏离会使生效档位显示为
  `diy`。CLI 的 `--preset`（或 `CODESMITH_PRESET`）优先于该键。一个
  预设捆绑了应用模式、推理档位、记忆级别、工具包含/排除列表、特性
  覆盖以及资源开关基线——参见 [PRESETS_cn.md](PRESETS_cn.md)。旧版
  `mode` 键仍作为弃用别名被接受（`minimal`/`balanced`/`maximal` 分别
  映射到 `simple`/`full`/`all`）。
- `sandbox_mode`（字符串，可选）：`read-only`、`workspace-write`、`danger-full-access`、`external-sandbox`。
  各平台的支持并不相同。macOS 使用 Seatbelt 进行策略执行。Linux 在
  安装了 `bubblewrap` 软件包时总是选择 bubblewrap（`prefer_bwrap` 键
  已废弃并被忽略），否则回退到强制执行的 Landlock 后端（内核 5.13+，
  仅文件系统——见 [SANDBOX_cn.md](SANDBOX_cn.md)）。Windows 目前没有 OS 沙箱；计划中的 Windows 辅助程序契约仅从
  进程树隔离开始，在实现之前不得将其描述为只读文件系统隔离、工作区
  写入强制、网络阻断、注册表隔离或 AppContainer 隔离——在那之前，
  Windows 上要求沙箱的策略在默认失败关闭姿态下被拒绝
  （`SANDBOX_UNAVAILABLE`）。高级沙箱控件
  可在 `[sandbox]` 下设置：`enabled`、`fail_if_unavailable`
  （默认 `true`——要求沙箱的策略无法强制执行时拒绝；`false` 为
  显式选择的降级回退，命令无约束运行）、
  `enabled_platforms`、`excluded_commands`、`auto_allow_bash_if_sandboxed`，
  以及 `[sandbox.filesystem]` 和 `[sandbox.network]` 表（`prefer_bwrap`
  已废弃并被忽略）。
  Shell 结果会同时报告请求的和实际生效的沙箱元数据，使回退行为
  明确可见。
- `sandbox_backend` / `sandbox_url` / `sandbox_api_key`（可选）：换世界
  沙箱后端——完全替换本地执行。`sandbox_backend` 为 `none`（默认）、
  `docker`、`gvisor`（别名 `runsc`）、`firecracker`（别名 `kata-fc`）、
  `gondolin`（QEMU microVM，主机白名单出网）
  或 `opensandbox`。容器家族（`docker`/`gvisor`/`firecracker`）经
  docker CLI 以策略编译的挂载运行每条命令，并支持后台任务；
  `opensandbox` 把命令路由到 `POST {sandbox_url}/v1/sandbox/run`（默认
  `http://localhost:8080`），以 `sandbox_api_key` 作为 Bearer token
  （单发，无后台任务）。后端的启动探测（守护进程、runtime、镜像）在
  引擎构建时运行并 fail-loud。容器镜像覆盖：`[sandbox.docker] image`
  （默认 `ubuntu:24.04`；必须本地存在且含 `bash`——绝不自动拉取）。
  环境变量等价物：`CODESMITH_SANDBOX_BACKEND` / `CODESMITH_SANDBOX_URL` /
  `CODESMITH_SANDBOX_API_KEY`。参见 [SANDBOX_cn.md](SANDBOX_cn.md)。
- `managed_config_path`（字符串，可选）：在用户/环境配置之后加载的托管配置文件。
- `requirements_path`（字符串，可选）：用于强制限定允许的审批/沙箱值的 requirements 文件。
  这里显式配置、但文件不存在的路径会让启动失败并报 `requirements file not found: …`
  （`managed_config_path` 报 `managed config file not found: …`）：显式配置的文件不会被静默跳过。
  内置默认路径不存在时不强制任何限制。
- `max_subagents`（整数，可选）：默认为 `10`，并钳制在 `1..=20`。
- `stream_idle_timeout_secs`（整数，可选，默认 `120`）：流式空闲
  看门狗——两个连续流事件之间允许的最大静默秒数，超时即判定流已
  静默停滞并中止转入透明重试路径。`0` 关闭看门狗；其余值钳制在
  `10..=3600`。
- `stream_idle_retry_increment_secs`（整数，可选，默认 `30`）：每次
  重试对看门狗窗口的加宽量，避免比基础窗口更长的 provider 静默段
  把每次重试都杀掉。`0` 保持窗口固定；值钳制在 `0..=600`。
- `[verification] result_claims`（布尔，可选，默认 `true`）：结果声明
  验证器（P3-8）——当一个已完成回合的最后一条助手消息断言"测试
  通过 / 构建成功"（中英文均可），引擎会重跑该回合内模型自己执行过的
  验证类命令（以已知测试/构建前缀开头的前台 `exec_shell` 调用——
  `cargo test`、`npm test`、`pytest`、`cargo build` 等——以及
  `run_tests` 调用），把声明与退出码对照。四要素判定
  （结论 / 维度 / 证据位置 / 失败类型）会作为内部运行时事件在下一次
  请求前追加进会话，模型必须让先前的声明与它对账；同时以状态
  toast 提示用户。声明背后没有任何验证命令时报告为
  `unsubstantiated`（无据声明）。重放模型已发送的验证命令、走同一套
  沙箱/网络策略——`exec_shell` 调用逐字重放（同一命令、cwd、超时），
  `run_tests` 声明重放为等价重构的 `cargo test` 调用——且不授予回合
  本来没有的任何权限：重放输入会重新对照审批策略（不再属于自动
  批准时跳过并记为 `verify-error`）、以与回合自身分发相同的工具
  开始/结束事件可见化，并随会话取消令牌中止。重放还有时长上限：
  原次执行超过两分钟时跳过重跑并记为 `verify-error`（重跑慢测试
  套件会在下一次请求前让墙钟翻倍）。设为
  `false` 恢复 P3-8 之前信任声明的行为。
- `[doctor] llm_fallback`（布尔，可选，默认 `false`）：`codesmith doctor`
  的 LLM 兜底层（P3-8 第 2 步）。doctor 是本地诊断命令，因此这次咨询式
  网络外发（及其 token 开销）为显式开启：设为 `true` 启用。启用后，
  确定性检查跑完后，收集到的警告/错误会连同环境上下文（操作系统、
  provider、base_url 与所配置 API 目标的模型名）交给一次咨询式 LLM
  调用——配置了 `[utility_model]` 时用它，否则用主客户端。发送前
  doctor 会打印明确的提示，指明载荷发往的 provider 与 base_url；发现
  详情在离开本机前会脱敏（home 目录前缀替换为 `~`）。由它给出根因
  推测（优先能串联多个发现的解释）和每个发现的一条具体后续动作，
  内建提示已覆盖的发现会被跳过。该段落渲染在
  "All checks complete!" 之后，明确标注咨询性质（确定性结果优先），
  模型不执行任何操作。跳过条件（无法解析客户端、空响应、传输错误、
  30 秒超时）都退化为一条安静的 `·` 行；`--json` 模式不新增实连调用。
  设为 `false`（或不设置）让 doctor 完全确定性。
- `subagents.*`（可选）：为 `agent_open` 及相关持久子代理会话设置按
  角色/类型的模型默认值。显式工具 `model` 值优先，其次是角色/类型
  覆盖，再次是父运行时模型。支持的便捷键有 `default_model`、
  `worker_model`、`explorer_model`、`awaiter_model`、`review_model`、
  `custom_model`、`max_concurrent`、`api_timeout_secs`、
  `inherit_full_registry` 和 `external_provider`。`[subagents] max_concurrent` 值会覆盖顶层
  `max_subagents`，同样钳制在 `1..=20`；`[subagents] api_timeout_secs`
  是子代理模型流的 idle 看门狗窗口（静默这么久的流先重试、再让子代理
  失败），钳制在 `1..=1800`，为 `0` 或未设置时保持 120 秒默认值。
  `[subagents] inherit_full_registry`（布尔，可选，默认 `false`）
  控制子权限收窄（`restrictToSubset`）：当为 `false` 时，子代理的
  工具面是其父代理有效工具的子集——子代理永远无法调用父代理没有的
  工具，且被收窄的父代理的孙代理继承收窄后的集合，而不是重新扩展到
  完整工具面。顶层 General 子代理仍获得完整工具面（其父代理不受
  限制），因此递归生成得以保留。设为 `true` 可恢复旧版 v0.6.6 的
  行为：无论父代理的有效集合如何，每个子代理都继承完整的代理
  工具面。`[subagents] external_provider`（字符串，可选，默认未设置）
  让子代理在进程外运行。未设置时子代理留在进程内。`"headless"` 把每个
  非 team 子代理作为同一二进制的 `codesmith exec --json` 子进程运行：
  角色指令经 `--append-system-prompt` 传入，父代理的模型与工作区被转发，
  `--auto` 仅在父代理本身自动审批时传递，剩余的 spawn 深度预算经
  `CODESMITH_SUBAGENT_DEPTH` / `CODESMITH_MAX_SPAWN_DEPTH` 继承，因此递归
  在跨进程时仍受限。容量（`max_concurrent`）不变地生效。进程外不支持、
  因而被拒绝或留在进程内的：`fork_context`（spawn 时拒绝）、
  `agent_send_input`（失败——子进程无法接收后续输入）、以及 `team` /
  `coordinator_worker` 子代理（始终进程内；它们共享进程内状态）。未知的
  provider 名在配置加载时被拒绝。单个 headless 子代理的运行超时固定为
  30 分钟。`"acp"` 把每个非 team 子代理的运行委派给一个由
  `[subagents.acp]` 配置的外部 Agent-Client-Protocol stdio 代理：
  `command`（字符串，必填）是要派生的可执行文件，`args`（数组，可选）
  是其静态参数，`env`（表，可选）是在父进程环境之上叠加的额外环境
  变量，`timeout_secs`（整数，可选，默认 1800）是单次运行的超时。
  子代理在任务工作区内运行；角色指令被折叠进 prompt（ACP 基线没有
  system-prompt 字段），运行中进度不会回流，子代理的步数不可观测
  （按 0 步上报）。其模型仅在子代理自己于 `session/new` 中宣布
  （`models.currentModelId`）时上报；否则 `agent_list` / `agent_eval`
  显示为未知（`null`），绝不以父代理模型顶替。当子代理为被门控的工具调用请求
  许可（`session/request_permission`）时，本 provider 按父进程姿态自动
  作答：`--auto` 选择允许类选项，其余选择拒绝——这一侧没有可问的人。`[subagents.models]` 接受小写的角色或类型键，如 `worker`、
  `explorer`、`general`、`explore`、`plan` 和 `review`。DeepSeek provider 上，值必须
  归一化为受支持的 DeepSeek 模型 id，代理才能被生成；其余 provider 原样接受
  该 id，以端点自己的命名为准（与 `agent_open` 的 `model` 输入同一条规则）。
  `[subagents.executors]` 接受 agent 类型键（`general`、`explore`、
  `plan`、`review`、`implementer`、`verifier`、`tool-agent`、`custom`、
  `team`、`coordinator-worker`），值为 `turn_executor` 注册表 id——见
  "Turn 执行器选择"。
- `runtime.*`（可选）：引擎递归限制。`runtime.max_spawn_depth`（整数，
  可选，默认 3）封顶子代理派生树——`spawn_depth + 1 > max_spawn_depth`
  时拒绝派生，CLI 打印的拒绝消息即指向此键。`0` 完全禁用子代理派生。
  该上限作用于 REPL、`exec` 与自动化线程；headless 子代理
  （`[subagents] external_provider = "headless"`）通过
  `CODESMITH_SUBAGENT_DEPTH` / `CODESMITH_MAX_SPAWN_DEPTH` 继承*剩余*预算，
  子进程内该继承值优先于本配置。
- `workflow.*`（可选）：模型可写 `workflow` 工具的边界（见
  [TOOL_SURFACE.md](TOOL_SURFACE.md)）。`workflow.timeout_secs`（整数，
  可选，默认 600）是一次 workflow 运行的墙钟上限，覆盖从内核拉起到
  关闭的全程；`0` 或超过 `1800` 的值在配置加载时即报错——绝不静默
  钳制。`workflow.max_agents`（整数，可选）是单次运行允许派生子代理
  的上限（并发 + 总量）；未设置时回退到子代理默认值（10），`0` 或
  超过 `20` 的值在加载时报错。`[workflow]` 表内的未知键在加载时即
  报错（`deny_unknown_fields`）。
- `skills_dir`（字符串，可选）：默认为 `~/.codesmith/skills`（每个
  skill 是一个包含 `SKILL.md` 的目录）。如果存在工作区本地的
  `.agents/skills` 或 `./skills` 则优先使用；运行时还会发现全局的
  agentskills.io 兼容目录 `~/.agents/skills` 以及更广泛的 Claude 生态
  目录 `~/.claude/skills`。首次启动会安装带版本号的内置 skills，
  覆盖常见工作流，包括 skill 创建、委派、MCP/插件脚手架、文档、
  演示文稿、电子表格、PDF 以及飞书/Lark。
- `mcp_config_path`（字符串，可选）：默认为 `~/.codesmith/mcp.json`。
  它显示在 `/config` 中，可以从 REPL 修改。新路径会被 `/mcp` 立即使用，但
  重建模型可见的 MCP 工具池需要重启会话。
- `notes_path`（字符串，可选）：默认为 `~/.codesmith/notes.txt`，
  由模型可见的 `note` 工具使用。
- `personality`（字符串，可选）：`calm`（默认）或 `playful`——
  系统提示词中的语气与风格叠加层。不区分大小写；其他值会导致启动
  校验失败。仅影响表达：它不能改变代理做什么，只能改变它怎么说。
  参见[系统提示词自定义](#系统提示词自定义)。
- `append_system_prompt`（字符串数组，可选）：文件路径，在装配好的
  系统提示词之后按声明顺序渲染为额外的提示词小节。`~` 和环境变量
  会被展开；无法读取的文件会被跳过并给出警告。
- `system_prompt` / `system_prompt_file`（字符串，可选）：完整系统
  提示词覆盖——内联文本或文件路径，两者都设置时内联优先。替换内置
  提示词（宪法、工具分类法、模式/审批层）；`append_system_prompt`
  小节仍会在其后渲染。除非需要从头构建角色，否则优先使用
  `instructions` + `append_system_prompt`。参见
  [系统提示词自定义](#系统提示词自定义)。
- `[memory].enabled`（布尔，可选）：未设置即**默认开启**——记忆文件
  会被读写，输入框的 `# foo` 快速记录开箱即用。生效值按优先级级联
  （从高到低）：`CODESMITH_DISABLE_AUTO_MEMORY` 环境变量、bare/simple
  模式、未设 `CODESMITH_REMOTE_MEMORY_DIR` 的远程模式、该设置（或
  `CODESMITH_MEMORY=on`）、最后默认开启。启用后，运行时会将用户记忆文件
  加载到 `<user_memory>` 提示词块中，在输入框中启用 `# foo` 快速记录，
  显示 `/memory` 斜杠命令，并注册 `remember` 工具。
  - `[memory].kod_enabled`（布尔，默认 `false`）：把记忆从单文件演化
    为基于目录的 Knowledge On Demand 系统（frontmatter 解析的 `.md`
    文件，以及系统提示里的 `MEMORY.md` 入口块；`remember` 写入、
    `knowledge_recall` 手动检索——没有按回合自动浮现）。需要
    `enabled = true` 和 `knowledge_on_demand` 特性开关。
  - `[memory].directory`（字符串，可选）：记忆目录覆盖；默认为
    `memory_path` 的父目录加 `/memory/`。开头的 `~` 会被展开。
  - `[memory].excludes`（数组，可选）：从四层 CLAUDE.md 记忆合并中剔除
    的路径。条目会做 `~` 展开并规范化（不展开 `$VAR`）；引擎启动时把该
    列表发布给所有加载点，`CODESMITH_MEMORY_EXCLUDES`（`:` 分隔）可在
    shell 里追加。
- `memory_path`（字符串，可选）：默认为 `~/.codesmith/memory.md`。
  启用后由用户记忆功能使用——完整功能面请参阅
  [`MEMORY.md`](MEMORY.md)（`# foo` 输入框前缀、`/memory` 斜杠命令、
  `remember` 工具、可选开关）。
- `snapshots.*`（可选）：用于文件回滚的 side-git 工作区快照：
  - `[snapshots].enabled`（布尔，默认 `true`）
  - `[snapshots].max_age_days`（整数，默认 `7`）
  - `[snapshots].max_workspace_gb`（整数，默认 `2`）：非排除工作区
    体积超过该上限时，快照功能在首次使用时自禁用；`0` 表示不设上限。
    体积遍历遵循 `.gitignore` 和模块内置排除项（`node_modules/`、
    `target/` 等）。
  - 快照位于
    `~/.codesmith/snapshots/<project_hash>/<worktree_hash>/.git`
    （设置了 `$CODESMITH_HOME` 时位于 `$CODESMITH_HOME/snapshots/…`），并且绝不
    使用工作区自身的 `.git` 目录
- `edit.*`（可选）：文件编辑工具（`write_file`、`edit_file`、
  `apply_patch`、`fim_edit`）的写前 parse 门：
  - `[edit].parse_gate`（布尔，默认 `true`）：对 `.rs` / `.toml` /
    `.json` 文件的写入在落盘前做语法检查。门是 **regression-only** 的——
    只有当文件在编辑前能正常 parse 而新内容不能时才拒绝写入；本来就
    坏的文件（以及新文件）永远不会被门锁死，修复仍然可以落盘。拒绝
    时报告出错行号，且文件保持原样。`Cargo.lock` 豁免。
  - 编辑前 rustfmt-clean 的 Rust 文件，过门后会用 `rustfmt` 重新规范化
    （在工具结果中注明），保住后续 patch 锚点；rustfmt 不可用或超时
    时静默跳过规范化——绝不因此阻塞写入。
  - 设为 `parse_gate = false` 恢复直写行为。若 `codesmith-agent-runtime`
    构建时未启用 `parse-gate` cargo feature（即 `syn` 依赖），门整体
    不编译。
- `context.*`（可选）：只增不减的 Fin seam 管理器，目前为可选。
  Fin 是关闭思考的快速 `deepseek-v4-flash` 路径，用于协调工作，
  如路由、摘要和上下文维护。阈值使用活跃请求输入估算，而不是生命
  周期累计 API 用量：
  - `[context].enabled`（布尔，默认 `false`）
  - `[context].project_pack`（布尔，默认 `true`）：在稳定提示词前缀中
    包含确定性的项目上下文包
  - `[context].verbatim_window_turns`（整数，默认 `16`）
  - `[context].l1_threshold`（整数，默认 `192000`）
  - `[context].l2_threshold`（整数，默认 `384000`）
  - `[context].l3_threshold`（整数，默认 `576000`）
  - `[context].cycle_threshold`（整数，默认 `768000`）
  - `[context].seam_model`（字符串，默认：已配置的 `[utility_model]`
    模型 id，否则为 `deepseek-v4-flash`）
  - `[context].tokenizer_path`（字符串，可选）：指向 HuggingFace
    `tokenizer.json`（BPE/Unigram）的路径。设置且可加载后，引擎中的
    每个 token 预算（压缩触发、容量预检、大输出路由、截断阈值）都从
    chars÷3 估算切换为精确计数——对 CJK 为主的文本和 JSON 工具输出
    明显更准。加载失败会记录警告并保持估算。可用如下方式获取
    tokenizer：
    `huggingface-cli download deepseek-ai/DeepSeek-V3 tokenizer.json --local-dir ~/.codesmith/tokenizers`
    然后把 `tokenizer_path` 指向下载的文件。
- `retry.*`（可选）：API 请求的重试/退避设置。作用于非流式模型调用
  （压缩摘要、utility 辅助），经重试客户端装饰器生效；流式重试——每个
  agent 的 turn，子代理也包括在内——由引擎的透明流重试持有独立的固定预算：
  - `[retry].enabled`（布尔，默认 `true`）
  - `[retry].max_retries`（整数，默认 `3`）
  - `[retry].initial_delay`（浮点秒数，默认 `1.0`）
  - `[retry].max_delay`（浮点秒数，默认 `60.0`）
  - `[retry].exponential_base`（浮点，默认 `2.0`）
  - `[retry].total_timeout`（浮点秒数；默认 `0.0`，或 `inf`，= 不限制）：单次调用
    整个重试过程的墙钟上限，含在途请求；负数或 NaN 在加载时报错
- `capacity.*`（可选）：运行时上下文容量控制器。这是可选的，因为其
  主动干预可以改写实时会话记录。
  - `[capacity].enabled`（布尔，默认 `false`）
  - `[capacity].low_risk_max`（浮点，默认 `0.50`）
  - `[capacity].medium_risk_max`（浮点，默认 `0.62`）
  - `[capacity].severe_min_slack`（浮点，默认 `-0.25`）
  - `[capacity].severe_violation_ratio`（浮点，默认 `0.40`）
  - `[capacity].refresh_cooldown_turns`（整数，默认 `6`）
  - `[capacity].replan_cooldown_turns`（整数，默认 `5`）
  - `[capacity].max_replay_per_turn`（整数，默认 `1`）
  - `[capacity].min_turns_before_guardrail`（整数，默认 `4`）
  - `[capacity].profile_window`（整数，默认 `8`）
  - `[capacity].deepseek_v3_2_chat_prior`（浮点，默认 `3.9`）
  - `[capacity].deepseek_v3_2_reasoner_prior`（浮点，默认 `4.1`）
  - `[capacity].deepseek_v4_pro_prior`（浮点，默认 `3.5`）
  - `[capacity].deepseek_v4_flash_prior`（浮点，默认 `4.2`）
  - `[capacity].fallback_default_prior`（浮点，默认 `3.8`）
- 通知：`[notifications]` 表和所有 `tui.*` 键已随 ratatui TUI 在 v0.10.0
  中移除。桌面通知现在只通过模型可调用的 `notify` 工具发出，它会自动
  检测终端协议（OSC 9、Kitty OSC 99、Ghostty OSC 777 或 BEL）；不再
  存在轮次完成通知配置。
- `network.*`（可选）：按域名的出站网络策略，管
  `fetch_url`、`web_search` 和 MCP HTTP 调用：
  - `[network].default`（`"allow"` | `"deny"` | `"prompt"`，默认
    `prompt`）——不在 allow/deny 列表中的主机的决策
  - `[network].allow` / `[network].deny`——主机列表；前导点
    （`.example.com`）匹配子域但不匹配顶点；deny 恒胜
  - `[network].proxy`——在显式信任的代理设置中，DNS 可能解析为
    fake-IP 或私有网段的主机名；字面 IP URL 仍被阻止
  - `[network].audit`（布尔，默认 `true`）——每次出站调用向
    `~/.codesmith/audit.log` 追加一行
  表缺失时，运行时应用同样的 `prompt` 默认（首次调用未批准主机
  会弹出标准审批提示），而不是静默放行所有主机；YOLO 会话照常
  自动批准。`/network` 编辑的是用户配置（默认 `~/.codesmith/config.toml`）
  里的这张表；运行中的会话沿用已加载的策略，改动在下次会话启动时生效。
- `skills.*`（可选）：社区技能安装器：
  - `[skills].registry_url`——`/skill install <name>` 查询的精选
    registry 索引；默认为内置 registry
  - `[skills].max_install_size_bytes`——单个技能的最大未压缩体积
    （默认 5 MiB）；超限的 tarball 在校验期间被拒绝
- `lsp.*`（可选）：编辑后 LSP 诊断注入。表缺失时：启用、
  5 秒轮询、每文件 20 条诊断、仅错误：
  - `[lsp].enabled`（布尔，默认 `true`）
  - `[lsp].poll_after_edit_ms`（整数，默认 `5000`）——`didOpen`/
    `didChange` 后等待服务器发布诊断的时长
  - `[lsp].max_diagnostics_per_file`（整数，默认 `20`）
  - `[lsp].include_warnings`（布尔，默认 `false`）
  - `[lsp].servers`——语言 slug → 命令数组的映射（如
    `rust = ["rust-analyzer"]`），覆盖内置服务器命令（rust →
    rust-analyzer、go → gopls、python → pyright、ts →
    typescript-language-server、java → jdtls 等）
- `auto.*`（可选）：`--model auto` 路由器调优：
  - `[auto].cost_saving`（布尔，默认 `false`）——完全的廉价路由选择
    加入：路由分类器运行在 `[utility_model]` 便宜大脑上，不明确的请求
    解析到 light 档。默认（`false`）保持强脑路由：由 provider 的
    heavy 档做分类，不明确的请求解析到 heavy。
  - `[auto].heavy_model` / `[auto].light_model`（字符串，可选）——
    显式档位覆盖。在透传 provider（OpenAI 兼容网关、Ollama、自定义
    端点）上路由器无法推断你的模型目录，会回落到你的主模型；把这两项
    钉住，即可在你实际提供的两个具体模型之间路由。
  - `[auto].router_model`（字符串，可选）——覆盖路由分类器本身。
    默认：质量优先路由下取 heavy 档，省钱模式下取 `[utility_model]`。
- `mods.*`（可选）：脚本 mod（Rhai）层控制——参见
  [MODS_cn.md](MODS_cn.md)：
  - `[mods].enabled`（布尔，默认 `true`）：控制整个脚本 mod 层
    （发现、`manage_mods` 工具）
  - `[mods].builtin`（字符串列表，默认为空）——按 id 装载的 opt-in
    内置 mod（改变行为的内置层：策略、替换、loop）。未知 id 会让启动
    审计大声失败
- `commands.*`（可选）：内建斜杠命令控制：
  - `[commands].disabled`（字符串列表，默认为空）——要隐藏的内建
    REPL 命令的规范名（或别名）。分派、`/help` 与 Tab 补全都跳过
    它们；同名用户命令（`.codesmith/commands/*.md`）与 mod 命令仍然
    可用——禁用只作用于内建层。未知名称会让 REPL 启动大声失败。
- `automations.*`（可选）：计划自动化运行（`/automations`）的边界。
  计划运行无人值守——没有人盯着去打断失控循环——因此上限低于
  交互式引擎默认值：
  - `[automations].max_steps`（整数，默认 `100`）——计划运行每回合
    的步数上限。交互式引擎默认值实际不设限；仅当某个自动化确实需要
    更长的回合时才调高。
  - `[automations].max_run_record_bytes`（整数，默认 `10737418240`，即
    10 GiB）——每个自动化保留的运行记录的字节上限（其
    `automations/runs/<id>/` 下运行记录文件的大小之和）。写入一条记录后
    超过上限时，删除该自动化最旧的已结束记录，直到回到上限以内；排队中
    或运行中的记录永不删除，每个自动化各享一份完整上限。`0` 表示保留
    全部记录。
- `workshop.*`（可选）：大工具输出路由。超过阈值的工具
  结果由 `[utility_model]` 模型压缩；只有综合结果进入父上下文，原文不再
  保留在任何地方——需要全文时以 `raw = true` 重跑该调用（`raw = true`
  可绕过路由）。未经路由、对转写来说过大的输出则由引擎溢写到磁盘，
  用 `retrieve_tool_result` 读回：
  - `[workshop].large_output_threshold_tokens`（整数，默认 `4096`）
  - `[workshop].per_tool_thresholds`——工具名 → 阈值的映射，为该
    工具覆盖全局值。此处显式取值位于可脚本化的 `large-output-route`
    策略层之上（见 `docs/MODS_cn.md`）；TOML 未设时由策略层提供默认值。
- `runtime_api.*`（可选）：`serve --http` 调优。目前只有
  `[runtime_api].cors_origins`——在内置 `localhost:3000` /
  `localhost:1420` 和 `tauri://localhost` 开发默认值之上追加允许的
  origin。解析顺序：`--cors-origin` CLI 参数，其次
  `CODESMITH_CORS_ORIGINS` 环境变量，最后该字段。
- `hook_sinks.*`（可选）：app-server 事件 sink。
  `[hook_sinks].unix_socket_path` 为结构化事件注册一个 Unix 域
  socket sink。刻意不提供共享的 `/tmp` 默认值——socket 归属必须
  显式声明。
- `hooks`（可选）：生命周期钩子配置（参见 `config.example.toml`）。
- `features.*`（可选）：功能开关覆盖（见下文）。

### 工作区笔记

`/note` 管理当前工作区 `.codesmith/notes.md` 中的一个简单笔记文件。
现有的 `/note <text>` 用法仍然会追加笔记。管理形式如下：

| 命令 | 操作 |
|---|---|
| `/note <text>` | 追加笔记（旧版简写） |
| `/note add <text>` | 显式追加笔记 |
| `/note list` | 以临时的从 1 开始的编号列出笔记 |
| `/note show <n>` | 显示编号 `n` 的完整笔记 |
| `/note edit <n> <text>` | 用新文本替换笔记 `n` |
| `/note remove <n>` | 删除笔记 `n`；`rm` 和 `delete` 是别名 |
| `/note clear` | 清空工作区笔记文件 |
| `/note path` | 显示解析后的工作区笔记路径 |

`/note list` 显示的编号不存储在文件中；每次读取笔记时都会根据当前
顺序推导。这使文件格式与现有的以 `---` 分隔的笔记保持兼容。

### 用户记忆

用户记忆由一个顶层路径设置和一个开关表组成（该功能默认开启）：

```toml
memory_path = "~/.codesmith/memory.md"

[memory]
enabled = true
```

注意：

- `memory_path` 与 `notes_path` 和 `skills_dir` 一样位于顶层；
  它不嵌套在 `[memory]` 之下。
- `CODESMITH_MEMORY_PATH` 从环境中覆盖文件路径。
- `CODESMITH_MEMORY=on`（也接受 `1`、`true`、`yes`、`y` 或 `enabled`）
  无需编辑 `config.toml` 即可开启该功能；
  `CODESMITH_DISABLE_AUTO_MEMORY=1`（或 `enabled = false`）可退出。
- bare/simple 会话和无持久存储的远程会话会自动禁用记忆。
- 禁用时该功能不起作用：不注入任何文件，`# foo` 按普通消息提交处理，
  模型看不到 `remember` 工具。
- 示例和完整的 `/memory` 命令面请参阅 [`MEMORY.md`](MEMORY.md)。

### 通知

`[notifications]` 表已随 ratatui TUI 在 v0.10.0 中移除。通知现在只通过
模型可调用的 `notify` 工具发出——模型在认为有必要时（例如长任务完成时）
发送桌面通知，该工具会自动检测终端协议（OSC 9、Kitty OSC 99、
Ghostty OSC 777 或 BEL）。没有任何需要配置的内容；如果你的终端没有
显示通知，那是终端能力问题，而不是配置问题。

### 已解析但当前未使用（为未来版本保留）

这些键会被配置加载器接受，但目前交互式 REPL 或内置工具并不使用：

- `tools_file`

## 工具目录

模型会收到**整个已注册工具面**，减去 preset 的 `tools.include`/`exclude`
遮罩掉的部分。只有工具自己的定义声明了延迟，它才会被隐藏；而"是否隐藏这些
声明延迟的工具"是 preset 的一个拨盘：除 `simple` 外，所有出厂档位都默认
打开**逐步披露（progressive disclosure）**——常驻核心之外，声明延迟的长尾
从请求中移除，改由 `tool_search` 控制工具按需提供：一次搜索（或直接首调）
返回其 schema，该工具从下一步起即可调用。要覆盖档位的决定，显式写
`[tools].progressive_disclosure`（显式值与档位不同还会把有效 preset 标记为
`diy`）；要让特定原生工具无论策略如何都保持常驻，将其加入
`[tools].always_load`：

```toml
[tools]
progressive_disclosure = false          # 显式覆盖；不写则继承所选档位
always_load = ["git_show", "notify"]    # 优先于两种策略
# plugin_dir = "~/.codesmith/tools"   # 默认；携带 `# name:` /
#                                     # `# description:` / `# schema:`
#                                     # frontmatter 头的脚本会被自动发现
#                                     # 并注册为工具

# 替换内置工具（以内置工具名为键；*禁用*已移至
# ~/.codesmith/capabilities.toml，见"能力清单"一节）：
[tools.overrides]
# web_search = { type = "command", command = "my-search-wrapper", args = ["--json"] }
# read_file = { type = "script", path = "~/.codesmith/tools/rr.sh" }
# read_file = { type = "disabled" }   # 已弃用——仍然生效，但请把名字
#                                     # 列进 capabilities.toml
```

`[tools.overrides]` 条目有两种活跃形态。`script` 运行本地脚本文件
（`path`，绝对路径或相对于插件目录），把工具的 JSON 输入接到 stdin，
并要求 stdout 返回 JSON `ToolResult`；`command` 以同样方式运行外部
二进制。任何静态 `args` 都会拼在工具的 JSON 输入之前。第三种形态
`disabled` 仍可解析但已弃用：它把工具从模型可见目录中移除（无法再被
调用），现在走能力清单的统一执行点——请改在 `capabilities.toml` 的
`[tools] disabled` 里列名。

## 能力清单

`~/.codesmith/capabilities.toml` 是声明式能力选择文件——模型可见工具
目录的会话级基线（只做选择；实现替换仍留在 `[tools].overrides`）：

```toml
[tools]
disabled = ["edit_file", "apply_patch"]   # 任意来源：内置、插件、mod
                                          # 贡献或 MCP 工具名均可
```

被禁用的工具在回合分发的组合点移除——从注册表本身移除，而不只是
目录——因此既不可见也不可执行，回合级掩码（preset 的
`tools.include`/`exclude`、斜杠命令 frontmatter）在主回合无法将其
复活。子代理工具集遵循同一基线：每个子代理注册表
（`agent_spawn`/`agent_open` 后代，任意 spawn 深度）都会移除被禁用
名字，自定义子代理的 `allowed_tools` 显式列出被禁用工具时会在
spawn 时报错并归因到 `capabilities.toml`。未知名字是无害的
no-op（工具名有增有减）；文件格式错误会在启动时报出字段路径并失败。
`CODESMITH_CAPABILITIES_MANIFEST` 环境变量可覆盖文件路径（运维/测试）；以这种方式指定的路径必须存在——文件缺失会在启动时报错，而不是加载一份空清单、把所有工具重新启用。
`/tools` 按来源分组展示当前目录，并列出被禁用名字。文件每进程读一次
——修改后需重启。

## 键位文件

`~/.codesmith/keybindings.toml` 重映射 REPL 的键盘动作。它是一个扁平的
TOML 映射：`app.*` 动作 id 对一个和弦字符串，或一个和弦数组；空数组表示
禁用该动作：

```toml
app.tools.expand = "Ctrl+O"
app.thinking.cycle = ["Alt+Shift+T", "Ctrl+X Ctrl+T"]
app.tasks.toggle = []          # 禁用
```

动作表、和弦记法、以及各层能解码什么，见归属文档
[KEYBINDINGS.md](./KEYBINDINGS.md)（`KEYBINDINGS_cn.md` 为中文对）。没有该文件
即用编译在内的默认键位。内容有误 —— 未知动作 id、无法解析的和弦、同一层里
一个和弦被两个动作争用 —— 会在 REPL 启动时带文件路径直接失败；某一层无法
解码的和弦以 stderr 警告加载。`CODESMITH_KEYBINDINGS_FILE` 可覆盖文件路径
（运维/测试）。文件每进程读一次 —— 修改后需重启。`/keybindings`（别名
`/hotkeys`）打印生效表，重映射过的行带 `*` 标记。

## 功能开关

功能开关位于 `[features]` 表之下，并跨 profile 合并。内置工具的默认值
为启用，因此你只需设置想要强制开启或关闭的条目。

```toml
[features]
shell_tool = true
subagents = true
web_search = true # enables canonical web.run plus the compatibility web_search alias
apply_patch = true
mcp = true
exec_policy = true
# file_freshness = true # read-before-edit validation for edit_file/write_file/fim_edit/apply_patch
```

完整注册表：`shell_tool`、`subagents`、`web_search`、`apply_patch`、
`mcp`、`exec_policy` 和 `file_freshness` 默认开启。另有四个默认关闭、
门控预览功能的开关：`vision_model`（`[vision_model]` 图像分析路径）、
`knowledge_on_demand`（经 `[memory].kod_enabled` 启用的目录式记忆）、
`agent_teams` 和 `coordinator_mode`。

`file_freshness`（默认开启）使编辑工具拒绝会话中从未读取过、或自上次
读取后在磁盘上发生变化的文件——错误信息会提示模型先 `read_file`。
它是正确性防护，不是安全控制，在包括 Yolo 在内的所有模式下都适用。

你也可以为单次运行覆盖功能开关：

- `codesmith --enable web_search`
- `codesmith --disable subagents`

使用 `codesmith features list` 查看已知开关及其生效状态。

## Coordinator 模式（Router/Worker）

`coordinator_mode`（默认关闭；`experiment` 预设开启）把 coordinator 模式
加入 Shift+Tab 环。会话仍从 Agent 启动——用 `/mode coordinator` 显式进入
Router 姿态。进入后 ticket 看板始终可用；工作流见
[`SUBAGENTS_cn.md`](SUBAGENTS_cn.md) 的 "Coordinator 模式" 一节。

`[coordinator.trigger]` 表（默认关闭）为交互式会话启用实验性的 GitHub
通知 trigger 源：

```toml
[coordinator.trigger]
enabled = true            # 默认 false —— 开启即授权行动
interval_minutes = 15     # 限幅 1..=1440
reasons = ["mention", "review_requested"]  # fast-path 准入
# repos = ["owner/name"]  # 可选白名单；留空 = 所有仓库
```

会话处于 coordinator 模式时按间隔轮询 `gh api notifications`（需安装
`gh` CLI），经确定性过滤（reason 白名单、可选 repo 白名单、按通知 id
去重——持久化于 `.codesmith/state/triggers.v1.json`）后，把命中候选以
`[github trigger]` 用户角色卡片送入会话。没有"仅观察"档：开启轮询即
授权 coordinator 对 trigger 采取行动。已知限制：仅交互式会话——
runtime-API 与桌面线程不运行轮询。

## 网页搜索 Provider

`web_search` 默认使用 DuckDuckGo，不需要 API 密钥。DuckDuckGo 路径
在 DDG 返回机器人质询或无可解析结果时保留 Bing 回退。Bing 仍可供
明确想要它的用户选择，并且在偏好基于 API 的 provider 时，可以选择
Tavily、Bocha、Metaso 或 Baidu。

`[search]` 表为统一 Web 服务选择 provider，该服务支撑所有 web 工具：
`web_search` 与 `web.run` 的文本搜索都遵循它（切换后端只改配置——
`web.run` 不再固定引擎），而 `fetch_url` 走同一服务的匿名 HTTP 抓取。
请求共享同一条超时/取消/错误分类路径；按域网络策略（`[network]`）
按主机生效，重定向的每一跳都会重新检查。

`fetch_url` 接受可选的 `prompt`：抓取页面、剥离 HTML 后，由会话辅助模型
只针对该页面回答这个问题，返回基于页面内容、简洁的 `answer`，而不是整页
正文。辅助模型优先使用配置的 `[utility_model]`，否则使用会话模型。两者
都不可用时（注入的 client 或构建失败），工具仍然成功，返回页面正文并注明
抽取不可用。

**Metaso**（[metaso.cn](https://metaso.cn)）为自有 key 提供每天 100 次
免费搜索额度；设置 `METASO_API_KEY` 或 `[search] api_key`。旧版本内置的
社区共享 key 已移除——所有安装共用一把 key 会把额度一起耗尽。

**Baidu** 使用位于
`https://qianfan.baidubce.com/v2/ai_search/web_search` 的百度 AI 搜索。
设置 `BAIDU_SEARCH_API_KEY` 或 `[search] api_key`。这只是搜索工具
后端；不会添加百度模型 provider。

**Volcengine** 使用 Volcengine Ark 的搜索后端。设置 `[search] api_key`
或 `VOLCENGINE_API_KEY` / `VOLCENGINE_ARK_API_KEY` / `ARK_API_KEY`
环境变量之一。

**`provider_native`** 使用当前模型 provider 自带的**服务端网页搜索工具**
（Anthropic 兼容的 `web_search`），而不是独立的搜索后端。它不需要
`[search] api_key`：直接复用 provider 的 `base_url`、`api_key` 和模型，
因此在支持服务端搜索的 Anthropic 兼容网关上（例如 BigModel 的
`/api/anthropic` 端点）用你已有的 key 就能工作。搜索引擎对纯 HTML 抓取
做反爬拦截时，这条链路仍然可用。当前 provider 必须是 Anthropic 兼容的
（`provider = "anthropic"`）；其他 provider 会在启动时直接报错，而不是
悄悄回退到抓取。

```toml
[search]
provider = "provider_native"
```

```toml
[search]
provider = "baidu" # duckduckgo | bing | tavily | bocha | metaso | baidu | volcengine | provider_native
# api_key = "YOUR_KEY" # required for tavily, bocha, metaso, and baidu
```

## 本地媒体附件

在输入框中使用 `@path/to/file` 可将本地文本文件或目录上下文添加到
下一条消息。使用 `/attach <path>` 附加任意本地文件（不限于图像），或使用
`Ctrl+V` 从剪贴板附加图像。音频/视频文件在摄入时被拒绝——本构建没有任何
可以转录或查看它们的消费者。

当活跃的 provider+模型支持视觉时，附加的图像会作为**原生图像内容块**
（OpenAI 兼容的 `image_url` 载荷）随消息发送——无需工具往返。视觉
支持由静态模型名矩阵判定（deepseek-vl*、Qwen-VL、GLM-V、gpt-4o 及
之后、claude-*、xiaomi mimo-v2.5 等），并可按 provider 覆盖：

```toml
[providers.openai]        # 或任意 [providers.*] 表 / [[providers.custom]] 条目
vision = true             # 网关前端是矩阵看不到的视觉模型时
```

自定义 `[[providers.custom]]` 网关默认为 `false`（矩阵中没有条目）——
需显式设置 `vision = true` 才能启用内联图像。不支持视觉时，附件降级
为文本引用模式：`[Attached image: … at <path>]` 占位行，外加一条
指引模型使用 `image_analyze` 工具（配置了 `[vision_model]` 时）或
`read_file` 的 OCR 提取的说明。

非图像附件按类型分派。文本文件（`md`、源代码、`json`、`csv` 等）的
内容会**内联进消息**——每个文件最多 64 KiB；超过上限的文本文件与其余
二进制（`zip`、`pdf`、`bin` 等）一样以**持久路径引用**附加：消息中
一行给出存储路径、字节数与媒体类型，模型按需用 `read_file` 或 shell
工具读取。PDF 有意走路径引用——`read_file` 已有文本提取，附件路径
不重复造一份。

每个进入消息的文件都会先拷贝到内容寻址存储
`~/.codesmith/attachments/<sha256>.<ext>`（相同内容只存一份），对话记录引用
的是存储路径而非你的原始文件——因此恢复的会话仍带着它的附件并可重新发送
给模型，即便原文件已被移动或删除。摄入上限固定：每个文件最多 10 MiB、每条
消息最多 8 个附件；除音频/视频外任何类型都可摄入。超限附件会被
明确拒绝——`/attach` 时检查类型、大小与数量，发送时对 `@path` 图像再检
一次——且拒绝记录与已接纳的一起写入会话文件（`context_references`，附
原因），绝不静默丢弃。上下文压缩把携带图像的消息摘要掉之后，最近的图像
（最多四张）会经由恢复 plan/todo 的同一个压缩后重注入挂点，以原生图像块
重新发给模型——内联文本与路径引用是普通消息文本，随消息一起被压缩。

附件行在提交前显示在输入框上方；移动到输入框开头，按 `↑` 选择附件
行，然后按 `Backspace` 或 `Delete` 将其移除，无需手动编辑占位文本。

## 托管配置与 requirements

codesmith 支持策略分层模型：

1. 用户配置 + profile + 环境变量覆盖
2. 托管配置（如果存在）
3. requirements 校验（如果存在）

在 Unix 上默认为：
- 托管配置：`/etc/codesmith/managed_config.toml`
- requirements：`/etc/codesmith/requirements.toml`

requirements 文件的形式：

```toml
allowed_approval_policies = ["on-request", "untrusted", "never"]
allowed_sandbox_modes = ["read-only", "workspace-write"]
```

如果配置的值违反 requirements，启动会失败并给出描述性错误。

公式、干预行为和遥测请参阅 `docs/capacity_controller.md`。

## 关于 `codesmith doctor` 的说明

`codesmith doctor` 遵循与二进制文件其余部分相同的配置解析规则。也就是
说 `--config` 和 `CODESMITH_CONFIG_PATH`
都会被尊重，MCP/skills 检查使用解析后的 `mcp_config_path` /
`skills_dir`（包括环境变量覆盖）。

要初始化缺失的 MCP/skills 路径，请运行 `codesmith setup --all`。
也可以运行 `codesmith setup --skills --local` 创建工作区本地的
`./skills` 目录。

`codesmith doctor --json` 输出机器可读的报告，并跳过实时 API
连通性探测。顶层键有：`version`、`config_path`、`config_present`、
`workspace`、`api_key.source`、`base_url`、`default_text_model`、
`strict_tool_mode`、`search_provider`、`memory`、`mcp`、`skills`、
`tools`、`plugins`、`storage`、`sandbox`、`platform`、
`api_connectivity`、`capability`。CI 使用方应依赖 `api_key.source`
（`env`/`config`/`missing`），而不是解析人类可读的 `doctor` 文本。

`capability` 键包含按 provider 的能力信息，这些信息派生自静态知识
（发布文档、API 指南）而不是实时 API 探测。顶层子键有：
`resolved_provider`、`resolved_model`、`context_window`、`max_output`、
`thinking_supported`、`cache_telemetry_supported`、`alias_deprecation`
和 `request_payload_mode`。显式设置的 `[providers.<id>] context_window`
（或 `[[providers.custom]]`）会替换 `context_window`；未设置时保持静态
值，包括已废弃别名的映射（DeepSeek `deepseek-chat` → V4 的窗口）。

在 CI 脚本中使用 `capability.context_window` 和 `capability.max_output`
进行模型上限检查；不要把 `capability.max_output` 当作每轮请求预算。
使用 `capability.thinking_supported` 决定是否配置推理力度。

## setup 的 status、clean 与扩展目录

`codesmith setup` 在现有的 `--mcp`、`--skills`、`--local`、
`--all` 和 `--force` 之外还接受几个标志：

- `--status` —— 打印紧凑的一屏状态（api key、base URL、模型、
  MCP/skills/tools/plugins 数量、沙箱、`.env` 是否存在）。只读且不
  联网；可在 CI 中安全运行。如果 `.env` 缺失而工作区中存在
  `.env.example`，状态输出会提示 `cp .env.example .env`。
- `--tools` —— 搭建 `~/.codesmith/tools/`，其中包含描述自描述
  frontmatter 约定（`# name:` / `# description:` / `# usage:`）的
  `README.md` 以及遵循该约定的 `example.sh`。该目录有意不做自动
  加载；请通过 MCP、hooks 或 skills 将单个脚本接入代理。
- `--plugins` —— 搭建 `~/.codesmith/plugins/`，其中包含 `README.md`
  和使用与 `SKILL.md` 相同 frontmatter 形式的 `example/PLUGIN.md`
  占位文件。插件同样不会自动加载；当你希望它们生效时，请从 skill、
  hook 或 MCP 包装器中引用它们。
- `--all` —— 现在一起搭建 MCP + skills + tools + plugins。
- `--clean` —— 列出 `~/.codesmith/sessions/checkpoints/latest.json` 和
  `offline_queue.json`（如果存在）。旧版
  `~/.codesmith/sessions/checkpoints/` 文件不会被自动扫描；设置
  `CODESMITH_HOME=~/.codesmith` 可进行一次性的旧版清理。传入
  `--force` 才会实际删除匹配的文件。这绝不会触碰真实的会话历史或
  任务队列。

`--status` 和 `--clean` 与脚手架类标志互斥。

## 引擎为何剥离 XML/`[TOOL_CALL]` 文本

codesmith 仅通过 API 工具通道（结构化的 `tool_use` / `tool_call` 项）
发送和接收工具调用。`crates/agent-runtime/src/engine/turn/stream.rs` 中的流式循环会
识别一组固定的伪包装器起始标记——`[TOOL_CALL]`、`<codesmith:tool_call`、
`<tool_call`、`<invoke `、`<function_calls>`——并将它们从可见的助手
文本中清除，而绝不会把它们变成结构化工具调用。当包装器被剥离时，
循环会在该轮发出一条紧凑的 `status` 通知，让用户明白为什么可见文本
变少了。任何重新启用基于文本的工具执行的更改都应视为回归；
`crates/agent-runtime/tests/protocol_recovery.rs` 中的协议恢复测试锁定了该契约。
