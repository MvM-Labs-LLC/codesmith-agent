# ACP agent

CodeSmith 通过 stdio 讲
[Agent Client Protocol](https://agentclientprotocol.com)。Zed、t3code 以及
任何自定义 ACP 客户端都可以启动 `codesmith serve --acp`，把它当作一个完整
的编码 agent 来驱动：CodeSmith 的工具、会话和配置都可用。

## 快速开始

```sh
codesmith serve --acp
```

进程从 stdin 读换行分隔的 JSON-RPC，向 stdout 写协议专用的 JSON（日志走
stderr）。它像 REPL 一样加载 `~/.codesmith/config.toml`（或
`CODESMITH_CONFIG_PATH`），所以客户端可以直接驱动已经配置好的 CodeSmith。

凭据也可以通过环境变量传入：`CODESMITH_API_KEY`、`CODESMITH_PROVIDER`、
`CODESMITH_MODEL`、`CODESMITH_BASE_URL`、`CODESMITH_AUTH_MODE`。用
`CODESMITH_HOME` 或 `CODESMITH_CONFIG_PATH` 隔离第二个账号或 profile。

### t3code

1. **Settings → Providers → Add provider → Show more → Local ACP command**
2. Executable：`codesmith`
3. Arguments 逐行填：`serve`、`--acp`
4. Environment：上面的凭据/配置变量
5. CodeSmith 自身的审批策略保持 `suggest`（不要设 `CODESMITH_YOLO` 或
   `approval_policy = "auto"`），否则 t3code 的 Supervised 模式收不到审批请求。

也可以走 ACP Registry 安装同一份二进制；见下文[Registry](#registry)。

## 会话接口

| 方法 | 行为 |
| --- | --- |
| `initialize` | 报告协议版本 1，以及模型/模式/命令/elicitation 能力。 |
| `session/new` | 按客户端 `cwd` 创建活动会话；返回 `models` 与 `modes`，接受 `mcpServers`。 |
| `session/list` | 列出已保存会话（新的在前）；传 `cwd` 时按项目过滤。 |
| `session/load` / `session/resume` | 重新加载已保存会话，并以 `_meta.isReplay` 回放文本、推理、工具调用和工具结果；返回 `models` 与 `modes`。 |
| `session/prompt` | 运行一个引擎回合；文本、推理、工具调用以 `session/update` 流式返回。 |
| `session/cancel` | 取消进行中的回合；prompt 以 `cancelled` 应答。 |
| `session/close` | 丢弃活动会话；已保存记录保留。 |
| `session/delete` | 释放活动会话并删除已保存记录（幂等）。 |
| `session/fork` | 以源会话的对话记录开一个新的活动会话；在 fork 完成一个回合前不落盘。 |
| `session/set_model` | 切换会话模型；已保存记录同步更新。 |
| `session/set_mode` | 在 `agent` 与 `plan` 之间切换。 |
| `session/request_permission` | Server → client，用于审批、路径访问和沙箱提权。 |
| `elicitation/create` | Server → client，客户端声明 form elicitation 时用于 `request_user_input`。 |

**模型。** `session/new` 报告配置的模型外加 `auto`（按请求路由）。客户端可以
通过 `session/set_model` 传任意模型 id（t3code 的 custom model 入口）；每个
prompt 都携带该选择，活动引擎还会收到 `Op::SetModel`，压缩窗口随之更新。

**模式。** 只提供 `agent` 与 `plan`。刻意不提供自动批准模式：需要监督审批的
客户端必须能继续看到审批。`yolo` 与 `coordinator` 仍由 CodeSmith 配置控制。
这里的 agent 模式对每次文件写入都会询问，这一点与 REPL 不同——REPL 里对工作区
普通文件的写入直接执行（见 [GUIDE_cn.md](GUIDE_cn.md)“模式”一节）：该规则由宿主
选择开启，只有 REPL 打开。

**命令。** `available_commands_update` 广告 `compact`；把 `/compact` 作为
prompt 发送会执行手动压缩而不是模型回合，压缩完成时 prompt 才应答。

**图片。** 只有配置的模型支持 vision 时才广告 `promptCapabilities.image`。
图片块走与 REPL、HTTP turn API 相同的持久化附件存储；纯图片 prompt 会带上
provider 能往返的 `[image]` 文本占位符。

**会话记录共享。** ACP 会话就是 REPL 写的同一份
`~/.codesmith/sessions/<uuid>.json`。编辑器里开始的对话可以在终端用
`/resume` 继续，反之亦然。`session/load` 会采用记录里的模型。

## MCP 服务器

`session/new`、`session/load`、`session/fork` 接受 ACP `mcpServers`
（`stdio`、`http`、`sse`；`acp` 隧道条目会被跳过，因为服务端没有广告该
能力）。客户端服务器会合并在用户的 `mcp.json` 之上（同名时客户端优先），
写入 `0600` 的 per-session 文件；引擎为该会话读取该文件，活动会话释放时
删除。变更集合需要新的 `session/new` 或 `session/load`。

在 t3code 里，这就是 T3 MCP 工具可用的原因：t3code 通过 HTTP 注入自己的
服务器（CodeSmith 广告 `mcpCapabilities.http` 与 `.sse`），或者走 stdio。

## 权限

所有 gate 都 fail closed：错误、取消、超时或无法识别的回答都拒绝该调用。

- **工具审批** —— `session/request_permission` 提供允许一次 / 本会话允许 /
  拒绝。"本会话允许"记住该审批分组键，但不持久化。
- **路径访问** —— 工具访问工作区外路径时，以 `locations` 和 `rawInput`
  发出请求。允许一次只授权本回合；"本会话允许"还会把路径持久化到工作区
  trust 列表，与 REPL 的 `/trust add` 一致。
- **沙箱提权** —— 询问是否用当前模式的沙箱策略重试一次；后续调用不会记住。
- **用户输入** —— `request_user_input` 变成 `elicitation/create` 表单
  （每个问题一个必填字符串 enum）。不支持 form elicitation 的客户端得到与
  `codesmith exec` 相同的取消结果。

## Registry

`scripts/acp-registry-manifest.py` 从 release bundle 生成 ACP Registry 条目：

```sh
python3 scripts/acp-registry-manifest.py \
  --bundles-dir bundles \
  --version 0.12.0 \
  --base-url https://github.com/camilesing/CodeSmith/releases/download/v0.12.0 \
  --output bundles/codesmith-acp-agent.json
```

输出 `version` + `agents` 信封，每个平台一个 `distribution.binary` target
（`darwin-aarch64`、`darwin-x86_64`、`linux-aarch64`、`linux-x86_64`、
`windows-x86_64`），各自携带 archive URL、包内 `cmd` 和 SHA-256。release
workflow 在构建 bundle 后运行它，并把 `codesmith-acp-agent.json` 附加到
release，因此条目可以随 release 提交到公共 ACP Registry（外部仓库）。

`linux-riscv64` bundle 没有对应的 ACP Registry 平台键，刻意跳过。

## 已知限制

- 不协商 ACP v2：服务端回答 `protocolVersion` 1，因此不发送 v2 config
  options 和 `usage_update`。客户端使用 v1 的模型/模式回退。
- `session/fork` 从当前会话头 fork；不支持从更早回合 fork（`_meta` 回合
  引用会被忽略）。
- 不支持音频 prompt；图片 prompt 取决于所配置模型的 vision 能力。
- 未实现 ACP 隧道 MCP 传输（`mcpCapabilities.acp`）。
- 每个会话同时只有一个 prompt；第二个会被拒绝。steering 是客户端的队列，
  不是 agent 的。
- `session/list` 没有分页；由存储的保留上限约束。
- "本会话允许"随活动会话存在；路径访问例外，会通过工作区 trust 列表持久化。