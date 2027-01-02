# 参考手册

`zx-agent` 各子命令与 `zx-im` 的参数、行为、语义与输出格式。配置键见 [CONFIGURATION.md](CONFIGURATION.md)，安全边界见 [SECURITY.md](SECURITY.md)，作为库使用见 [LIBRARY.md](LIBRARY.md)。

## 命令行参数

`run`、`chat`、`acp` 与 `zx-im` 都有 `--model`、`--cwd`、`--tools` 与四个预算参数；`sessions` 只有 `--cwd`，`zx-im` 另有必填的 `--config`。其余参数只适用于标出的子命令。默认值为“agent”的取自所用的 agent（见[内置 agent](CONFIGURATION.md#内置-agent)），显式传入时覆盖。上限与预算作用于每一次运行，chat、acp 与 zx-im 中即每次提问。

| 参数 | 默认值 | 说明 |
|---|---|---|
| `--model` | `ZX_MODEL`，再取 `config.toml` 的 `model` | 模型 ID；都没有时以退出码 2 结束 |
| `--tools` | agent | 逗号分隔，替换工具集合 |
| `--cwd` | 当前目录 | 新会话的工作目录，也是 `sessions` 与 `--resume` 所看的目录。续接的会话在它开始时的目录工作：续接时给出另一个目录，或原目录已不存在，都以 2 结束。`acp` 中会话的目录由客户端给出，`--cwd` 只用于 `session/list` 没带 `cwd` 时 |
| `--max-model-requests` | agent | 模型请求次数上限，失败的尝试也计入；0 时不请求模型 |
| `--timeout-secs` | agent | 时间上限（秒），0 不限 |
| `--token-budget` | agent | 输入加输出 token 上限，0 不限 |
| `--cost-budget` | agent | 花费上限，需要模型的单价，0 不限 |
| `<提示词>` | 无 | 仅 `run`：任务描述，`-` 从 stdin 读取。以 `@` 开头的参数附一张图片（如 `@shot.png`，PNG、JPEG、GIF 或 WebP，至多 10 MiB，相对路径按启动时的目录），有图片时可以不给描述；`--continue` 不收 `@` 参数。图片用不了、给了多于一个描述或什么都没给时以 2 结束 |
| `--fail-on-denied` | 关闭 | 仅 `run`：有工具调用被拒时以 9 代替 0 |
| `--dangerously-skip-approvals` | 关闭 | `run`、`chat`、`acp` 与 `zx-im`：不询问任何审批，拒绝规则照旧，也不要求隔离执行环境。启动时在 stderr 打印 `[danger]`；以 root 运行且执行环境不隔离时以 2 结束。只在沙箱中使用，见 [SECURITY.md](SECURITY.md#跳过审批) |
| `--session` | `run`：只在内存；`chat`：会话目录中的新文件 | 仅 `run` 与 `chat`：会话文件，不存在则创建，存在则继续 |
| `--no-session` | 关闭 | 仅 `chat` 与 `acp`：不写会话文件；`chat` 中不能与 `--session`、`--resume` 同用 |
| `--resume [ID 前缀]` | 关闭 | 仅 `chat`，不能与 `--session` 同用 |
| `--continue` | 关闭 | 仅 `run`，须给出已存在的 `--session`，不能再给提示词：不加新输入，让模型接着回答（如崩溃之后）。会话以失败或被取消的回答结尾时先省略它；以完成的回答结尾且没有排队的消息时以 1 结束、不发请求 |
| `--output` | `text` | 仅 `run` 与 `chat`。`text`：进度与诊断在 stderr，最终回答在 stdout，`run` 没有得到回答时 stdout 为空；`jsonl`：每个事件一行 JSON，输出到 stdout；`jsonl-deltas`：同 `jsonl`，另有流式的 `message_update` |
| `--color` | `auto` | 仅 `chat`：`auto` 在交互终端上着色（设了 `NO_COLOR` 或 `TERM=dumb` 时不着色），`always`、`never` |

## run 退出码

| 退出码 | 含义 |
|---|---|
| 0 | 完成：模型给出了最终回答 |
| 1 | 失败，如模型请求出错且重试无效（见[模型请求失败](#模型请求失败)）、会话文件写入失败 |
| 2 | 参数或配置错误 |
| 3 | 达到 `--max-model-requests`：模型还要请求，次数已用完 |
| 4 | 达到 `--timeout-secs` |
| 5 | 被 SIGINT 或 SIGTERM 中止；任务开始之前（连接 MCP、建会话）收到信号，或收尾（如导出追踪）期间再收到时，进程立即被该信号结束，没有退出码 |
| 6 | 截断：最终回答达到输出 token 上限，自动续写（agent 的 `continueOnLength`）用完后仍未完成；续写所需的请求超出预算时按那项预算的退出码结束。已生成的部分照常输出 |
| 7 | 达到 `--token-budget`：用量已达预算，模型还要继续 |
| 8 | 达到 `--cost-budget`：花费已达预算，模型还要继续 |
| 9 | 只在给出 `--fail-on-denied` 时：有最终回答，但至少一次工具调用被策略或审批拒绝。不加这个参数时仍是 0，被拒的次数在报告的 `deniedCalls` 里 |

## chat

- 直接输入问题开始下一轮。任务运行期间输入的文本作为插话，在下一次模型请求前进入上下文；任务结束时没被读到的插话作为下一轮提问；任务被取消（Ctrl+C、`/new`、`/quit`）时丢弃，并说明丢弃了哪些。一行是一条消息。在终端粘贴多行时逐行处理：第一行开始任务，其余各行是插话，以 `/` 开头的仍是命令，有审批在等时则是对它的回答。管道输入的每一行等前一行的任务结束。一条消息至多 1 MiB，超限或无效 UTF-8 的行丢弃并提示。逐行读取，没有行编辑。
- stdout 只有模型的回答，其余在 stderr：每个工具调用一行 `[tool] bash: <命令> -> ok 12ms` 及结果的前 3 行（`edit_file` 与覆盖文本文件的 `write_file` 显示补丁的前 20 行），每轮一行 `[turn] 3 request(s) · 30 in · 15 out · 4.4s`。
- 会话：不给 `--session` 时存为主目录下的 `sessions/--<工作目录>--/<UTC 时间>_<会话 ID>.jsonl`（目录名是工作目录去掉开头的 `/`、其余 `/` 换成 `-`），Unix 上新建的目录为 0700、文件为 0600。`--resume` 续接最近的会话，跳过读不出的并说明有几个，一个都没有时新建并提示，`--resume <ID 前缀>` 找不到或不唯一时以 2 结束；没说过话的会话不算，也不列出。`zx-agent sessions` 每行一个会话：ID 前 8 个字符、最近活动时间、消息数、会话名称（没有名称时为第一条提示词的首行）。

| 输入 | 行为 |
|---|---|
| `/help` | 查看命令 |
| `/model`、`/model <id>` | 查看模型，或空闲时切换同一 provider 的模型，保留历史 |
| `/reasoning`、`/reasoning <级别>` | 查看或空闲时修改推理强度（`off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`；`default` 交给服务端） |
| `/new` | 开新会话，清空历史和授权，重新加载 agent 与项目说明；运行中先取消任务。旧会话文件保留 |
| `/compact` | 请模型压缩旧上下文，原始记录保留；没有可压缩的部分时不发请求 |
| `/continue` | 不加新输入，让模型接着回答，规则同 `run --continue` |
| `/status` | 模型、agent、会话文件、工作目录，以及本会话累计的轮数、请求数与 token 用量 |
| `/quit` | 取消当前任务并退出 |
| Ctrl+C | 取消当前任务或审批，保留会话；空闲时 2 秒内连按两次退出 |
| EOF（Ctrl+D）、SIGTERM | EOF 结束会话，管道中的任务先完成，任务等审批时则取消任务（退出码 0）；SIGTERM 取消并退出 |

需要审批的调用显示工具名、参数（长文本至多显示 60 行）与要审批的原因，等待选择：

```text
[approval] bash: ls -la
  the agent requires tool approval; not auto-approved: "ls -la" starts with none of the auto-approved commands
  1/y allow once · 2 allow identical calls in this conversation · 3/n deny
[approval] choose 1, 2 or 3:
```

1 只允许这一次；2 本会话允许工具名与参数完全相同的调用；3 拒绝，任务继续，此后在终端输入的话作为插话交给模型。其他输入不授权，再问一次；超时（`approvalTimeoutSecs`）不执行。自动放行的命令不询问，规则见 [SECURITY.md](SECURITY.md#自动放行)。

退出码：`/quit`、EOF 与空闲时连按两次 Ctrl+C 为 0，参数或配置错误、读取终端失败为 2，SIGTERM 为 5。单轮的模型或预算错误报告后继续对话。会话记录写不进去时报告原因、以 1 结束，不再发请求：此后的对话不会留下记录。原因排除后，用 `--resume` 或同一个 `--session` 接着对话。

## ACP

经 stdin 与 stdout 收发 ACP v1 的 JSON-RPC 消息，诊断在 stderr。客户端给的 `mcpServers` 被忽略，MCP 服务器只来自 `config.toml`。

- 会话：每个会话一个文件，放在 chat 为该工作目录使用的会话目录中（`--no-session` 时只在内存）。
  - `session/new`：`cwd` 由客户端给出，会话此后一直在这个目录工作。
  - `session/load` 续接并回放整段对话（含摘要替换掉的部分与图片），`session/resume` 续接但不回放；两者只认在所给 `cwd` 开始的会话。
  - `session/list` 列出说过话的会话，标题为会话名称或第一条提问。
  - `session/close` 取消进行中的回合，把会话移出内存并释放文件，文件保留；客户端不发它时，会话留到进程退出。
  - `session/fork` 未实现。
- 能力：`initialize` 声明 `promptCapabilities.image` 与 `sessionCapabilities.close`；保存会话文件时另声明 `loadSession` 与 `sessionCapabilities` 的 `list`、`resume`。
- 命令：以 `available_commands_update` 声明 `/name` 与 `/compact`。`/name <名称>` 给会话起名，不发给模型，以 `session_info_update` 通知新标题；`/compact` 摘要较早的对话，自成一个回合，可以用 `session/cancel` 取消，进度以 `compaction_update` 通知（客户端声明了 `session.compaction` 时）。没给名称、`/compact` 带了输入或图片时以 `-32602` 应答。其他文本是普通提问。
- 回合：`session/prompt` 结束时应答 `stopReason`：完成为 `end_turn`，截断与 token、成本预算用尽为 `max_tokens`，请求次数用尽为 `max_turn_requests`，取消为 `cancelled`；出错或超时以 JSON-RPC 错误应答。提问取文本与图片，`resource_link` 以一行 `[resource <URI> (<名称>)]` 交给模型，音频与内嵌资源略去；图片适配不了、提问既没有文本也没有图片时以 `-32602` 应答，不记入会话。
- 配置项：建会话、载入与续接的应答带两个单选的 `configOptions`：`model`（`[[models]]` 列出的与会话正在用的模型）与 `reasoning`（`default` 与 `off` 到 `max`）。`session/set_config_option` 在空闲时修改，与 chat 的 `/model`、`/reasoning` 相同；回合进行中或值无效时以 `-32602` 应答。
- 更新：回答与推理流式发送；工具调用发 `tool_call` 及其状态，`read_file`、`edit_file`、`write_file` 带文件的位置，`edit_file` 与 `write_file` 附 diff；内置工具的输出与失败结果放进代码块，运行中的进度显示在调用里。重试、上下文过长与钩子失败以 `notice` 告知（客户端没有声明 `session.notices` 时只写进 stderr）。审批经 `session/request_permission`（允许一次、本会话允许相同调用、拒绝），内容是要审批的原因与完整的调用（标题只有调用的开头，长文本至多显示 60 行），等待时间同 chat。
- 用量：会话的模型在 `[[models]]` 有 `contextWindow` 时，以 `usage_update` 报告上下文的 token 数与窗口大小；不带花费，因为协议要求写明币种，而单价不记币种。
- 退出：客户端关闭 stdin，或收到 SIGINT 或 SIGTERM 时，先取消进行中的回合，等它们把已有的内容写进会话再退出，这时回合的应答不保证送达。退出码都是 0；开始服务之前（连接 MCP、建 agent）收到信号，或等待期间再收到时，进程立即被它结束。

## IM 服务

IM 服务是程序 `zx-im`。接入一个平台的步骤见 [IM_SETUP.md](IM_SETUP.md)，`im.toml` 见 [CONFIGURATION.md](CONFIGURATION.md#imtoml)。

### 对话

- 私聊整段是一个会话。频道（飞书为群）里 @ 机器人，回答在这条消息的线程里，线程是一个会话。没 @ 机器人的频道消息与机器人没参与过的线程不理会。
- 它参与过的线程里，没 @ 任何人的话也会读（Slack 要 `message.channels` 等事件），包括对常驻任务报告的回复，由模型决定回不回，每句都要请求一次模型。它动手之前不显示任何东西：要用工具时才出现状态卡片，不用工具的直接回答，不必回的（如“谢谢”、大家之间的话）没有任何动静。还没动手就失败的只记一条 `failed`。它正在做事时，这样的话作为插话进入运行。@ 了别人的话只记进会话。
- 第一次为对话建会话前，先读入之前最近的至多 50 条消息（其他机器人的也读，本机器人的不读）：在别人发起的线程里被 @ 时读线程；在频道里直接 @ 时读频道里上次 @ 它之后的消息，不读线程里的回复，“上次 @”以平台上的消息为准，所以重启不影响。读不到时（如缺权限）照常回答，记一条 `failed`。⚠ COMPLIANCE REVIEW: [飞书：读取群内全部消息与历史消息] Subject to Legal/Export Compliance approval。
- 群聊中交给模型的每条消息前加发言人的名字（Slack 要 `users:read`；飞书没有名字与回执，模型看到的是按应用区分的 open_id）。机器人回答的消息，其发送者的平台用户 ID 作为这条输入的 actor 记入会话，交给策略、钩子与工具；触发的是 `trigger:<来源>`。线程里其他机器人的消息（如告警）只记进会话、不回答，同伴 @ 它的除外（见[agent 之间](#agent-之间)）；正文为空时取附件的文字，不读 `blocks`。
- 单独发送 `/new` 立即开新会话，之前的保留，此后接上的也是新会话。

### 运行中

- @ 它的与私聊的消息一收到就加上 👀（Slack 要 `reactions:write`；飞书没有），不等读名字、图片与历史，也不等会话打开。
- 随后发一张状态卡片（`replies.working`，“处理中”）。在 Slack 里它列出走过的每一步，至多每 3 秒更新一次：标题是模型说的“要做什么”，没说时是第一个调用，展开后看得到各个调用。卡片上的“停止”按钮与 `/cancel` 一样，聊天里的人都能点；只停这张卡片所说的工作，过时的点击不起作用。飞书只显示标题，没有各步与按钮。
- 回答总是另发一条，因为平台不为改动一条消息提醒人。随后收起卡片：没有用过工具的删除，其余的改成 `replies.finished`（没有给出回答时是 `replies.unfinished`）与用时，各步仍可展开；取消与停机直接写在卡片上，改不了时另发一条。模型答完后又因插话接着请求时，先发这个回答，再为接下来的工作发一张新卡片，所以一次运行可以有几个回答。
- 在 Slack 中按 Markdown 显示：标题、粗体、列表、表格与代码块。回答里写的 @ 不生效，叫不到人，也叫不到频道。超过 4,000 个字符时分成几条，尽量断在段落之间，不断在代码块或表格中间。
- 回答发不出时，隔 5 秒、30 秒、2 分钟、10 分钟各再试一次，只送还没送出的部分，仍不行就放弃并记一条 `failed`；回答仍在会话里。这期间这个对话不处理新消息，它们随后按顺序处理。运行中途的回答没送出时不重试，随最后的回答一起再送。
- 要回答的消息作为插话进入运行，任务结束时没读到的作为下一次运行的提问。单独发送 `/cancel` 取消任务并丢弃没读到的插话；`/new` 先取消再开新会话；`/compact` 摘要较早的对话，像一次任务一样占运行名额、可被 `/cancel` 取消，会话不空闲或没有名额时回复 `replies.busy`。
- 审批：使用 assistant agent（`[[chats]]` 给聊天指定了 agent 时用那个），自动放行之外的调用发审批卡片（显示 bash 的命令，或其他工具的全部参数，至多 1500 个字符），只有审批人点击才生效：聊天在 `[[chats]]` 有自己的 `approvers` 时是他们，否则是 `access.approvers`。卡片只有“允许”与“拒绝”，允许的只是这一次调用，因为点按钮的人不一定是发起对话的人；长期放行写进 agent 的 `permissions.allow`，完全不询问用启动参数 `--dangerously-skip-approvals`。超时（`approvalTimeoutSecs`）与取消也显示在卡片上。触发开始的运行没有人在场，要审批的调用不发卡片，立即拒绝，模型读到原因后先做别的，并在回答里说明需要什么；有人的消息插进这次运行，或在线程里接着问时，照常发卡片。
- 提问：要由人决定才能往下做时，agent 用工具 `ask_question` 发一张卡片，写明问题与 2 到 4 个选项，运行就此结束，不占名额，也没有时限。聊天里的人都能选，只有第一次点击算数，卡片随即写明谁选了什么；选中的一项作为他的消息进入对话，也可以不点，直接写别的。它不代替审批：之后的调用该审批的照常审批。与 `send_file` 一样不由 agent 的 `tools` 启用，受 `permissions.ask` 与 `deny` 约束。飞书没有按钮，选项列在问题下面，由人写出来。
- 失败或超时时，原因下面有一个按钮 `replies.retry`（“重试”），点了就当作人说了这句话，在原会话里接着做。

### 笔记

人可以让 agent 记住对整个聊天有效的约定，例如“search 是测试用的，以后不用报”“payment 归小李管”。

- 属于聊天，不属于线程：这个聊天的每个对话与常驻任务都按它做，别的聊天看不到。聊天里的人都能让它改动或删除，问一句“你都记得什么”就会列出来。
- agent 用每个会话都有的工具 `remember` 与 `forget` 记下、改动与删除；它们与 `send_file` 一样不由 agent 的 `tools` 启用，受 `permissions.ask` 与 `deny` 约束。每条至多 500 个字符，一个聊天至多 30 条；更长的写进文档或 skill。
- 每次运行前，会话里没有笔记现在的样子时，就写进去一条，所以改动之后开着的会话也立即按新的来，摘要略去了也会补上。
- 只有人发起的运行能改动，常驻任务与触发开始的不能。存在 backlog 里，重启与换主之后照常，`/new` 之后也还在。

### 图片与文件

- 要回答的消息带图片（PNG、JPEG、GIF、WebP）时，交给模型前向平台下载：每条至多 4 张，每个文件至多 20 MiB，再缩到模型接口的上限内。用不了的图片在正文末尾写一行 `[image <名字> could not be used: <原因>]`；只记进会话的消息不下载，写 `[image <名字> not shown]`；读入的历史不带图片。Slack 的 bot token 只发往 `files.slack.com` 或 `apiBase` 的主机。⚠ COMPLIANCE REVIEW: [飞书：下载用户发送的图片（数据）] Subject to Legal/Export Compliance approval。
- 比 `longAnswerChars` 更长的回答作为 `answer.md` 发出，随后说一句 `replies.answerAttached`；发不出时（如缺发文件的权限）照旧分段发文字，记一条 `failed`。每个会话有工具 `send_file`，不由 agent 的 `tools` 启用，受 `permissions.ask` 与 `deny` 约束：发模型写的内容，或工作目录下的一个文件（至多 20 MiB，原样发出、不经脱敏，见 [SECURITY.md](SECURITY.md#工具)）。飞书的图片也作为文件发出。⚠ COMPLIANCE REVIEW: [飞书：zx-im 向该平台上传 agent 产出的文件（数据）] Subject to Legal/Export Compliance approval。

### 各对话的 worktree

会话默认都在 `--cwd` 里工作，几个对话同时改代码时会互相影响：后一个在前一个的分支上提交，连同它没改完的文件。`im.toml` 的 `[worktrees]` 让每个对话（一个线程或一段私聊）在 `<dir>/<平台>.<聊天>.<线程>` 的 git worktree 里工作：

- 第一次打开会话时建，停在 `--cwd` 的仓库当时检出的提交上，不在任何分支上；`--cwd` 是仓库的子目录时，会话在 worktree 的同一子目录里。拉取最新代码与建分支由 agent 做，提示词里有说明。`/new` 之后仍用同一个；触发开出的线程也各有一个。建不成时回复 `replies.cannotOpen` 与原因，下一条消息再试。
- 启动时与此后每小时删掉上次打开会话已过 `maxAgeDays` 天的，记 `worktree_removed`，被 git 忽略的文件一起删掉；对话再继续时在原路径重建，提交过的分支还在仓库里。里面有只此一份的东西时不删：未提交的改动、未跟踪的文件、不在任何分支或标签上的提交、检出的子模块；用 `git worktree lock` 锁住的也不删。还留着哪些，用 `git worktree list` 看。
- 分开的只有仓库跟踪的文件：子模块不检出，被忽略的文件（如 `.env`、`node_modules`、`target`）不带过去，`git stash`、端口与测试数据库仍然共用。
- 写上这一段之前开始的对话仍在 `--cwd` 里，`/new` 之后换到自己的 worktree。
- 几个副本共用 Postgres 时，`dir` 在各副本自己的磁盘上：接手的副本在原路径重建，上一个主那里没提交或没推送的内容不在其中。

### agent 之间

`[[peers]]` 列出可以互相 @ 的其他 agent（同伴）。每个 agent 是平台上单独的应用和单独的 `zx-im` 进程，凭据、工作目录与会话各自分开，只经线程里的消息往来；接入步骤见 [IM_SETUP.md](IM_SETUP.md#两个-agent-协作)。

- 交出去：平台上有同伴的线程里，会话有工具 `mention_agent`，发一条消息 @ 指定的同伴；与 `send_file` 一样不由 agent 的 `tools` 启用，受 `permissions.ask` 与 `deny` 约束。回答里写的 @ 会被转义，叫不到任何人。
- 收到同伴的 @：与人的一样开始运行，但它不当作命令，也不插进进行中的运行：运行结束后再逐条处理，人的消息在前。同伴没 @ 本 agent 的话只记进会话。它的话不是批准，要审批的调用仍由审批人点卡片。
- 交回来：同伴提问时，运行最后的回答另发一条 @ 它，再长也以文字发出；运行中已经用 `mention_agent` @ 过它时不再重复。同伴答复本 agent 的提问时，回答是给人的，不再 @ 它，往来就此结束。没有给出回答的运行（失败、取消、超时）不 @ 任何人，由人处理。
- 上限：一个线程里没有人说话时，连续接下 `maxPeerTurns` 条同伴的消息，每个 agent 各自计数；再来的只记进会话，回复 `replies.peerLimit`。线程里有人说话（不论对谁）后重新计数。
- 谁在等谁、来回了几次都从会话记录读出，重启后不变。`/new` 开的会话里没有之前的往来，对方此后送来的答复会被当成提问。

### 容量与用量

- 达到 `[limits]` 的上限时，消息不被接纳，记一条 `failed` 写明碰到的是哪一项；要机器人回答的消息另回复 `replies.overloaded`。一条消息从被接纳到处理完都计入它所在会话的数量与字节配额；只写着 `/cancel`、`/new` 或 `/compact` 的消息与审批点击不占配额，但每个会话的收件箱另有上限：32 条，`maxPendingMessages` 更大时与它相同。除 `/new` 新建的以外，打开会话都要先取得 `maxRunning` 的名额。
- 每天的用量：`dailyTokens`、`dailyCost` 在 `[limits]` 中限整个服务，在 `[[chats]]` 中限一个聊天，按 UTC 的一天计。每次运行与 `/compact` 结束时按它报告的用量计入，失败的尝试与摘要请求都算。用完后，要开始新工作的提问与 `/compact` 只回复 `replies.dailyLimit`，触发只记 `failed`；插进进行中运行的消息照常处理，进行中的运行照常结束，所以一天的用量可能超出上限，要硬上限时给 agent 设单次预算。会话存在目录时只在内存中计数，重启后当天从零计；存在 Postgres 时记在库里，重启后接着计。

### 主动发起

不等人发消息就开始的运行有三个来源：人在对话里设下的常驻任务，说好到时候再看一眼的回看，以及宿主程序经 `Program::on_triggers` 给出的触发（如告警）。它们都没有人在场，要审批的调用见[运行中](#运行中)。

**常驻任务**在对话里说一句就能设下，例如“每个工作日早上 9 点看一遍集群，有异常再告诉我”。agent 用每个会话都有的工具 `set_routine`、`list_routines` 与 `delete_routine` 设下、改动、暂停、查看与删除；它们与 `send_file` 一样不由 agent 的 `tools` 启用，受 `permissions.ask` 与 `deny` 约束。

- 在设下它的对话里做：每次到点，提示词作为一条输入进入原来的会话，之前说过的与上次的结果都在上下文里，回答发在那个线程或私聊里。同一个聊天里的人在任何一个线程都能查看、改动与删除这个聊天的全部常驻任务，至多 20 个。
- 时间是五段的 cron（只写数字，星期日为 0 或 7，日与星期都限定时符合其一就算）加 IANA 时区，最短每 5 分钟一次。夏令时跳过的钟点顺延，重复的只做一次。
- 有话才说，说了就让频道里的人都看到（Slack 里线程的消息同时出现在频道；飞书只在话题里）：不发状态卡片；模型判断没有新内容时什么也不发；接连失败只说第一次，做成之后再失败才再说。
- 到点时上一次还在排队的，并入上一次。停机期间错过几次，启动后只补做一次。改动或恢复之后从那时算起，不补之前的。
- 只有人发起的运行能设下、改动与删除；常驻任务与触发开始的运行只能查看，这样它们读到的内容不能借提示注入留下长期的任务。
- 存在 backlog 里，重启与换主之后照常。对话 `/new` 之后，它在新会话里接着做。

**回看**只做一次，例如“修好了，半小时后帮我确认”。agent 用工具 `check_back` 约下，给出多少分钟之后，或某个时区的钟点，至多 90 天；到点时在原来的对话里看，用 `list_routines` 查看、`delete_routine` 取消，和常驻任务合计至多 20 个。

- 结果只发在那个对话里，没有状态卡片；没做成，或当天用量已用完时也会说，因为有人在等。
- 还没有结果时（如构建还在跑），它可以接着再约一次，这时什么也不发；没有人过问时至多接连约 20 次，再没有结果就要说明情况。
- 人与回看自己能约，常驻任务与触发不能。停机期间到点的，启动后补做，重启不会做两次。

**触发**在一个聊天里发标题开出新线程，或在已有的对话里，以 `source` 的身份提问。此后回答与接话都与 @ 开始的对话相同，在线程里接着问要 @ 机器人。

- 只能用于名单里的聊天，否则只记 `failed`；开新线程的计入 `maxConversations`。
- 与消息一样先写入 backlog 再开始：停机或崩溃时还没开始的，下次启动时开始；线程已经开出、提示词还没写进会话的，在原来的线程里接着问。标题发不出时与回答一样再试，仍不行就放弃这次触发。崩溃恰好落在发出标题与记下线程之间时，会多开一个线程。
- 按来源与它的 ID 去重，同一个 ID 再给一次不会再开始。

### 名单与重读

只在名单（`access.chats`）里的聊天回答；名单外要机器人回答的消息回复 `replies.unauthorized`，并记 `unauthorized` 日志，名单要写的 ID 可以从这里取（见[取得 ID](IM_SETUP.md#取得-id)）。会话只保存机器人参与的对话中的消息，其余在路由处丢弃；线程中任何人的话都会进入模型的上下文。

收到 SIGHUP 时重读 `im.toml`（只在 Unix 上）：服务自己的段按启动时的规则检查，通过后 `chats` 与 `approvers` 立即生效，记 `reloaded`；读不了或检查不过时保留原名单，记 `failed`。其他段（含 `[[chats]]` 与 `[[peers]]`）的改动重启后才生效，但一起检查，所以移出一个聊天时要把指向它的 `[[chats]]` 项一起删掉。移出的聊天里的常驻任务不再做，每次到点记一条 `failed`，可以先在聊天里删掉。

重读时逐个聊天比较文件给它的 `[[chats]]` 项与生效中的那一项（按内容比较，`approvers` 换了顺序也算不同）：重读前不在名单里、两项不同的聊天不进名单，重启后才服务；已在名单里的聊天仍用生效中的设置。文件新加的平台要重启才连接，在那之前它的聊天也不进名单。这几种情况都记一条 `deferred`，重启前每次重读都记。启动期间收到的 SIGHUP 留到开始服务时重读。

### 崩溃、重启与多副本

- 收到的消息与触发先写入 backlog（`<dir>/.backlog`，每条一个文件，Unix 上只有属主能读），消息再向平台确认投递；写入会话、已回复或有意丢弃之后才删除，处理完的消息 24 小时内再被投递时被认出并丢弃。写不进 backlog 的消息不确认，等平台重投。启动时先接着做没做完的工作，再按到达顺序处理上个进程留下的消息，然后接收新的；读不出的一条记录只记一条 `failed` 并留在原处，不影响其余的。崩溃恰好落在写入会话与删除记录之间时，这条消息处理两次；不防断电（写入后不 fsync）。
- 进行中的工作（运行与 `/compact`）也记在 backlog 里，结果送出之后才删除。进程在此期间停止、崩溃或被杀时，下次启动在原来的会话里接着做，记一条 `resumed`：
  - 沿用原来的状态卡片，先改回“处理中”，各步与用时从头算起。开始过的工具调用不再执行，模型读到“结果未知”，由它先核对再决定；重新计算单次运行的上限，不受当天用量的限制。
  - 已经结束、只差送出的，直接送出回答或失败的原因，不再请求模型；崩溃恰好落在送出之后时会送两次。
  - 人用 `/cancel` 或 `/new` 取消的不接着做。
  - 接着做了 5 次、进程每次都没等它做完就结束的（正常停机也算，因为可能正是它重启了服务），以及会话或聊天已经不在的，就此放弃：回复 `replies.interrupted`，收起卡片，并记一条 `failed`。
- `[sessions]` 写 `postgresUrl` 时，会话、backlog 与每天的用量存进 Postgres 中 `zx_im_` 开头的表，行为同上，写入以库的提交为准。启动时建好缺的表，表的版本与程序的不同时拒绝启动；一条语句（含连接）30 秒内没完成即算失败，下一条语句重新连接；同一会话有两个写入者时，后写入同一条记录的那个追加失败，会话不会分叉。
- 存在 Postgres 时，几个 `zx-im` 可以用同一个 `im.toml` 同时运行，一个进程也先当选再服务：
  - 当选：拿到库里那把锁的为主，在 stderr 写 `[im] leading, term <n>`，再连平台。
  - 待命：其余的写 `[im] another replica leads; this one waits to take over`，每 2 秒再试，期间不连平台，照样响应 SIGHUP。
  - 接手：主的进程结束时锁随即放出，主所在的节点或网络出问题时库约半分钟后放出。新的主把任期号加一，此后上一任的写入都被拒绝；再按启动的流程读会话头部、处理 backlog，上一任没做完的工作与对话都在原会话里接着。
  - 退位：主每 5 秒核对一次任期，连接断开、5 秒没有回应或任期变了就停止服务，在 stderr 写 `zx-im: lost the lead: <原因>`，以 1 结束。

### 网络与退出

- 只需出网。平台要求限流等待时按它说的秒数等待后重试：一次调用至多重试 3 次、合计至多等 20 秒，要求更久时这次调用立即失败。经 HTTP 代理出网写 `config.toml` 的 [`[proxy]`](CONFIGURATION.md#代理)。WebSocket 长连接只信任编译进程序的根证书：在解开 TLS 的出口代理（私有 CA）后面，REST 调用能通而长连接的握手可能失败。
- 平台凭据与 `postgresUrl` 的保护见 [SECURITY.md](SECURITY.md#密钥)。
- 会话头部带标签 `im.platform`、`im.chat` 与 `im.thread`（私聊为空）。启动时读会话头部，记下每个对话最近的会话，续接时打开它；存储里已没有这个会话时记一条 `failed`，像首次一样新建。
- 退出：SIGINT 或 SIGTERM 时取消进行中的任务，状态改为 `stopped` 的文案，下次启动接着做；还没写入会话的消息不回复，同样留在 backlog 里。收尾期间再收到信号时进程立即被它结束。退出码：正常为 0，配置错误与被拒的凭据为 2，其他使服务停下的失败为 1，如启动时读不出存储、失去主的身份、等待当选时与数据库断开；错误写到 stderr，以 `zx-im:` 开头。

### 日志

stdout 每行一个 JSON 对象，都有 `type` 与 `timeMs`（Unix 毫秒）；关于一个对话的另有 `platform`、`chat` 与 `thread`（私聊为 `null`）。对话内容不在日志里，在会话中。

| `type` | 何时 | 其他字段 |
|---|---|---|
| `run` | 一次运行结束 | `work`（`prompt`，`/compact` 为 `compaction`）、`outcome`，预算用尽时另有 `budget` 与 `truncated`；`modelRequests`、`inputTokens`、`outputTokens`、`cacheReadTokens`、`cacheWriteTokens`、`cost`（没有单价时为 `null`）、`durationMs` |
| `approval` | 一次审批结束 | `toolCallId`、`tool`、`approvalId`（没发出卡片时为 `null`）、`user`（谁点的，没有人点时为 `null`）、`result` |
| `unauthorized` | 名单外的聊天有消息要机器人回答 | `user`（发送人） |
| `triggered` | 触发或到点的常驻任务开始提问 | `source`（常驻任务为 `routine:<ID>`） |
| `resumed` | 接着做上个进程没做完的工作 | `times`：第几次接着做它 |
| `released` | 空闲的对话释放了会话 | |
| `worktree_removed` | 删掉了过期的 worktree | `path` |
| `reloaded` | 重读之后名单生效 | `chats` 与 `approvers`：两份名单各有几项 |
| `deferred` | 重读把一个聊天的改动留到重启 | `platform`、`chat`、`change` |
| `failed` | 出了错而服务继续运行 | `error`；平台的连接重试、中途断开、静默后重连与读不了的帧带 `platform` |

## 语义

### 与 pi 一致的关键语义

1. provider 不抛错：失败编码为 `stopReason` 为 `error` 或 `aborted` 的消息。
2. 模型的回复里没有工具调用时，循环结束。
3. 工具调用先逐个检查，再并发执行，按调用顺序写结果；有一个工具是 `Sequential` 时整批串行。
4. 工具失败（找不到、参数无效、被拒绝、执行报错、panic）都变成工具结果，循环继续。
5. 回复因 `length` 截断时，不执行其中的工具调用。
6. 插话在每一步结束后插入，后续消息在本来要停下时插入。
7. 发给模型的上下文以会话投影为准；重试时用 `context_edit` 省略失败的回答，不重复用户消息。
8. 系统提示词是对话的一部分：第一条 system 消息记录完整提示词，之后只追加变化的段落。

### 与 pi 的差异

| 项目 | zx-agent |
|---|---|
| 上限 | 有模型请求数、时间、token 与花费上限 |
| 工具确认 | 宿主审批；`run` 无人时拒绝 |
| 工具放行 | 由独立的接口 `ToolPolicy` 判定（放行、拒绝、询问），取所有策略中最严的结论；钩子只观察与改写，不拦截调用（pi 在 `beforeToolCall` 钩子里拦截） |
| 输出截断 | 按 agent 的 `continueOnLength` 自动续写，仍未完成时运行以截断结束 |
| 会话写入失败 | 立即中止运行，之后不再写入；会话随即关闭，再次打开时从存储读回 |
| 会话文件 | 启动时立即创建；chat 默认存入会话目录，`--resume` 续接；复制会话与切换分支只在 SDK |
| 会话名称 | 不能清除；chat 没有起名命令；`session/set_title` 在协议中仍不稳定，未实现 |
| 队列取法 | 两个队列共用一种取法（`QueueMode`），默认 `All`；pi 两个队列各设一种，默认 `one-at-a-time` |
| 扩展的消息与状态 | 运行中排队，下一步开始时或运行结束时写入；消息只有文本；请求只声明当前活跃的工具 |
| 扩展的打包与命令 | 没有打包的接口与扩展注册的命令：工具、策略与钩子由宿主直接注册，不重新编译的扩展走 MCP |
| 环境信息 | 会话打开时写入系统提示词 |
| 项目上下文文件 | 每层目录只认 `AGENTS.md`（pi 还认 `CLAUDE.md` 等），其他文件由 agent 的 `context.files` 列出 |
| 续接会话的目录 | 记录的目录已不存在时报错，不询问是否改在当前目录继续 |
| 参数校验 | 严格按 JSON Schema，不转换类型；改写只在工具的 `prepare_arguments` 中 |
| `edit_file` 的唯一性 | 在匹配所用的那份文本里数：逐字匹配到的片段，不因别处有宽松形式相同的文字而被当成不唯一；pi 总在宽松形式里数 |
| 中断的工具调用 | 有副作用的调用执行前先记录开始；恢复时补写“结果未知”或“未执行”，不重放 |
| 工具结果与图片 | 文本 `content` 与图片 `images`（在文本旁，不穿插），另有不发给模型的 `details` 与 `usage`；没有 `structuredContent`、`runToolCall` |
| 失败分类 | provider 判断失败的种类，运行只按种类决定重试或摘要；pi 按错误文本判断 |
| 上下文过长 | 只按错误识别（HTTP 413、错误码、通用措辞），不按服务推断 |
| 摘要 | 触发点是 `triggerTokens` 与窗口的 70% 中较小的（pi 取窗口减 `reserveTokens`）；读取边界之前的上下文，上一份摘要代替它替换的记录；每条事实引用边界之前的原始条目，沿用上一份摘要的事实沿用它的引用；宿主自己做摘要时实现 `Summarizer` |
| 失败或被取消的回答 | 其后有新的用户消息时，写出的正文与调用仍发给模型，只有思考的不发；pi 整条略去 |
| 续跑 | 末尾失败或被取消的回答先全部省略，再续跑 |
| `prepare_request` | 只能替换模型与推理强度，不能改上下文 |
| 流式增量 | 只有文本、思考、工具调用的开始与参数四种；回答由 `Provider::answer` 返回，成败看它的 `stop_reason`（pi 的流以 `done` 或 `error` 事件结束） |
| 推理写法 | OpenAI 兼容服务由 `provider.reasoningFormat` 显式选择；Anthropic 写成自适应思考加 `output_config.effort` |
| 模型元数据 | 只有 `[[models]]` 给出的上下文窗口、单价与能否看图，没有内置模型表 |
| 界面 | 没有 TUI，交互界面交给 ACP 客户端 |

### 图片

- 提问的图片来自 ACP 客户端、`run` 的 `@文件` 与 IM 附件；工具结果的图片来自 `read_file` 读到的 PNG、JPEG、GIF、WebP 与 MCP 工具的结果。
- 进入会话前按 pi 的上限适配：每边不超过 2000 像素、base64 不超过 4.5 MiB 的原样保留，更大的缩小后重新编码（先试 PNG，再试几档质量的 JPEG，仍放不下就继续缩小）。解不开的文件被拒，不进会话；解码一张至多用 256 MiB 内存。`read_file` 读到缩小过的图片时写明原尺寸与比例。
- 只有 `[[models]]` 的 `input` 含 `"image"` 的模型收到图片；发给其他模型时，provider 把一条消息的图片换成一句说明（`(image omitted: model does not support images)`，工具结果为 `(tool image omitted: …)`），会话里仍存原图。
- 用户消息的图片在文本之前，工具结果的图片在文本之后。OpenAI 兼容服务的工具消息只收文本，图片在这批结果之后以一条用户消息发出；Anthropic 不收失败结果里的图片，它们放在这一轮全部结果之后。
- 估算上下文大小时每张图片按 4800 字节（约 1200 token）计；摘要请求读不到图片的内容。图片不经脱敏（见 [SECURITY.md](SECURITY.md#密钥)），以 base64 存进会话文件，也在事件里。

### 模型请求失败

provider 判断每次失败的种类，记在失败回答的 `providerError` 里：`kind` 是种类，`status`（HTTP 状态）、`code`（服务端的错误码）与 `retryAfterMs`（服务端要求等待的毫秒数）在服务端给出时才有。运行只按 `kind` 决定接下来做什么：

| `kind` | 失败 | 之后 |
|---|---|---|
| `rate_limited` | 限频：HTTP 429 或限频的错误码、措辞 | 重试 |
| `unavailable` | 服务过载、出错或暂时不可用：HTTP 5xx 或相应的错误码、措辞，或 OpenAI 兼容服务以 `finish_reason: "error"` 结束回答 | 重试 |
| `transport` | 连接失败或中途断开，包括流结束时没有结束原因（如网关截断了流）；结束原因已到之后的断开或超时不算失败，回答照常使用 | 重试 |
| `timeout` | 连接、等待响应头或流中下一段数据超时（后两者为 `provider.idleTimeoutSecs`），或 HTTP 408 | 重试 |
| `context_overflow` | 上下文过长：HTTP 413、相应的错误码、通用措辞，或指明上下文过长的结束原因 | 开启自动摘要时摘要一次再试，否则失败 |
| `access_denied` | 凭据、权限或配额被拒：HTTP 401、403 或相应的错误码；Anthropic 的 402 与月度花费上限（429，`enforced_spend_limit_reached`）也算 | 失败 |
| `api_key` | 取不到 API key，或 key 不能作为请求头的值，请求没有发出 | 失败 |
| `refused` | 服务端以正常结束、截断与调用工具以外的原因结束回答（如 `content_filter`、`refusal`），`code` 为该取值 | 失败 |
| `protocol` | 响应不合协议，如无法解析的数据 | 失败 |
| `resource_limit` | 超出流式响应的上限：每次请求 16 MiB、每个 SSE 事件 1 MiB | 失败 |
| `other` | 其他失败，如 HTTP 400 | 失败 |

HTTP 错误按状态归类，错误码表明上下文过长或凭据、配额问题时以错误码为准；OpenAI 兼容服务在 200 的响应或流中报告错误、以 HTTP 状态作错误码时（如网关转述的 502），按那个状态归类；状态不能说明时（如 400），措辞表明上下文过长也算 `context_overflow`。重试至多 `provider.maxRetries` 次，遵守服务端的 `Retry-After`，它要求等的超过 60 秒时不再重试。失败原因里的服务地址只写到 origin（协议、主机与端口）。

### 系统提示词的组成

| 部分 | 内容 | 何时出现 |
|---|---|---|
| 说明 | agent 的说明 | 总是 |
| `<approvals>` | 哪些工具调用要审批，由实际生效的权限生成，agent 的说明里不必写：有人回答时（chat、acp、zx-im）列出要人批准的工具与可以免审批的命令前缀，没人回答时（run）列出会被拒绝的工具；跳过审批时说明不询问 | 有工具要审批或跳过审批时 |
| `<environment>` | 操作系统与版本、CPU 架构、会话打开的时间（UTC）与时区、工作目录；容器执行时描述容器 | 总是 |
| `<project_context>` | 自动发现的 `AGENTS.md` 与 agent 列出的文件 | 有项目说明时 |
| `<available_skills>` | skill 的名称、描述与正文文件路径 | 启用 `read_skill` 且登记了 skill 时 |
| `<conversation>` | 对话经聊天平台进行：群聊中每条消息前有发言人的名字；一次任务只发出最终回答，所以最终回答要自成一体 | `zx-im` 的会话 |
| `<worktree>` | 工作目录在 `[worktrees]` 的目录下时怎么用它：先拉取与建分支、不用 `git stash`、多少天后删掉、重建后先看在哪个分支上 | `im.toml` 有 `[worktrees]` 时 |
| `<model>` | 会话的模型 ID，切换模型时只追加这一段；钩子为单个请求换的模型不算 | 总是 |

环境信息通过读文件获得，不执行命令；主机名和用户名不写入，因为提示词会发给模型服务方。恢复会话时只追加有变化的段落，发送方式见 `provider.systemUpdates`。

## 输出格式

### 事件（`--output jsonl`）

每行一个事件，带信封字段：`schemaVersion`（当前为 7）、`seq`（运行内从 1 递增）、`atMs`、`sessionId`、`runId` 与 `type`。新增事件类型或字段时 `schemaVersion` 不变，读取方跳过不认识的 `type` 与字段；删除、改名或改变含义时才提高。一次运行以 `run_start` 开始，以 `run_end`（`report`）结束：

```json
{"schemaVersion":7,"seq":12,"atMs":1761700000000,"sessionId":"…","runId":"…","type":"run_end","report":{"outcome":"completed","finalText":"## Summary ...","modelRequests":3,"retries":0,"usage":{"input":1200,"output":300,"cacheRead":0,"totalTokens":1500},"sessionId":"…"}}
```

预算用完时 `outcome` 为 `budget_exhausted`，另带 `budget`（`model_request_limit`、`token_budget` 或 `cost_budget`）与 `truncated`（最后的回答是否在输出 token 上限处被截断）；文本模式的最后一行写作 `outcome=budget_exhausted budget=token_budget truncated=true`。`report.modelRequests` 含摘要请求；`report.usage` 只含模型的用量，失败的尝试也计入，被取消的请求记为 0，配置了单价时有 `totalCost`；工具报告的花费在 `toolUsage`，被拒的调用数在 `deniedCalls`。

其余事件：`attempt_start` / `attempt_end`（每次尝试，含重试与上下文溢出恢复）、`step_start` / `step_end`、`request_start`、`message_start` / `message_update`（需 `--output jsonl-deltas`）/ `message_end`、`tool_execution_start` / `tool_execution_update` / `tool_execution_end`、`tool_decision`（策略的结论）、`approval_requested` / `approval_resolved`、`retry_scheduled`、`context_edited`、`context_overflow`、`compaction_start` / `compaction_end` / `compaction_failed`、`custom_entry`、`hook_failed`、`tool_call_recovered`。chat 中手动 `/compact` 另输出一行不带信封字段的 `compaction_report`。事件包含用户输入、工具参数、脱敏后的工具输出与模型输出；各事件的字段见 `zx_core::events::EventKind` 的 rustdoc，JSON 中写成 camelCase。

### OpenTelemetry 追踪

run、chat、acp 与 zx-im 在设置了 `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`（完整地址）或 `OTEL_EXPORTER_OTLP_ENDPOINT`（后接 `/v1/traces`）时，用 OTLP/HTTP 导出追踪，都没设时不建立任何连接；其余标准变量由 OpenTelemetry SDK 读取。导出经 `config.toml` 的 [`[proxy]`](CONFIGURATION.md#代理)，收集端在集群内时写进 `noProxy`。服务名依次取 `OTEL_SERVICE_NAME`、`OTEL_RESOURCE_ATTRIBUTES` 中的 `service.name`，都没有时为 `zx-agent` 或 `zx-im`。只导出 span。

一次运行是一条 trace：`run` 之下有 `attempt`、`step`、`request`、`tool <工具名>` 与 `compaction`，属性带运行 ID（`zx.run.id`）、模型、结果、用量与成本，不含输入、输出、参数与错误文本。`run` 在 `TRACEPARENT`（及 `TRACESTATE`）为合法值时接续调用方的 trace。导出经有界队列，满时丢弃，收集端慢或拒收都不会让运行等待；退出时最多等待 5 秒，有 span 没有送达时在 stderr 说明有多少个与原因（`[otel] 4 of 4 spans were not exported: …`），不改变退出码。命令看不到可能带认证头的 `OTEL_EXPORTER_OTLP_HEADERS`、`OTEL_EXPORTER_OTLP_TRACES_HEADERS` 与 `OTEL_EXPORTER_OTLP_METRICS_HEADERS`，工具输出中出现它们的值时脱敏。

### 会话文件（`--session`）

第一行是头部，之后每行一个条目，条目之间通过 `parentId` 连成一棵树：

```json
{"type":"session","version":18,"id":"…","timestamp":1761700000000,"cwd":"/srv"}
{"id":"a1b2c3d4","parentId":"f0e1d2c3","timestamp":…,"type":"message","message":{"role":"user","content":"…","timestamp":…}}
{"id":"c3d4e5f6","parentId":"b2c3d4e5","timestamp":…,"type":"context_edit","targetId":"b2c3d4e5","replacement":null}
```

- 只追加：修正上下文靠追加 `context_edit`，原始记录保留；`context_edit` 不能指向 system 或摘要消息。
- 同一文件同一时间只有一个写入者（`flock`）；被占用时 `run` 与 `chat` 以 2 结束。Unix 以外的平台不加锁。
- 崩溃留下的未写完的尾记录在下次打开时略过并在 stderr 报告，在追加下一条记录之前截掉；其他损坏报错，文件保持原样。一次写入失败、超时或被中断后不再写入，会话随即关闭。
- 只读写版本 18，其他版本的文件拒绝打开，不做升级。SDK 正式上线后才兼容旧版本。zx-im 的对话索引跳过其他版本的会话：这样的对话下次被回答时新建会话。
- 头部记格式版本、会话 ID、开始时间与工作目录，创建后不变；可选的 `labels`（宿主给会话的标签）与 `forkedFrom`（复制分支时的来源会话）。模型可以中途更换，每次请求用的在 `request_config` 里。
- 每次模型请求前记录 `request_started`（配置变化时先记 `request_config`），可还原当时的请求；`source.kind` 是 `task` 或 `summary`。不记录 API key、URL 与 HTTP 头。
- 用户消息与工具结果可以带 `images`（`mimeType` 与 base64 的 `data`）；用户消息可以带 `actor`（谁发的，由接入方给出，不发给模型）。
- 有副作用的工具调用执行前记录 `tool_call_started`。被取消的运行为整批调用写下结果；运行没能写下结果时（进程崩溃、宿主丢弃 `Run`、会话写入失败）与失败或被取消的回答里的调用，由下一次运行补写错误结果，不重放，并发出 `tool_call_recovered`：`started`（结果未知，先核对再重试）、`not_started`、`read_only`（只读工具，可重新调用）、`start_unknown`（当前未配置该工具）。
- 摘要记录为 `compaction_started`、`compaction` 与 `compaction_failed`：开始记录写明保留部分的第一条记录（`firstKeptEntryId`）与摘要由谁产出（内核请求模型时为 `request`，宿主的摘要器为 `summarizer`），后两者经 `compactionId` 指向它。摘要的每条事实必须引用读过的条目；引用只证明出处可定位，不证明陈述正确。
- 扩展的记录：`custom`（状态，不进入模型上下文）与 `custom_message`（投影为一条用户消息）。会话名称：`name` 记录的 `name`，以文件中最后一条为准，不进入模型上下文。

---

REFERENCE.md · v0.80 · 2027年1月
