# zx-agent 路线图

本文档只记录现状：设计有变化时先更新本文档再改代码，过程在 PR 与 git 历史里。用法见 [README](../README.md)。

## 1. 目标

通用内核加场景配置：一个内核支撑人机对话（`chat`、`zx-im`）、无人值守（`run`）与被嵌入（`acp`、Rust SDK）。

- G1：各前端共用同一个 `Session`，内核中没有“是不是交互模式”的判断。
- G2：新增场景只需新增 agent 文件、提示词或插件，不改内核。
- G3：`.claude/CLAUDE.md` 的不变量全部保留，每次模型请求都能从会话文件还原。

## 2. 设计原则

机制在内核、策略在外层；没有人时拒绝；会话日志是唯一事实来源，只追加；扩展优先用 MCP 与 ACP；纵深防御；没有第二个使用者就不抽象。

## 3. 已定决策

每条是现行规则加理由；细节以所指的文档与 rustdoc 为准。

| 编号 | 现行规则 |
|---|---|
| D2 | 已授权的依赖：`toml`、`rmcp`、`agent-client-protocol`（只开 `stdio`）、`opentelemetry` / `opentelemetry_sdk` / `opentelemetry-otlp`、`jiff`（只开 `std`、`tz-system`、`tzdb-zoneinfo`）、`jsonschema`（`zx-core` 的 feature `json-schema`）、`thiserror`、`tokio-tungstenite`、`base64`、`image`（只开 `gif`、`jpeg`、`png`、`webp`），以及 zx-im 的 feature `postgres` 后的 `tokio-postgres`、`tokio-postgres-rustls`（只开 `aws-lc-rs`）、`rustls` 与 `rustls-platform-verifier`，以及只作测试依赖的 `proptest`（关掉默认 feature，只开 `std`）。reqwest 与 rustls 的约束见规则 07，serde_json 的 `preserve_order` 见规则 01。其他新依赖与升级先征得同意 |
| D4 | 会话 API 是进程内方法调用，不做提交队列 / 事件队列（SQ/EQ） |
| D5 | 命令默认在本机执行，容器执行在 `config.toml` 中显式开启：Kubernetes Job 的 Pod 内通常没有 Docker |
| D8 | 只做 MCP 客户端：只接工具，只用 Streamable HTTP；MCP 服务器与领域工具由外部实现 |
| D10 | 通用，不为场景定制：环境、平台或厂商的知识放在 agent、部署清单或配置里；外部系统经适配器调用 `run`、SDK 或 IM，zx-agent 不解析其私有格式；provider 的协议方言显式开启。例外：回答中的推理内容原样回传给同一 provider 名与模型，不设开关，因为它只回放该服务自己发来的内容 |
| D11 | 容器是沙箱：限制放在外墙上，容器内默认可写、联网，命令不以 root 运行，审批由 agent 决定；只读、无网络是可选的严格模式（见 [SECURITY.md](SECURITY.md#容器执行)） |
| D12 | chat 不给 `--session` 时把会话存到主目录的会话目录，`--no-session` 只存在内存；`run` 只在给出 `--session` 时写文件 |
| D13 | 界面交给 ACP 客户端：`acp` 只实现 agent 一侧；`chat` 冻结为应急与脚本化入口，不再加功能；`run` 保留并维护 |
| D14 | 不做 rpc 模式：非 Rust 宿主经 ACP，无人值守经 `run`，常驻服务经 `zx-im` 与 SDK |
| D15 | 只读写当前会话格式（`TRANSCRIPT_VERSION`，现为 18），其他版本一律拒绝；格式变化时提高版本号，只加字段也提高，由记录还原请求的方式变化也提高。新版本直接替换旧版本，不写读取旧版本的代码。SDK 正式上线后才需要兼容旧版本（用户 2026-12-08 定，取消了此前“版本 18 起新代码仍要读旧版本”的规则），兼容到哪个版本届时再定 |
| D16 | IM 按人的对话直觉：私聊整段一个会话，群聊一个线程一个会话；机器人参与过的线程里不 @ 它的消息只作上下文，刚被它回答的人接着说不必 @；在频道里直接 @ 时先读入上次 @ 之后的消息（至多 50 条），“上次”以平台上的消息为准，不另存游标，不加开关 |
| D17 | `config.toml` 是环境，agent 文件是角色，都在主目录，agent 的 front matter 用 TOML。没有项目级配置文件，项目内容不能改变环境或权限；主目录的 `agents/<名字>.md` 替换同名内置 agent，没有 `--agent`，其他名字的文件只在宿主选用时读取（zx-im 按聊天选，D39）。命令行设置权限的唯一例外是 `--dangerously-skip-approvals`（D47） |
| D18 | 没有命令白名单与幂等键（增量摘要见 D60） |
| D19 | CLI 精简：chat 没有执行时间线、状态行、fork 与会话树命令（会话树与复制在 SDK）；otel 只导出 span；审批等待只有 `approvalTimeoutSecs` 一个设置；`--session` 只属于 `run` 与 `chat`；`[[mcp]]` 没有不看进度的总超时 |
| D20 | 会话可以起名（pi 的 `/name`）：追加 `name` 记录，不改头部与文件名，不进入模型上下文，不能清除；只经 ACP 的 `/name` 与 SDK 的 `Session::set_name` 设置，chat 按 D13 不加命令；`session/set_title` 在协议中仍不稳定，不实现 |
| D21 | 唯一入口是 `Agent`、`Session` 与由调用方读取的 `Run`；`Runner`、`StepLoop`、`RunnerConfig` 与 `Toolbox` 是内核内部类型 |
| D22 | 摘要功能统一叫 compaction：操作及其记录、模块、类型与 ID 都叫 compaction；summary 只指 compaction 产出的文本、它的限额与要这段文本的请求（`kind: summary`）；任务请求叫 task（`kind: task`） |
| D23 | 领域词只有 Session、Run、Step、ToolCall 四层：一次任务请求及其工具调用叫 step，不叫 turn（turn 只指 ACP 与 chat 里一次提问到回答）。运行结果用过去分词：`completed`、`truncated`、`failed`、`cancelled`、`timed_out`；预算用完是 `budget_exhausted` 并写明哪一项，因为退出码与 IM 回复要逐个区分预算。会话的记录树叫 transcript |
| D24 | 库与接入方式分开（布局按 D62）：库是内核 `zx-core`、模型层 `zx-ai` 与应用层 `zx-app`；命令行、IM 服务与新的接入方式是建在库上的独立 crate，要共用配置的经 `zx-app`，它不依赖命令行解析、ACP 与 IM。`zx-util`（共用小工具）与 `zx_ai::http`（两个 provider 共用的 HTTP 部分）不属于 API；测试设施在只作测试依赖的 `zx-testing`，测试替身经 feature 打开、不进生产 API |
| D25 | 会话写入失败、超时或写入中被丢弃后自行关闭，由 `Agent` 从存储重开。文件工具按路径排队修改，队列由宿主传入，一个进程的所有会话共用一个；取消调用不提前让出 |
| D26 | 预算与计数按整次运行累计，重试与溢出恢复共用；续写是否还有预算由内核判断。配置费用预算后，任务请求在钩子选定最终模型后校验单价，摘要与溢出恢复也校验；无法计价时在发送前失败 |
| D27 | IM 的路由只分派消息；运行、排队与空闲的会话数以及每个会话待处理消息的数量与字节都有上限。打开会话都要先取得运行名额；运行结束时没读到的插话留给下一次运行；第一次为对话建会话前先读它之前的消息（D16） |
| D28 | 宿主自己的会话索引从会话头部建立（`TranscriptStore::headers`），JSONL 存储不缓存；IM 服务启动时这样建立对话到会话的索引。宿主的配额作为输入的凭证（`PendingInput::held`）随消息转移，内核只携带、不计量 |
| D29 | 内核只留机制：内核定义记录格式与存储接口，自带的存储只有 `MemoryStore`；只有一个程序或一种存储用的代码不在内核；内核的文档与报错用 Rust 字段名，不提命令行参数与 agent 文件的键；只有内核写的审计记录（请求、摘要、工具调用的开始）没有公开的写入方法。`zx-app` 只放各程序都要的装配与收尾，不打印，要说的返回给宿主；只有一个程序用的行为留在那个程序里 |
| D30 | 自动摘要只在请求得到回答、摘要却不可用时暂停（出错、断流或超时不暂停），上下文再增长两次成功摘要之间的那段后再试，最晚在它占到窗口的 75% 时（再晚摘要请求自己就装不下），同一个失败付费的频率不超过正常摘要；暂停不挡上下文溢出后的恢复（每次运行至多一次）：溢出的上下文只有摘要才放得下，挡住它会话就只能手动摘要或新建；触发点见 D63。IM 的每个平台是 `zx-im` 的 `platform` 下的同层模块，互不引用，带着自己的 `im.toml` 段与 `PlatformFactory`（D34）；飞书在默认开启的 feature `feishu` 后 |
| D31 | 模型请求的失败由 provider 归类：`zx-ai` 只定义中立的种类（`ProviderErrorKind`），重试与上下文溢出恢复只看种类，没有种类的失败不重试；HTTP 状态、错误码与措辞属于哪一类是协议与厂商的知识，只写在 provider 的 crate 里 |
| D32 | `zx-app` 的 `builtin` 与内核同一规则（D29）：设置类型自己校验，文档与报错用自己的字段名，`zx-app` 把错误换成 `config.toml` 的键并给出程序的默认值；执行器自己决定 shell 并为提示词描述自己；命令策略的程序清单可以追加，续写的提示语可以替换，都不新增配置键 |
| D33 | IM 收到的每条消息先写入 backlog（trait `Backlog`）再确认投递，写入会话、已回复或有意丢弃之后才删除，去重也只由它做。消息的凭证与配额作为输入的 hold 交给内核（D28），写入会话后才释放。停止时没写入会话的消息留到下次启动、不再回复；崩溃落在写入会话与删除记录之间时重复处理一次，先接受，不为此改会话格式 |
| D34 | 宿主经 `zx_app::Application` 给 agent 加部件只用三个动词：`add_*` 在自带的旁边加一个，`set_*` 换掉唯一的那个，`register_*` 登记由配置按名字选用的实现（`provider.api`、`execution`，IM 平台经 `Program::register_platform`）；会话存储是交给 `build` 的 `SessionPlace`。宿主的部件与自带的同等对待，名字重复时 `build` 报错；只有声明隔离的执行环境允许 `permissions.approveAll`。自建的 zx-im 经 `Program::customize` 用同样的动词。用法见 [LIBRARY.md](LIBRARY.md#与命令行共用配置) |
| D35 | 被取消的运行为整批工具调用写下结果（未开始的记为未执行，执行中被打断的按有无副作用说明）；只有运行没能写下结果时（崩溃、宿主丢弃 `Run`、会话写入失败）与失败或被取消的回答里的调用，由下一次运行补写（不变量 10）。被取消打断的钩子回调不算钩子失败 |
| D36 | 支持图片输入：用户消息与工具结果在文本旁带 `images`（base64 与媒体类型），不与文本穿插；`[[models]]` 的 `input` 默认只有文本，没声明 `"image"` 的模型由 provider 把图片换成一句说明，会话存原图；进入会话前按 pi 的上限适配。入口：`read_file` 与 MCP 的结果、ACP 提问、`run` 的 `@文件`、IM 附件（Slack 与飞书。⚠ COMPLIANCE REVIEW: [飞书平台模块下载用户发送的图片（软件/数据）] Subject to Legal/Export Compliance approval）。音频与视频不收 |
| D37 | zx-im 可以不等人发消息就开始对话：触发（`zx_im::Trigger`）在名单里的频道开出线程、问给定的提问，此后照常。来源是 `im.toml` 的 `[[schedules]]` 与宿主经 `Server::triggers`、`Program::on_triggers` 给出的触发。zx-im 不开监听端口，告警等外部系统由宿主的适配器接入（D10）；触发不进 backlog，停机期间到点的不补 |
| D38 | MCP 客户端适合常驻：服务器停机期间的调用以错误结果交给模型，恢复后照常；会话失效（404）时重新握手、重发请求，都不必重启宿主。工具只在启动时列出一次：说明与参数在会话打开时声明，放行规则在装配时定，换了工具重启生效。请求头由 `headers` 给出，引用了变量的值与 `token` 一样是凭据。`trustReadOnly = true` 时信任 `readOnlyHint`，agent 的 `ask` 与 `deny` 仍可收紧 |
| D39 | zx-im 按聊天选 agent 与审批人：`[[chats]]` 给名单里的聊天指定 `agent`（主目录 `agents/<名字>.md`）或 `approvers`（替换 `access.approvers`，只能是该平台的用户）；选 agent 的只有部署配置，命令行与项目内容都选不了（D17）。每个 agent 启动时各装配一次；MCP 连接、会话存储与 `[limits]` 共用，工作目录与模型按进程。聊天换了 agent 后，已有对话在原会话里继续 |
| D40 | zx-im 按天的用量上限：`[limits]` 给整个服务、`[[chats]]` 给一个聊天设每天（UTC）的 `dailyTokens` 与 `dailyCost`。用完后新的工作不再开始，进行中的运行照常结束，所以一天可能超出，硬上限靠 agent 的单次预算；按运行报告计入，失败的尝试与摘要请求都算。不在内核里加跨运行的预算：天的边界、按聊天计与回复都属于 IM 服务 |
| D41 | zx-im 不重启就换名单：收到 SIGHUP 时重读 `im.toml`，检查通过后 `[access]` 立即生效；其他段（含 `[[chats]]`）重启后生效，一起检查是为了重启时不失败；带不同 `[[chats]]` 设置的新聊天等重启（D56）。只在 Unix 上。用信号而不轮询文件：何时生效由运维决定，不会读到改了一半的文件。库：`Access::replace` |
| D42 | zx-im 的运行指标：每次运行结束时报 `ServerEvent::Ran`（`RunRecord`），程序写成日志的一行 `run`，由日志系统统计；不加依赖，不开指标端口 |
| D43 | zx-im 发文件：平台接口 `ImChannel::send_file`，默认实现说不能发。比 `longAnswerChars` 更长的回答作为 Markdown 文件发出，发不出时照旧分段发文字；工具 `send_file` 发模型写的内容或工作目录里的一个文件，后者不经脱敏，用户知情后选定。宿主经 `Application::add_session_tools` 按会话的头部给每个会话自己的工具，不由 agent 的 `tools` 启用，受 `ask` 与 `deny` 约束 |
| D44 | zx-im 多副本用主备：所有副本在 Postgres 上争抢一把 advisory lock，拿到的是主（连平台、跑定时、服务对话），其余待命；主退出或与库断开时备接手，按重启的流程在原会话里接着。防脑裂：每任主有递增的任期号，每次写入在同一条语句里核对它，被取代的旧主写不进去，持锁的连接一断就停止服务（以 1 结束，由编排系统重启为备）。不做多活：平台把事件随机分给各连接，多活要在副本间转发消息与点击，吞吐也不是瓶颈。会话、backlog、运行状态、每天的用量与任期都存进 Postgres；配了 Postgres 时一个进程也先当选再服务；工作目录仍在各自的 Pod 里。代码在 zx-im 默认开启的 feature `postgres` 后，存储的测试在设了 `ZX_TEST_POSTGRES_URL` 时连真实的 Postgres |
| D45 | 配置文件里的占位符：字符串值可以写 `${NAME}`、`${NAME:-默认值}`、`${NAME-默认值}`，`$$` 写字面的 `$`；写环境变量名的键都已去掉，改在值里引用。凭据也可以写字面值（同 pi），凭据引用的变量对命令隐藏，值都在工具输出中脱敏。不支持 pi 的 `$NAME`（与正文的 `$` 混淆，写了报错）与 `!命令`（从配置文件执行命令）。没用现成的库：`shellexpand` 与 `subst` 都会展开不带花括号的 `$NAME` |
| D46 | 代理：`config.toml` 的 `[proxy]` 用于程序自己的全部出网连接（模型、MCP、IM 平台的 REST 与 WebSocket、追踪导出），写了就只用它；没写时 HTTP 请求读环境变量中的代理，长连接直连。只支持 `http://` 代理；agent 执行的命令不受影响。库中是 `ai::Proxy` |
| D47 | 跳过审批：`run`、`chat`、`acp` 的 `--dangerously-skip-approvals` 让一次运行不询问任何审批（含 agent 的 `ask`），拒绝规则照旧；是 D17 的唯一例外，配置与项目文件都打不开它，zx-im 没有这个开关。不要求隔离，以 root 运行且执行环境不隔离时拒绝启动。默认不开：Claude Code、Gemini CLI 与 Codex CLI 跳过审批都要显式开启，不询问的默认只适合有隔离的部署（容器执行加 `approveAll`）。库中是 `Overrides::asking`（`Asking::Never`） |
| D48 | 外部评审后的规则：① 自动放行没放行时，审批原因写明没满足哪一条；② `run` 没人回答审批、bash 不询问且执行环境不隔离时打印 `[bash]`，root 只在跳过审批时拒绝；③ 落盘的工具结果按 `toolOutput.maxAgeDays` 保留；④ `edit_file` 与 `write_file` 经同目录的新文件改名替换原文件，会改变文件身份时原地写。不做：错误类型全面换成枚举（规则 03）、MCP 的 stdio（D8）、把 `files` 移出 `builtin`、让容器中的调用并发（每次约 3 次 `docker exec`，相对模型请求不大） |
| D49 | 第二轮外部评审后的规则：① 服务端要求的重试等待超过 60 秒时不再重试（同 pi）；② IM 平台调用的限流等待合计至多 20 秒，短于出站时限 30 秒，要求更久时立即以“被限流”失败；③ 传输错误只写服务地址的 origin；④ OpenAI 兼容服务的 usage 缺某个计数时保留原值；⑤ 错误措辞按具体短语判断；⑥ IM 审批只给一次性授权。不做：两个 provider 共用读流程、读个别服务商放在别处的 usage（用到时按 D10 显式开启）、拆 crate、细分 `ImError` 与配置错误、IM 的指标导出（D42）、Responses API（第 5 节） |
| D50 | 第三轮外部评审后的规则：① 配置文件的表在读取处写出全部字段（规则 05）；② zx-core 的单元测试按 `lib.rs` 的模块清单检查模块引用；③ 事件流新增类型或字段时 `schemaVersion` 不变；④ `TranscriptStore::headers` 不给出其他格式的会话。不做：合并配置的三层表示、`Config` 字段私有化、notices 结构化、追踪导出放进 feature、一次报出全部校验错误、登记部件时就报名字冲突、合并运行层的文件、裁剪 `Session` 与公开 API、hold 换成具名 trait、为会话自行关闭另发事件 |
| D51 | 内核不提供打包的接口与斜杠命令：部件只有两处给出，所有会话共用的进 `AgentConfig`，属于一个会话的由 `SessionSetup` 给出、随会话释放；一组部件一起交付时由宿主的注册代码完成，不重新编译的扩展走 MCP。理由：打包的接口只是建 agent 时取一次的几张清单，运行中的能力都在 `HookContext` 上；斜杠命令是各入口自己的输入约定。以后要按配置选用包或运行时加载，形状是安装函数，放在应用层 |
| D52 | 会话的缓存键只有 provider 一个开关：内核给每个任务请求带上会话 ID（`Request::cache_key`），发不发由 provider 的设置决定，会话 ID 随请求配置记入会话。`Agent::new` 拒绝空的模型名与不是有限非负数的花费预算 |
| D53 | 一条规则在每个入口都检查：① 请求带推理强度时，请求体里由强度写入的字段只由它决定（`off` 也一样）；② 自定义记录的类型是 `transcript::CustomType`，拒绝空白；③ provider 名不能为空（`Agent::new`、`Session::set_model` 与建 provider 时检查）；④ 模型单价须是不小于零的有限数，规则只在 `ModelCost::is_valid`；⑤ 为零的时长与上限由收下它的一方拒绝；⑥ `TranscriptQuery::arrange_headers` 去掉其他格式的会话 |
| D54 | 应用层的规则：① 哪些工具要审批只决定一次，策略与提示词的 `<approvals>` 段读同一份清单，有人回答时的 bash 也在其中；② 宿主自己构建的 `Config` 与 `config.toml` 同样保护凭据，占位符只在读文件时展开；③ 不起作用的设置要说出来（登记了 skill 却没有 `read_skill` 报错，`[container]` 没被用到时提示）；④ `build(名字, 模型, …)` 是唯一入口，凭据经 `add_credentials` 给出；⑤ `[[mcp]]` 到 `mcp::ServerConfig` 的转换只写一处；⑥ `${NAME}` 的解析只有 zx-app 用，在它的 `config::env` |
| D55 | IM 服务与命令行的规则：① 聊天自己的设置只在建服务时核对一次（`Server::new` 返回 `Result`），换名单时不再核对；② 平台的地址在建 channel 时检查，错误里不写地址本身；③ `DailyLimit` 自己校验（`DailyLimit::new`）；④ 平台调用的出站时限是常量 30 秒；⑤ `--deltas` 须与 `--output jsonl` 同用 |
| D56 | 重读名单不让聊天按别的设置开始服务：重读时比较文件给聊天的 `[[chats]]` 项与生效中的那一项，重读前不在名单里、两项不同的聊天等重启才服务，已在名单里的聊天仍用生效中的设置，都记 `deferred`。理由：否则本该用只读 agent、只让值班的人审批的聊天，会先按默认的 agent 与审批人服务，日志里看不出来。库的 `Access::replace` 不核对设置，由宿主决定 |
| D57 | 会话格式版本 16：删去头部的 `model`、`compaction` 记录的 `firstKeptEntryId` 与摘要请求里重复的 provider、模型与输出上限，这些事实各有一处原本；版本 15 及更早的会话被拒绝，不写升级代码（还没有使用者）。此后的规则见 D15 |
| D58 | 模型层的规则：① 流只以一个 `StreamEvent::End` 结束，成败看 `stop_reason`；② `AssistantMessage::tool_calls` 返回借用的迭代器；③ 空的 API key 不论怎样给出都不带凭据；④ 回答的 `provider` 与 `model` 须是 provider 的名字与请求的模型（推理内容按这两个字段回放，D10）；⑤ 类型按主题分模块，只有实现 provider 才用的项在 `zx_ai::provider`；⑥ 用户消息是具名的 `UserMessage`；⑦ 选项方法叫 `Provider::provider_options`；⑧ 结束流的共用件（`Failure`、`end`）在 `zx_ai::provider`，第三方 provider 不必打开 `zx-ai` 的 feature `http`；⑨ `[provider]` 中决定请求体写法的键直接读进 provider 的 `BodyOptions`，会话的 `providerOptions` 记的也是它：两处的名字与取值是同一份定义，改键名就是改会话格式（D15） |
| D59 | 毫秒时钟（`now_ms`、`duration_ms`）与 `create_private_dir` 在 `zx-util`：几个 crate 都用，与模型无关。不下沉：两个程序的 `connect` 与 `with_model_hint`、两个 `http_client`（依赖 reqwest）、两个 `exists`、过期文件的清理（按规则 08 保留重复）、只让属主读的文件权限 |
| D60 | 增量摘要，会话格式版本 17：摘要读取边界之前的上下文，生效的摘要代替它替换的记录，不再每次读取全部原始记录（会话越长摘要请求越大，超过 2 MiB 后只能新建会话）。事实仍只能引用边界之前的原始记录，沿用上一份摘要的事实引用它方括号里的条目，不引用摘要本身；被纠正的记录照旧让读过它的摘要失效。由会话还原的摘要请求随之改变，按 D15 提高版本号；版本 16 的会话被拒绝，不写兼容代码（用户同意） |
| D61 | 会话记录层只用 transcript 的词，存储只有一个接口：`TranscriptStore` 按会话 ID 创建、打开、追加（`append(id, seq, json)`）、关闭（同步的 `close`）、读取与列出，去掉每个会话一个的 `SessionLog` 与 `LogRecord`；`Transcript` 持有私有的写入守卫，丢弃时调用 `close`。契约：只有 `Transcript` 调用 `append` 与 `close`；每次成功的 `create` 或 `open` 恰好对应一次 `close`，失败或被丢弃的不调用，所以存储在最后一个 `.await` 之后才登记写入者；一次追加失败、超时或被丢弃后不再追加，JSONL 文件写入失败后也不再接受记录；格式版本由 `Transcript::create` 检查，存储不检查。会话不会分叉：已有的 `seq` 一律拒绝；内存与 JSONL（`flock` 与进程内的写入表）在打开时拒绝第二个写入者，数据库允许两个都打开，靠唯一键让后写入同一个 `seq` 的那个失败。`Session*` 改名为 `Transcript*`（如 `TranscriptHeader`、`LoadedTranscript`、`TranscriptQuery`、`TranscriptList`），存储的实现改名为 `MemoryStore` 与 `JsonlStore`，`AgentConfig::storage` 与 `SessionPlace::from_storage` 改名为 `store` 与 `from_store`；`Agent` 与 `Session` 的方法仍叫 session（`list_sessions`、`set_name`），收发记录层的类型（`TranscriptList`、`TranscriptName`）：运行中的叫 session，存下来的叫 transcript；报错仍说 session，不向用户暴露记录层的词。一并整理的记录层 API：`Transcript::branch(Option<&str>)` 代替 `branch` 与 `reset_leaf`，`SummarizedBy::Request` 直接带 `instructions`、去掉 `SummaryRequest`（JSON 不变），`session_name` 与 `append_session_name` 改名为 `name` 与 `append_name`，`measured_context` 收窄为 `pub(crate)`。会话格式版本 18：`session_info` 记录改名为 `name`，头部的 `parentSession` 改名为 `forkedFrom`，JSONL 头部行的标签仍是 `session`；版本 17 的会话被拒绝，不写兼容代码（用户同意）。理由：用户选定 Codex 的风格，一个按 ID 读写的接口比存储加写入日志两层好懂、好维护 |
| D62 | crate 按功能合并（用户 2026-12-17 定），由 12 个减为 7 个：`zx-ai-openai`、`zx-ai-anthropic` 与 `zx-ai-http` 并进 `zx-ai`，provider 在默认开启的 feature `openai`、`anthropic` 后，二者都打开 `http`；工作区以 `default-features = false` 引用 `zx-ai`，内核不打开 provider，依赖中没有 HTTP 客户端。`zx-builtin` 并进 `zx-app` 的 `builtin` 模块，原来的 feature `mcp` 去掉（`zx-app` 一直需要 MCP 客户端）；代价是只要内核加内置工具的宿主也要依赖 `zx-app` 的配置与追踪导出。只做再导出的 `zx-agent` 删去，它的集成测试按规则 06 分开：测内核的移到 `crates/zx-core/tests/`，会话放在内存里；用到附带实现、会话文件或 HTTP provider 运行的移到 `crates/zx-app/tests/`。测试设施随之分层：工作区不默认打开 `zx-core` 的 `json-schema`（由 `zx-app` 打开），`zx-testing` 用到 `zx-app` 的会话文件辅助在 feature `jsonl` 后；否则内核的测试经 `zx-testing → zx-app` 绕回内核，`--no-default-features` 的检查会被重新打开的 feature 架空 |
| D63 | 自动摘要只按 token 触发（用户 2026-12-22 指出约 5.8 万 token 就摘要太早，要求参照业界做法调高）：触发点取 `compaction.triggerTokens` 与会话当时模型的窗口的 70% 中较小的一个，没写 `contextWindow` 的模型按 128000 算；去掉 `triggerBytes` 与 `reserveTokens`。内置的 `assistant` 为 40 万 token，`unattended` 仍关闭。理由：① 原来先触发的是 256 KiB 的字节阈值，百万窗口用到 6% 就摘要；字节与 token 的比例随内容变化（实测每 token 2.3 到 4.5 字节），所以不再按字节；② 百万窗口也不用满：上下文越长费用越高，模型也越容易漏掉其中的内容，Claude Code 对这样的模型同样默认取 40 万；③ 不用 pi 的“窗口减 16384”：这里的摘要请求把原文写成带条目 ID 的 JSON，实测比同样内容的任务请求多占约 30% 的 token，照那样算，12.8 万到 40 万的窗口都装不下自己的摘要请求 |
| D64 | agent 之间经 IM 协作（用户 2026-12-22 定，先做 Slack）：每个 agent 是单独的平台应用与单独的 `zx-im` 进程，凭据、工作目录与会话各自分开，只经线程里的消息往来；可以互相 @ 的写在 `im.toml` 的 `[[peers]]`，其他机器人仍只作上下文。① 模型只能用工具 `mention_agent` @ 同伴，回答里的文字照旧转义：说到对方与叫对方要分得开；② 同伴提问时回答 @ 它，同伴答复时回答给人、不再 @，往来由此结束；③ 没有人说话时连续接下的同伴消息有上限（默认 6，取 NanoClaw 的默认值），到了等人；④ 同伴的话不算批准、不当命令、不插进运行；⑤ 谁在等谁从会话记录推出，不另存状态。Slack 的[指南](https://docs.slack.dev/ai/building-for-multiplayer)同样要求只回应 @ 了自己的机器人、并给 agent 之间的回复设上限。不做：一个进程里几个 agent（凭据与工作目录分不开）、运行失败时通知对方（由人处理） |
| D65 | 每个对话自己的 git worktree（用户 2026-12-23 定）：`im.toml` 写了 `[worktrees]` 时，`zx-im` 为每个线程或私聊从工作目录的仓库建一个，会话在其中工作，到期删除，对话再继续时在原路径重建。起因：实测同一目录里两个线程先后改代码时，后一个在前一个的分支上提交，并带走它没改完的文件；只允许一个运行（`maxRunning = 1`）也没有用，没改完的文件留在目录里。① 由 `zx-im` 建，不由 agent 自己建：bash、相对路径、免审批的 `cd` 与 AGENTS.md 都从会话的工作目录算起，它在建会话时就定下，agent 中途换目录后每条命令都要带 `cd` 并逐条审批；② 内核不变，它只认工作目录；③ `zx-im` 只建、重建与删除，拉取、建分支与合并由 agent 按仓库的习惯做；④ 只此一份的东西不删，其中不在任何分支上的提交要自己查：git 删 worktree 时不拦；⑤ 不与容器执行同用：容器只挂工作目录，worktree 的 git 数据在仓库里。不做：带过去被忽略的文件、给每个对话分配端口或数据库 |

## 4. 当前阶段

P0–P5、P10–P14、P16–P19 已完成（P19 是常驻 agent 的八项能力：主动发起、MCP 常驻、按聊天选 agent、按天的用量上限、名单热加载、发文件、运行指标、多副本）。进行中：

- P6 执行环境、P7 MCP、P8 `acp`：已实现，待真实集群、MCP 服务器与 ACP 客户端（Zed 或 Wisp）上的验收，见第 5 节。
- P9 可选增强：Anthropic 的 provider 已实现，只对模拟服务测试过，待真实 API 验收（付费，须用户授权）；DeepSeek 经 OpenAI 兼容接口可用。
- P15 IM 对话模型（D16）：Slack 实现了读线程与频道、查名字与回执；飞书读话题与群，名字与回执待按需补上。⚠ COMPLIANCE REVIEW: [飞书：读取该平台上话题与群的历史消息；补上名字后还会读取用户名称] Subject to Legal/Export Compliance approval。
- P20 agent 之间经 IM 协作（D64）：Slack 已实现，只对假的 Slack 测过，待真实工作区验收，见第 5 节。
- P21 每个对话自己的 git worktree（D65）：已实现，用真实的 git、假的 Slack 与假的模型测过，待真实模型验收，见第 5 节。

观测、数据库等场景能力由外部实现（D8、D10）。

## 5. 待办与已知缺口

验收：

- 真实集群：常驻 Pod 部署包与多集群配置没有在真实集群上执行过；只读规则只看命令字面。
- 真实 MCP 服务器：对 Streamable HTTP 服务器跑通列出、调用与审批；HTTPS 未测，请求头、停机后恢复与重新握手只对假服务器测过。
- zx-im 发文件只对假的平台测过：Slack 的三步上传与飞书的 multipart 上传按官方文档写成。
- ACP 客户端：只用手写客户端与 SDK 示例客户端验证过；客户端是否发 `session/close` 待确认，再考虑空闲释放；会话自行关闭后不自动重开。
- 主备（D44）只在本机与 CI 的 Postgres 16 上测过，`im-replicas` 组件只用 kustomize 渲染核对过；主所在网络断开时约半分钟放锁是按 TCP keepalive 推算的。
- 读频道与话题的历史（D16）只对模拟服务测过；飞书待真实租户核实：历史消息里 @ 机器人的 `mentions[].id` 是否就是 `/bot/v3/info` 给的 `open_id`、富文本在列消息接口里的结构、话题的根消息是否在 `thread` 容器的结果里、`end_time` 是否包含边界那一秒。⚠ COMPLIANCE REVIEW: [飞书：读取群与话题的历史消息（数据）] Subject to Legal/Export Compliance approval。
- 图片（D36）：Anthropic provider 收发图片没有在真实 API 上验证；IM 的图片只验证过飞书只开 `im:message` 时的下载，`im:message:readonly` 与 `im:message.history:readonly` 没有试。⚠ COMPLIANCE REVIEW: [飞书平台模块下载用户发送的图片（软件/数据）] Subject to Legal/Export Compliance approval。
- Slack 线程里其他机器人的消息（只读 `text` 与附件的文字、不读 `blocks`）与带 `file_share` 子类型的消息，处理方式依据 Slack 文档，没有在真实工作区验证。
- agent 之间的 @（D64）只对假的 Slack 测过，要两个应用才能在真实工作区验证：来回一次的完整流程，以及一个应用 @ 另一个时送来的事件与其中的 `user`、`bot_id`。Slack 的[文档](https://docs.slack.dev/concepts/agent-design)写明会送来 `app_mention`，NanoClaw 的说明写机器人的消息不触发它；`zx-im` 也从 `message` 事件的正文认出 @，订阅了 `message.channels`、`message.groups` 就两种情况都能收到。
- 每个对话自己的 worktree（D65）：没有用真实模型验证它会先拉取、建分支再提交，不用 `git stash`，worktree 重建后先回到自己的分支；大仓库检出要多久、占多少磁盘也没有量过。
- 应用层 `zx-app` 尚无真实 Web 宿主验收。
- 容器里的文件写入在调用被丢弃后仍写完，只用假 docker 验证过。

已知缺口：

- 会话存在目录时单进程是部署边界：backlog 与状态记录只在本进程的会话目录里；存在 Postgres 时可以主备，不做多活。对话索引随机器人参与过的对话增长，不淘汰。接手的副本看不到上一个主在工作目录与 worktree 里写的文件，也没有那里没推送的提交。
- 飞书群聊中 @ 任意机器人都算 @ 本机器人：事件不指出被 @ 的机器人是否属于本应用；事件里 `mentions` 的 `id.open_id` 能否与本机器人的 open_id 比较，未核实。⚠ COMPLIANCE REVIEW: [飞书平台模块的消息路由（软件/代码）] Subject to Legal/Export Compliance approval。
- agent 之间（D64）：同伴的 @ 是提问还是答复，按会话记录里问过几次、得到几次答复推断，对不上时会认错：`/new` 之后才到的答复被当成提问，多一次来回；问过却一直没有答复的同伴，下一次提问被当成答复，回答不 @ 它。同伴反问之后，本 agent 的最终回答不会自动 @ 它，要模型再用一次 `mention_agent`。对方的“处理中”也会记进会话。⚑ D:5/CHINA FLAG: 飞书还不支持同伴：官方文档写明开通 `im:message.group_at_msg.include_bot:readonly` 后能收到其他机器人的 @，没有实现也没有验证。⚠ COMPLIANCE REVIEW: [飞书平台模块的消息路由（软件/代码）] Subject to Legal/Export Compliance approval。
- 输入被钩子改写时，原始输入与替换它的 `context_edit` 分两次追加，其间崩溃时原始输入会留在投影中。
- 输入队列按相等认条目：循环记录一条排队输入时宿主撤回了它，而它后面排着一条相等的输入，记录后的 `remove_front` 会移走后面那条（`crates/zx-core/src/input.rs` 的 `InputQueues::withdraw` 与 `remove_front`）。要有相等的重复输入和并发的撤回，范围很窄；修复要给每个条目单独的身份，所以只记录、不修。
- 会话写入只 `flush`、不 `fsync`，断电时已写入的记录可能没有落盘。
- HTTP 错误带服务端回应的原文，不经脱敏写入会话与事件。
- MCP 工具的参数 schema 没有大小上限，原样交给模型。
- JSONL 存储不缓存：`headers` 每次读取范围内每个会话文件的头部，`list` 每次回放匹配的会话；会话很多时再引入索引。
- 每一步多次重建并复制整个投影；每开一个会话都重建所有会话共用的部分并重新编译工具参数的 JSON Schema。2026-12-22 用 release 构建量过：2 MiB 的上下文每步约 1.2 毫秒，开一个会话 0.15 毫秒（7 个工具）到 5.8 毫秒（157 个），远小于一次模型请求，暂不优化。
- 两个 HTTP provider 发请求与读事件流的流程仍大体相同；再下沉到 `zx_ai::http` 要引入回调，单独设计。
- ACP：运行中不显示扩展要求显示的消息（回放时显示）；不显示扩展记下的状态与恢复时补写的调用结果；通知队列无界（SDK 的 `send_notification` 不等待）；还没有用量中的花费、会话模式（会改变权限，按 D17 不由客户端决定）、计划、`session/fork` 与内嵌资源。
- 摘要请求比它读的上下文大（D63），所以上下文已经占满窗口时，溢出后的那次摘要也装不下，运行失败：会出现在换到窗口更小的模型、实际窗口不到约 10 万 token 却没写 `contextWindow`、或一步增长很多时。补救是换回窗口更大的模型执行 `/compact`。根治要截短摘要读的工具结果（pi 截到 2000 字符），由会话还原的摘要请求随之改变，要提高格式版本。
- 图片每次请求都重发，图片多时请求体可能超出服务的上限（被归为上下文过长）；每张按约 1200 token 估算，不按尺寸。音频与视频不收。
- IM 平台的连接刚建立就被断开时立即重连，退避每次重置；是否计入退避未定。
- 执行环境扩展前，需让执行器提供文件资源身份；当前文件锁按宿主路径协调。
- 集成测试还没有全放进被测的 crate（规则 06）：`crates/zx-cli/tests/` 的 `container.rs` 与 `crash_recovery.rs` 里有只用库的测试；拆分要先把假 docker 移进 `zx-testing`。
- 落盘目录的符号链接检查与随后的打开、过期删除之间有竞态，要消除得按目录描述符逐级打开。
- OpenAI 的 Responses API 没有实现：需要时另写一个 provider，经 `register_provider` 登记。
- 没有确定性测试的行为：chat 在会话自行关闭后重开、尾记录修复不阻塞运行时、MCP 放弃通知的 10 秒超时、provider 在接收端被丢弃后不再读流、文件写入失败时原文件不变、`acp` 慢的会话准备不挡其他请求。

待评估与暂缓：

- 待评估：保留近期用户消息原文、摘要前把较早的长工具结果换成引用；失败运行后排队输入的处置（pi 的 `afterFailedRun`，现由宿主用 `take_queued` 处置）；工具触发的 `handoff`；一个进程内的子 agent（单次运行的上下文或时长成为瓶颈时再评估；几个 agent 经 IM 协作见 D64）；对照 pi durable 的较大项（部分结果落盘、后台摘要、扩展的可读状态、延迟加载的工具、持久化的睡眠与定时、附带的数据库存储）；对照 pi 的 Discord 接入（附件的进出、停机期间漏掉的 @ 的补读、`/status`）。
- 暂缓：审计中写明自动放行命中的前缀（要改 `PolicyDecision` 的 JSON 契约）；FauxProvider 响应增量之间的取消；provider 取消后的宽限期与 `stop_reason` 一致性检查；`JsonlFile::create` 失败后留下文件。

待用户决定：

- `run` 的内置 agent（及部署的 `unattended.md`）是否默认开启自动摘要：现在关闭，撞到上下文上限时以 1 结束；开启的代价是摘要丢失信息。
- `run -` 从 stdin 读提问不设上限（chat 每行至多 1 MiB），上限取多少待定。
- 飞书在私聊里回复不开话题，靠进程内记下的私聊集合判断，重启后从 backlog 重放的私聊消息用不上它；根因是 `Destination` 不带聊天种类，要改平台接口。⚠ COMPLIANCE REVIEW: [飞书平台模块的消息发送（软件/代码）] Subject to Legal/Export Compliance approval。

## 6. 验证记录

只记录付费或真实环境上的运行；常规测试每个 PR 都跑，CI 覆盖 Linux 与 macOS，本地使用 macOS。

⚠ COMPLIANCE REVIEW: [DeepSeek：下表中写明经 DeepSeek 的各行把请求发往该服务的 API] Subject to Legal/Export Compliance approval

| 日期 | 运行 | 结果 |
|---|---|---|
| 2026-11-01 | `crates/zx-agent/tests/real_api.rs`，DeepSeek 的 `deepseek-flash` 与 `deepseek-chat` 各一次 | 均为 6 项通过；只覆盖 `collapse` 模式，不含压缩用例 |
| 2026-11-02 | `run` 调用 `deepseek-flash`：附加请求字段取默认、关闭思考、`reasoning_effort="low"` | 均以 0 退出，关闭思考的字段生效 |
| 2026-11-02 | 摘要评测，两个模型各三次 | `deepseek-chat` 三次通过；`deepseek-flash` 因推理用满当时默认 2048 token 的输出预算而失败，调高后尚未运行 |
| — | `provider.systemUpdates = "inline"` | 只在一个服务上验证过 |
| 2026-11-19、11-20 | Anthropic provider 向 `claude-haiku-5-5` 验证 `thinking.block_binding`、纯文本与图片 | 未能进行：第一个请求返回 400 “credit balance is too low”，没有用量；Anthropic provider 仍只对模拟服务测过 |
| 2026-11-20 | `openai` provider 向 DeepSeek 的 `deepseek-flash`：`run` 的纯文本、`read_file` 往返与 `run @图片`，ACP 带图片的一轮；声明 `input = ["text", "image"]` 前后各跑一次 | 均通过：未声明时模型收到说明、会话存原图，声明后两种图片都答对；约 7700 token；事件、会话与 stderr 都不含 API key |
| 2026-11-20 | 直连 `deepseek-flash`（清空环境变量、只传 key）：`run` 的 bash、策略拒绝加 `--fail-on-denied`、两种预算、截断与续写、不存在的模型、超时与 Ctrl+C 后的 `--continue`、并行的两个 `read_file`、超出上限的图片、GIF；开启思考的工具往返；`chat` 的 `/compact`、`--resume` 与 `AGENTS.md`；`acp` 的审批与取消；另有 10 个不发请求的场景 | 均符合预期，退出码依次为 0、9、7、8、6、1、4、5；bash 读不到 key 所在的变量；7.9 MB 的 PNG 缩成 2000×1538 的 JPEG 后答对；动图答第一帧；约 4.3 万 token；输出、会话与 stderr 都不含 API key |
| 2026-11-21 | 直连 `deepseek-flash`：不带 `thinking` 字段、显式开启、显式关闭各 3 次；经本地 CONNECT 代理切断第一条连接两次（流的前 18% 处与 TLS 握手中） | 默认开启思考；两次切断都在约 2 秒后重试一次并完成：流中途断开时会话先记失败的回答再记 `context_edit`，用户消息没有重发；约 2 千 token；输出与会话都不含 API key |
| 2026-11-21 | `zx-im` 接真实的 Slack 工作区，模型为 `deepseek-flash`：频道 @、线程接话、自动放行、私聊、运行中 SIGTERM、停机期间的私聊、`/cancel`、`/compact`、`/new`、空闲释放后再发、审批卡片的放行与超时、附图片 | 均符合文档：停机期间的消息在重启约 1 分钟后由 Slack 重投并得到回答；缺 `files:read` 时下载图片得到 403，模型收到说明；bash 读不到两个 Slack token 与 key 所在的变量 |
| 2026-11-21 | `zx-im` 接真实的飞书租户（企业自建应用，长连接），模型为 `deepseek-flash`：群里 @、话题里不 @ 的回复、话题里 @ 接着问（中间重启一次）、富文本消息里 @ 并附图片、审批卡片的放行、未授权的私聊。⚠ COMPLIANCE REVIEW: [飞书租户中的验收经该平台收发消息与图片] Subject to Legal/Export Compliance approval。 | 均符合文档：没开“获取群组中所有消息”时话题里不 @ 的回复没有送来；重启后按话题接回原会话；只开 `im:message` 就能下载图片；约 1.3 万 token |
| — | 真实 Docker（`ZX_DOCKER_TEST_IMAGE`，`crates/zx-cli/tests/container.rs`） | macOS 的 Docker Desktop 上用 `debian:bookworm-slim` 与一个 Ubuntu 系镜像跑过；原生 Linux 只由 CI 覆盖；没有在 rootless Docker 或 Podman 上验证 |
| 2026-11-01 | `deploy/kubernetes/` 在本机 Docker Desktop 的 Kubernetes v1.36.1（2 个 arm64 节点），假模型 | 镜像、只读账号、run、chat 审批、`operator.yaml` 的每项写操作、定时巡检、脱敏、会话文件锁与清理均符合预期；多集群由同一集群扮演远端，新增集群约 1 分钟后生效 |
| — | IM 组件（当时为子命令，此后拆为程序 `zx-im`，未重测），Slack 指向不可达地址 | 启动、`/proc/1/environ` 中没有 API key、重试日志不含凭据、SIGTERM 后退出码 0、孤儿进程被回收 |
| — | `deploy/kubernetes/` 的巡检会话卷与清理、`--fail-on-denied`、`zx-agent-cluster-view`、按命名空间授予的 `operator.yaml`、`/tmp` 的 1Gi 上限、`part-of` 标签 | 只经 `kubectl kustomize` 本地渲染检查，清理命令只在 macOS 的 sh 与 find 上试过；没有在集群上运行 |

未验证：x86_64 镜像与其他集群、推送到镜像仓库、真实模型下的部署、真正分属两个集群的多集群访问、kubeconfig 的 exec 插件凭据。

## 7. 已决定不做

- `--output-schema`、OS 级沙箱、完整 TUI、插件热加载、WASM 插件、云端托管运行时、A/B 行为评测框架
- 异步审批：审批在运行内等待，计入运行时限；跨越运行要把运行的状态存下来，与自动续跑同类
- rpc 模式（D14）；chat 的便利功能（D13）
- durable 的自动续跑与重放：重启时 zx-im 已标明中断的运行，没处理的消息由 backlog 保住，再问一次即在原会话里接着做；工具结果中的 `structuredContent` 与 `runToolCall`；codemode
- MCP 的 stdio 与 OAuth（D8）：外部服务器由宿主实现，可以提供 Streamable HTTP；常驻部署里管理 stdio 子进程、走浏览器授权都不合适。工具列表也不重新列出（D38）
- 事件 JSON 中预算的名字 `model_request_limit` 不改为与设置同名的 `max_model_requests`：事件是对外格式，改名的收益只是名字对齐

---

ROADMAP.md · v0.103 · 2026年12月
