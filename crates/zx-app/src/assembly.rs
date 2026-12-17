//! 由配置做出的 agent：config.toml、agent 文件、宿主启动时在它们之上的设定（[`Overrides`]），
//! 加上宿主自己添加的部件。每个宿主都在这里经 [`Application`] 构建 agent；这里的代码不知道命令行、
//! 终端与协议。
//!
//! - `settings`：叠加了宿主所给模型与环境变量的 config.toml、其中的凭据，以及要脱敏的密钥文件
//! - `mcp`：config.toml 中的 MCP 服务器，每个进程只连接一次，供所有会话使用
//! - `provider`：agent 的 provider，由按 config.toml 所给名字登记的工厂构建
//! - `agent`：宿主构建的 agent，以及用它创建或恢复的会话
//! - `skills`：read_skill，agent 为自己的 skills 注册它
//! - `setup`：每个会话自己得到的东西：执行环境、在其上工作的工具、长工具结果的存储，
//!   以及描述其目录的提示词段落
//! - `execution`：会话的命令在哪里执行：按 config.toml 所给名字登记的执行环境工厂；
//!   宿主不另外注册时，为本机或 Docker 容器
//! - `place`：宿主把会话存在哪里：内存、单个文件或主目录

mod agent;
mod execution;
mod mcp;
mod place;
mod provider;
mod settings;
mod setup;
mod skills;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use zx_agent::ai::{ModelMeta, Reasoning};
use zx_agent::builtin::redact::{MIN_SECRET_CHARS, short_secret_files};
use zx_agent::builtin::tools::FileMutationQueue;
use zx_agent::compaction::Summarizer;
use zx_agent::hooks::Hook;
use zx_agent::policy::ToolPolicy;
use zx_agent::tools::Tool;
use zx_agent::transcript::TranscriptHeader;
use zx_util::registry::Registry;

pub use self::agent::{Approvals, ConfiguredAgent};
pub use self::execution::{ExecutorFactory, ExecutorSession};
pub use self::place::SessionPlace;
pub use self::provider::{ProviderFactory, ProviderInput};
pub use self::settings::NoModel;
use self::settings::{Settings, all_secret_files, checked_secret_files};
use crate::config::{Config, Credentials, cost_budget};
use crate::otel::TraceHook;

/// 一个进程里各 agent 共用、只读取和连接一次的东西：叠加了宿主设定的配置、MCP 服务器、
/// 要脱敏的密钥文件、命令不能看到的变量与追踪导出。它为每个存放会话的地方构建一个
/// [`ConfiguredAgent`]，宿主自己的存储也算一处（[`SessionPlace::from_store`]）；
/// 启动时不打开任何会话。
///
/// 宿主用三种动词给出自己的部件：`add_*` 在装配自带的部件旁再加一个（工具、每个会话自己的工具、
/// 钩子、策略、提示词段落、凭据），`set_*` 替换已有的那一个（摘要器、追踪导出），`register_*`
/// 登记一个由 config.toml 按名字选用的部件（provider、执行环境）。它们与内置部件同等对待；
/// 名字已被其他部件占用时，[`build`](Self::build) 失败。
pub struct Application {
    settings: Settings,
    /// 宿主在 agent 之上的设定：工作目录、工具、预算与哪些调用要询问。
    overrides: Overrides,
    /// config.toml 中各 MCP 服务器的工具，每个进程只连接一次，供所有会话使用，提供给每个 agent，按
    /// `[[mcp]]` 的顺序排列；没有 `[[mcp]]` 时为空。哪些要询问取决于 agent，所以由每个 agent
    /// 在构建时决定：依据工具名，以及以 `trustReadOnly`
    /// 受信任的服务器声明了哪些只读（[`Effects::ReadOnly`](zx_agent::tools::Effects::ReadOnly)）。
    mcp_tools: Vec<Arc<dyn Tool>>,
    /// 内容要从工具输出中脱敏的文件：`ZX_SECRET_FILES` 与 config.toml 中的文件。
    secret_files: Vec<PathBuf>,
    /// 启动时要告知的事，交给宿主显示：[`notices`](Self::notices)。
    notices: Vec<String>,
    /// 配置之外宿主的凭据：[`add_credentials`](Self::add_credentials)。
    credentials: Credentials,
    /// 宿主导出追踪时，把每个会话的运行导出为追踪的钩子。
    traces: Option<TraceHook>,
    /// 宿主加给每个会话的提示词段落，形式为 `(name, content)`。
    host_sections: Vec<(String, String)>,
    /// 宿主自己的工具，与内置工具一样，在 agent 启用的地方提供。
    tools: Vec<Arc<dyn Tool>>,
    /// 为每个会话做出宿主工具的部件，在每个会话中提供。
    session_tools: Vec<Arc<dyn SessionTools>>,
    /// 宿主自己的钩子与策略，按名字，排在装配自带的之后。
    hooks: Vec<(String, Arc<dyn Hook>)>,
    policies: Vec<(String, Arc<dyn ToolPolicy>)>,
    /// 宿主给出时，代替 agent 的模型生成摘要的部件。
    summarizer: Option<Arc<dyn Summarizer>>,
    /// config.toml 可以在 `provider.api` 中指名的 provider，以及可以在 `execution`
    /// 中指名的执行环境：先是内置的，再是宿主的。
    providers: Registry<dyn ProviderFactory>,
    executors: Registry<dyn ExecutorFactory>,
    /// 每个文件的修改队列，所有会话的文件工具都在其中排队，这样两个会话永远不会覆盖对方的编辑。
    file_queue: Arc<FileMutationQueue>,
}

impl Application {
    /// 以宿主给出的 `config` 连接，并在其上叠加 `overrides`。`home` 只是 agent
    /// 文件所在的地方（`agents/`）：不从中读取 config.toml，也不读取 `ZX_MODEL`、`ZX_BASE_URL` 与
    /// `ZX_SECRET_FILES`。配置中是最终的值（[`Config`]），
    /// 其中的凭据与文件中的一样受到保护（[`Config::credentials`]）。
    ///
    /// 以下情况失败：配置被 [`Config::validate`] 拒绝、没有模型（[`NoModel`]）、[`Overrides`]
    /// 无效、某个 MCP 服务器无法使用、某个密钥文件无法使用。
    pub async fn from_config(config: Config, home: Option<PathBuf>, overrides: Overrides) -> Result<Self> {
        let settings = Settings::over(overrides.model.clone(), None, config, home)?;
        let secret_files = checked_secret_files(settings.config.secret_files.clone())?;
        Self::connect(settings, secret_files, overrides).await
    }

    /// 以环境的配置连接：zx-agent 主目录（[`config::home`](crate::config::home)）中的 config.toml，
    /// 读取时替换其 `${NAME}` 占位符，并在 agent 之上叠加 `overrides`。模型取
    /// [`Overrides::model`]，其次 `ZX_MODEL`，再次 config.toml；provider 的地址取 `ZX_BASE_URL`，
    /// 其次 config.toml，再次 provider 自己的默认值；除 config.toml 中的文件外，`ZX_SECRET_FILES`
    /// 中的文件也要脱敏。
    ///
    /// 失败条件与 [`from_config`](Self::from_config) 相同，另外主目录或 config.toml
    /// 无法读取时也失败。
    pub async fn from_environment(overrides: Overrides) -> Result<Self> {
        let settings = Settings::from_environment(overrides.model.clone())?;
        let secret_files = all_secret_files(&settings.config.secret_files)?;
        Self::connect(settings, secret_files, overrides).await
    }

    /// 两种启动方式在检查完 `settings` 与 `secret_files` 之后共用的部分：检查 `overrides`、连接 MCP
    /// 服务器，并记下启动时要告知的事。
    async fn connect(settings: Settings, secret_files: Vec<PathBuf>, overrides: Overrides) -> Result<Self> {
        // 与 agent 文件中一样拒绝；工具与它所替换的 agent 一起检查。
        if let Some(amount) = overrides.cost_budget {
            cost_budget(amount)?;
        }
        let (mcp_tools, mut notices) = mcp::connect(&settings.config).await?;
        if overrides.asking == Asking::Never {
            notices.insert(0, SKIPPED_APPROVALS.to_string());
        }
        let executors = execution::built_in(&settings.config.container);
        notices.extend(execution::unused_container_notice(&settings.config));
        for file in short_secret_files(&secret_files) {
            notices.push(format!(
                "[secret] {}: the value is shorter than {MIN_SECRET_CHARS} characters; it is still redacted, and so is every other occurrence of the same text in tool output",
                file.display()
            ));
        }
        Ok(Self {
            settings,
            overrides,
            mcp_tools,
            secret_files,
            notices,
            credentials: Credentials::default(),
            traces: None,
            host_sections: Vec::new(),
            tools: Vec::new(),
            session_tools: Vec::new(),
            hooks: Vec::new(),
            policies: Vec::new(),
            summarizer: None,
            providers: provider::built_in(),
            executors,
            file_queue: Arc::default(),
        })
    }

    /// 经宿主的追踪钩子 `traces` 导出每个会话的运行；`None` 不导出任何东西，
    /// 例如宿主没有可导出的收集器时。
    /// 导出由宿主开始和结束（[`with_telemetry`](crate::shutdown::with_telemetry)）；这里不安装它。
    pub fn set_traces(mut self, traces: Option<TraceHook>) -> Self {
        self.traces = traces;
        self
    }

    /// 用 `summarizer` 代替 agent 的模型生成摘要。
    pub fn set_summarizer(mut self, summarizer: Arc<dyn Summarizer>) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    /// 在 API key 与配置中的凭据之外添加 `credentials`，例如 IM 服务各平台的 token，
    /// 与那些凭据一样受到保护（[`Config::credentials`]）。
    pub fn add_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials.extend(credentials);
        self
    }

    /// 把段落 `name` 加进每个会话的提示词，排在装配给出的段落之后：模型应当了解的宿主自身的情况，
    /// 例如它的回答怎样到达人。agent 的说明不提任何宿主，这样一个 agent 可以服务所有宿主。
    pub fn add_prompt_section(mut self, name: &str, content: &str) -> Self {
        self.host_sections.push((name.into(), content.into()));
        self
    }

    /// 添加 `tool`，与内置工具一样：在 agent 的 `tools` 启用它的地方提供，在其 `permissions.ask`
    /// 列出它的地方询问。它也必须像内置工具一样自己限制输出，并在调用被取消时停止；
    /// 它的返回值同样要经过脱敏，agent 启用 read_output 时也同样进入长结果的存储。
    pub fn add_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.push(tool);
        self
    }

    /// 让 `tools` 根据会话的头部为每个会话做出工具：作用于会话所涉对象的宿主工具，
    /// 例如会话标签所指的那个对话。不论 agent 的 `tools` 启用了什么，它们在每个会话中都提供，除非
    /// agent 的 `permissions.ask` 列出它们，否则直接运行；`permissions.deny` 拒绝它们。
    /// 与内置工具一样，每个工具自己限制输出，并在调用被取消时停止。
    pub fn add_session_tools(mut self, tools: Arc<dyn SessionTools>) -> Self {
        self.session_tools.push(tools);
        self
    }

    /// 以 `name` 添加 `hook`，排在装配在它声明的层级中的钩子之后。
    /// 脱敏在默认层级的所有钩子之后运行，所以钩子无法把密钥带回来。
    pub fn add_hook(mut self, name: &str, hook: Arc<dyn Hook>) -> Self {
        self.hooks.push((name.into(), hook));
        self
    }

    /// 以 `name` 添加 `policy`。所有策略中最严的结论成立，所以策略可以收紧 agent
    /// 的权限所允许的范围，但不能放宽。
    pub fn add_policy(mut self, name: &str, policy: Arc<dyn ToolPolicy>) -> Self {
        self.policies.push((name.into(), policy));
        self
    }

    /// 以 `name` 登记 `factory`，`name` 即选用它的 `provider.api` 的值。`openai` 与 `anthropic`
    /// 是内置的；工厂用 `[provider]` 中 zx-app 自己不读的键构建 provider，并检查这些键。
    pub fn register_provider(mut self, name: &str, factory: Arc<dyn ProviderFactory>) -> Self {
        self.providers.register(name, factory);
        self
    }

    /// 以 `name` 登记 `factory`，`name` 即选用它的 `execution` 的值。`local` 与 `container`
    /// 是内置的；工厂为每个会话启动执行环境，agent 中执行命令和操作文件的工具都经由它工作。
    pub fn register_executor(mut self, name: &str, factory: Arc<dyn ExecutorFactory>) -> Self {
        self.executors.register(name, factory);
        self
    }

    /// 为 `model`（通常是 [`Self::model`]）装配名为 `name` 的 agent，其会话存放在 `place`，
    /// 与宿主的其他 agent 共用启动时读取和连接的东西。这个 agent 是 zx-agent 主目录中用户的
    /// `agents/<name>.md`；没有这个文件时，是同名的内置
    /// agent（[`Builtin::name`](crate::config::Builtin::name)）。名字由宿主选择，有多个 agent
    /// 时取自宿主自己的配置，例如 zx-im 为每个聊天选择；项目内容不能选择。启动时读取；
    /// 每个会话在创建或打开时得到自己的执行环境。
    ///
    /// 以下情况失败：名字含字母、数字、`-` 与 `_` 以外的字符；名字既不是内置 agent 的名字，
    /// 也没有对应的文件；agent 文件或工具设置无法使用；有花费预算却没有单价；provider 设置无效；
    /// provider 或执行环境没有登记工厂；在本机执行命令时 agent 批准所有调用；在本机以 root
    /// 身份跳过审批；宿主的部件与已有部件重名。
    pub fn build(
        &self,
        name: &str,
        model: &str,
        place: &SessionPlace,
        approvals: Approvals<'_>,
    ) -> Result<ConfiguredAgent> {
        ConfiguredAgent::build(self, name, model, place, approvals)
    }

    /// 启动时确定的模型 ID，确定方式见 [`from_environment`](Self::from_environment)。
    pub fn model(&self) -> &str {
        &self.settings.model
    }

    /// config.toml 的 `[[models]]` 是否给出了 `model` 的单价；没有单价就无法计算它的花费。
    pub fn has_prices(&self, model: &str) -> bool {
        self.settings
            .config
            .models
            .get(model)
            .is_some_and(|meta| meta.cost.is_some())
    }

    /// config.toml 的 `[[models]]` 对每个模型的描述，按 ID 索引；一个都没列出时为空。
    pub fn models(&self) -> &HashMap<String, ModelMeta> {
        &self.settings.config.models
    }

    /// config.toml 设置的推理强度；没设时为 `None`。
    pub fn reasoning(&self) -> Option<Reasoning> {
        self.settings.config.reasoning
    }

    /// 请求没有指定目录时新会话的工作目录：[`Overrides::cwd`]；`None` 表示当前目录。
    pub fn cwd(&self) -> Option<&Path> {
        self.overrides.cwd.as_deref()
    }

    /// 启动时要告知的事，不含密钥，交给宿主显示或记录：审批已跳过、连接了哪些 MCP 服务器、
    /// 执行环境用不到的 `[container]` 设置，以及值很短的密钥文件。
    pub fn notices(&self) -> &[String] {
        &self.notices
    }
}

/// 宿主为每个会话单独给出的工具（[`Application::add_session_tools`]），根据会话所涉的对象做出，
/// 例如在会话标签所指的对话中发消息的工具。
pub trait SessionTools: Send + Sync {
    /// [`tools`](Self::tools) 做出的工具的名字，agent 的权限可以列出它们。
    fn names(&self) -> Vec<String>;

    /// `header` 所描述会话的工具：[`names`](Self::names) 中的一部分，或者没有。
    fn tools(&self, header: &TranscriptHeader) -> Vec<Arc<dyn Tool>>;
}

/// 宿主启动时在 config.toml 与 agent 之上的设定，例如程序的参数：`None` 与 [`Asking::AsConfigured`]
/// 保持原值。
#[derive(Default)]
pub struct Overrides {
    /// 模型 ID，覆盖配置中的（[`Application::from_environment`]）。
    pub model: Option<String>,
    /// 哪些工具调用在执行前询问，覆盖 agent 的权限。
    pub asking: Asking,
    /// 新会话的工作目录；没有时为当前目录。
    pub cwd: Option<PathBuf>,
    /// 启用的工具，按名字，代替 agent 的：每个名字去掉两端空白，空的丢弃。
    pub tools: Option<Vec<String>>,
    /// 每次运行的模型请求数，失败的尝试也算。
    pub max_model_requests: Option<u32>,
    /// 每次运行的墙钟时间上限，单位秒；0 取消 agent 的上限。
    pub timeout_secs: Option<u64>,
    /// 每次运行的 token 数；0 取消 agent 的预算。
    pub token_budget: Option<u64>,
    /// 每次运行的花费，单位与配置的单价相同；0 取消 agent 的预算。与 agent 文件中一样，
    /// 负数或非有限的金额被拒绝。
    pub cost_budget: Option<f64>,
}

/// 哪些工具调用在执行前请求审批。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Asking {
    /// agent 的权限要求询问的工具、权限未允许的 MCP 服务器工具，以及在有人回答时，除自动批准之外的
    /// bash 命令。
    #[default]
    AsConfigured,
    /// 都不询问，与 agent 批准所有调用（`permissions.approveAll`）时一样，此时 agent 的
    /// `permissions.ask` 也可以列出工具；与它不同的是，不论命令在哪里执行都可以，只有以 root
    /// 身份运行时要求执行环境隔离命令。被拒绝的工具与命令仍然被拒绝。
    Never,
}

/// 跳过审批的启动（[`Asking::Never`]）给出的提示。
const SKIPPED_APPROVALS: &str = "[danger] approvals are skipped: every tool call runs without asking, bash commands on this machine unless execution isolates them; only the agent's deny rules still apply";

/// 新会话的工作目录，即头部记录的目录：`cwd` 或当前目录，取真实路径。
/// 本机执行与容器执行以同样的方式记录目录，容器把工作区挂载在这个路径上。
///
/// 目录无法解析或不是目录时失败。
pub fn resolve_cwd(cwd: Option<&Path>) -> Result<PathBuf> {
    let asked = match cwd {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir().context("cannot find the current directory")?,
    };
    let cwd = asked
        .canonicalize()
        .with_context(|| format!("cannot resolve the working directory {}", asked.display()))?;
    anyhow::ensure!(
        cwd.is_dir(),
        "the working directory is not a directory: {}",
        cwd.display()
    );
    Ok(cwd)
}
