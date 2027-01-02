# 安全模型

策略只是第一道防线，不是安全边界。生产环境以最小权限账号运行，放在容器或虚拟机中，必要时限制网络。

## 命令策略

命令策略（`CommandPolicy`）只检查 bash，只负责拒绝，没有命令白名单；其余命令是否询问见[权限](CONFIGURATION.md#权限)。它拒绝的命令：

- 含 `--no-preserve-root`、`dd if=`、`:(){`、`> /dev/sd` 或 `> /dev/nvme`（`>` 后有没有空格都算；转小写、合并空白后按子串比较）；
- 含 `rm -rf /` 或 `rm -fr /`，且 `/` 就是整个路径（其后是命令结尾、空白、`*`、引号或 `;`、`&`、`|`、`)`、`` ` ``）；`rm -rf /tmp/build` 可以运行；
- 任意一个词（按文件名比较，如 `/sbin/reboot`）是 `shutdown`、`reboot`、`poweroff`、`halt`、`mkfs`（含 `mkfs.<类型>`），或是 `init 0`、`init 6`、`telinit 0`、`telinit 6`；`grep`、`last`、`journalctl`、`cat`、`echo` 等只读程序的参数不算，引号里的 `|`、`;` 等也是参数（引号没有闭合、跨行或含命令替换时，仍当作命令的分隔），有选项能运行别的程序的不算只读程序（`rg` 的 `--pre`、`man` 的 `-P`、`sort` 的 `--compress-program`）；
- 含 agent 的 `permissions.deny` 中 `bash(<文本>)` 的文本。

这些规则容易绕过，只起减速作用。

## 跳过审批

`run`、`chat`、`acp` 与 `zx-im` 的 `--dangerously-skip-approvals` 让它们不询问任何审批，拒绝规则照旧。它不要求隔离命令的执行环境：命令在本机执行时以当前用户的权限执行，模型读到的任何内容（网页、MCP 的结果、仓库里的文件）都可能借提示注入执行命令、读取或发出这个用户能读到的数据。只在沙箱或一次性的环境中使用；以 root 运行且执行环境不隔离时拒绝启动。需要长期不询问的部署，用容器执行加 `permissions.approveAll`。

`zx-im` 带上它之后，名单里的聊天中的任何人都能让它执行命令，常驻任务与触发开始的运行也不再受审批拦截；它读到的日志里若有注入内容，命令可以读出进程环境里的平台凭据与模型 key，并发往外部。影响只由运行它的账号、容器与网络限定：给只读的集群账号，不挂载别的凭据，用 NetworkPolicy 限制出网，名单只放信得过的聊天。

`run` 本来就没有人回答审批：agent 的 `permissions.ask` 与 `deny` 都没有 bash 时（内置的 `unattended` 就是这样），bash 命令不经询问直接执行。执行环境不隔离时，`run` 在开始前于 stderr 打印一行 `[bash]` 说明这一点（跳过审批时只打印 `[danger]`）。

## 自动放行

自动放行（`permissions.allow` 的 `bash(<前缀>)`）只决定是否询问。满足以下全部条件的命令不经审批：

- 是由清单中的前缀组成的管道；前缀按词比较，只合并空白，区分大小写（`head` 不放行 `HEAD`）；
- 只由字母、数字、空格、制表符和 `- _ . / : = , @ + | ^ ~ !` 组成：引号、`\`、`$`、通配符、括号、`#`、`;`、`&`、`` ` ``、`>`、`<` 与换行都改为询问，因为它们能让 shell 执行的内容与字面不同；
- 不含 URL（`://`），也不含 `permissions.allowExcept` 的字词（不分大小写；内置 assistant 为 `secret`）；
- 程序在 `permissions.allowOptions` 中列出了选项时，只带这些选项。

开头进入工作目录的 `cd <工作目录> &&`（或 `cd . &&`）不参与检查：命令本来就在工作目录执行，而模型常这样写。目录须是工作目录的字面写法（只含字母、数字和 `- _ . / : @ + , =`），`cd ~/repo`、`cd $HOME`、其他目录与 `;` 连接的 `cd` 都照常检查。

命令因此仍要审批时，审批的原因后面写明没满足的那一条（`not auto-approved: …`）。

检查不含任何具体程序的知识。把 kubectl 之类的程序加进 `allow` 时，要同时列出它可带的选项，否则任何选项都不会触发询问；`deploy/kubernetes/agents/assistant.md` 只放行 kubectl 的只读选项，`--server`、`--kubeconfig`、`--token`、`--raw` 等都要询问。自动放行的命令能读到什么取决于账号与凭据，读到的内容会进入模型上下文。

## 工具

- bash 命令结束、超时或被取消时，终止其进程组；用 `setsid` 等方式脱离进程组的进程可能继续运行，需要保证时用容器执行。
- `read_file`、`grep`、`find`、`ls` 不经命令检查，可以读进程能读的任何文件；`edit_file`、`write_file` 可以写进程能写的任何普通文件，包括工作目录之外的。需要限制时不启用它们，或用容器执行。内置的 `unattended` 与 Kubernetes 的 agent 不启用写文件与搜索工具。
- `edit_file` 与 `write_file` 在同一进程中对同一个文件逐个修改，不协调其他进程或经 bash 的写入。它们把新内容写进同目录的新文件再改名替换原文件，中途失败或进程被杀不会留下写了一半的文件；会改变文件身份时（经符号链接、硬链接、属主或属组不同、目录不能新建文件），以及在 Linux 上新文件的 ACL 或 SELinux 标签与原文件不同时，改为原地写，仍可能留下写了一半的文件。macOS 上替换会丢掉文件的 ACL 与其他扩展属性（如 Finder 标签）。
- 输出都有界：`read_file` 单文件至多 10 MiB，每次至多 2000 行或 50 KiB；搜索工具有条数与 60 秒超时上限。
- `read_output` 只读落盘目录中以输出 ID 命名的普通文件，过期删除也只删这样的文件。它在本机读取并跟随符号链接，所以落盘目录默认在主目录下，不要用 `toolOutput.directory` 指向不可信内容能写的地方，如不可信仓库的工作目录。
- MCP 服务器与工具都由使用者显式列出；工具描述与结果来自外部服务，可能含注入内容。工具按有副作用处理，除非 `[[mcp]]` 的 `trustReadOnly` 信任该服务器的只读标注：这等于让服务器决定它的哪些工具不经审批执行，只对自己掌控的服务器打开。调用失败的错误里，服务器地址只写到端口。服务器以 JSON 回应时，回应整份读进内存后才截断，超过 16 MiB（rmcp 的上限）时这次调用失败。
- zx-im 每个会话的 `send_file` 把文件作为附件发进对话：模型自己写的内容来自已脱敏的上下文，工作目录里的文件则原样发出、不经脱敏，文件里的密钥会进入聊天平台。只能发工作目录下的普通文件（按真实路径判断），至多 20 MiB。不需要时在 agent 的 `permissions.deny` 中写 `send_file`，要人确认时写进 `permissions.ask`。
- zx-im 为 `[worktrees]` 运行的 git 不经审批：它不执行仓库的 hook 与 fsmonitor，也看不到凭据引用的变量，但仓库的 git 配置里的 filter（如 Git LFS）照常执行，而能写文件的 agent 也能改写这份配置。worktree 只把各对话的文件分开，不是隔离：命令与文件工具仍能读写它之外的文件。
- zx-im 的同伴（`[[peers]]`）能让本 agent 开始运行，所以同伴的话按不可信输入看待：它可能转述了自己读到的网页、仓库文件或工具结果里的注入内容。同伴的话不算批准，要审批的调用仍要 `approvers` 点卡片；但不经审批的调用会直接执行，所以自动放行的范围要按“任何一个同伴都可能被注入”来定。只把自己掌控的机器人写进名单。工具 `mention_agent` 不需要时写进 `permissions.deny`，要人确认时写进 `permissions.ask`。
- 常驻任务由聊天里的任何人设下，此后没有人在场也会运行，所以要审批的调用立即拒绝，它能做的只有自动放行的那些：放行范围按“没有人看着”来定。常驻任务与触发开始的运行不能设下、改动或删除常驻任务。不要这个功能时，把 `set_routine` 写进 `permissions.deny`。

## 密钥

- 凭据是这些值：`config.toml` 的 `provider.apiKey`、MCP 的 `token`、`provider.headers` 与 MCP 的 `headers` 中引用了变量的值、引用了变量的 `provider.baseUrl` 与 MCP 的 `url`、`ZX_BASE_URL` 给出的地址、带用户名或密码的代理地址，宿主登记的 provider 在 `[provider]` 中引用了变量的其他键，`im.toml` 的平台凭据（Slack 的两个 token，飞书的 App Secret）与 `postgresUrl`，以及 OpenTelemetry 的请求头变量（`OTEL_EXPORTER_OTLP_HEADERS` 等）。`provider.headers` 与 MCP 的 `headers` 中直接写的值、直接写的地址不算凭据。算凭据的地址在工具输出中整个替换；地址里没有凭据、又要让模型看到它时，直接写在 `provider.baseUrl` 里。
- 凭据通常写成 `${变量名}`；直接写在文件里时，它会随文件出现在任何能读到文件的地方：文件只给运行它的账号读，不要提交进仓库。
- 在本机执行的命令看不到凭据引用的变量；工具输出在写入会话、事件和回传模型之前，把凭据的完整字面值替换为 `[REDACTED]`。这两项由 `zx-app` 的装配设置；作为库使用时要宿主自己设置（`LocalExecutor::hidden_env` 与 `RedactSecrets`，见 [LIBRARY.md](LIBRARY.md)）。宿主注册的执行环境经 `ExecutorSession::hidden_env` 得到要隐藏的变量，命令看不到它们由该执行环境负责；宿主加的 IM 平台经 `BuiltChannel::credentials` 报告自己的凭据，与内置平台的同样处理。
- 其他凭据文件用 `config.toml` 的 `secretFiles` 或 `ZX_SECRET_FILES` 登记（如 Kubernetes ServiceAccount 的 token）。文件每次过滤前重新读取，轮换下来的旧值保留最近 32 个继续过滤；短于 8 个字符的值会替换掉所有相同的文本，启动时在 stderr 以 `[secret] <文件>: …` 提示。过滤器出错时丢弃原始输出，返回错误结果。
- 过滤不识别未知、编码或拆分后的密钥（工具先截断输出再过滤，密钥正好跨在截断处时，留下的那一段不被替换），也不处理用户输入、模型输出、工具参数、项目上下文、说明与图片：截图里的密钥会原样进入模型请求与会话文件。
- 因此要控制会话文件的访问权限；chat 默认把会话写到主目录下，不想留下记录时用 `--no-session`。
- zx-im 把会话存进 Postgres 时，会话、没处理完的消息与用量都在库里：给它一个只能访问自己那个库的账号，跨网络连接时写 `sslmode=require`（默认的 `prefer` 在服务端声称不支持 TLS 时改用明文，中间人可借此降级）。
- 本机执行时，工具与 agent 是同一系统用户，仍可经其他途径读到凭据（如 Linux 的 `/proc/<pid>/environ`）；其他环境变量（如云厂商凭证）bash 仍能读到，需要时在启动前清理。隔离要靠容器执行或不同账号。
- 项目上下文会发给模型服务方；在不可信仓库中用 `discover = false` 的 agent（见[项目上下文](CONFIGURATION.md#项目上下文)）。

## 容器执行

容器执行（`execution = "container"`，键见[配置说明](CONFIGURATION.md#容器执行)）时，bash、文件读写与搜索工具在 Docker 容器中执行；read_skill 与 read_output 仍读取本机文件。容器是沙箱：限制放在容器的外墙上，容器内默认给命令该用户能有的全部权限。

- 每个会话一个容器，打开会话时创建（chat 的 `/new` 换一个新容器；acp 与 zx-im 同时打开几个会话就有几个容器），随会话关闭或进程结束而删除，被 SIGKILL 时也一样。容器带 `zx-agent.session=<会话 ID>` 标签。启动时检查命令不以 root 运行、镜像有 bash 等程序、容器用户能读（可写时能写）工作目录；不满足、镜像不在本地或 Docker 不可用时以退出码 2 结束。
- 容器内默认：工作目录以读写方式挂载在同一路径，改动直接作用于宿主机；容器自身的文件可写；加入 `bridge` 网络，可以联网。严格模式为 `network = "none"`、`workspace = "readOnly"`、`rootfs = "readOnly"`。
- 外墙：只挂载工作目录，不加 `--privileged`，不挂 Docker socket，不用宿主机的网络与 PID 命名空间，去掉全部 capability 并设 `no-new-privileges`，限制进程数与内存，命令不以 root 运行。命令不继承 agent 的环境变量，API key 不进入容器。
- 同一容器内的调用逐个执行；每条命令结束时终止命令用户的全部进程，脱离进程组的后台进程也不例外。终止失败或 10 秒内没完成时，留下的进程至多活到下一条命令结束。
- 审批照常；容器执行时 agent 可以设 `permissions.approveAll = true` 不再询问，拒绝规则仍然生效。宿主注册的执行环境声明自己隔离命令（`ExecutorFactory::isolates`）时也可以，隔离是否成立由宿主负责。
- 可写又联网时，挂进容器的内容（代码、`.git` 中的远端地址等）可能被发送出去。会话文件与落盘目录必须在工作目录之外，路径也不能途经它，否则启动时报配置错误（在主目录中运行 chat 时改用另一个 `ZX_AGENT_HOME`）。
- 容器中没有 agent 的环境变量，也只看得到工作目录，所以需要凭据的在线访问（如集群 API）不经容器执行。

---

SECURITY.md · v0.30 · 2027年1月
