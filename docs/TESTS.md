# 测试文件一览

每个集成测试文件覆盖什么；具体行为见测试名。原则与放置位置见 `.claude/rules/06-testing.md`，测试设施的索引在 `crates/zx-testing/src/lib.rs` 的模块文档。会话文件与事件的 JSON 格式、`config.toml` 与 agent 文件的规则（含 `deploy/kubernetes/agents/*.md` 与 `examples/agents/review.md`）由各模块的单元测试覆盖。

集成测试都可以在仓库根目录按文件名运行，如 `cargo test --test step_loop`。脚本化的模型 `FauxProvider` 只在 `zx-ai` 的 feature `testing` 打开时编译：`zx-core`、`zx-app`、`zx-cli` 与 `zx-im` 的测试依赖经 `zx-ai` 打开它；`zx-testing` 不打开它，所以发布版里没有。会话文件的辅助（`create_session_file`、`open_session_file`）在 `zx-testing` 的 feature `jsonl` 后，`zx-app` 与 `zx-cli` 的测试打开它；`zx-core` 的测试把会话放在内存里。`crates/zx-cli/tests/common/` 与 `crates/zx-im/tests/common/` 是只有本 crate 的测试用到的辅助，见两处 `mod.rs` 的模块文档。

## 内核：`crates/zx-core/tests/`

经 `zx-core` 与 `zx-ai` 的公开接口测循环、运行、审批、钩子、会话、摘要与请求的还原。

| 文件 | 内容 |
|---|---|
| `crates/zx-core/tests/step_loop.rs` | 循环语义：工具往返与顺序、失败、截断、上限、取消、队列；系统提示词的记录、参数预处理，工具的进度、详情与用量 |
| `crates/zx-core/tests/runner.rs` | 运行层：默认的上限、预算、重试、时限、取消与丢弃；事件的编号与信封 |
| `crates/zx-core/tests/approvals.rs` | 策略与审批：取最严的结论、人的回答与它的有效范围、没有人回答时的处理、事件与报告 |
| `crates/zx-core/tests/hooks.rs` | 钩子在运行中的作用：改动输入、上下文、工具输出与下一步，失败与取消，观察事件，运行的次序 |
| `crates/zx-core/tests/interrupted_calls.rs` | 没有结果的调用：执行前记录开始；崩溃、丢弃或取消打断的运行，每个调用怎样得到结果且不重放 |
| `crates/zx-core/tests/session.rs` | 共享会话：Busy、取消、`Run` 的读取与丢弃、hold 的释放、插话与后续消息、`take_queued`、经会话回答审批、切换模型与推理强度、起名、记录写不进去时自行关闭 |
| `crates/zx-core/tests/images.rs` | 提问与工具结果的图片到达模型并记入会话 |
| `crates/zx-core/tests/prepare_request.rs` | `Hook::prepare_request` 对单次请求的替换 |
| `crates/zx-core/tests/continue_run.rs` | 不加新输入的续跑 |
| `crates/zx-core/tests/overflow_recovery.rs` | 上下文过长后摘要并开始新的尝试 |
| `crates/zx-core/tests/model_meta.rs` | 单价、成本、token 阈值与缓存键；费用预算的单价校验 |
| `crates/zx-core/tests/extension_capabilities.rs` | 钩子与宿主在运行中发消息、记状态、改工具集；排队输入的取法 |
| `crates/zx-core/tests/custom_records.rs` | `custom` 与 `custom_message` 记录 |
| `crates/zx-core/tests/session_branch.rs` | `Session::branch` 切换分支 |
| `crates/zx-core/tests/session_fork.rs` | 复制分支成新会话 |
| `crates/zx-core/tests/session_storage.rs` | 宿主自己实现的 `TranscriptStore`：创建、按标签列出、另一个 `Agent` 续接、唯一键拦住第二个写入者 |
| `crates/zx-core/tests/session_compaction.rs` | 存储中的摘要记录与从摘要后续跑；记录本身与投影在 `zx-core` 的单元测试 |
| `crates/zx-core/tests/compaction.rs` | 手动与自动摘要：计费、引用的校验、失败与暂停、上限、超时与取消 |
| `crates/zx-core/tests/summarizer.rs` | 宿主自己的 `Summarizer`：不请求模型、开始记录写名字、失败、引用校验、超时、取消与 panic |
| `crates/zx-core/tests/actors.rs` | 会话标签与输入的 actor：策略与钩子看到什么、记入会话 |
| `crates/zx-core/tests/request_audit.rs` | 从会话记录还原请求（G3），含固定会话文件的逐字节比对 |
| `crates/zx-core/tests/hook_contract.rs` | 钩子输入输出的 JSON 契约 |

## 应用层：`crates/zx-app/tests/`

经 `zx-app` 的公开接口测：需要附带实现（内置工具、执行环境、策略、钩子、MCP 客户端）或真实 HTTP provider 的运行，以及装配与追踪导出。

| 文件 | 内容 |
|---|---|
| `crates/zx-app/tests/session_file.rs` | 会话文件里的运行：写下什么、何时写下，重新打开后接着什么 |
| `crates/zx-app/tests/continuation.rs` | 截断的回答的续写：怎么问、怎么接上、占用的预算 |
| `crates/zx-app/tests/openai_mock.rs` | 真实 HTTP 下的 OpenAI 兼容 provider：SSE、失败的归类与重试、超时、取消、请求头、API key 的来源、缓存键与输出上限的字段 |
| `crates/zx-app/tests/anthropic_mock.rs` | 真实 HTTP 下的 Anthropic provider：带思考与签名的工具往返、请求头与请求体、含缓存的用量、思考块属于另一段对话时的失败、过载与拒绝的归类 |
| `crates/zx-app/tests/executor.rs` | 工具只经执行器运行命令与读写文件；隐藏的变量；执行器描述自己 |
| `crates/zx-app/tests/container.rs` | 容器执行环境：启动与它的检查、命令、超时与取消、读写文件；`real_*` 在设置 `ZX_DOCKER_TEST_IMAGE` 时用真实 Docker |
| `crates/zx-app/tests/search_tools.rs` | grep、find、ls |
| `crates/zx-app/tests/file_mutations.rs` | 共用队列协调同一文件的修改；调用被丢弃后文件锁到写完 |
| `crates/zx-app/tests/file_tools.rs` | edit_file 与 write_file；调用被丢弃时文件仍写完整 |
| `crates/zx-app/tests/output_store.rs` | 长结果先脱敏再落盘与分页；过期结果的删除 |
| `crates/zx-app/tests/redaction.rs` | 运行中的脱敏：次序、进度与详情；匹配规则在 `builtin::redact` 的单元测试 |
| `crates/zx-app/tests/mcp.rs` | MCP 客户端对假服务器：两代协议、工具的选择与命名、结果、错误与超时、放弃调用、停机与重新握手、请求头、只读标注 |
| `crates/zx-app/tests/real_api.rs` | 付费的真实模型 API，默认跳过（红线 9） |
| `crates/zx-app/tests/application.rs` | 宿主的显式配置装配与检查、会话的创建与续接、启动提示、凭据的隐藏与脱敏、宿主部件与自带的同等对待、`register_*` 的选用与名字冲突、`approveAll` 要求隔离、`Overrides::asking`、`add_session_tools` |
| `crates/zx-app/tests/otel.rs` | OpenTelemetry 的 span 层级、属性与 traceparent |

## 驱动程序：`crates/zx-cli/tests/`

运行编译出的 `zx-agent`。

| 文件 | 内容 |
|---|---|
| `crates/zx-cli/tests/run_cli.rs` | `run`：退出码 0 到 9、jsonl 输出、参数冲突、追踪导出、请求设置、`[proxy]`、续接的会话在原目录工作、`@文件` 附图、`[bash]` 提示 |
| `crates/zx-cli/tests/chat_cli.rs` | chat：审批与跳过审批、斜杠命令、摘要、输出行、信号、PTY、会话写不进去、参数冲突 |
| `crates/zx-cli/tests/sessions_cli.rs` | chat 的会话目录、`--resume` 与 `zx-agent sessions` |
| `crates/zx-cli/tests/acp_cli.rs` | `acp`：协议、权限请求、取消、会话的加载、续接、列出与关闭、`/name` 与 `/compact`、信号、图片、配置项、上下文用量、工具调用的显示、通知 |
| `crates/zx-cli/tests/agents_cli.rs` | agent 文件、权限、上下文、skill 与工具结果落盘；配置错误以 2 结束 |
| `crates/zx-cli/tests/config_cli.rs` | `config.toml` 的位置与优先级 |
| `crates/zx-cli/tests/hooks_cli.rs` | 程序中的密钥脱敏与钩子失败输出 |
| `crates/zx-cli/tests/mcp_cli.rs` | `[[mcp]]` 接入 run 与 chat：放行与收紧、跳过审批、工具的顺序、请求头、`[proxy]`、凭据的隐藏与脱敏、启动失败 |
| `crates/zx-cli/tests/container.rs` | 容器模式下的 run 与 chat：审批、启动前的检查、失败时的说明、退出后不留容器；`real_*` 同上 |
| `crates/zx-cli/tests/crash_recovery.rs` | 被杀死的 `run` 由下一次运行接着：命令不重新执行 |

## IM 服务：`crates/zx-im/tests/`

服务与平台经程序 `zx-im` 的库测，程序运行编译出的 `zx-im`。飞书 channel 的测试要 feature `feishu`，`cargo test -p zx-im --no-default-features` 时不编译。worktree 的测试（`im_server`、`im_cli.rs` 与 `crates/zx-im/src/server/worktrees/tests.rs`）在临时目录里运行本机的 git，不读开发者的 git 配置。

Postgres 存储的单元测试（`crates/zx-im/src/postgres/` 各模块，含主备）与 `im_cli.rs` 中会话存在 Postgres 的测试，只在设置 `ZX_TEST_POSTGRES_URL` 时连库运行，没设置时在 stderr 说一句后跳过；每个测试在库里新建一个自己的 schema，用完不删。CI 在 Linux 上起一个 Postgres 16 容器这样运行。本地运行：

```bash
docker run --detach --name zx-im-postgres --publish 127.0.0.1:5432:5432 \
  --env POSTGRES_USER=zx --env POSTGRES_DB=zx --env POSTGRES_HOST_AUTH_METHOD=trust postgres:16
ZX_TEST_POSTGRES_URL=postgres://zx@127.0.0.1:5432/zx cargo test -p zx-im
```

| 文件 | 内容 |
|---|---|
| `crates/zx-im/tests/im_server/` | IM 服务，线束在 `main.rs`，测试按主题分在 `conversations`、`commands`、`approvals`、`runs`、`lifecycle`、`statuses`、`images`、`triggers`、`chats`、`daily`、`access`、`files`、`peers`、`worktrees` |
| `crates/zx-im/tests/im_slack.rs` | Slack channel 对假 Slack：地址检查、限流、代理、backlog 与确认、其他机器人的消息与 @ 它们、读线程与频道、图片、发文件 |
| `crates/zx-im/tests/im_feishu.rs` | 飞书 channel 对假开放平台：地址检查、限流、backlog 与确认、图片与富文本、读群与话题、发文件 |
| `crates/zx-im/tests/im_cli.rs` | 程序 `zx-im`：日志、配置错误、开始服务前的检查与 MCP、完整流程、名单外的 @、SIGKILL 后再启动、`[[chats]]` 的 agent、两个进程的 agent 互相交接、两个线程各在自己的 worktree 里改同一个仓库、SIGHUP 重读名单、会话存在 Postgres 与两个副本的主备 |

---

TESTS.md · v0.60 · 2026年12月
