# 扩展

CodeSmith 扩展是编译内置或从安装根以 dylib 加载的模块，它们向 agent 循环贡献**工具**、**斜杠命令**与**生命周期事件处理器**，并通过同一注册面贡献 **provider**、**提示词分段**、**技能**、**消息投影**与**工具守卫**。扩展是一个工厂（`impl Extension`），在 `configure` 期间向 `ExtensionApi` 注册自己的贡献项。

> **脚本 Mod。** 同一 `Extension` 契约也由 Rhai 脚本 **Mod** 实现（`~/.codesmith/mods/<id>/mod.toml` + `mod.rhai`）—— 无需编译 Rust 即可获得钩子、工具、斜杠命令与持久 KV，首次激活门控并支持热重载。它们运行在本文档描述的同一套 runner / 接缝 / 重载机制之上。作者指南：[MODS_cn.md](MODS_cn.md)——其中含"该用哪一层"的逐表面地图（Rhai mod / 内建 Rhai / Rust 扩展）。

宿主在引擎构建时（`build_extension_runtime()`，位于
`crates/cli/src/core/engine.rs`）组装扩展运行时，并在每次运行时重载
（`manage_mods` 工具的 `action="reload"`）时重新组装：发现编译内置注册（`inventory`）+
dylib 源（安装根）→ 与磁盘上的 `ExtensionStateStore` 对账（跳过
已禁用的）→ 针对一个 stub api 逐个加载并配置 → `bind_core` 宿主
上下文 —— 之后 runner 将生命周期事件分发给已注册的处理器。

扩展工具按轮实时接入宿主：通过
`EngineHost::build_turn_dispatcher` 中的 `register_extension_tools`
注册到每轮的 `ToolRegistry`，agent 循环将其视为普通的
`ToolSpec`（对子代理按来源分层 —— 见
[沙箱立场](#沙箱立场)）。扩展/mod 的**斜杠命令在 REPL 中分发**：
`ExtensionRunner::try_dispatch_command`
（`crates/extensions/src/runner.rs`）由行式 REPL 在用户命令之后、内建
静态表之前调用 —— mod 命令可遮蔽内建命令，用户命令可遮蔽 mod 命令。

每次 populate/reload 还会为每个发现的扩展/mod 收集一条结构化审计条目 —— `Loaded` / `Failed { 原始错误 }` / `PendingConsent` / `Disabled` / `TrustGated` —— 以启动被动通知、reload 消息与 `tracing` 汇总（有失败时）三个面呈现。mod.toml 校验为 schema 聚合式（错误带字段路径）。

## 注册面

扩展可注册的一切，以及宿主对它们的处理：

- **工具 + 斜杠命令** —— `register_tool(Box<dyn ToolDefinition>)` /
  `register_command(Box<dyn CommandDefinition>)`；按上文所述按轮实时接线（仅限主轮）。
- **内建命令停用（`disable_command`）** —— 隐藏一个内建斜杠命令的
  表项（分派、`/help`、Tab 补全全部跳过）而不提供替代实现；同名的
  用户命令与 mod 注册命令仍然可用（user > mod > builtin）。框架对
  名称不透明存储——由宿主按其内建表解析并对未知名称告警。随该
  generation 的其他绑定注册在 reload 时一并清除。
- **Provider（Rust 形态：`register_provider`）** —— 完整的
  `Arc<dyn ProviderFactory>`，汇入宿主解析客户端所用的
  `codesmith_agent::provider::SharedProviderRegistry`。注册会写日志
  （target `codesmith_extensions`），并在下一次客户端解析时生效 ——
  已构建的客户端从不被热替换。注销经 `ProviderRegistration` drop guard
  对称完成；reload 丢弃该 generation 的全部 guard。
- **Provider 别名（脚本形态：`register_provider_alias`）** —— 声明式
  别名到内置 provider（新自定义 id + 可选 `base_url` /
  `default_model` / `http_headers` 覆盖）；即 Rhai 的
  `register_provider(spec)` 原生函数。Rhai mod 无法实现 `LlmClient`
  （设计上无 async/网络），因此这是它们唯一的 provider 贡献形式。
- **Turn 执行器（`register_turn_executor`，Rust/dylib 层）** —— 从零编写
  的 turn 循环（`Arc<dyn TurnExecutorFactory>`，经
  `codesmith_agent_runtime::engine::contribute_turn_executor` 整体装箱）。
  贡献经 api 对象流入宿主内存（dylib 自己的静态量对 dlopen 的映像私有）；
  引擎在下一个 turn 装配时收养到进程共享的 `TurnExecutorRegistry`、打上
  世代戳，配置用 `turn_executor = "<id>"` 选用。生命周期绑定世代：reload
  的库腾挪记录退役阈值，引擎 op loop 在两阶段 dylib 卸载**之前**按阈值
  清扫注册——注册表永远不会持有指向已解除映射内存的 vtable；reload 重新
  加载扩展时按新世代重新注册。被拒绝的替换（该 id 上有 in-flight turn）
  保持待定，下个装配重试。不对脚本 mod 开放——它们的循环贡献是
  `register_loop`。
- **提示词分段（`register_prompt_section`）** —— 追加到基础系统提示词的
  命名、会话内稳定分段（≤16 段，加载时校验）。宿主在每轮
  `BeforeAgentStart` 接缝**之前**追加它们，因此 handler 的整段提示词
  替换仍然优先。reload 清除该 generation 的分段（前缀缓存纪律）。
- **消息投影（`register_message_projection`）** —— 宿主在会话转录上
  维护的折叠（Rhai 形态：`register_message_projection(key, init, fold)`
  注册 + `projection_state(key)` 读取）。追加式增量折叠；整体替换
  （会话重载重建、压缩、`/edit` 回滚）从头重折。状态从不落快照 ——
  它由日志重建。
- **技能（`register_skill`）** —— 会话技能目录中的一个内存技能
  （Rhai 形态：`register_skill(spec)`，字段 `name` / `description` /
  `body` / 可选 `when_to_use`）：系统提示词 `## Skills` 块、`/skills`
  与按名的 `load_skill` 均可见，来源归因 `mod: <owner>`。
  名字与文件系统目录冲突时文件系统获胜；名字已被其他 mod 持有则加载
  失败；≤16 个；reload 清除该 generation 的注册。注册技能不带
  `paths`（不参与条件匹配），子代理不渲染技能目录。
- **工具守卫（`GuardHandler`；Rhai 形态 `register_guard(callback)`）** ——
  包在 `ToolCall` 接缝上的 deny-only 闭包：返回字符串即拒绝该调用
  （归因 `guard (mod: <id>)`），返回其他任何值则弃权。没有 allow 或
  transform 词汇，拒绝由构造保证单调（block 短路整条链）。守卫在接缝
  处、审批之前评估，同样把关子代理工具调用（子代理的 turn 按其
  agent 类型作用域分发 `ToolCall`；script 来源的处理器一并覆盖）；
  脚本出错则弃权并打 warn。
- **事件处理器（`on` / `on_variant`；Rhai 形态：任意 kind 用
  `on(event, cb)`，通用 Agent 对齐的 emit/serial 子集用 `on_event(kind, cb)`
  ——waterfall kind 会让 mod 加载失败）** —— 见
  [处理器](#处理器结果--按变体订阅)。

### 工具目录：`ToolsChange` + 能力清单

回合分发器将编译后的模型可见目录与上一主回合基线做差量（来源分类
快照见 `cli/src/core/tool_catalog.rs`），发出仅 emit 的
`ToolsChange { added, removed }`；`/tools` 按来源分组展示当前基线。
首次构建静默建立基线；子代理工具集走独立路径（`spawn_subagent`），
不会让基线来回翻转。

会话级选择存于能力清单（`~/.codesmith/capabilities.toml`，
`[tools] disabled = [...]`；环境变量覆盖
`CODESMITH_CAPABILITIES_MANIFEST`）。被禁用的工具在组合点
（`EngineConfig.disabled_tools`）移除 —— 在主轮与任何子代理中都既
不可见也不可执行，与 spawn 深度无关。轮内掩码（preset 的
`tools.include`/`exclude`、斜杠命令 frontmatter、每轮的
`allowed_tools`/`blocked_tools`）叠加其上，无法复活被禁用的工具。
该文件每进程读取一次；畸形的清单会让引擎构建大声失败。旧
config.toml 的 `[tools].overrides <name> = { type = "disabled" }` 形态
仍可解析（外部配置契约）并且生效 —— 以弃用警告并入有效集合。

## 引导（Bootstrap）

编译内置的扩展通过 [`inventory::submit!`](https://docs.rs/inventory)
注册。在 `crates/extensions/src/lib.rs` 中声明 `pub mod <name>;` 就是
发现所需的全部 —— 无需运行时注册调用。宿主的
`build_extension_runtime()` 在引擎构建时调用一次
`codesmith_extensions::discover_static()`。

## REPL 内管理器

`/extension` 命令组（`crates/cli/src/interactive/commands/extension_cmds.rs`）
是用户操作面：

| 子命令 | 效果 |
|---|---|
| `/extension list` | 列出编译内置 + 已安装扩展（id、版本、范围、启用状态、安装来源）。 |
| `/extension info <id>` | 显示单个扩展的元数据（版本、来源、dylib 路径、配置、来源记录、启用状态）。 |
| `/extension enable <id>` | 在 `extensions_state.toml` 中标记启用；在下次 `/extension reload` 生效。 |
| `/extension disable <id>` | 标记禁用；同样等重载生效。 |
| `/extension status` | 报告绑定的 runner 代数 + 已绑定工具/命令数（外加启动审计中的失败加载），然后列出 turn 执行器槽位（通用 Agent D1）：每个已注册的 `turn_executor` id、本会话选中的是哪个、各自在飞的 turn 数——主 turn 与按 spawn 深度分组的子代理，数据来自租约注册表（无在飞时显示 `idle`）。视图只读；注册表本身是公开的 seam 表面（注册走 `shared_turn_executors`（host 档）或 `register_turn_executor`（dylib 档））。 |
| `/extension reload` | 重新填充共享 runner `Arc` —— 与 `manage_mods` 工具同一 chokepoint（见下文）。 |
| `/extension install <source> [--global]` | 拉取（`git:` / `path:` / `crate:` / `prebuilt:`）→ 构建（源码类走 `cargo build`）→ 放置到 `<root>/<id>/`，写 `extension.toml` 与加载器校验的 sha256 边车，并记录 `installed[]` 来源。默认装到项目根；`--global` 选择 `~/.codesmith/extensions`。向**未受信任**工作区做项目安装会打印警告（发现侧信任门仍会拒载——用 `/trust add <path>` 信任该工作区）。`/extension reload` 加载它。 |
| `/extension uninstall <id>` | 移除 `<root>/<id>/` 并清除来源记录；绑定在下次重载清除，dylib 在下一个轮边界卸载。 |

`prebuilt:<https-url>` 仅限 HTTPS，可选 `--checksum <sha256>`（不匹配
则拒绝安装）。

运行时重载机制（`/extension reload`、`/mods reload` 与 `manage_mods`
工具共用 —— `crates/cli/src/mod_ops.rs` →
`reload_extension_runtime`，`crates/cli/src/core/engine.rs`）：

- 它会重新填充**共享的 runner `Arc`**，且在此之前先排空该运行时的在飞
  子代理 turn（结构性所有权，通用 Agent 对齐 ——
  `agent-runtime/src/turn_lease.rs`）：每个租约收到带原因的取消
  （`extension reload`，通用 Agent `disposed` 的类比），按 spawn 深度从深到浅，
  并有界等待其结束（`RELOAD_DRAIN_TIMEOUT`，5 秒）；超过界限仍未释放的
  租约会写进 reload 消息并继续重载（子代理不持有 dylib 句柄，因此下面的
  卸载仍然安全）。主 turn（深度 0）永不排空——REPL 路径没有在飞主 turn，
  `manage_mods` 工具路径里主 turn 就是重载发起者（通用 Agent 的发起者血缘排除；
  排空它会自等死锁）。有在飞租约的 turn-executor id 同样拒绝被替换
  （`TurnExecutorRegistry::register` 带在飞数 fail loud）。随后：执行
  runner 的清除套件（`clear_bound_registrations`：handlers、tools、
  commands、已停用的内建命令、providers（丢弃注册 guard）、prompt
  sections、skills、消息投影、policies）→ `drain_libraries_to_pending`
  → `invalidate`（递增 generation）→ 发现（静态 + dylib）→ 与状态对账
  → 逐个 `load` → `bind_core`（全新的 `HostExtensionContext`）。
  `App.extension_runner` 和 Engine 的字段都会实时更新（没有 `Arc`
  交换 —— 它们共享引擎构建的那一个）。被排空的 `Library` 会在引擎
  op-loop 的下一次顶部（轮边界）被 `drop_pending`。重载前绑定的
  处理器之后不再观察（被清除，而不是重复）；新安装的扩展会在下一
  次重载时被拾取。
- **安装根 + 信任门** —— 不变：dylib 安装位于
  [发现](#发现)一节所记载的安装根之下，项目本地 dylib 在加载时仍受
  工作区信任门控（`apply_trust_gate`）—— 安装本身在设计上与信任无关。

## 发现

- **静态（编译内置）：** 扩展通过 `inventory::submit!` 注册一个
  `ExtensionRegistration { factory, metadata }`；`discover_static()`
  收集链接进二进制的每一个注册。树内 `scratchpad` 示例是参考注册。
- **Dylib（安装根）：** `discover_dylib(&global_roots, &project_roots)`
  遍历安装根（全局 `~/.codesmith/extensions`，项目本地
  `.codesmith/extensions`）。每个根可以是扩展子目录的容器、单个清单
  目录（含 `extension.toml`）、或裸 `.dylib`/`.so`/`.dll` 文件；来源按
  规范化 dylib 路径去重。加载经 `libloading` 与 lockstep
  `*mut dyn Extension` 交接（`codesmith_register_extension`），加载器
  校验安装时写入的 sha256 边车。项目本地信任门（`apply_trust_gate`）
  在工作区未受信任时丢弃项目根的 dylib；`ProjectTrust { FirstLoad }`
  事件在 onboarding 接受时翻转该信任。

## 最小示例

树内 `scratchpad` 扩展（`crates/extensions/src/sample_scratchpad.rs`）
贡献了全部三个基础贡献点 —— 一个工具、一个斜杠命令与一个事件
处理器。原文摘录：

```rust
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use codesmith_agent::extension::*;
use codesmith_tools::{ToolCapability, ToolResult};
use serde_json::{Value, json};

use crate::ExtensionMetadata;
use crate::discovery::ExtensionRegistration;

/// Instance-scoped scratchpad string: created once per `ScratchpadExtension`
/// in `configure` and shared by that instance's tool + command, so concurrent
/// sessions never read or overwrite each other's scratch data (a real
/// per-session store scoped via [`ExtensionContext`] is §F2). Guarded by a
/// `std::sync::Mutex` because extension handlers/tools may be called from any
/// runtime worker.
type Scratch = Arc<Mutex<Option<String>>>;

/// The sample extension. [`Extension::configure`] registers all three
/// contribution kinds against the (stub) [`ExtensionApi`]; the runner flushes
/// them into the live registries at `bind_core`.
pub struct ScratchpadExtension;

#[async_trait]
impl Extension for ScratchpadExtension {
    fn metadata(&self) -> &ExtensionMetadata {
        static M: ExtensionMetadata = ExtensionMetadata::new("scratchpad");
        &M
    }
    async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
        let scratch: Scratch = Arc::new(Mutex::new(None));
        api.register_tool(Box::new(ScratchTool {
            scratch: Arc::clone(&scratch),
        }))?;
        api.register_command(Box::new(ScratchCommand { scratch }))?;
        api.on(Arc::new(TurnStartLogger))?;
        Ok(())
    }
}

// ScratchTool: impl ToolDefinition (name/description/input_schema/capabilities/execute)
// ScratchCommand: impl CommandDefinition (name/description/run)
// TurnStartLogger: impl Handler (handle)

inventory::submit! {
    ExtensionRegistration {
        factory: || Box::new(ScratchpadExtension),
        metadata: ExtensionMetadata::new("scratchpad"),
    }
}
```

`cargo test -p codesmith-extensions scratchpad_is_discoverable` 可证明
发现能拾取它（REPL 里 `/extension list` 可见 —— 见
[REPL 内管理器](#repl-内管理器)）。完整的工具/命令/处理器主体见该文件。

## 扩展字段（trait 契约）

所有契约位于 `crates/agent/src/extension.rs`。扩展作者依赖
`codesmith-extensions`（它 re-export `codesmith_agent::extension::*`），
这样一个 crate 就同时提供了 trait 和运行时辅助。

- **`Extension`** —— 工厂：`metadata() -> &ExtensionMetadata` +
  `async fn configure(&self, api: &dyn ExtensionApi) -> Result<(), ExtensionError>`。
- **`ExtensionApi`** —— 注册面（两阶段：加载时为 stub，`bind_core`
  时为真实实现）：`register_tool(Box<dyn ToolDefinition>)` /
  `register_command(Box<dyn CommandDefinition>)` /
  `on(Arc<dyn Handler>)`（订阅所有事件）/
  `on_variant(ExtensionEventKind, Arc<dyn Handler>)`（仅订阅一个变体
  —— runner 在分发前按 `event.kind()` 过滤按变体处理器）+ 用于过期
  上下文防护的 `generation() -> u64`，以及上文的路线 A/B 注册项和
  带作用域的变体（`register_tool_scoped` / `on_variant_scoped` /
  `restrict_tools`——见[注册作用域](#注册作用域通用-agent-对齐)）。
- **`ExtensionContext`** —— 交给处理器的以读为主的宿主状态：
  `cwd() / mode() / is_idle() / signal() / generation()` 为真实实现；
  `abort() / shutdown() / compact() / get_context_usage()` 返回
  `ExtensionError::Unimplemented`（见[已知限制](#已知限制)）。
- **`ExtensionCommandContext: ExtensionContext`** —— 交给命令处理器
  的严格子 trait；它不携带任何会话变更方法（这一拆分是为了类型
  安全）。
- **`ExtensionEvent`** —— `#[non_exhaustive]`，32 个变体（`resources-discover` 已于 0.11.0 移除；`provider-request-error` 随 通用 Agent 重试瀑布加入；`turn-stopping` 随 通用 Agent 串行 steer 加入；五个 workflow 生命周期事件随模型可写的 `workflow` 工具加入；`result-verified` 随结果声明验证器的 turn 后判定加入）：
  `SessionStart` / `TurnStart` / `ToolCall` / `ToolResult` / `TurnEnd` /
  `SessionShutdown` / `ProjectTrust` / `Input` /
  `BeforeAgentStart` / `AgentStart` / `BeforeProviderHeaders` /
  `BeforeProviderRequest` / `AfterProviderResponse` /
  `AssistantStream` / `ToolExecutionStart` / `ToolExecutionUpdate` /
  `ToolExecutionEnd` / `AgentEnd` / `AgentSettled` /
  `SessionBeforeSwitch` / `SessionBeforeFork` / `SessionBeforeCompact` /
  `SessionCompact` / `ToolsChange` / `TurnStopping` / `WorkflowStart` /
  `WorkflowLog` / `WorkflowAgentStart` / `WorkflowAgentEnd` /
  `WorkflowEnd`。`ExtensionEvent::kind()` 将每个
  变体映射到一个 `ExtensionEventKind` 判别值，用于按变体分发。
- **`Handler`** —— 返回结果：
  `async fn handle(&self, event: &ExtensionEvent, ctx: &dyn ExtensionContext)
  -> Result<HandlerOutcome, ExtensionError>`。返回 `Continue`（无变化；
  继续）、`Cancel { reason }`（中止周围的操作 —— 仅对 `SessionBefore*`
  变体与 `TurnStopping` 有意义，后者是倒置读法：周围的操作就是"停止
  轮"，所以 `Cancel` 让轮继续，`reason` 成为追加为 user 消息的 steer
  提示）、`Block { reason }`（阻止操作 —— 仅对 `ToolCall` 与
  `ProviderRequestError` 有意义）、`Ask { reason }`（把操作路由到宿主
  审批通道 —— 仅对 `ToolCall` 有意义；**fail-closed**：无通道 ⇒ 调用
  被拒绝，绝不静默放行）或 `Transform(ExtensionEvent)`（替换正在运行的事件供后续
  处理器使用，并在具备变换能力的接缝处应用其可执行字段 ——
  `Input`/`BeforeAgentStart`/`BeforeProviderRequest`/`ToolCall`/
  `ToolResult`）。变体特定语义由宿主在每个接缝处强制执行；不合时宜
  的结果（例如在 `TurnEnd` 处 `Block`）会被忽略（按 `Continue`
  处理）。`emit` 按注册顺序链接处理器，因此 `Transform` 对下一个
  处理器可见；`Cancel`/`Block`/`Ask` 短路。
- **`AroundToolHandler`** —— 通用 Agent around-dispatch（tools/execute）：
  `async fn call(&self, call: ToolCallEvent, next: ToolCallNext<'_>) ->
  Result<ToolResult, ToolError>`。经 `ExtensionApi::register_around_tool`
  注册；handler 按注册顺序组合（最外层在前），包裹**两条**分发臂 ——
  并行与串行 —— 包住整个执行事务（串行臂的审批门也在内，因此否决
  连问题一起跳过）。从不 `await next` 即否决；否决词汇是
  `Err(ToolError::permission_denied(reason))`，与审批拒绝同一反馈形状。
  around 链的结果是执行结果：计入 loop guard 失败升级（不同于 `Block`
  干预）。不对脚本 mod 开放（异步接缝——见 `docs/MODS.md`）。
- **`AroundTurnHandler`** —— 内核组合的运行期半边（通用 Agent 的 `next()`
  包裹一个完整 turn——主 turn 与每个子代理 turn）：`async fn call(&self, turn: TurnAroundEvent, next:
  TurnNext<'_>) -> anyhow::Result<StopReason>`。经
  `ExtensionApi::register_around_turn` 注册；handler 按注册顺序组合
  （最外层在前），包住已组合执行器的 `AgentExecutor::run` —— 在循环
  前后加阶段，或不 `await next` 直接返回自己的 `StopReason` 即否决。
  `next` 是单次 future（await 一次跑一次内层 turn；「重跑循环」在此
  不可表达）。下一 turn 装配时生效；reload 随本代一并清除。包裹主 turn
  与每个子代理 turn（子代理在其 agent 类型作用域上组合该链——dylib 来源
  的包装从不包裹子代理）；主 turn 上链位于引擎 turn 记账（`TurnStarted` /
  `TurnComplete`、收割）之内，因此被否决的 turn 仍以 handler 的理由
  正常收尾。与选择半边——`turn_executor` 配置键（`docs/CONFIGURATION_cn.md`）
  ——配对。不对脚本 mod 开放（异步接缝）。
- **`ToolDefinition`** —— 扩展侧工具契约：`name / description /
  input_schema / capabilities / async execute(input, ctx)`。`execute`
  接收一个 `ExtensionContext`（而不是宿主的 `ToolContext`）—— 使
  扩展与 `ToolContext` 的约 30 个宿主耦合字段解耦。
- **`CommandDefinition`** —— 扩展侧斜杠命令契约：
  `name / description / async run(ctx, args) -> CommandOutput`。运行时
  查找是 `ExtensionRunner::try_dispatch_command`，由 REPL 在用户命令
  与内建静态表之间分发。
- **`ExtensionError`** —— `StaleContext`（防护信号）+ `Config` /
  `Tool` / `Command` / `Conflict` / `Install` / `Load` / `Unimplemented`。

## 处理器：结果 + 按变体订阅

`Handler::handle` 返回 `HandlerOutcome`，`ExtensionRunner::emit` 按
注册顺序链接处理器 —— `Transform` 对下一个处理器可见，
`Cancel`/`Block` 短路。每个处理器调用都通过 `catch_unwind` 隔离：
panic 的处理器会通过 `tracing` 记录日志并被跳过 —— 它不会让 agent
循环崩溃 —— 处理器返回 `Err` 同样会被记录 + 链继续（尽力而为）。

用 `on` 订阅**所有**事件，或用 `on_variant` 订阅**某一个**变体
（runner 在分发前按 `event.kind()` 过滤按变体处理器，因此按变体
处理器永远不会看到不匹配的事件）：

```rust
use codesmith_agent::extension::*;
use async_trait::async_trait;

struct AbortCompaction;
#[async_trait]
impl Handler for AbortCompaction {
    async fn handle(
        &self,
        event: &ExtensionEvent,
        _ctx: &dyn ExtensionContext,
    ) -> Result<HandlerOutcome, ExtensionError> {
        // Fires ONLY for SessionBeforeCompact (per-variant subscription).
        match event {
            ExtensionEvent::SessionBeforeCompact =>
                Ok(HandlerOutcome::Cancel { reason: "user aborted".into() }),
            _ => Ok(HandlerOutcome::Continue),
        }
    }
}

async fn configure(api: &dyn ExtensionApi) -> Result<(), ExtensionError> {
    api.on_variant(ExtensionEventKind::SessionBeforeCompact, Arc::new(AbortCompaction))?;
    Ok(())
}
```

## 注册作用域（通用 Agent 对齐）

注册携带一个**作用域**——通用 Agent 的按 agent 作用域键，收敛为两个状态：
`Scope::Global`（默认；所有普通 `register_tool` / `on` / `on_variant`
都用它）与 `Scope::AgentType(id)`（子代理类型字符串：`general`、
`explore`、`implementer`……）。存在三个带作用域的注册方法：

- **`register_tool_scoped(scope, tool)`** —— 面向一个作用域的工具。
  `AgentType(id)` 工具在该 agent 类型的目录视图里**遮蔽**同名的
  global 工具，且绝不进入 global（主轮）视图。
- **`on_variant_scoped(kind, scope, handler)`** —— 面向一个作用域的
  按变体处理器。它只接收在该作用域分发的事件
  （`ExtensionRunner::emit_scoped`）；主轮的 `emit`（Global）永远不会
  触达它。没有带作用域的订阅所有事件形态——请按变体注册。
- **`restrict_tools(scope, names)`** —— **deny-only** 名单，为
  `scope` 覆盖的视图剪掉*global* 扩展工具层（`Global` 条目剪掉每个
  视图包括主轮；`AgentType(id)` 条目只剪该类型的视图）。构造上就是
  单调的，与 `GuardHandler` 给执行时拒绝的棘轮相同：没有 allow 形态、
  条目相交、没有任何东西能重新放行被拒名字。restrictions 不会剪
  scoped 注册（agent 类型为自己声明的东西不能被部署限制投票否决
  ——通用 Agent："restrictions do not affect scoped registrations"），并且
  它们只剪扩展层自己的工具——按名字拒绝内建工具是 `GuardHandler`
  （执行时拒绝）或配置 `disabled_tools` 的领域。

视图推导（`ExtensionRunner::bound_tools_scoped(&scope)`，按名排序）：
global 注册减去所有覆盖该视图的 restriction，然后——对 `AgentType`
视图——把该类型自己的注册叠加上去（同名 ⇒ scoped 胜）。
`bound_tools()` 即 `Global` 视图；主轮的 `register_extension_tools`
解析的正是它，所以 scoped 工具与被全局拒绝的名字永远不会出现在
主目录里。

已知限制：注册作用域按**来源分层**解析（5b）——子代理注册表只挂载
script/compiled-in 扩展工具，子代理 turn 在其 agent 类型作用域上的分发
会跳过 dylib 来源的处理器与 around-tool 包装，因为 detached 后台子代理
（`agent_open` 会话）可能活得比一次 reload 的两阶段 dylib drop 更久，
所以 dylib 贡献保持仅主轮（dylib 甚至无法注册 scoped 工具/处理器——加载
直接失败报错）。子代理 turn 与主 turn 跑同一个循环，在自己的作用域分发
完整生命周期（turn、provider 与工具事件；深度 ≥ 1 的 `SessionBeforeFork`
fork veto 也按子作用域分发——同一条 dylib 安全规则）；会话级事件
（`SessionStart` / `SessionShutdown` / 压缩、`ToolsChange`、`AgentSettled`）
保持仅主轮。带作用域的注册面也未向脚本 mod 开放。按名字
拒绝内建工具不是这份名单的职责（见上）。

## 分发三态（通用 Agent 对齐）+ 宿主接缝映射

每个 `ExtensionEventKind` 声明自己的分发模式（`dispatch_mode()`）
—— 三态之一，命名对齐通用 Agent 扩展模型，两个框架
共用一套词汇：

| CodeSmith `DispatchMode` | 通用 Agent 术语 | 语义 |
|---|---|---|
| `Emit` | emit | 广播：handler 按订阅顺序运行，结果仅具参考性（`Transform`/`Cancel`/`Block` 被忽略） |
| `Serial` | serial | 带否决的有序监听：`Cancel` 中止待定的宿主操作并短路链（`SessionBefore*` 接缝；`TurnStopping` —— 待定操作就是"停止轮"本身，故 `Cancel { reason }` 让轮继续，即 steer，`reason` 成为模型可见的提示） |
| `Waterfall { can_deny: false }` | waterfall | transform 折叠：每个 handler 的 `Transform` 折入运行中的事件（对下一个 handler 可见）；终值作用于接缝（`Input`、`BeforeAgentStart`、`BeforeProviderRequest`、`ToolResult`） |
| `Waterfall { can_deny: true }` | waterfall + deny | 折叠外加 `Block`：handler 可改写事件的可操作字段（`ToolCall`：调用 `input` —— 改写后的输入才是审批、执行与入档的输入；`ProviderRequestError`：重试 `plan`），或直接拒绝操作；拒绝是单调的（`ToolCall`、`ProviderRequestError`）。在 `ToolCall` 处折叠额外遵守 `Ask { reason }` —— 审批通道路由，fail-closed（见接缝表） |

该匹配与 `kind()` 同为穷尽匹配，并由 `event_dispatch_contract_table`
测试锁定，声明的契约不会无声漂移。通用 Agent 的五种分发模式只移植了这三种
—— 并行扇出（parallel）与首值获胜（bail）刻意未建，只在出现真实消费者
时再加。CodeSmith **不**采纳 通用 Agent 的
"一切皆插件"内核 —— 内核（turn loop、provider 注册表、会话日志）保持
编译期装配；对齐的只是分发词汇。`Waterfall` 也不是 通用 Agent 那样以
`next()` 包裹操作的 around-dispatch —— 它保持折叠链，每个 transform
对下一个 handler 可见；`next()` 包裹形式仅存在于工具执行
（`AroundToolHandler`，见下节）。能力图谱（`docs/CAPABILITY_GRAPH.md`，由
`scripts/capability-graph.py` 生成、CI 校验）列出每个接缝的
定义/提供者/消费者三件套。

`EmitOutcome` 是 `#[must_use]`，因此每个 emit 点都会绑定结果
（emit 接缝使用 `let _ =`；能力接缝检查 `out.outcome` /
`out.event`）。不合时宜的结果（例如在 `TurnEnd` 处 `Block`）会被
忽略 —— 按 `Continue` 处理 —— 因此为其变体返回错误能力的处理器是
无操作（no-op），而不是错误。

Rhai 桥：脚本 mod 用 `on_event(kind, callback)` 注册 emit 监听与
serial 否决——门禁就是 `dispatch_mode()` 本身，waterfall kind 会让
mod 加载失败并指向 `on()`（对齐前的全量表面，含 waterfall
transform——刻意保留的 CodeSmith 超集）或 `register_guard`（拒绝
底线）。around-dispatch 与 `Ask` 在任何通道都没有脚本形态（异步 /
UI 决策通道；不存在 `ask()` 控制值，脚本永远产生不了 `Ask` 结果）。

### Around-dispatch（通用 Agent tools/execute）

`next()` 包裹形式仅存在于工具执行，即 `AroundToolHandler` trait（经
`ExtensionApi::register_around_tool` 注册）—— 它刻意不是一种
`DispatchMode`：包裹无法表达为折叠。`wrap_tool_dispatch` 按注册顺序
（最外层在前）把链组合在 `turn::batches` 两条臂的分发终端之外 ——
并行臂的"复用早启或新跑"，串行臂的"审批门加执行"。从不 `await next`
即否决。通用 Agent 的 `tools/execute` 中间件与此接缝同词汇；上面的
`Waterfall` 折叠保持折叠。

这条链只在执行时被咨询。只读调用可能已经在 `ContentBlockStop` 处投机起跑
（`engine/turn/stream.rs` 的 `early_start_safe`），早于任何 handler 看到
它——因此链要否决、或 `ToolCall` handler 要 `Block` / `Ask` 的调用，已经
真的跑过一次；回传给模型的是否决结果。创始人决定接受这一点；已知缺口
说明见 `stream.rs` 模块文档。

| 变体 | Emit 位置 | 遵守的结果 | 效果 |
|---|---|---|---|
| `SessionStart { reason }` | `engine/mod.rs` op-loop 之前 | emit | — |
| `SessionShutdown` | `engine/mod.rs` MCP 关闭之后 | emit | — |
| `TurnStart` | `host_executor` 轮入口 | emit | — |
| `TurnEnd` | `host_executor` 轮退出（被中断 + 无工具调用） | emit | — |
| `TurnStopping(TurnStoppingEvent)` | `host_executor` 无工具调用分支 —— 在 steer 冲刷 + 子代理回收的续轮分支之后、终态路径之前 | **Cancel** | 通用 Agent turn-stopping 串行 steer：轮即将以 `NoToolCalls` 结束时先问扩展；`Continue`（或无 handler）弃权 —— 默认停止；首个 `Cancel { reason }` steer —— `reason` 原样追加为 `user` 角色消息（模型可见 ⇒ 会话天然记录；只追加，前缀缓存不动），轮在新步上继续。steer 每轮上限 3 次（loop guard）—— 到顶的 steer 被丢弃（`tracing` warn，不追加提示），轮照常结束。`reason` 是轮即将结束的原因（唯一 emit 位点处为 `no-tool-calls`）；`MaxSteps`/`Interrupted`/`Error` 终态路径不询问 |
| `Input(InputEvent)` | 每个用户输入入口（`engine::input_through_extensions`）：`Engine::handle_send_message` 组装 turn 时（提交的 turn 文本——早于 `BeforeAgentStart` / `AgentStart`）、每条 turn 中途的 steer（`HostAgentExecutor::push_steer_message`：请求前排空、子代理等待、流中缓冲冲刷），以及执行器自己写入种子时的 `host_executor::run_inner`（嵌入场景） | **Transform** | 在输入被记录与发送之前重写 `text`；被改写成空白的 steer 会被丢弃。引擎以空种子运行执行器，所以主 turn 的文本在组装时经过该接缝——绝不会经过两次 |
| `BeforeAgentStart(AgentStartEvent)` | `host_executor::run_inner` 顶部 | **Transform** | 注入 `inject_message`（history push）+ 若设置了 `system_prompt` 则覆盖 |
| `AgentStart` | `host_executor::run_inner`（emit） | emit | — |
| `BeforeProviderHeaders(BeforeProviderHeadersEvent)` | `host_executor` 在构建 `request` 之前 | emit | payload = provider 客户端的额外 HTTP 头（JSON 对象，含凭据性质的值已掩码）；传输层由 api key 生成的认证头不列出 —— 它们从不离开客户端 |
| `BeforeProviderRequest(BeforeProviderRequestEvent)` | `host_executor` 在 `request` 构建后、流式开始前 | **Transform** | 重写 `request.messages` |
| `AfterProviderResponse(AfterProviderResponseEvent)` | `host_executor` `Content` 分支在 `accumulate_usage` 之后 | emit | payload = 组装后的 `MessageResponse` 序列化（流式合成：`id` 为空 —— 归约器拿不到 wire 响应对象；`content`/`stop_reason`/`usage` 来自流归约） |
| `ProviderRequestError(ProviderRequestErrorEvent)` | `stream_with_transparent_retry` `Empty` 分支，每次重试决策前 | **Transform + Block** | 通用 Agent request-error 瀑布，在透明重试守卫内部问询：`Continue` 保持默认策略（有界重试；限流退避）；`Transform` 改写 `plan` —— `Retry { delay_ms }` 改写退避（钳制 5 分钟）或在默认预算耗尽后强制重试（强制重试上限 6 次）；`Block` 放弃并让失败上浮。`failure` 携带分类类别（snake_case）+ 原始消息；`attempt` 是 1 起始的失败尝试序号。重试不进模型上下文 —— 扩展决策由 `tracing` 记录 |
| `AssistantStream(AssistantStreamEvent)` | 回调桥流式增量路径（`agent-runtime/src/callback_bridge.rs`） | emit | 每个线上增量一个 assistant **文本**块；分发在离线程执行，受每增量 250 ms + 每轮累计 1 s 预算约束 —— 超预算的处理器被脱离（运行至完成、结果被丢弃、从不在执行中途被取消），该轮后续增量跳过分发；无订阅者时完全不分发；thinking 增量保持仅 UI |
| `ToolCall(ToolCallEvent)` | `host_executor` 并行 + 串行工具分发——同一个循环，主 turn 与子代理 turn 一视同仁（子代理的工具调用按其 `AgentType` 作用域分发——仅 script/compiled-in 处理器，dylib 处理器被跳过） | **Transform + Block + Ask** | handler 可改写调用 `input`、拒绝它或询问用户。`Block` 跳过审批 + `tool.run` → `Err(ToolError::permission_denied(reason))`，`blocked = true`。`Ask { reason }` 把调用路由到审批决策通道，无视其静态分类 —— 串行臂强制走门（fail-closed：无通道 ⇒ 拒绝）；并行臂在批的顺序化预分发循环里就地询问（只读调用变成用户把关），拒绝按 block 记录，批准的升级策略记日志并按固定上下文运行。在并行批中，改写后的输入必须重新分类为自动批准，否则调用在该处被阻断 —— 改写无法把未批准的输入偷运过免审批批；模型可重新发起调用以走串行审批门。`on_tool_start` 与审计记录看到的是改写后的输入。around-dispatch（`AroundToolHandler`）包裹两条臂的分发终端 —— 见上节。子代理 turn 中：`Block` 拒绝，`Ask` fail-closed（子代理的 turn 不带审批通道——拒绝并把理由回传），transform 改写后的输入才是执行与子代理转录记录的输入 |
| `ToolResult(ToolResultEvent)` | `host_executor` 并行 + 串行，emit 重排到 `on_tool_end` 之前——同一个循环，主 turn 与子代理 turn 一视同仁（子代理每次工具执行之后，按其作用域——终值内容即子代理转录记录的内容） | **Transform** | 替换结果；`on_tool_end` + 下游 `outcomes[idx].result` 看到的是变换后的结果。这就是 通用 Agent post-execute 的 accept/replace 等价物 —— `Continue` 接受、`Transform` 替换（执行后不存在拒绝；拒绝用 `ToolCall` 接缝）。`ToolResult` 携带 canonical/rendered 分离：`content` 是模型可见渲染，`canonical` 是结构化机器值（仅存活于当前进程，不随转录持久化）—— 改写 `content` 不得改写 `canonical` |
| `ToolExecutionStart` | `host_executor` 工具闭包（`tool.run` 之前） | emit | — |
| `ToolExecutionEnd` | `host_executor` 工具闭包（`tool.run` 之后） | emit | — |
| `AgentEnd` | `host_executor::run_inner` 每个 `return Ok(...)` | emit | — |
| `AgentSettled` | `engine/mod.rs` 运行后排空（容量应用之后） | emit | — |
| `SessionBeforeCompact` | `host_executor::run_compaction` 在 `should_compact` 门控之后 | **Cancel** | 跳过压缩（`return`） |
| `SessionCompact` | `host_executor::run_compaction` 在摘要应用之后 | emit | — |
| `SessionBeforeSwitch` | `/cd` REPL 命令（`crates/cli/src/interactive/commands/dir_cmds.rs`）——其唯一触发点，`cd_allowed` 信任检查之后、工作区赋值 + `Op::SyncSession` 重根之前 | **Cancel** | mod 否决则会话留在原目录（原因回显用户、归因到 mod）；`Continue`（或无 handler）放行切换 |
| `ProjectTrust` | `HostServices::build_turn_dispatcher`（`crates/cli/src/core/engine/runtime_traits.rs`；+ `spawn_subagent`）在 `build_tool_context_for` 之后（每轮 `Trusted`/`Untrusted`）；`FirstLoad` 当前无 emit 位点 —— onboarding 信任提示的发出随 TUI 在 0.10.0 移除 | emit | 来自 `session.trust_mode` 的每轮 `Trusted`/`Untrusted`；`FirstLoad` 为 onboarding 信任接受（`TrustReason::FirstLoad`）而定义，但已无活跃 emit 位点 —— 运行时 `trust_mode` 开关（`/trust on`）、YOLO 进入和持久化信任启动在每轮表现为 `Trusted`/`Untrusted`，而不是 `FirstLoad` |
| `ToolsChange { added, removed }` | `HostServices::build_turn_dispatcher` 在所有选择源应用之后 | emit | 最终模型可见目录与上一主回合基线的差量；首次构建静默建立基线；子代理工具集不经过此接缝 |
| `—`（dylib LOAD，不是事件） | `populate_extension_runtime`（`crates/cli/src/core/engine.rs`）在 `discover_static` 之后 | n/a（加载阶段） | `discover_dylib(&global_roots, &project_roots)` → `apply_trust_gate(discovered, !is_workspace_trusted(workspace))` 丢弃项目本地（`global == false`）→ `state.is_enabled` 对账 → 在 OS 线程加载运行时上执行 `ExtensionRunner::load_dylib`；重载经 `reload_extension_runtime`→`populate` 拾取。`ExtensionRunner.libraries` 持有 `Library` 句柄；运行时重载时它们 `drain_libraries_to_pending` 到 `pending_drop`（与各 clear 一并执行）+ 引擎 op-loop 在下一个轮边界对它们执行 `drop_pending`。经 `codesmith_register_extension` 实现 lockstep `*mut dyn Extension`。 |
| `SessionBeforeFork` | spawn 工具族（`agent_open` / `agent_spawn` / `agent_run`，任意深度——runner 随 `SubAgentRuntime` 传递，孙代 fork 也可否决）+ `HostServices::spawn_subagent`（`crates/cli/src/tools/subagent/mod.rs`、`core/engine/runtime_traits.rs`） | **Cancel** | 在子代理 fork 会话状态前发出；`Cancel` 以模型可见错误中止该次 spawn。深度 ≥ 1 的上下文里该 veto 按子代理类型作用域分发，dylib 来源处理器在那里被跳过（§F5d——detached 子代理可能活得比 reload 的 `Library` drop 更久）；深度 0 与引擎内部路径保持 Global emit（主执行器在轮内持有 `Library` 存活）。Global 的 script/compiled-in 处理器在任意深度都收到该 veto |
| `ToolExecutionUpdate` | `exec_shell`（前台）/ `exec_shell_wait` 轮询循环 → `ToolContext::progress` → `callback_bridge::RunnerProgressSink` | emit | 命令运行期间的节流检查点（间隔 ≥1s、仅有新输出时）：`id` = shell 任务 id，`message` = 自上一检查点以来的输出（尾部截至 4 KiB）；同一检查点以 `Event::ToolCallProgress` 到达 UI；按 AssistantStream 的预算/断路器派发；仅主回合；沙箱后端与交互式运行不报 |
| `WorkflowStart` | `workflow` 引擎（`crates/cli/src/tools/workflow/engine.rs`），一次性内核拉起之前 | emit | 一次 workflow 运行开始；预算被拒的请求不触发（运行从未开始）。整个 workflow 事件族按**调用者**的 scope 派发：主 turn 调用工具时为 Global，子代理调用时为该子代理的 agent 类型 scope（`SubAgentRuntime::dispatch_scope`，由 `SubAgentToolRegistry::new` 设置）——dylib 来源 handler 在那里被跳过（5b），Global 的脚本/编译内置 handler 在每个深度都看得到 |
| `WorkflowLog(WorkflowLogEvent)` | workflow RPC 桥，每次 `log(...)` 辅助调用 | emit | `message` = 一条有界日志（与运行自身缓冲保留的同一条目） |
| `WorkflowAgentStart(WorkflowAgentStartEvent)` | workflow RPC 桥（`spawn_with_events`），在运行的代理预算放行该子级之后 | emit | `objective` = 子级的 objective 文本 |
| `WorkflowAgentEnd(WorkflowAgentEndEvent)` | workflow RPC 桥，一个子级结束时 | emit | `status` + `steps`；被运行级墙钟上限丢弃的子级只有 `WorkflowAgentStart` 而无配对的 End——那里的终态信号是运行级的 `WorkflowEnd`（超时） |
| `WorkflowEnd(WorkflowEndEvent)` | `workflow` 引擎，终态结果（成功或失败） | emit | `status`（`completed`/`failed`）、失败时的 `error` 类别（`timeout`/`script_error`/`kernel_spawn`）、`agent_calls`；不携带返回值——转录中的工具结果即记录 |

> `Transform` 载荷的可执行字段在完整处理器链运行之后才于接缝处应用
> （因此来自处理器 N 的 `Transform` 会作为正在运行的事件对处理器
> N+1 可见）。`Cancel`/`Block` 短路该链。最终的
> `EmitOutcome.outcome` 永远不会是 `Transform`（已折叠进
> `EmitOutcome.event`）；能力接缝检查 `out.outcome` 中的
> `Cancel`/`Block`，检查 `out.event` 中的变换后可执行字段。

## 沙箱立场

CodeSmith **不**对扩展做沙箱隔离。扩展与 agent 循环运行在同一进程中，
拥有完整的宿主访问权 —— **信任其来源**。对于不受信任的扩展，请将
整个 CodeSmith 进程容器化。项目本地 dylib 安装在首次加载前要求工作区
受信任（见上文信任门）；`ProjectTrust` 的每轮 emit 是扩展处理器看到的
会话信任状态的仅 emit 信号（`FirstLoad` 自 0.10.0 移除 TUI 后已无活跃
emit 位点）。

扩展安装期间的 `cargo build` 会运行源码的 `build.rs` ——
**任意代码执行，已被接受（信任来源）**；对不受信任的来源请容器化。
安装本身与信任无关（它只*读取*信任以发出警告：项目本地安装在工作区
受信任之前不会加载）。已加载的 dylib 在进程内运行并拥有完整的宿主
访问权 —— 信任其来源；对不受信任的来源请容器化。编译内置的扩展在
构造上就是可信的（它们随二进制发布）。

扩展工具**按来源分层**（5b）：主轮不问来源挂载 Global 视图；子代理
注册表通过 `ExtensionRunner::mountable_tools_for_subagents` 解析自己
agent 类型的视图，它会过滤掉 **dylib 来源**工具——detached 后台子代理
（`agent_open` 会话）可能活得比一次 reload 的两阶段 `Library` drop
更久，因此 dylib `Arc` 永不跨入子代理（§F5d T4 安全不变量，按来源而非
按表面重述）。script/compiled-in 扩展工具可自由挂载进子代理；能力清单
移除与 read-only 收窄像治理其他工具一样治理它们（扩展工具声明
`ReadOnly` 能力即可加入 explore 子代理的表面）。

安全卸载依赖两阶段 `Library` drop 加上在飞 turn 租约（结构性所有权，
`agent-runtime/src/turn_lease.rs`）：每个运行中的 turn——装配时的主
turn、每个进程内子代理的整个运行——都持有一份 `TurnLease`（键为
agent + 扩展代次 + turn-executor id，按 runner 作用域），其登记表回答
「谁在哪个代次下跑着什么」。UI 线程上的重载在排空该运行时的在飞子代理
（见上）之后，将孤儿 `Library` 移动到 `pending_drop`
（`drain_libraries_to_pending`）；引擎 op-loop 顶部仅在没有任何「在
已退役代次下装配、声明了 dylib 暴露」的租约时才将其 DROP
（`drop_pending`）——主 turn 的租约在轮间释放，子代理租约声明零暴露
（5b）——否则带日志推迟（安全网；正常路径不触发）。这使得
运行时重载 + 卸载可以与在飞的轮安全并发。其安全性由该
租约校验的不变量 + 单调用点纪律证明；dylib+Miri 不可靠（libloading 的
`Library::drop` 会运行 `dlclose`/`FreeLibrary`，而 Miri 不对其建模），
因此证明来自不变量 —— 而不是一次 Miri 运行。

## 已知限制

- `Input` 只携带文本——处理器无法区分提交的 turn 与 turn 中途的 steer，
  也无法拒绝一条输入（该接缝是不可拒绝的 waterfall；把 steer 改写成空白
  会将其丢弃）。子代理的后续输入（`agent_send_input`）以 steer 的形态、
  在子代理的分发作用域上经过该接缝。
- `ExtensionContext::abort() / shutdown() / compact() /
  get_context_usage()` 返回 `ExtensionError::Unimplemented`。
- `TurnStopping` 的 steer 每轮上限 3 次（loop guard）；只有 `NoToolCalls`
  终止会询问 —— `MaxSteps` / `Interrupted` / `Error` 终态路径不咨询扩展，
  且到顶被丢弃的 steer 提示不追加进会话。
- `AroundToolHandler` 与 `Ask` 仅是编译扩展面 —— 脚本 mod 两者皆不可用
  （异步 / UI 决策通道）；见 `docs/MODS.md`。around 链结果计入 loop guard
  失败升级，不同于 `Block` 干预。
- 脚本侧的 通用 Agent 表面是 `on_event`（仅 emit/serial kind）+
  `register_guard`；脚本的 waterfall 参与留在更早的 `on()` 全量表面，
  且脚本看不到注册作用域（没有 `on_event_scoped`）。
- 没有扩展到扩展的发布/订阅。原 §F3 的 `EventBus` 骨架
  （`subscribe`/`publish` 返回 `Unimplemented`）已在零消费者时删除 ——
  它在运行时困住调用者而不提供任何能力。只有当某个扩展真正需要
  扩展间通信时，才按该需求重新设计并回归。
- `ExtensionApi` 没有渲染器、快捷方式或标志注册面。
- `AssistantStream` 只携带文本增量 —— thinking 增量保持仅 UI。
- 能力清单每进程读取一次；修改需要重启。
- 热加载永久排除 —— 仅限安装（`/extension install`）+ 运行时重载
  （`/extension reload` 或 `manage_mods(action="reload")`）。

## 故障排查

- **编译内置扩展没有加载。** 没有 `inventory::submit!` 到达
  链接 —— 确认扩展的 crate 是 workspace 成员，且
  `crates/extensions/src/lib.rs` 声明了其模块。`cargo test -p
  codesmith-extensions scratchpad_is_discoverable` 可证明注册已接线。
  `/extension list` / `/extension status` 显示宿主看到的视图；加载
  失败会体现在
  `tracing` 汇总（target `codesmith_extensions`）中，dylib 安装可以直接
  查看 `~/.codesmith/extensions` / `<workspace>/.codesmith/extensions`。
- **Runner 读起来是 "not bound"。** 引擎尚未构建（启动前），
  或 `state.extension_runner` 没有从句柄复制（`crates/cli/src/interactive/mod.rs`
  中 `spawn_engine` 之后）。
- **改动后 mod 层没有反应。** 运行时重载是引擎级的 —— 运行
  `/extension reload`（或 `/mods reload`）（见 [MODS_cn.md](MODS_cn.md)）。
- **处理器返回 `Continue` 但没有任何变化。** `Continue` 按设计表示
  "无变化"。要取消/阻止/变换，请返回对应的变体 —— 并注意变体特定
  语义（非 `ToolCall` 接缝处的 `Block` 会被忽略；见上文的宿主接缝
  映射）。`emit` 将每个处理器调用隔离在 `catch_unwind` 之后：panic
  的处理器会通过 `tracing` 记录日志并被跳过 —— 它不会让 agent 循环
  崩溃 —— 处理器返回 `Err` 同样会被记录 + 链继续。
- **`configure` 捕获的 `Arc<dyn ExtensionApi>` 现在返回
  `StaleContext`。** runner 已被 `invalidate()`（通过运行时重载
  或未来的 reload/fork/switch）；请捕获新的 api，
  或在使用前对照活跃 runner 检查 `generation()`。
- **测试在 `tokio runtime blocking/shutdown.rs` 处 panic。** 在运行时
  worker 线程内创建并 drop 了一个嵌套的 tokio 运行时。
  `build_extension_runtime` 正是为了避免这一点而在普通 OS 线程
  （`std::thread::scope`）上驱动 `configure` —— 如果你看到此现象，
  说明 thread::scope 守卫被绕过了。
