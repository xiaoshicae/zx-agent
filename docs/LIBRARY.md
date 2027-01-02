# 作为库使用

库分三层：模型层 `zx-ai`、内核 `zx-core`、应用层 `zx-app`；命令行与 IM 服务是建在库上的程序。

| 要用什么 | 依赖 | 说明 |
|---|---|---|
| 内核 | `zx-core` 与 `zx-ai` | `zx-ai` 写 `default-features = false` 时不编译 HTTP 客户端 |
| 自带的 provider | `zx-ai` 的 feature `openai`、`anthropic` | 默认都开启 |
| 按 JSON Schema 校验工具参数 | `zx-core` 的 feature `json-schema` | 默认开启；关掉时只检查参数是 JSON 对象 |
| 内置工具、执行环境、策略、钩子、JSONL 会话文件、MCP | `zx-app` 的 `builtin` 模块 | |
| `config.toml`、agent 文件、追踪导出、进程的收尾 | `zx-app` | 见[与命令行共用配置](#与命令行共用配置) |
| 测试用的脚本化 provider `zx_ai::faux::FauxProvider` | `zx-ai` 的 feature `testing` | 默认关闭，在 `[dev-dependencies]` 里打开 |

各 crate 都不发布到 crates.io，从仓库依赖，几个 crate 写同一个提交：

```toml
[dependencies]
zx-core = { git = "https://github.com/xiaoshicae/zx-agent", rev = "<提交>" }
zx-ai = { git = "https://github.com/xiaoshicae/zx-agent", rev = "<提交>", default-features = false, features = ["openai"] }
```

用法如下，其中的 `provider`、`tools` 与 `policy` 由宿主建好，能运行的完整例子是 `crates/zx-app/examples/library.rs`（`cargo build --example library`）：

```rust
let mut config = AgentConfig { system_prompt, tools, ..AgentConfig::new(provider, model) };
config.policies.push("permissions", policy);
let agent = Agent::new(config)?;
let session = agent.create_session(SessionOptions::new(cwd)).await?;
let mut run = session.send("任务描述")?;      // 读它，运行才推进
while let Some(event) = run.next().await {
    // 渲染事件
}
let report = run.wait().await;                // 只要结果时直接 session.send(..)?.wait().await
```

库的默认值不加限制，也不做保护：不限模型请求数、时间、token 与花费，没有钩子，不续写、不摘要、不落盘，会话只在内存里；没有策略时每个工具调用都放行，`LocalExecutor` 不对命令隐藏任何环境变量（API key 也不例外），工具输出只在注册了 `builtin::redact::RedactSecrets` 时脱敏。`library.rs` 设了请求数与时间的上限、截断后续写一次与两条策略，并对命令隐藏、在输出里脱敏 API key；其余仍是默认值。

## 扩展点

能换的部件都是 `AgentConfig` 的字段，接口在各自的模块里；只属于一个会话的部件由 `SessionSetup` 给出，随会话释放。签名、出错条件与是否响应取消以 rustdoc 为准（`cargo doc --open`）。下表不带 crate 名的路径在 `zx_core` 中，`ai::` 指 `zx_ai`，`builtin::` 指 `zx_app::builtin`。

| 部件 | 实现 | 放进 | 参照 |
|---|---|---|---|
| 工具 | `tools::TypedTool`（参数有自己的类型）；形状在编译时未知的用 `tools::Tool` | `AgentConfig::tools`；一个会话的工具放 `SessionParts::tools` | rustdoc 示例；`builtin::tools` |
| 是否放行工具调用 | `policy::ToolPolicy` | `AgentConfig::policies.push(名字, …)`；所有策略取最严的结论 | rustdoc 示例；`builtin::policy` |
| 循环各处的观察与改写 | `hooks::Hook` | `AgentConfig::hooks.push(名字, …)`；按会话保存状态的钩子放 `SessionParts::hooks` | rustdoc 示例；`builtin::redact`、`builtin::continuation` |
| 模型服务 | `ai::Provider` | `AgentConfig::new(provider, model)` | rustdoc 示例；`ai::openai`、`ai::anthropic` |
| 会话存储 | `transcript::TranscriptStore` | `AgentConfig::store` | rustdoc 示例；`transcript::MemoryStore`、`builtin::jsonl::JsonlStore` |
| 摘要 | `compaction::Summarizer` | `AgentConfig::summarizer` | `crates/zx-core/tests/summarizer.rs` |
| 一个会话的工具、钩子与提示词段落 | `agent::SessionSetup` | `AgentConfig::session_setup` | `crates/zx-app/src/assembly/setup.rs` |
| 内置工具执行命令、读写文件的地方 | `builtin::executor::Executor` | `builtin::tools::executor_tools` 建出跑在它上面的内置工具 | `builtin::executor` 的 `LocalExecutor`、`ContainerExecutor` |

经 `zx_app::Application` 装配的宿主（见下文）另有三个接口：由 `config.toml` 按名字选用的 provider 与执行环境实现 `zx_app::ProviderFactory`、`ExecutorFactory`，经 `register_provider`、`register_executor` 登记；按会话的头部给每个会话工具的实现 `SessionTools`，经 `add_session_tools` 加入。IM 的扩展点见[IM 平台](#im-平台)。

## 要点

- `Session` 的 `send`、`continue_run` 与 `compact` 返回 `Run`：读它运行才推进，读得慢运行就等，丢弃即取消。同一时间只有一次运行，重叠的调用返回 Busy。重新打开会话之后，`finished_answer` 说明上次的运行是停在了中途（用 `continue_run` 接着做），还是已经写完了回答。
- 审批默认 `ApprovalMode::Deny`：策略询问的调用立即被拒绝。`AgentConfig::approval_mode` 设为 `Wait(时长)` 时，运行发出 `approval_requested`，宿主用 `Session::resolve_approval` 回答，超时或取消按拒绝处理。不要在读事件的循环里等人回答，否则超时与取消要到下一次读取才生效。
- 图片先经 `builtin::images::fit`（文件的字节）或 `fit_base64` 适配，再放进提问（`Input::User` 的 `images`）或工具结果（`ToolOutput::with_images`）；没适配的图片可能超出 API 的上限，此后每次请求都失败。模型能否看图写在 `AgentConfig::models` 的 `ModelMeta::takes_images`。
- 调用者：`SessionOptions::labels`（如租户或所属对话）与 `Input::User` 的 `actor` 经 `RunContext` 交给策略与钩子（钩子的是 `HookContext::run`），`actor` 也在 `ToolContext` 里，内核只记录与传递。
- 待处理的输入不限量：要计量时用 `PendingInput::held(输入, 凭证)`，凭证在输入离开队列或写入会话后被丢弃。
- 自动摘要默认关闭：`AgentConfig::compaction` 的 `trigger_tokens` 设为 `Some(阈值)` 开启。窗口写进 `AgentConfig::models`，按会话当时的模型取：上下文先超过窗口的 70% 时提前摘要。
- 内核给每个任务请求带上会话 ID（`Request::cache_key`），发不发由 provider 的设置决定，如 `OpenAiConfig` 的 `body.prompt_cache_key`。
- 宿主自己的会话索引用 `Agent::session_headers`：只读头部，按开始时间从新到旧。
- 一组工具、策略与钩子没有打包的接口：由宿主的一个函数放进 `AgentConfig`；MCP 服务器的工具在 `builtin::mcp::Server` 的 `tools` 里。
- 几个会话的 `edit_file` 与 `write_file` 要互相协调时，共用一个 `FileMutationQueue`。
- 附带实现的设置可以在启动前检查：`ContainerConfig`、`OutputStoreConfig`、`mcp::ServerConfig` 与 `policy::ProgramOptions` 的 `validate`。
- 连接经代理：provider 设置、`mcp::ServerConfig` 与 zx-im 平台设置的 `proxy`（`ai::Proxy`），默认读环境变量中的代理。
- 长结果落盘：`OutputStore::new(OutputStoreConfig::new(目录))` 交给 `SpillOutputs::with_reader`；目录要在工作目录之外，`read_output` 会跟随其中的符号链接。
- 调整内置的策略与钩子：`CommandPolicy` 的 `deny_also`、`deny_programs_also`、`data_argument_programs_also` 只能追加默认列表；`ContinueOnLength::with_prompt` 换续写的提示语；`AutoApprove` 交给 `RulePolicy::auto_approve`，只把 bash 命令的询问改为放行。

## 与命令行共用配置

`zx_app::Application` 让别的 Rust 宿主（如 Web 服务）与命令行、`zx-im` 共用同一套装配：`config.toml`、agent 文件、执行环境与 MCP。它不打印，启动与收尾要说的都返回给宿主。用法见 `crates/zx-app/tests/application.rs`。

- 入口：`Application::connect(config, overrides)`。`Config::from_environment` 给出与命令行相同的配置：主目录的 `config.toml` 叠加 `ZX_MODEL`、`ZX_BASE_URL` 与 `ZX_SECRET_FILES`；宿主也可以自己构建 `Config`，其中是最终的值，`${NAME}` 只在读文件时展开；没给 `Config::home` 又启用 `read_output` 时，`tool_output.directory` 要是绝对路径。模型取 `Overrides::model` > `Config::model`。从值看不出来的凭据（取自哪些变量、哪个请求头带凭据）写进 `Config::credentials`，或经 `add_credentials` 给出。没有模型时的错误可以向下转型为 `NoModel`。
- `build(名字, 模型, …)` 得到 `ConfiguredAgent`：名字指主目录的 `agents/<名字>.md`，没有这个文件时是同名的内置 agent（`unattended`、`assistant`）。会话放在哪里由 `SessionPlace` 选（宿主自己的存储用 `SessionPlace::from_store`），谁回答审批由 `Approver` 选。启动提示（`notices`，如 `[danger]`、`[mcp]`）由宿主输出。
- 宿主的部件只用三个动词：`add_*` 在自带的旁边加一个（`add_tool`、`add_hook`、`add_policy`、`add_prompt_section`、`add_credentials`、`add_session_tools`），`set_*` 换掉唯一的那个（`set_summarizer`、`set_traces`），`register_*` 登记由配置按名字选用的实现（`register_provider` 对应 `provider.api`，`register_executor` 对应 `execution`）。它们与自带的同等对待：工具由 agent 文件的 `tools` 启用、受 `[permissions]` 约束，脱敏总在宿主的钩子之后，宿主的策略只能收紧；名字重复时 `build` 报错。
- 只有 `ExecutorFactory::isolates` 返回 `true` 的执行环境允许 agent 设 `permissions.approveAll`。`Overrides::asking` 为 `Asking::Never` 时不询问任何审批，也不要求隔离；以 root 运行且执行环境不隔离时 `build` 报错。
- 收尾用 `zx_app::shutdown`：`spawn_signal_handler` 让 SIGINT 与 SIGTERM 取消一个 `CancellationToken`；`next_event` 读运行的下一个事件，取消后让运行停下。
- 追踪导出用 `zx_app::otel::with_telemetry`：环境变量给出 OTLP 地址时启动，结束时导出剩下的部分；开始导出、有多少个 span 没有送达与原因经宿主给的 `tell` 告知。

## IM 平台

程序 `zx-im` 的库导出 `zx_im::Program`，`zx_im::main` 就是 `Program::new().run()`。宿主自己的 IM 程序在它上面加东西，示例见 `crates/zx-im/examples/host.rs`（`cargo build -p zx-im --example host`）。

| 要做的事 | 用什么 |
|---|---|
| 接入别的聊天平台 | 实现 `ImChannel` 与从 `im.toml` 的段建出它的 `PlatformFactory`，经 `Program::register_platform(名字, factory)` 登记：以这个名字为段名的段交给它，`platform()` 须等于这个名字。段的占位符用 `zx_app::config::expand_table` 展开，凭据经 `BuiltChannel::credentials` 报告。每次调用只管一条消息：长文本由服务按 `split` 逐条发出（默认每条 4,000 个字符，平台算法不同时覆盖它），`update` 换不了时返回错误，要不要另发由服务决定。状态卡片默认只发标题、留在原处；显示得了各步与停止按钮的平台覆盖 `show_work` 与 `update_work`，删得了消息的覆盖 `delete`。提问默认把选项列成文字；有按钮的平台覆盖 `ask` 与 `settle`，把点击作为带 `Received::picked` 的消息交给服务。能把线程里的消息同时显示在聊天里的覆盖 `announce`。已结束的审批卡片用 `CardLabels::outcome` 的文案。能与其他机器人往来的平台另实现 `talks_to_bots` 与 `mention` |
| 给 agent 加工具、钩子、策略、provider 或执行环境 | `Program::customize`：闭包拿到 `Application`，动词同上；按对话给工具时（`add_session_tools`），`SessionKey::of_labels` 由会话的标签得到对话 |
| 不等人发消息就开始对话 | `Program::on_triggers` 给出的 `Triggers`：`start(Trigger { .. })` 返回时触发已经存下，来源可以就此确认；`id` 用来源自己的事件 ID，重复给出不会再开始；`place` 是新线程（连同标题）或已有的对话，`kind` 说明是发生了一件事、反复做的还是回看，由此决定什么时候说话 |
| 换会话以外的存储 | `ServerConfig` 的 `backlog`（`Backlog`）与 `usage_store`（`UsageStore`）。默认的 `MemoryBacklog` 重启后什么也不留，没做完的工作不会接着做，这时把 `Replies::stopped` 改成请人重新发送 |
| 统计运行 | `Server::new` 的 `ServerSink`：每次运行结束收到 `ServerEvent::Ran`（`RunRecord`） |

不经 `Program`、直接用库的 `Server` 时，下面这些由宿主给出：

- 聊天自己的 agent 与审批人：`ServerConfig::chats`，其中的 agent 要把会话存在服务的 agent 的存储里；`Server::new` 核对它并返回 `Result`。
- 可以互相 @ 的其他 agent：`ServerConfig::peers`。主动 @ 它们的工具由宿主提供，结果里带上 `Peer::mention_details`。
- 每个对话自己的 git worktree：`ServerConfig::worktrees`，用 `Worktrees::open` 构造，git 不能看到的变量取 `ConfiguredAgent::hidden_env`；怎么用 worktree 由宿主写进提示词，其中的目录取 `Worktrees::dir`。
- 每天的上限：用 `DailyLimit::new` 构造。
- 运行期间换名单：留一份 `ServerConfig::access` 的克隆，用它的 `Access::replace`。
- 触发：`Server::triggers`。
- 常驻任务：`ServerConfig::routines`，用与 `backlog` 相同的存储构造；设下它们的工具只有 `Program` 给出。笔记同样：`ServerConfig::notes`。

服务等 channel 与各存储的每次调用至多 30 秒（channel 的 `run` 与存入消息、触发的 `keep` 除外）。服务的行为见 [REFERENCE.md](REFERENCE.md#im-服务)。

---

LIBRARY.md · v0.74 · 2027年1月
