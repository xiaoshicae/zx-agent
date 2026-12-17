//! `config.toml`：agent 在哪里、用什么运行。这个文件可以没有，其中的每个键也都可以不写：
//! 没写的保持内置默认值。宿主与环境变量在其上的设定由装配（`crate::assembly`）叠加。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use zx_agent::ai::{ModelCost, ModelMeta, Proxies, Proxy, Reasoning};
use zx_agent::builtin::executor::{Access, ContainerConfig, InvalidContainerConfig};
use zx_agent::builtin::mcp::ServerConfig;
use zx_agent::builtin::output_store::{
    InvalidOutputStoreConfig, MAX_FILE_BYTES, MIN_THRESHOLD_BYTES, OutputStoreConfig,
};
use zx_ai_http::client::check_proxy;

use super::placeholders::{Credentials, Holds, carries_user, expand_table};
use super::provider::ProviderSettings;
use super::{parsed, read_text};

/// `toolOutput.directory` 没有另行指定时长工具结果存放的位置：相对于每个会话的工作目录。
const DEFAULT_TOOL_OUTPUT_DIRECTORY: &str = ".zx-agent/outputs";

/// `toolTimeoutSecs` 没有另行指定时，bash 命令可以运行、MCP 调用可以等待的秒数。
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 120;

/// `approvalTimeoutSecs` 没有另行指定时，人回答审批的时限，单位秒：足够长，让人能注意到 IM
/// 线程中的卡片；又足够短，让被遗忘的审批不会一直拖住任务。
const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 600;

/// 一天，`toolOutput.maxAgeDays` 的单位。
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// 在本机以 agent 的用户身份执行命令的内置执行环境：`execution` 没有指名其他执行环境时，config.toml
/// 指的就是它。
pub const LOCAL: &str = "local";

/// 在为每个会话启动的 Docker 容器中执行命令的内置执行环境，使用 [`ContainerSettings`] 的设置。
pub const CONTAINER: &str = "container";

/// `execution = "container"` 的容器设置，即 `[container]` 表；未设置的值使用执行环境的默认值。
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ContainerSettings {
    /// 容器模式下必填；镜像必须已经在本地。
    pub image: Option<String>,
    /// 执行命令所用的 `uid:gid`。
    pub user: Option<String>,
    /// 内存上限，Docker 的写法，例如 `1g`。
    pub memory: Option<String>,
    /// 容器中的最大进程数。
    pub pids_limit: Option<u32>,
    /// Docker 网络，例如 `bridge`（执行环境的默认值）或 `none`。
    pub network: Option<String>,
    /// 命令能否修改工作区；默认可写。
    pub workspace: Option<Access>,
    /// 命令能否修改容器的根文件系统；默认可写。
    pub rootfs: Option<Access>,
}

/// 外部 MCP 服务器，模型可以调用其中列出的工具，在宿主启动时连接。它的工具要询问人，
/// 在没有人能回答的地方被拒绝，除非 agent 的 `permissions.allow` 列出它们，或者该服务器受信任、
/// 可以声明哪些工具只读。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct McpServerSettings {
    /// ASCII 小写字母、数字与 `-`。它的工具以 `<name>__<tool>` 的名字提供给模型。
    pub name: String,
    /// 服务器的 MCP 端点（Streamable HTTP）。
    pub url: String,
    /// 作为 `Authorization: Bearer` 原样发送的 token；不设时不发送。
    /// 是凭据（[`Config::credentials`]）。
    pub token: Option<String>,
    /// 每个请求都原样发送的请求头，按名字。哪些值是凭据由 [`Config::credentials`] 说明。
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 要提供给模型的服务器工具，按服务器给它们的名字。
    pub tools: Vec<String>,
    /// 是否信任服务器的 `readOnlyHint`：它注解为只读的工具不经询问就运行（除非 agent 的
    /// `permissions.ask` 列出它），并视为没有副作用。
    #[serde(default)]
    pub trust_read_only: bool,
    /// 一次调用在没有回答也没有进度通知的情况下最多可以等多久，单位秒；不设时用 `toolTimeoutSecs`。
    /// 一直报告进度的调用受运行的超时与取消约束。
    pub timeout_secs: Option<u64>,
}

impl McpServerSettings {
    /// 连接服务器所用的设置：其条目中的每个键，调用以 `timeoutSecs` 为时限，否则以 `tool_timeout`
    /// 为时限，请求经 `proxy` 发送。
    fn server_config(&self, tool_timeout: Duration, proxy: &Proxy) -> ServerConfig {
        let Self {
            name,
            url,
            token,
            headers,
            tools,
            trust_read_only,
            timeout_secs,
        } = self;
        ServerConfig {
            token: token.clone(),
            headers: headers.clone().into_iter().collect(),
            trust_read_only: *trust_read_only,
            call_timeout: timeout_secs.map_or(tool_timeout, Duration::from_secs),
            proxy: proxy.clone(),
            ..ServerConfig::new(name.as_str(), url.as_str(), tools.clone())
        }
    }
}

/// 检查过的 `config.toml`：这个用户的每个 agent 运行所在的环境。宿主自己构建的配置中是最终的值：
/// 只有读取文件时才替换 `${NAME}` 占位符，但 [`ProviderSettings::api_key`] 例外，
/// 不论来自哪里都要展开。
#[derive(Debug)]
pub struct Config {
    /// 文件所在或应在的位置；没有主目录时为 `None`。
    pub path: Option<PathBuf>,
    /// 模型 ID，除非宿主或 `ZX_MODEL`
    /// 指定了一个（[`Application::from_environment`](crate::Application::from_environment)）。
    pub model: Option<String>,
    /// 推理模型思考的强度。
    pub reasoning: Option<Reasoning>,
    /// 每次回复的输出 token 上限。
    pub max_tokens: Option<u32>,
    /// bash 命令与 MCP 调用的默认超时，单位秒。
    pub tool_timeout_secs: Option<u64>,
    /// 工具调用等待人审批的时长，单位秒；无人回答的请求被拒绝。
    pub approval_timeout_secs: Option<u64>,
    /// 存放要从工具输出中脱敏的密钥的文件，或存放这类文件的目录；加载后是绝对路径。
    pub secret_files: Vec<PathBuf>,
    /// 怎样访问模型。
    pub provider: ProviderSettings,
    /// 执行命令和操作文件的工具在哪里运行：执行环境，按其登记的名字：[`LOCAL`]、[`CONTAINER`]，
    /// 或宿主登记的名字（[`Application::register_executor`](crate::Application::register_executor)）。
    pub execution: String,
    /// `execution` 为 [`CONTAINER`] 时使用。
    pub container: ContainerSettings,
    /// 启用 read_output 时长工具结果保存在哪里。
    pub tool_output: OutputStoreConfig,
    /// 关于模型的已知信息，按 ID（`[[models]]`）：上下文窗口与单价。
    pub models: HashMap<String, ModelMeta>,
    /// 外部 MCP 服务器。
    pub mcp: Vec<McpServerSettings>,
    /// 程序自己的连接怎样到达网络：到模型、MCP 服务器、聊天平台与追踪收集器的连接。`[proxy]`
    /// 给出代理，替换环境变量中的代理；没有它时，环境变量中的代理按 HTTP 客户端的读取方式生效。
    /// agent 执行的命令看到的是原样的环境。
    pub proxy: Proxy,
    /// 配置中的凭据：命令不继承它们的变量，它们的值以及这些变量的值都要从工具输出中脱敏。读取
    /// config.toml 时会列出它们：MCP 服务器的 token、引用变量的请求头值（原样写出的不算凭据），
    /// 以及带用户名或密码的代理，连同它们引用的变量。
    /// 自己构建配置的宿主要列出从值本身看不出来的部分：它取凭据所用的变量，以及携带凭据的请求头；
    /// token 与上述代理不论是否列出都会脱敏。API key 不在其中：装配会展开它，
    /// 并以同样的方式保护它及其引用的变量。宿主用
    /// [`Application::add_credentials`](crate::Application::add_credentials) 添加自己的凭据，例如
    /// IM 服务的 token。
    pub credentials: Credentials,
}

impl Default for Config {
    /// 文件不存在意味着什么：内置默认值，且没有文件。
    fn default() -> Self {
        Self {
            path: None,
            model: None,
            reasoning: None,
            max_tokens: None,
            tool_timeout_secs: None,
            approval_timeout_secs: None,
            secret_files: Vec::new(),
            provider: ProviderSettings::default(),
            execution: LOCAL.to_string(),
            container: ContainerSettings::default(),
            tool_output: OutputStoreConfig::new(DEFAULT_TOOL_OUTPUT_DIRECTORY),
            models: HashMap::new(),
            mcp: Vec::new(),
            proxy: Proxy::default(),
            credentials: Credentials::default(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawConfig {
    model: Option<String>,
    reasoning: Option<String>,
    max_tokens: Option<u32>,
    tool_timeout_secs: Option<u64>,
    approval_timeout_secs: Option<u64>,
    secret_files: Vec<PathBuf>,
    /// provider 的表，除 zx-app 取走的键外都由 provider 读取。
    provider: toml::Table,
    execution: Option<String>,
    container: ContainerSettings,
    tool_output: RawToolOutput,
    models: Vec<RawModel>,
    mcp: Vec<McpServerSettings>,
    /// 没有 `[proxy]` 表时为 `None`，代理交给环境变量决定。
    proxy: Option<RawProxy>,
}

/// `[proxy]`：程序自己的连接所用的代理，代替环境变量中的代理。
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawProxy {
    http: Option<String>,
    https: Option<String>,
    no_proxy: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawToolOutput {
    directory: Option<PathBuf>,
    threshold_bytes: Option<usize>,
    max_file_bytes: Option<usize>,
    max_age_days: Option<u32>,
}

/// 一个 `[[models]]` 条目。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RawModel {
    id: String,
    context_window: Option<u64>,
    cost: Option<ModelCost>,
    /// 模型接受的输入；没写时只有文本（pi: `input`，默认 `["text"]`）。
    input: Option<Vec<ModelInput>>,
}

/// `[[models]]` 条目声明模型接受的一种输入。
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ModelInput {
    Text,
    Image,
}

impl Config {
    /// 读取并检查 zx-agent 主目录（[`home`](super::home)）中的 config.toml；
    /// 没有主目录时为内置默认值。这正是
    /// [`Application::from_environment`](crate::Application::from_environment) 读取的文件，
    /// 供宿主在此之前启动的部件使用：它的聊天平台与追踪导出，它们经 [`proxy`](Self::proxy) 发送。
    pub fn from_environment() -> Result<Self> {
        match super::home()? {
            Some(home) => Self::load(&home.join(super::CONFIG_FILE)),
            None => Ok(Self::default()),
        }
    }

    /// 读取并检查 `path` 处的文件；不存在的文件视为空文件。文件中的路径相对于它所在的目录。
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            _ => Some(read_text(path)?),
        };
        Self::parse(text.as_deref(), path).with_context(|| format!("invalid {}", path.display()))
    }

    /// `text` 中的配置，即 `path` 处的文件；`None` 表示空文件。其中的占位符会被替换。
    fn parse(text: Option<&str>, path: &Path) -> Result<Self> {
        let (raw, credentials) = match text {
            Some(text) => {
                // 先按原样读取，这样错误能指出所在行。
                toml::from_str::<RawConfig>(text)?;
                let mut table: toml::Table = toml::from_str(text)?;
                let credentials = expand_table(&mut table, &holds)?;
                (toml::Value::Table(table).try_into()?, credentials)
            }
            None => (RawConfig::default(), Credentials::default()),
        };
        // 文件路径总有上级目录；没有时用根目录代替。
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        let mut config = raw.into_config(path, parent)?;
        config.credentials = credentials;
        config.validate()?;
        Ok(config)
    }

    /// bash 命令可以运行、没有 `timeoutSecs` 的 MCP 服务器调用可以等待多久：`toolTimeoutSecs`，
    /// 或其默认值。
    pub(crate) fn tool_timeout(&self) -> Duration {
        Duration::from_secs(self.tool_timeout_secs.unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS))
    }

    /// 工具调用等待人审批的时长：`approvalTimeoutSecs`，或其默认值。
    pub(crate) fn approval_timeout(&self) -> Duration {
        Duration::from_secs(self.approval_timeout_secs.unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS))
    }

    /// 连接每个 `[[mcp]]` 服务器所用的设置，按条目顺序：其条目中写的内容，没写 `timeoutSecs`
    /// 时调用以 [`tool_timeout`](Self::tool_timeout) 为时限，请求经 `[proxy]` 发送。
    pub(crate) fn mcp_servers(&self) -> impl Iterator<Item = ServerConfig> + '_ {
        let tool_timeout = self.tool_timeout();
        self.mcp
            .iter()
            .map(move |server| server.server_config(tool_timeout, &self.proxy))
    }

    /// 模型调用所配置 MCP 工具时用的名字，同时检查 `[[mcp]]` 条目：像 [`ServerConfig::validate`]
    /// 那样检查连接所用的设置（其错误写明服务器及其字段），以及只有 config.toml 才能表达的问题：
    /// 按键名报告为零的 `timeoutSecs`，以及两个同名的条目。
    pub(crate) fn mcp_tool_names(&self) -> Result<Vec<String>> {
        let mut servers = HashSet::new();
        let mut names = Vec::new();
        for (settings, server_config) in self.mcp.iter().zip(self.mcp_servers()) {
            let name = settings.name.as_str();
            // 放在检查设置之前，否则错误写出的会是设置中对应的字段名，而不是这个键。
            ensure!(
                settings.timeout_secs != Some(0),
                "MCP server {name}: timeoutSecs must be greater than zero"
            );
            names.extend(server_config.validate().map_err(anyhow::Error::msg)?);
            ensure!(servers.insert(name), "more than one MCP server is named {name:?}");
        }
        Ok(names)
    }

    /// 因其本身性质而属于凭据的值，不论来自文件还是宿主：每个 MCP 服务器的 token，
    /// 以及每个带用户名或密码的代理。
    pub(crate) fn credential_values(&self) -> Vec<String> {
        let tokens = self.mcp.iter().filter_map(|server| server.token.clone());
        let proxies = match &self.proxy {
            Proxy::Through(Proxies {
                http,
                https,
                no_proxy: _,
            }) => [http.clone(), https.clone()],
            Proxy::FromEnvironment | Proxy::Direct => [None, None],
        };
        tokens
            .chain(proxies.into_iter().flatten().filter(|url| carries_user(url)))
            .collect()
    }

    /// 检查每个值：[`load`](Self::load) 读完文件后检查的内容，
    /// 也是宿主自己构建的配置在投入使用之前必须通过的检查。错误写明存放该值的 config.toml 键。
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.model.as_deref().is_none_or(|model| !model.trim().is_empty()),
            "model must not be empty"
        );
        for (key, value) in [
            ("maxTokens", self.max_tokens.map(u64::from)),
            ("toolTimeoutSecs", self.tool_timeout_secs),
            ("approvalTimeoutSecs", self.approval_timeout_secs),
        ] {
            ensure!(value != Some(0), "{key} must be greater than zero");
        }
        ensure!(!self.execution.trim().is_empty(), "execution must not be empty");
        self.provider.validate(self.reasoning)?;
        for (id, meta) in &self.models {
            check_model(id, meta)?;
        }
        self.tool_output.validate().map_err(|error| tool_output_error(&error))?;
        // 没有镜像就不会启动容器，[container] 的其余设置也用不到。
        if self.execution == CONTAINER || self.container.image.is_some() {
            self.container.container_config()?;
        }
        self.mcp_tool_names()?;
        if let Proxy::Through(proxies) = &self.proxy {
            for (key, url) in [("proxy.http", &proxies.http), ("proxy.https", &proxies.https)] {
                if let Some(url) = url {
                    check_proxy(url).map_err(|error| anyhow::anyhow!("{key} {error}"))?;
                }
            }
        }
        Ok(())
    }
}

impl ContainerSettings {
    /// 执行命令的容器的设置：这些设置叠加在执行环境的默认值之上，并经过检查。错误写明 config.toml
    /// 的键，例如缺少 `container.image` 时。
    pub(crate) fn container_config(&self) -> Result<ContainerConfig> {
        let Self {
            image,
            user,
            memory,
            pids_limit,
            network,
            workspace,
            rootfs,
        } = self;
        let Some(image) = image else {
            bail!("execution = \"container\" needs container.image");
        };
        let mut config = ContainerConfig::new(image.as_str());
        if let Some(user) = user {
            config.user.clone_from(user);
        }
        if let Some(memory) = memory {
            config.memory.clone_from(memory);
        }
        if let Some(limit) = *pids_limit {
            config.pids_limit = limit;
        }
        if let Some(network) = network {
            config.network = network.parse().map_err(container_error)?;
        }
        if let Some(access) = *workspace {
            config.workspace_access = access;
        }
        if let Some(access) = *rootfs {
            config.rootfs_access = access;
        }
        config.validate().map_err(container_error)?;
        Ok(config)
    }
}

/// 执行环境拒绝的容器设置，以 config.toml 中的键来表述。
fn container_error(error: InvalidContainerConfig) -> anyhow::Error {
    let message = match error {
        InvalidContainerConfig::EmptyImage => "container.image must not be empty".to_string(),
        InvalidContainerConfig::EmptyUser => "container.user must not be empty".to_string(),
        InvalidContainerConfig::RootUser(user) => {
            format!("container.user {user:?} is root; commands must run as an unprivileged user")
        }
        InvalidContainerConfig::EmptyMemory => "container.memory must not be empty".to_string(),
        InvalidContainerConfig::ZeroPidsLimit => "container.pidsLimit must be greater than zero".to_string(),
        InvalidContainerConfig::EmptyNetwork => "container.network must not be empty".to_string(),
        InvalidContainerConfig::SharedNetwork(network) => format!(
            "container.network {network:?} would share a network namespace outside the sandbox; use bridge, none or a network of your own"
        ),
    };
    anyhow::anyhow!(message)
}

/// 长工具结果的存储拒绝的设置，以 config.toml 中的键来表述；在 config.toml 中阈值为 0
/// 表示什么都不存。
fn tool_output_error(error: &InvalidOutputStoreConfig) -> anyhow::Error {
    let message = match error {
        InvalidOutputStoreConfig::EmptyDirectory => "toolOutput.directory must not be empty".to_string(),
        InvalidOutputStoreConfig::MaxFileBytes(_) => {
            format!("toolOutput.maxFileBytes must be 1..={MAX_FILE_BYTES}")
        }
        InvalidOutputStoreConfig::ThresholdBytes { max_file_bytes, .. } => format!(
            "toolOutput.thresholdBytes must be 0, which keeps results inline, or {MIN_THRESHOLD_BYTES}..={max_file_bytes} (toolOutput.maxFileBytes)"
        ),
        // config.toml 给出的整天数永远不会太少；自己设置时长的宿主会收到这条报错。
        InvalidOutputStoreConfig::MaxAge(_) => {
            "toolOutput.maxAgeDays must be 0, which keeps the results, or at least 1".to_string()
        }
    };
    anyhow::anyhow!(message)
}

impl RawConfig {
    /// 这个文件描述的配置；`parent` 是它所在的目录。
    fn into_config(self, path: &Path, parent: &Path) -> Result<Config> {
        let Self {
            model,
            reasoning,
            max_tokens,
            tool_timeout_secs,
            approval_timeout_secs,
            secret_files: secrets,
            provider,
            execution,
            container,
            tool_output,
            models,
            mcp,
            proxy,
        } = self;
        let mut config = Config {
            path: Some(path.to_path_buf()),
            model,
            reasoning: parsed("reasoning", reasoning)?,
            max_tokens,
            tool_timeout_secs,
            approval_timeout_secs,
            secret_files: resolved_secret_files(secrets, parent)?,
            provider: ProviderSettings::from_table(provider)?,
            execution: execution.unwrap_or_else(|| LOCAL.to_string()),
            container,
            tool_output: tool_output.into_config(parent)?,
            models: HashMap::new(),
            mcp,
            proxy: proxy.map_or(Proxy::FromEnvironment, |RawProxy { http, https, no_proxy }| {
                Proxy::Through(Proxies { http, https, no_proxy })
            }),
            // 由展开了文件的调用方设置。
            credentials: Credentials::default(),
        };
        for model in models {
            ensure!(
                !config.models.contains_key(&model.id),
                "more than one [[models]] entry has the id {:?}",
                model.id
            );
            let input = model.input.unwrap_or_else(|| vec![ModelInput::Text]);
            ensure!(
                input.contains(&ModelInput::Text),
                "models.{}: input must include \"text\"",
                model.id
            );
            config.models.insert(
                model.id,
                ModelMeta {
                    context_window: model.context_window,
                    cost: model.cost,
                    takes_images: input.contains(&ModelInput::Image),
                },
            );
        }
        Ok(config)
    }
}

/// config.toml 中每个字符串存放的是什么：API key 留给装配，装配以 provider
/// 自己的变量为默认值展开它；MCP 服务器的 token 是凭据，引用了变量的请求头与服务器 URL、
/// 带用户名或密码的代理也是。
fn holds(keys: &[&str]) -> Holds {
    match keys {
        ["provider", "apiKey"] => Holds::Kept,
        ["mcp", "token"] => Holds::Credential,
        ["provider" | "mcp", "headers", _] | ["provider", "baseUrl"] | ["mcp", "url"] => Holds::Named,
        ["proxy", "http" | "https"] => Holds::Address,
        _ => Holds::Text,
    }
}

/// 检查关于模型 `id` 的已知信息：有 ID，以及 agent 也会拒绝的情况（`Agent::new`），这里以
/// config.toml 的键来表述：为零的上下文窗口，以及不是合法金额的单价（[`ModelCost::is_valid`]）。
fn check_model(id: &str, meta: &ModelMeta) -> Result<()> {
    ensure!(!id.trim().is_empty(), "models: an entry has no id");
    ensure!(
        meta.context_window != Some(0),
        "models.{id}: contextWindow must be greater than zero"
    );
    ensure!(
        meta.cost.is_none_or(|cost| cost.is_valid()),
        "models.{id}: prices must be zero or more, per million tokens"
    );
    Ok(())
}

/// 密钥文件，相对于 config.toml 所在的目录 `parent`。
fn resolved_secret_files(paths: Vec<PathBuf>, parent: &Path) -> Result<Vec<PathBuf>> {
    ensure!(
        paths.iter().all(|path| !path.as_os_str().is_empty()),
        "secretFiles: an entry must not be empty"
    );
    Ok(paths.into_iter().map(|path| parent.join(path)).collect())
}

impl RawToolOutput {
    /// 叠加在默认值之上的设置：位于每个会话工作目录中的 [`DEFAULT_TOOL_OUTPUT_DIRECTORY`]，
    /// 或显式给出的目录（相对于 `parent`）；阈值为零时什么都不存，时长为零时结果一直保留。
    fn into_config(self, parent: &Path) -> Result<OutputStoreConfig> {
        let Self {
            directory,
            threshold_bytes,
            max_file_bytes,
            max_age_days,
        } = self;
        let mut config = OutputStoreConfig::new(DEFAULT_TOOL_OUTPUT_DIRECTORY);
        if let Some(path) = directory {
            // 在这里检查：空路径与 `parent` 拼接后会指向 `parent` 本身。
            ensure!(!path.as_os_str().is_empty(), "toolOutput.directory must not be empty");
            config.directory = parent.join(path);
        }
        if let Some(bytes) = threshold_bytes {
            config.threshold_bytes = (bytes > 0).then_some(bytes);
        }
        if let Some(bytes) = max_file_bytes {
            config.max_file_bytes = bytes;
        }
        if let Some(days) = max_age_days {
            config.max_age = (days > 0).then(|| Duration::from_secs(u64::from(days) * SECONDS_PER_DAY));
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests;
