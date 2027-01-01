# 配置：config.toml、agent 与 im.toml

配置都放在主目录里，都可以没有：`config.toml` 决定环境（模型、provider、执行环境、MCP 服务器、模型元数据、落盘位置），没有时用内置默认值；agent 决定角色（说明、工具、权限、预算、项目上下文、skills、摘要），没有时用内置的 agent。IM 服务另有 `im.toml`，见文末。

## zx-agent 主目录

主目录是 `~/.zx-agent`；设置 `ZX_AGENT_HOME` 时改用它，值必须是绝对路径，否则以退出码 2 报错。

| 路径 | 内容 |
|---|---|
| `config.toml` | 环境配置 |
| `agents/assistant.md`、`agents/unattended.md` | 替换同名的内置 agent |
| `sessions/--<工作目录>--/` | chat 与 acp 的默认会话目录（目录名见 [REFERENCE.md](REFERENCE.md#chat)），`zx-agent sessions` 列出的也是它 |
| `outputs/` | 长工具结果的默认目录，见[工具结果落盘](#工具结果落盘) |

没有项目级配置文件：项目内容不能改变环境或权限。要为某个项目换一套配置，用另一个 `ZX_AGENT_HOME`。

## config.toml

最多 64 KiB 的普通 UTF-8 文件。键用 camelCase，顶层的键写在第一个 `[表]` 之前。未知的键与无效的值以退出码 2 报错，错误信息带文件路径与键名，值的类型不对时不写出字符串的值；语法错误写明行与列，不引用那一行，因为它可能写着凭据。

字符串值可以写占位符，读文件时展开（`im.toml` 也一样）：

- `${NAME}` 换成环境变量 NAME 的值；NAME 由字母、数字与 `_` 组成，不以数字开头。`$$` 写字面的 `$`，其他的 `$` 照原样（如 `$5`）。
- `${NAME:-默认值}` 在 NAME 未设置或为空时取默认值，`${NAME-默认值}` 只在未设置时取；默认值照字面使用，不能含 `$` 与 `}`。
- 以退出码 2 报错并写明键与变量：shell 的 `$NAME` 写法（提示改写成 `${NAME}`，字面文本写 `$$NAME`）、`${` 没有闭合或写法不合法（如 `${NAME:x}`）、变量没有值又没有默认值（`provider.apiKey` 例外，见下表）。

```toml
model = "my-model"
reasoning = "high"

[provider]
baseUrl = "https://llm-gateway.example.com/v1"
apiKey = "${LLM_API_KEY}"          # 引用环境变量；也可以直接写 key

[[models]]
id = "my-model"
contextWindow = 128000
cost = { input = 0.27, output = 1.10, cacheRead = 0.07 }   # 每百万 token 的单价
input = ["text", "image"]                                  # 这个模型能看图
```

模型取 `--model` > `ZX_MODEL` > `model`，服务地址取 `ZX_BASE_URL` > `provider.baseUrl` > 默认值；其余键没有命令行参数。这两个变量与 `ZX_AGENT_HOME` 为空或不是 UTF-8 时视为没设。三处都没有模型时以退出码 2 报错。

| 键 | 语义 |
|---|---|
| `model` | 模型 ID |
| `reasoning` | 推理强度：`off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`；模型不支持的级别由服务端拒绝。不设时请求不带推理设置；chat 的 `/reasoning` 与 ACP 的 `reasoning` 选项可以改 |
| `maxTokens` | 每次回复的输出 token 上限，大于零；不设时不限。推理计入输出的模型在上限太小时可能回答为空 |
| `approvalTimeoutSecs` | chat、acp 与 zx-im 等待审批的秒数，至少 1，默认 600，超时视为拒绝。等待的时间也计入运行的时间上限 |
| `toolTimeoutSecs` | bash 命令与 MCP 调用的默认超时，秒，至少 1，默认 120。模型可以为单条 bash 命令申请更长时间，上限为该值与 600 秒中较大的一个 |
| `secretFiles` | 存放密钥的文件或目录（目录中以 `.` 开头的文件跳过），其内容在工具输出中替换为 `[REDACTED]`；相对路径相对 `config.toml` 所在目录，启动时须存在，每个文件至多 64 KiB。`ZX_SECRET_FILES`（逗号分隔）中的文件另外加上。见 [SECURITY.md](SECURITY.md#密钥) |
| `provider.api` | 由哪个 provider 访问模型：`openai`（默认，OpenAI 兼容的 Chat Completions）、`anthropic`（Anthropic Messages API），或宿主经 `register_provider` 注册的名字；没有注册的名字以 2 报错。标明“仅 `openai`”的键对 `anthropic` 是配置错误；宿主注册的 provider 自己检查 `api`、`apiKey`、`maxRetries` 以外的键 |
| `provider.baseUrl` | 服务地址，请求的路径接在它后面：`openai` 不含 `/chat/completions`，默认 `https://api.openai.com/v1`；`anthropic` 不含 `/v1/messages`，默认 `https://api.anthropic.com`。须是 `http://` 或 `https://` 开头、以路径结尾的地址，不带查询串与片段（`ZX_BASE_URL` 也一样）。引用了变量时是凭据，`ZX_BASE_URL` 给出的也是，见 [SECURITY.md](SECURITY.md#密钥) |
| `provider.apiKey` | API key，通常写成 `"${变量名}"`，也可以直接写 key。不写时为 `${OPENAI_API_KEY}`（`openai`）或 `${ANTHROPIC_API_KEY}`（`anthropic`）。引用的变量没有值时请求不带认证头（本地模型服务不要 key）。是凭据，见 [SECURITY.md](SECURITY.md#密钥) |
| `provider.apiKeyHeader` | 仅 `anthropic`。API key 放在哪个请求头：`x-api-key`（默认）或 `authorization`（发 `Authorization: Bearer <key>`，如 OpenRouter 的 Anthropic 兼容接口）。不按服务地址推断 |
| `provider.systemUpdates` | 续接会话时系统提示词的变化怎样发送：`collapse`（默认）合进开头的系统提示词；`inline` 发在变化发生的位置，保留提示词缓存，但服务必须接受对话中间的 system 消息 |
| `provider.reasoningFormat` | 仅 `openai`。`reasoning` 的写法：`effort`（默认，`reasoning_effort`，`off` 不发送）、`thinking`（`thinking` 对象加 `reasoning_effort`）或 `reasoning-object`（`reasoning.effort`），以服务的文档为准 |
| `provider.maxTokensField` | 仅 `openai`。输出上限（`maxTokens` 与 `compaction.maxSummaryTokens`）写进请求体的字段：`max_tokens`（默认）或 `max_completion_tokens`（OpenAI 的 o 系列模型只接受后者） |
| `provider.fillMissingReasoning` | 仅 `openai`。`true` 时，只要此前有一个回答带 `reasoning_content`，其余回答发送时补一个空的，用于拒绝“只有部分回答带推理”的思考模式服务 |
| `provider.promptCacheKey` | 仅 `openai`。`true` 时把会话 ID 作为 `prompt_cache_key` 发送；拒绝未知字段的服务不能打开 |
| `provider.extraFields` | 加到每个请求体中的字段，TOML 的值按 JSON 发送；不能写的字段见表后 |
| `provider.headers` | 每个请求都发送的请求头，如网关的路由头；不能是携带 API key 的头（`openai` 的 `Authorization`，`anthropic` 由 `apiKeyHeader` 定）；`Content-Type` 总是 `application/json`，写了不生效 |
| `provider.idleTimeoutSecs` | 等待响应头或下一段流的最长时间，秒，至少 1，默认 120 |
| `provider.maxRetries` | 临时性错误的重试次数，默认 3 |
| `execution` | 命令在哪里执行：`local`（默认，本机）、`container`（见下文“容器执行”），或宿主经 `register_executor` 注册的名字；没有注册的名字以 2 报错 |
| `[[models]]` | 模型元数据，见下文“模型元数据” |
| `[[mcp]]` | 外部 MCP 服务器，见下文“MCP 服务器” |
| `[proxy]` | 程序自己的出网连接经过的代理，见下文“代理” |

`provider.extraFields` 不能写 zx-agent 自己设置的字段：

- 总是不能写的：`openai` 为 `model`、`messages`、`stream`、`stream_options`、`tools`、`max_tokens`、`max_completion_tokens`（打开 `promptCacheKey` 时还有 `prompt_cache_key`），`anthropic` 为 `model`、`messages`、`system`、`tools`、`max_tokens`、`stream`。
- 推理强度写入的（`openai` 按 `reasoningFormat`；`anthropic` 为 `thinking.type`、`thinking.display` 与 `output_config.effort`）：设了 `reasoning` 时不能写；没设时可以写，只在请求不带推理强度时发送（运行中经 `/reasoning` 或 ACP 设了强度的请求不发送，`off` 也算）。

`reasoning`、`maxTokens` 与 provider 中决定请求体写法的键（`systemUpdates`、`reasoningFormat`、`maxTokensField`、`fillMissingReasoning`、`promptCacheKey`、`extraFields`）随请求记入会话；服务地址、`headers` 与 API key 不记录。

### 模型元数据

`[[models]]` 每项写一个模型，没有内置的模型表。

| 键 | 语义 |
|---|---|
| `id` | 必填，模型 ID，不能重复 |
| `contextWindow` | 上下文窗口的 token 数，大于零；决定自动摘要最晚何时触发，见[上下文管理](#上下文管理) |
| `cost` | 每百万 token 的单价：`input`（不读也不写缓存的提示词 token）与 `output` 必填，`cacheRead`、`cacheWrite` 默认 0；都不小于零，币种自定但须一致。有单价时回复带 `usage.totalCost`，花费预算需要单价 |
| `input` | `["text"]`（默认）或 `["text", "image"]`；不含 `"image"` 时图片换成一句说明，见 [REFERENCE.md](REFERENCE.md#图片) |

### provider 示例：Anthropic

`api = "anthropic"` 经 [Messages API](https://platform.claude.com/docs/en/api/messages/create) 访问 Claude 模型：

```toml
model = "claude-opus-5-5"
reasoning = "high"

[provider]
api = "anthropic"                  # API key 默认取 ANTHROPIC_API_KEY
# 经网关时：
# baseUrl = "https://llm-gateway.example.com/anthropic"
```

- 请求带 `anthropic-version: 2026-10-21`，`headers` 中的同名头替换它。不设 `maxTokens` 时每次请求的输出上限为 64000 token（这个 API 要求给出上限）。
- `reasoning` 写成自适应思考（`thinking.type = "adaptive"`、`display = "summarized"`）加 `output_config.effort`，`minimal` 与 `low` 都写成 `low`；`off` 写成 `thinking.type = "disabled"`，不接受它的模型（如 Claude Opus 5.5）返回 400，这时去掉 `reasoning`。不设 `reasoning` 时请求不带思考设置；只接受 `budget_tokens` 的旧模型把 `thinking` 写进 `extraFields`。
- 思考块连同签名记入会话，只回传给产生它的 provider 名与模型。系统提示词、工具定义与对话末尾标为缓存断点（`cache_control`）。
- 思考块的签名绑定产生它时的对话开头；之后的请求开头不同时（如 `collapse` 下系统提示词变了），服务按 `thinking.block_binding.prefix_mismatch_behavior` 处理：`"error"` 以 400 拒绝，`"drop_block"` 丢掉这些思考块后照常回答，不设时由模型与账号决定。服务报告的改动（`input_transformations`）记入回答的 `inputTransformations`；provider 不改写请求。要让服务丢掉这些思考块，带上请求头并设这个字段（不设 `reasoning` 时 `thinking` 还要写 `type`）：

```toml
[provider]
api = "anthropic"
systemUpdates = "inline"           # 模型接受对话中间的 system 消息时，系统提示词的变化不改动开头
headers = { anthropic-beta = "thinking-binding-controls-2026-08-01" }
extraFields = { thinking = { block_binding = { prefix_mismatch_behavior = "drop_block" } } }
```

### provider 示例：DeepSeek

⚠ COMPLIANCE REVIEW: [DeepSeek：对话内容、命令输出与工具结果发往该服务的 API，属于远程访问与数据外发] Subject to Legal/Export Compliance approval。

DeepSeek（官方文档页面没有写明公司所在地；据公开信息为中国公司，未核实）的 API 兼容 OpenAI 格式（[官方文档](https://api-docs.deepseek.com/)），用默认的 `openai` provider：

```toml
model = "deepseek-flash"

[provider]
baseUrl = "https://api.deepseek.com"
apiKey = "${DEEPSEEK_API_KEY}"
# 关闭思考模式：
# extraFields = { thinking = { type = "disabled" } }
```

- 思考模式默认开启（实测不带 `thinking` 字段时与显式开启相同），`extraFields` 中的 `reasoning_effort` 调整强度。回答中的 `reasoning_content` 记入会话并回传（官方文档：带工具的请求必须回传，否则返回 400）；历史中混有不带推理内容的回答（如中途换过模型）时打开 `provider.fillMissingReasoning`：pi #3668 记录过这种历史经 OpenRouter 调用时返回 400 “The `reasoning_content` in the thinking mode must be passed back to the API.”，本项目没有实测。
- `deepseek-flash` 收图片（[Vision 指南](https://api-docs.deepseek.com/guides/vision)，实测通过），要发图片时在 `[[models]]` 写 `input = ["text", "image"]`；`deepseek-v4-pro` 不收（据[价格页](https://api-docs.deepseek.com/quick_start/pricing)）。

### provider 示例：OpenRouter

用 OpenRouter 的 OpenAI 兼容接口与默认的 `openai` provider：

```toml
model = "anthropic/claude-haiku-5.5"

[provider]
baseUrl = "https://openrouter.ai/api/v1"
apiKey = "${OPENROUTER_API_KEY}"

[[models]]
id = "anthropic/claude-haiku-5.5"
input = ["text", "image"]
cost = { input = 0.10, output = 0.50, cacheRead = 0.01, cacheWrite = 0.125 }   # 美元每百万 token
```

模型 ID、单价（`pricing`，含缓存的读写单价）与收哪些输入（`architecture.input_modalities`）由 `https://openrouter.ai/api/v1/models` 列出，查询不需要 key。`[[models]]` 不写缓存单价时按 0 计，花费偏低；提示词达到 10 万 token 时 OpenRouter 按更高一档计费，`[[models]]` 只有一档。

调 Claude 也可以用 `anthropic` provider 经 OpenRouter 的 Anthropic 兼容接口，它以 `Authorization: Bearer` 认证：

```toml
[provider]
api = "anthropic"
baseUrl = "https://openrouter.ai/api"
apiKey = "${OPENROUTER_API_KEY}"
apiKeyHeader = "authorization"
```

### 容器执行

`execution = "container"` 时 bash、read_file、edit_file、write_file 与搜索工具（grep、find、ls）在 Docker 容器中执行；行为与安全边界见 [SECURITY.md](SECURITY.md#容器执行)。`execution` 是别的值时 `[container]` 不起作用（写了 `image` 时仍会检查），启动时 stderr 一行 `[container]` 说明这一点。

| 键 | 语义 |
|---|---|
| `container.image` | 必填，须已在本地，不会自动拉取 |
| `container.user` | 命令的 `uid:gid`，默认为运行 zx-agent 的用户（以 root 运行时为 `65534:65534`）；不能是 root |
| `container.memory` | Docker 写法的内存上限，默认 `1g` |
| `container.pidsLimit` | 进程数上限，大于零，默认 256 |
| `container.network` | Docker 网络：`bridge`（默认）、`none`（无网络）或自建网络的名字；`host` 与 `container:<名字>` 报配置错误 |
| `container.workspace` | `readWrite`（默认）或 `readOnly`：命令能否修改工作目录 |
| `container.rootfs` | `readWrite`（默认）或 `readOnly`：命令能否修改容器的根文件系统；`readOnly` 时只有内存中的 `/tmp` 可写 |

### 代理

`[proxy]` 给出程序自己的出网连接经过的代理：模型请求、MCP 服务器、IM 平台的 API 与长连接（WebSocket），以及追踪导出。

```toml
[proxy]
http = "http://proxy.internal:3128"                              # http:// 与 ws:// 的目标
https = "http://user:${PROXY_PASSWORD}@proxy.internal:3128"     # https:// 与 wss:// 的目标
noProxy = ["localhost", "127.0.0.1", ".svc.cluster.local", "10.0.0.0/8"]
```

| 键 | 语义 |
|---|---|
| `proxy.http` | `http://` 与 `ws://` 目标经过的代理 |
| `proxy.https` | `https://` 与 `wss://` 目标经过的代理：代理用 `CONNECT` 建立隧道，TLS 在隧道里与目标直接握手 |
| `proxy.noProxy` | 直连的主机：主机名涵盖它自己与子域，IP 地址只涵盖自己，CIDR 网段涵盖其中的地址，`*` 涵盖所有主机；按目标地址的写法比较，不解析域名。一项里可以用逗号分隔多个，所以 `["${NO_PROXY}"]` 沿用环境变量的列表 |

- 代理地址写成 `http://[用户名:密码@]主机[:端口]`（默认端口 80），用户名与密码按 URL 的写法转义（`@` 写作 `%40`）；`https://`、`socks5://` 等其他代理以 2 报错。带用户名或密码的地址是凭据（见 [SECURITY.md](SECURITY.md#密钥)）：命令也要经代理时，不要让它引用命令所用的 `HTTPS_PROXY`，另用一个变量。
- 写了 `[proxy]` 就只用它，表里既没有 `http` 也没有 `https` 时所有连接直连。没写时，HTTP 请求读环境变量 `HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY` 与 `NO_PROXY`，IM 平台的长连接直连。agent 执行的命令不受 `[proxy]` 影响。

## agent

### 内置 agent

`run` 使用内置的 `unattended`，`chat`、`acp` 与 `zx-im` 使用内置的 `assistant`，全文在仓库的 `crates/zx-app/agents/`。主目录下的同名文件替换它们；其他名字的文件只在 `zx-im` 的 [`[[chats]]`](#imtoml) 为某个聊天选用时读取（名字只能用字母、数字、`-` 与 `_`），没有选择 agent 的命令行参数。Kubernetes 用的 agent 在 `deploy/kubernetes/agents/`。

| | `unattended` | `assistant` |
|---|---|---|
| 说明 | 没有人值守：只用工具收集证据，最后给出结果 | 和人对话，审批由人回答 |
| 工具 | `bash`、`read_file`、`read_skill` | `bash`、`read_file`、`edit_file`、`write_file`、`grep`、`find`、`ls`、`read_skill`、`read_output` |
| 权限 | 没有 `[permissions]`：没有人回答审批时，bash 命令除内置的拒绝规则外都直接执行 | bash、`edit_file`、`write_file` 要审批；`grep`、`head`、`tail`、`wc`、`jq` 开头的命令直接执行（`allowExcept = ["secret"]`） |
| 上限 | 30 次模型请求、900 秒 | 不限 |
| 截断后续写（`continueOnLength`） | 1 次 | 不续写 |
| 项目 `AGENTS.md`（`context.discover`） | 不加载 | 加载 |
| 自动摘要（`compaction.triggerTokens`） | 关闭 | 上下文超过 40 万 token，或超过模型窗口的 70% 时 |

`read_skill` 只在登记了 skill 时提供；`read_output` 见下文“工具结果落盘”。

### 文件格式

文件最多 64 KiB：第一行 `+++` 到下一行 `+++` 之间是 TOML front matter，之后是说明（系统提示词的开头）。格式错误或有未知的键时以退出码 2 报错。完整示例在仓库的 `examples/agents/`。

```markdown
+++
extends = "assistant"
tools = ["read_file", "read_skill"]

[permissions]
deny = ["bash"]

[limits]
maxModelRequests = 12

[[skills]]
name = "rust-review"
description = "Review Rust ownership, async cancellation, errors and test coverage."
path = "skills/rust-review/SKILL.md"
+++
You review code without changing files.
```

| 键 | 语义 |
|---|---|
| `extends` | `unattended` 或 `assistant`，只能是内置 agent。省略时从空的基线开始：没有工具、权限、上限、上下文、skills、自动摘要与说明，此时必须写说明 |
| `tools` | 替换启用列表：`bash`、`read_file`、`edit_file`、`write_file`、`grep`、`find`、`ls`、`read_skill`、`read_output`；`[]` 禁用全部 |
| `continueOnLength` | 输出达到 token 上限后自动续写的次数，每次续写占一次模型请求 |
| `[permissions]` | 见下文“权限” |
| `limits.maxModelRequests` | 每轮模型请求数，失败的尝试也计入；`"unlimited"` 不限，`0` 不请求模型 |
| `limits.timeoutSecs` | 每轮总时间上限，`0` 关闭 |
| `limits.tokenBudget` | 每轮输入加输出 token 上限，以服务返回的用量为准，摘要请求、失败的尝试与缓存命中的输入也计入；`0` 关闭 |
| `limits.costBudget` | 每轮花费上限，按 `[[models]]` 的单价计算；摘要请求与失败的尝试计入，工具报告的花费不计入；`0` 关闭。模型没有单价时以 2 拒绝启动；运行中换到没有单价的模型时，请求在发送前失败 |
| `context.discover` | 是否自动发现项目 `AGENTS.md`，见下文“项目上下文” |
| `context.files` | 显式上下文文件 |
| `[[skills]]` | 登记 `name`、`description`、`path`；正文由 `read_skill` 按需读取，所以 `tools` 里须有 `read_skill`，否则以 2 报错 |
| `compaction.*` | 见下文“上下文管理” |

两种预算都在每次请求之前检查，最后一次请求可能超出。`context.files` 与 `skills.path` 相对 agent 文件所在目录解析。

合并规则：文件写了的键整个替换继承的值，列表也是；表（`permissions`、`limits`、`context`、`compaction`）逐键合并，`permissions.allowOptions` 按程序替换。说明不为空时替换继承的说明。命令行的 `--tools` 与预算参数再覆盖文件。agent 不改变子命令的交互方式：`run` 始终无人值守，chat 始终在终端审批（`approveAll` 除外）。

## 权限

条目是工具名（内置工具，或 MCP 工具 `<服务器名>__<工具名>`），或 `bash(<文本>)`。

```toml
[permissions]
ask = ["bash", "edit_file", "write_file"]
allow = ["bash(kubectl get)", "bash(grep)", "prom__query"]
allowExcept = ["secret"]
deny = ["bash(rm -rf)", "write_file"]

[permissions.allowOptions.kubectl]
long = ["namespace", "output"]
shortWithValue = ["n", "o"]
shortFlags = ["A"]
```

| 键 | 语义 |
|---|---|
| `ask` | 要审批的工具名，不能写 `bash(...)`。run 没有人审批而拒绝，chat 在终端询问，zx-im 发审批卡片，acp 交给客户端。有人审批时（后三者），bash 不写在这里也要审批 |
| `allow` | `bash(<前缀>)`：以该前缀开头的命令不经审批直接执行，只在 bash 需要审批时起作用，匹配规则见 [SECURITY.md](SECURITY.md#自动放行)。MCP 工具名：该工具直接执行（MCP 工具默认都要审批）。写内置工具名，或同一工具同时在 `ask` 与 `allow` 中，报错 |
| `allowExcept` | 命令中出现其中的字词（不分大小写）时，`allow` 放行的命令仍要审批 |
| `allowOptions.<程序>` | 该程序的命令不经审批时可以带的选项：`long`（不带 `--` 的长选项名）、`shortWithValue`（带值的单字母选项，如 `-oyaml`）、`shortFlags`（不带值、须单独出现，如 `-A`）。其他选项一律审批，没有列出的程序不限选项。程序写成一个小写的词，须是 `allow` 中某条 `bash(...)` 的第一个词，并且没有别的条目以路径或经 `sudo` 等程序运行它（选项限制不了那样的命令），否则以 2 报错 |
| `deny` | 工具名：拒绝该工具，批准也不能覆盖。`bash(<文本>)`：拒绝任何位置含该文本的命令，不分大小写。内置的拒绝规则始终保留 |
| `approveAll` | `true` 时不询问任何审批，拒绝规则仍然生效。只能与隔离命令的执行环境一起使用（内置的只有 `execution = "container"`），`ask` 须为空（扩展 `assistant` 时写 `ask = []`） |

没有命令白名单：只允许一部分命令时，写 `ask = ["bash"]` 加上 `allow`，其余命令要审批，在 run 中被拒绝。条目无效（工具名不认识、为空、`bash()` 中没有文本或缺右括号）时以 2 报错。

## MCP 服务器

只支持 Streamable HTTP，本项目只做客户端。

```toml
[[mcp]]
name = "prom"
url = "https://prom-mcp.monitoring.svc/mcp"
token = "${PROM_MCP_TOKEN}"
headers = { X-Scope-OrgID = "team-a", X-Api-Key = "${PROM_MCP_KEY}" }
tools = ["query", "query_range"]
trustReadOnly = true
```

| 键 | 语义 |
|---|---|
| `name` | 服务器名，小写 ASCII 字母、数字与 `-`，不能重复。模型看到的工具名是 `<name>__<工具名>`（其他字符换成 `_`，全名至多 64 个字符） |
| `url` | `http://` 或 `https://` 端点；引用了变量时是凭据 |
| `token` | 可选，以 `Authorization: Bearer` 发送，通常写成 `"${变量名}"`；是凭据 |
| `headers` | 可选，每个请求另带的请求头；引用了变量的值是凭据，直接写的值不是。头名不能重复，不能是传输自己用的 `Accept`、`Content-Type`、`Mcp-Session-Id`、`MCP-Protocol-Version`、`Last-Event-ID`；写了 `token` 时不能再设 `Authorization` |
| `tools` | 交给模型的工具，至少一个，其余不暴露；服务器缺少其中的工具时启动失败 |
| `trustReadOnly` | 可选，默认 `false`。为 `true` 时信任服务器的 `readOnlyHint`：标为只读的工具不经审批直接执行（agent 的 `permissions.ask` 与 `deny` 仍然有效），中断时也不按“可能已改动”报告。只对自己掌控的服务器打开 |
| `timeoutSecs` | 可选，大于零：一次调用多久没有应答也没有进度通知就超时，默认同 `toolTimeoutSecs`；每条进度通知重新计时 |

- 列出的工具中，agent 的 `permissions.allow` 列出的与 `trustReadOnly` 认作只读的直接执行，其余每次都要审批（run 中因此拒绝）。
- 每个进程启动时连接一次并列出工具，服务器之后更新了工具，重启后才生效。连不上或缺少列出的工具时以 2 报错。成功时 stderr 每个服务器一行 `[mcp] <名字>: <工具>; protocol <版本>; <地址去掉路径的部分>`（只读的工具名后带 ` (read-only)`），经 `http://` 发送凭据时另加 `; credentials are sent unencrypted`。
- 服务器在运行中停机或重启后不必重启 zx-agent 或 zx-im：停机期间的调用失败，错误作为工具结果交给模型；会话失效（404）时自动重新握手并重发。
- 结果中的文本原样交给模型，最多 2000 行或 50 KiB；图片按模型 API 的上限适配后随结果交给模型，适配不了的图片、音频与二进制资源只写一行说明；进度通知作为工具进度显示。

## 项目上下文

开启 `context.discover` 时，从最近的 Git 根目录到工具 cwd 依次加载各层 `AGENTS.md`（没有 Git 根目录时只检查 cwd），只认这个文件名。自动发现的文件解析符号链接后必须位于 Git 根目录（或 cwd）内，否则在请求模型前以 2 报错。每个文件最多 64 KiB，总量最多 256 KiB，超限报错，不截断。`context.files` 列出的文件排在自动发现的之后，路径相对 agent 文件所在目录，不限于 Git 根目录内，与自动发现的一起受上述上限约束。

## skills

- 来源：只有 agent 的 `[[skills]]`，不扫描全局目录，不解析 SKILL.md 的 frontmatter，不执行其中的脚本。
- 读取：每个 skill 的名称、简介与正文文件的路径进入系统提示词；正文只在模型调用 `read_skill` 时读取，与其他工具结果一样经过策略、脱敏与审计。命令行的 `--tools` 为一次运行去掉 `read_skill` 时，这次运行没有 skill。
- 上限：最多登记 64 个；`name` 为 1–64 个小写字母、数字或连字符，不能重复；`description` 为 1–1024 字节；正文至多 64 KiB，分页读取，一页连同脚注至多 50 KiB。

## 上下文管理

自动摘要由 `compaction.triggerTokens` 开启；手动 `/compact` 不需要它。每次请求前估算上下文的 token 数，超过触发点就先摘要。触发点是 `triggerTokens` 与模型窗口的 70% 中较小的一个：窗口是 `[[models]]` 给会话当时所用模型的 `contextWindow`，没写按 128000 算。窗口小到触发点不高于 `keepRecentBytes / 4` 时不提前摘要，只在模型以上下文过长拒绝请求之后摘要。一次提问之内的工具调用超过触发点时同样摘要：较早的调用与结果进入摘要，这条提问原样保留在摘要之前；此时还没有足够旧的内容时先照常请求，之后每次请求前再看。

| 键 | 语义 |
|---|---|
| `compaction.triggerTokens` | 上下文超过多少 token 时自动摘要，0 关闭；非零须高于 `keepRecentBytes / 4` |
| `compaction.keepRecentBytes` | 保留的近期消息字节数，大于零，默认 65536；最新输入与全部 system 总是完整保留 |
| `compaction.maxSummaryTokens` | 摘要输出 token 上限，1–32768，默认 8192；推理计入输出的模型（如 deepseek-flash）先推理再写摘要，上限太小时摘要被截断。调高时，窗口小于 128000 的模型可能装不下摘要请求，也可能要调高 `timeoutSecs` |
| `compaction.timeoutSecs` | 摘要的总超时，秒，至少 1，默认 300 |

- 一次摘要占一次模型请求预算；配置了花费预算时，摘要前同样校验模型单价。
- 自动摘要失败时上下文保持原样，运行照常发出请求。摘要得到了回答却不可用（如不是合法的 JSON，或用完了输出上限）时，本会话暂停自动摘要，等上下文再增长一个摘要间隔后再试，最晚在它占到窗口的 75% 时；手动 `/compact` 成功或切换模型时恢复。请求出错、断流或超时不暂停。暂停期间模型以上下文过长拒绝请求时，仍摘要一次再继续。
- 开启自动摘要时，模型以上下文过长拒绝请求后，运行先摘要一次再继续（不占 `provider.maxRetries`）；没开时运行失败。摘要读取边界之前的上下文，上一份摘要代替它替换的记录；这部分超过 8 MiB 时无法摘要，需要 `/new`。
- 换到窗口更小的模型之前先 `/compact`：摘要由换后的模型做，原来的上下文它可能装不下。

## 工具结果落盘

agent 启用 `read_output` 时，超过阈值的工具结果在脱敏之后写入文件，会话与模型收到它的开头与末尾（各约占阈值的一半，所以命令的报错与退出码不会被略去），中间的说明给出输出 ID、偏移与略去的字节数，略去的部分由模型用 `read_output` 分页读取；不启用时结果保持内联。`read_file`、`read_skill` 与 `read_output` 自己分页，它们的结果不落盘。写入失败或 3 秒内没完成时结果保持内联。

| 键 | 语义 |
|---|---|
| `toolOutput.thresholdBytes` | 超过此大小的结果落盘；0 保持内联，否则为 256–`maxFileBytes`，默认 8192 |
| `toolOutput.maxFileBytes` | 单个文件上限，1–1048576，默认 1 MiB |
| `toolOutput.directory` | 结果目录，相对主目录，默认 `outputs`。不知道主目录时须写绝对路径，容器执行时不能在工作目录下或途经它，否则以 2 报错 |
| `toolOutput.maxAgeDays` | 结果文件保留的天数，按最后修改时间计；每个会话第一次落盘前删除更旧的结果文件。0 不删除，默认 7 |

Unix 上新目录与文件的权限为 0700 与 0600。

## im.toml

`zx-im --config <im.toml>` 读取的 IM 服务配置。行为见 [REFERENCE.md](REFERENCE.md#im-服务)，接入步骤见 [IM_SETUP.md](IM_SETUP.md)。

- 文件：与 `config.toml` 一样是最多 64 KiB 的普通 UTF-8 文件，未知的键视为错误，占位符的写法相同。
- 必须写的：`[access]`（含 `chats`）、`[sessions]` 与至少一个平台的段。
- 平台的段：服务自己的段（`[access]`、`[limits]`、`[sessions]`、`[worktrees]`、`[replies]`、`[cardLabels]`、`[[schedules]]`、`[[chats]]`、`[[peers]]`）以外，每个段配置以段名注册的平台。内置的有 `slack` 与 `feishu`（在默认开启的 cargo feature `feishu` 后），宿主自己的程序可以加别的（见 [LIBRARY.md](LIBRARY.md#im-平台)）；没有注册的段名以 2 报错。

```toml
[slack]
# appToken = "${SLACK_APP_TOKEN}"     # 凭据，注释中的值为默认值；也可以直接写 token
# botToken = "${SLACK_BOT_TOKEN}"
# apiBase = "https://slack.com/api"   # 经代理或测试服务器时改

# 飞书；两个平台可以同时配置。名单中写作 feishu:oc_…（群或私聊）与 feishu:ou_…（用户）
# [feishu]
# appId = "${FEISHU_APP_ID}"          # App ID 不是机密，不算凭据
# appSecret = "${FEISHU_APP_SECRET}"
# apiBase = "https://open.feishu.cn"
# tokenUrl = "https://accounts.feishu.cn/oauth/v3/token"

[access]
chats = ["slack:C0123456789"]   # 只在这些频道或私聊中回答，其他地方只回一句“未授权”
approvers = ["slack:U0123456789"]       # 只有这些用户能批准或拒绝；默认为空，审批只能超时

[limits]
maxRunning = 4               # 同时运行的会话数，默认 4，其余排队
maxConversations = 128       # 同时服务的会话数：运行的、排队的与空闲而会话尚未释放的，默认 128
maxPendingMessages = 32      # 每个会话已取入但尚未处理的消息数，默认 32
maxPendingBytes = 262144     # 上述消息的 UTF-8 文本总字节数与单条入站消息上限，默认 256 KiB
maxPeerTurns = 6             # 没有人说话时，一个线程里连续接下多少条同伴的消息，默认 6
idleSecs = 1800              # 会话空闲多少秒后释放（关闭会话文件），默认 1800
longAnswerChars = 8000       # 比这更长的回答作为 Markdown 文件 answer.md 发出，默认 8000 字符
# dailyTokens = 2000000      # 整个服务每天（UTC）的输入加输出 token，默认不限
# dailyCost = 5.0            # 整个服务每天的花费，按 [[models]] 的单价，默认不限

[sessions]
dir = "/data/sessions"       # 会话文件在 <dir>/--<工作目录>--/ 下；<dir>/.running 与 <dir>/.backlog 是服务自己的记录
# postgresUrl = "${ZX_IM_POSTGRES_URL}"   # 改存 Postgres：连接串，与 dir 二选一

# 可选：每个对话在自己的 git worktree 里工作，同时改一个仓库时互不影响
[worktrees]
dir = "/data/worktrees"      # 一个 zx-im、一个仓库单独用一个目录
maxAgeDays = 3               # 对话这么多天没有人说话就删掉它的 worktree，默认 3；0 从不删

# 可选：定时开始对话，可以写多个（行为见 REFERENCE.md 的“主动发起”）
[[schedules]]
name = "hourly"                    # 不能重复；对话的来源记为 schedule:hourly
chat = "slack:C0123456789"         # 须在 access.chats 里
everySecs = 3600                   # 至少 60；第一次在启动后一个间隔
prompt = "检查集群：未就绪的 Pod 与最近一小时的 Warning 事件，有问题再展开。"
# title = "定时巡检"                 # 开出线程的那条消息，默认为 name

# 可选：某个聊天用自己的 agent、审批人或每天的上限，可以写多个
[[chats]]
chat = "slack:C0987654321"         # 须在 access.chats 里，不能重复
agent = "prod-readonly"            # 主目录的 agents/prod-readonly.md；不写时用 assistant
approvers = ["slack:U0123456789"]  # 替换 access.approvers，只能是这个聊天所在平台的用户
# dailyCost = 1.0                  # 这个聊天每天的花费，在 [limits] 的上限之内另算

# 可选：可以与本 agent 互相 @ 的其他 agent（同伴），可以写多个
[[peers]]
user = "slack:U0222222222"         # 它的应用的用户 ID，不能重复
name = "reviewer"                  # 模型对它的称呼，不能重复
description = "审代码，只读：告诉它分支名和要重点看什么。"   # 它负责什么，写给模型看

# 可选：替换默认的英文文案，全部字段与中文译文见仓库的 deploy/kubernetes/im/im.example.toml
[replies]
working = "处理中…"
[cardLabels]
allowed = "已批准"
```

- 平台段里的地址（`apiBase`，`[feishu]` 还有 `tokenUrl`）须是 `http://` 或 `https://` 的 URL，`apiBase` 不带查询串与片段，否则以 2 报错并写明段与键（不写地址本身）。
- `[limits]` 中的各个 `max*` 与 `longAnswerChars` 须为正整数；`dailyTokens` 须为正整数，`dailyCost` 须为正数。写了 `dailyCost`（`[limits]` 或任一 `[[chats]]`）时，模型要在 `config.toml` 的 `[[models]]` 中有单价，否则以 2 报错。
- `[sessions]` 写 `dir` 与 `postgresUrl` 之一。`dir` 是本机磁盘或持久卷上的目录，供一个进程使用。`postgresUrl` 是 Postgres（12 或更新）的连接串（凭据），如 `postgres://zx:<密码>@db.example.com:5432/zx?sslmode=require`：账号要能在库的默认 schema 中建表与函数（如库的所有者）；`sslmode` 只有 `disable`、`prefer`（默认）与 `require`，用 TLS 时按系统的根证书校验证书与主机名，跨网络连接写 `require`；连不上库或表的版本不是这个程序的时以 2 结束。存在 Postgres 时可以用同一个 `im.toml` 运行几个副本（见 [REFERENCE.md](REFERENCE.md#崩溃重启与多副本)）。Postgres 在默认开启的 cargo feature `postgres` 后。
- `[worktrees]` 要求本机有 git（仓库里 `deploy/kubernetes/Dockerfile` 的镜像没有装）、`--cwd` 在仓库当前检出的提交里，并且命令在本机执行（`execution = "local"`），否则以 2 结束。`dir` 缺少时创建，Unix 上只有本用户能读。换掉 `dir` 或去掉这一段之后，之前的对话仍在原来的 worktree 里工作，那里的不再到期删除；worktree 已经删掉的对话回复打不开，发 `/new` 后换到新的地方。行为见 [REFERENCE.md](REFERENCE.md#各对话的-worktree)。
- `[[chats]]` 让一个进程服务的聊天各有自己的角色，例如生产群用只读的 agent、只让值班的人审批。每项至少写 `agent`、`approvers`、`dailyTokens`、`dailyCost` 之一；工具、权限、上限与说明都随 agent 文件。每个 agent 启动时各装配一次、试开一个会话，有误时以 2 结束；MCP 连接、`[sessions]` 与 `[limits]` 由所有聊天共用。聊天换了 agent 后，已有的对话在原会话里继续，按新 agent 的设置。
- `[[peers]]` 写对方，不写自己；对方也要把本 agent 写进它的名单。三个键都必填，不能为空。所在平台要能与其他机器人往来，否则以 2 结束：内置的平台里目前只有 Slack 可以。接入步骤见 [IM_SETUP.md](IM_SETUP.md#两个-agent-协作)，行为见 [REFERENCE.md](REFERENCE.md#agent-之间)。
- 改了 `[access]` 不必重启，发 SIGHUP 让 `zx-im` 重读；其他段的改动重启后生效，规则见 [REFERENCE.md](REFERENCE.md#名单与重读)。

---

CONFIGURATION.md · v0.71 · 2027年1月
