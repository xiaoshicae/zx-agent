//! 宿主构建的 agent：在设置所定的环境中，agent 文件叠加宿主的 [`Overrides`]，加上每个 agent
//! 都注册的 provider、策略与钩子、宿主自己的部件，以及宿主用它创建或打开的会话。
//!
//! agent 文件在这里加载，宿主构建的每个 agent 加载一次，依赖它的一切也在这里决定，
//! 例如它启用宿主的哪些工具、MCP 服务器的哪些工具要询问。属于单个会话的部分在 `setup` 中。
//!
//! - `approvals`：哪些调用在执行前询问，只决定一次，供策略和告知模型的提示词段落共用

mod approvals;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use zx_ai::{PREAMBLE, Provider, SystemPrompt};
use zx_core::hooks::HookChain;
use zx_core::policy::{ApprovalMode, PolicyChain, PolicyDecision};
use zx_core::tools::Tool;
use zx_core::{Agent, AgentConfig, Session, SessionOptions};

use self::approvals::{APPROVALS, Asked, Offered};
use super::execution::ExecutorFactory;
use super::provider::ProviderInput;
use super::setup::{self, PerSession, SPILL_OUTPUTS};
use super::skills::ReadSkillTool;
use super::{Application, Asking, Overrides, SessionPlace, resolve_cwd};
use crate::builtin::continuation::ContinueOnLength;
use crate::builtin::policy::{AutoApprove, CommandPolicy, Rule, RuleMatcher, RulePolicy};
use crate::builtin::redact::RedactSecrets;
use crate::builtin::tools::BASH;
use crate::config::{
    AgentDefinition, Credentials, HostTools, ModelRequestLimit, Permissions, READ_SKILL, RawLimits, Skill,
    Unexpandable, env_value, expand, known_tool, variables,
};
use crate::otel;

/// 装配注册的钩子与策略的名字，显示在 `hook_failed` 事件、追踪与策略错误中。
const CONTINUE_ON_LENGTH: &str = "continue_on_length";
const REDACT_SECRETS: &str = "redact_secrets";
const TRACE_EXPORT: &str = "trace_export";
const COMMAND_POLICY: &str = "command_policy";
const AGENT_PERMISSIONS: &str = "agent_permissions";
const BASH_APPROVAL: &str = "bash_approval";
/// 装配的钩子的名字，包括每个会话的长结果存储所用的那个：宿主的钩子不能使用这些名字。
const BUILT_IN_HOOKS: [&str; 4] = [CONTINUE_ON_LENGTH, REDACT_SECRETS, TRACE_EXPORT, SPILL_OUTPUTS];
/// 装配的策略的名字：宿主的策略不能使用这些名字。
const BUILT_IN_POLICIES: [&str; 3] = [COMMAND_POLICY, AGENT_PERMISSIONS, BASH_APPROVAL];

/// agent 会话中的工具调用需要审批时由谁回答。
#[derive(Clone, Copy)]
pub enum Approvals<'a> {
    /// 没有人，用于无人值守的运行：策略要求询问的调用被拒绝。
    Nobody,
    /// 一个人，在 config.toml 的审批超时内回答。每条 bash 命令都先询问，agent 自动批准的除外；agent
    /// 批准所有调用或宿主跳过审批（[`Asking::Never`]）时一条也不询问，此时其他调用也都不询问；
    /// 其他工具按 agent 的权限处理。文本是 bash
    /// 命令的审批请求向回答者给出的理由（`approval_requested` 的 `reason`），例如 "shell commands
    /// require approval in the chat"；对 agent 的自动批准未覆盖的命令，请求还会说明未覆盖之处。
    Person(&'a str),
}

/// 由 config.toml 与 agent 文件配置、叠加了宿主设定的 agent，以及存放其会话的 [`SessionPlace`]；
/// 另附宿主要显示的信息，例如它的名字与不经询问就执行的命令。
pub struct ConfiguredAgent {
    agent: Agent,
    provider: Arc<dyn Provider>,
    name: String,
    /// [`auto_approve_commands`](Self::auto_approve_commands)。
    auto_approve_commands: Option<Vec<String>>,
    /// [`isolates_commands`](Self::isolates_commands)。
    isolates_commands: bool,
    /// [`hidden_env`](Self::hidden_env)。
    hidden_env: Vec<String>,
    /// [`notices`](Self::notices)。
    notices: Vec<String>,
    place: SessionPlace,
    /// 请求没有指定目录时新会话的工作目录：[`Overrides::cwd`]。
    cwd: Option<PathBuf>,
}

impl ConfiguredAgent {
    /// `app` 中名为 `name` 的 agent，向 `model` 发请求，会话存放在 `place`，与 `app`
    /// 共用它读取和连接的东西。启动时读取；此时还没有会话。
    ///
    /// 失败条件与 [`Application::build`] 相同。
    pub(super) fn build(
        app: &Application,
        name: &str,
        model: &str,
        place: &SessionPlace,
        approvals: Approvals<'_>,
    ) -> Result<Self> {
        let config = &app.settings.config;
        let host = host_tools(app);
        check_names(app, &host)?;
        let AgentDefinition {
            name,
            instructions,
            tools: enabled,
            permissions,
            limits,
            max_continuations,
            context,
            skills,
            compaction,
        } = load_agent(app, name, &host)?;
        // 没有单价时每个回复的花费都是零，预算永远不会停止运行。
        anyhow::ensure!(
            limits.cost_budget.is_none() || app.has_prices(model),
            "a cost budget needs the prices of the model {model:?}: add them to [[models]] in config.toml"
        );
        let models = config.models.clone();
        let executor_factory = executor_factory(app, &permissions)?;
        let (provider, key_credentials) = provider(app)?;
        let credentials = credentials(app, key_credentials);
        let auto_approve_commands = permissions.allowed_commands();
        let offered = Offered {
            enabled: &enabled,
            session: &host.session,
            mcp: &app.mcp_tools,
        };
        let asked = Asked::new(app.overrides.asking, &permissions, &offered);
        let approvals_section = asked.section(approvals, &auto_approve_commands);
        let isolates_commands = executor_factory.isolates();
        let notices = asked.notices(approvals, &permissions, executor_factory.as_ref());
        let (policies, approval_mode) = policies(app, &permissions, &asked, approvals);
        let hooks = hooks(app, max_continuations, &credentials);
        let skills = skills_tool(skills, &enabled);
        let role = AgentConfig {
            system_prompt: SystemPrompt::new(&instructions).with_section(APPROVALS, &approvals_section),
            tools: shared_tools(app, &enabled),
            max_tokens: config.max_tokens,
            reasoning: config.reasoning,
            hooks,
            policies,
            approval_mode,
            models,
            limits,
            retry: config.provider.retry.clone(),
            compaction,
            summarizer: app.summarizer.clone(),
            store: place.store(),
            session_setup: Some(Arc::new(PerSession {
                enabled_tools: enabled,
                context,
                skills,
                executor_factory,
                hidden_env: credentials.variables.clone(),
                tool_timeout: config.tool_timeout(),
                tool_output: config.tool_output.clone(),
                place: place.clone(),
                file_queue: Arc::clone(&app.file_queue),
                host_sections: app.host_sections.clone(),
                session_tools: app.session_tools.clone(),
            })),
            ..AgentConfig::new(Arc::clone(&provider), model)
        };
        Ok(Self {
            agent: Agent::new(role)?,
            provider,
            name,
            auto_approve_commands: match asked {
                Asked::Nothing => None,
                Asked::Tools { .. } => Some(auto_approve_commands),
            },
            isolates_commands,
            hidden_env: credentials.variables,
            notices,
            place: place.clone(),
            cwd: app.overrides.cwd.clone(),
        })
    }

    /// 装配好的内核 agent，用于发送输入、列出和关闭会话。
    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    /// 所配置角色的名字，供宿主显示。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// provider，供切换会话模型的宿主使用。
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// agent 自动批准的命令前缀：匹配的 bash 命令不经询问就执行，其余命令都要询问回答审批的人；
    /// 没有命令要询问时为 `None`，因为所有调用都已被 agent 或宿主批准（[`Asking::Never`]）。
    /// 供宿主显示。
    pub fn auto_approve_commands(&self) -> Option<&[String]> {
        self.auto_approve_commands.as_deref()
    }

    /// 执行环境是否在本机之外执行命令，即在容器之类的隔离环境中（[`ExecutorFactory::isolates`]）。
    /// 供宿主显示。
    pub fn isolates_commands(&self) -> bool {
        self.isolates_commands
    }

    /// agent 的命令不能看到的变量：API key 与其他凭据的变量。宿主自己运行程序时同样去掉它们。
    pub fn hidden_env(&self) -> &[String] {
        &self.hidden_env
    }

    /// 宿主在第一次运行前告诉用户一次的关于 agent 的事：没有人回答审批且执行环境不隔离命令时，bash
    /// 命令会不经任何人询问就在本机执行。没有要说的时为空。
    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    /// agent 存放会话的地方，供列出会话或显示会话文件的宿主使用。
    pub fn place(&self) -> &SessionPlace {
        &self.place
    }

    /// 打开一个已存储的会话；无法打开时，错误中写明它的文件。
    pub async fn open(&self, id: &str) -> Result<Session> {
        match self.agent.open_session(id).await {
            Ok(session) => Ok(session),
            Err(error) => Err(self.place.naming_file(id, error).await),
        }
    }

    /// 新会话的工作目录：请求指定了项目目录时为 `cwd`，否则为 [`Overrides::cwd`]，
    /// 再否则为当前目录，取真实路径。
    ///
    /// 该目录无法解析或不是目录时失败。
    pub fn new_session_cwd(&self, cwd: Option<&Path>) -> Result<PathBuf> {
        resolve_cwd(cwd.or(self.cwd.as_deref()))
    }

    /// 在 `cwd` 中创建会话，否则在 [`Overrides::cwd`] 或进程的当前目录中。
    ///
    /// 读取项目的说明，并启动会话的执行环境（例如容器）；无法启动时，在创建会话文件之前报告。
    pub async fn create(&self, cwd: Option<&Path>) -> Result<Session> {
        // 解析目录只是两次同步读取元数据。
        let options = SessionOptions::new(self.new_session_cwd(cwd)?);
        self.agent.create_session(options).await
    }
}

/// 宿主自己的工具与它给每个会话的工具的名字，agent 可以列出它们。
fn host_tools(app: &Application) -> HostTools {
    HostTools {
        own: app.tools.iter().map(|tool| tool.name().to_string()).collect(),
        session: app.session_tools.iter().flat_map(|tools| tools.names()).collect(),
    }
}

/// agent 的所有会话共用的工具：先是 agent 的 `enabled`
/// 工具列出的宿主工具（与列出内置工具的方式相同），再是每个 agent 都提供的 MCP 服务器工具。
fn shared_tools(app: &Application, enabled: &[String]) -> Vec<Arc<dyn Tool>> {
    app.tools
        .iter()
        .filter(|tool| enabled.iter().any(|name| name == tool.name()))
        .chain(&app.mcp_tools)
        .cloned()
        .collect()
}

/// 拒绝与已有部件重名的宿主部件。provider 或执行环境不能以已被占用的名字登记。
/// 宿主的工具不能与内置工具同名，因为会话到创建时才得到内置工具；其他同名的工具由内核在创建 agent
/// 时拒绝。宿主的钩子不能与内置钩子或它的其他钩子同名，策略之间也一样：
/// 内核的钩子链与策略链靠名字区分它们。宿主的提示词段落与装配的段落并列添加，所以不能与那些段落、
/// agent 的说明或宿主的其他段落同名。
fn check_names(app: &Application, host: &HostTools) -> Result<()> {
    app.providers.check_names().map_err(anyhow::Error::msg)?;
    app.executors.check_names().map_err(anyhow::Error::msg)?;
    for name in host.own.iter().chain(&host.session) {
        anyhow::ensure!(
            !known_tool(name),
            "the host's tool {name:?} has the name of a built-in tool"
        );
    }
    let mut hooks: HashSet<&str> = BUILT_IN_HOOKS.into();
    let mut policies: HashSet<&str> = BUILT_IN_POLICIES.into();
    for (name, _) in &app.hooks {
        anyhow::ensure!(
            hooks.insert(name),
            "the host's hook {name:?} has a name that a built-in hook or another of the host's hooks goes by"
        );
    }
    for (name, _) in &app.policies {
        anyhow::ensure!(
            policies.insert(name),
            "the host's policy {name:?} has a name that a built-in policy or another of the host's policies goes by"
        );
    }
    let mut sections: HashSet<&str> = setup::SECTION_NAMES.into_iter().chain([PREAMBLE, APPROVALS]).collect();
    for (name, _) in &app.host_sections {
        anyhow::ensure!(
            sections.insert(name),
            "the host's prompt section {name:?} has a name that the agent's instructions, a section of the assembly or another of the host's goes by"
        );
    }
    Ok(())
}

/// config.toml 在 `execution` 中指名的执行环境的工厂。没有这个工厂时失败；agent 的 `permissions`
/// 批准所有调用而工厂不隔离命令时也失败。
fn executor_factory(app: &Application, permissions: &Permissions) -> Result<Arc<dyn ExecutorFactory>> {
    let name = &app.settings.config.execution;
    let factory = app
        .executors
        .get(name)
        .map_err(|error| anyhow::anyhow!("execution: {error}"))?;
    anyhow::ensure!(
        !permissions.approve_all || factory.isolates(),
        "permissions.approveAll needs execution = \"container\" in config.toml, or another executor that isolates commands: without a sandbox, every command would run on this machine unasked"
    );
    unasked_as_root(app.overrides.asking, factory.as_ref(), current_user())?;
    Ok(Arc::clone(factory))
}

/// 本进程以谁的身份运行，关系到它的命令能改动什么。
#[derive(Clone, Copy, PartialEq, Eq)]
enum User {
    /// root，其命令能改动本机上的任何东西。
    Root,
    Other,
}

/// 本进程运行时的用户：有效用户 ID 为 0 时是 root。
fn current_user() -> User {
    #[cfg(unix)]
    {
        // SAFETY: geteuid 不接受参数，不访问内存，也不会失败。
        if unsafe { libc::geteuid() } == 0 {
            return User::Root;
        }
    }
    User::Other
}

/// `user` 是 root、跳过了审批且 `factory` 不隔离命令时失败：否则每条命令都会不经询问、以 root
/// 身份在本机执行。
fn unasked_as_root(asking: Asking, factory: &dyn ExecutorFactory, user: User) -> Result<()> {
    anyhow::ensure!(
        asking == Asking::AsConfigured || user == User::Other || factory.isolates(),
        "approvals cannot be skipped as root where commands run on this machine: run as another user, or set execution = \"container\" in config.toml"
    );
    Ok(())
}

/// config.toml 的 provider，由为其 `provider.api` 登记的工厂构建，以及其 API key 的凭据：
/// `provider.apiKey`，否则为 provider 自己的变量。
fn provider(app: &Application) -> Result<(Arc<dyn Provider>, Credentials)> {
    let config = &app.settings.config;
    let factory = app
        .providers
        .get(&config.provider.api)
        .map_err(|error| anyhow::anyhow!("provider.api: {error}"))?;
    let written = match &config.provider.api_key {
        Some(written) => written.clone(),
        None => format!("${{{}}}", factory.api_key_env()),
    };
    let named = variables(&written).map_err(|error| anyhow::anyhow!("provider.apiKey: {error}"))?;
    let api_key = match expand(&written) {
        Ok(expanded) => Some(expanded.value),
        // 本地服务（vLLM、Ollama、llama.cpp）通常不需要 key，所以允许缺少 key。
        Err(Unexpandable::Unset(_)) => None,
        Err(error) => anyhow::bail!("provider.apiKey: {error}"),
    };
    let key_credentials = Credentials {
        variables: named,
        values: api_key.iter().cloned().collect(),
    };
    let built = factory.build(ProviderInput {
        options: &config.provider.options,
        api_key,
        reasoning: config.reasoning,
        proxy: &config.proxy,
    })?;
    Ok((built, key_credentials))
}

/// 名为 `name` 的 agent，叠加宿主的工具与预算并经过校验：显式给出的值替换 agent 的值，
/// 它的工具可以是 `host` 的工具。
fn load_agent(app: &Application, name: &str, host: &HostTools) -> Result<AgentDefinition> {
    let config = &app.settings.config;
    let mut agent = AgentDefinition::load(name, app.settings.home.as_deref(), config, host)?;
    if let Some(tools) = &app.overrides.tools {
        agent.tools = tools
            .iter()
            .map(|name| name.trim())
            .filter(|name| !name.is_empty())
            .map(String::from)
            .collect();
    }
    budgets(&app.overrides).apply(&mut agent.limits)?;
    agent.validate(config, host)?;
    Ok(agent)
}

/// `overrides` 中的请求上限、时间上限以及 token 与花费预算，像 agent 文件的 `[limits]` 那样叠加在
/// agent 的设置之上。
fn budgets(overrides: &Overrides) -> RawLimits {
    RawLimits {
        max_model_requests: overrides.max_model_requests.map(ModelRequestLimit::Count),
        timeout_secs: overrides.timeout_secs,
        token_budget: overrides.token_budget,
        cost_budget: overrides.cost_budget,
    }
}

/// agent 有 skills 且其 `enabled` 工具包含 read_skill 时，返回 read_skill 及供提示词使用的 `skills`
/// 目录：有 skills 的 agent 文件会启用它，但宿主代替给出的工具（[`Overrides::tools`]）可能不含它。
fn skills_tool(skills: Vec<Skill>, enabled: &[String]) -> Option<(Arc<dyn Tool>, String)> {
    if skills.is_empty() || !enabled.iter().any(|name| name == READ_SKILL) {
        return None;
    }
    let tool = ReadSkillTool::new(skills);
    let catalog = tool.catalog();
    Some((Arc::new(tool), catalog))
}

/// agent 的每个会话依次征询的策略：命令策略、agent 的 `permissions` 连同要询问的工具 `asked`
/// 构成的策略、宿主自己的策略，以及在有人回答时，执行 bash 命令前询问的策略。
/// 所有调用都已批准时（[`Asked::Nothing`]）什么都不询问。另外返回由谁回答。
///
/// 每个对 bash 询问的策略都拿到自动批准的命令：所有策略中最严的结论胜出，所以只要有一个仍然询问，
/// 其他策略的自动批准就会失效。
fn policies(
    app: &Application,
    permissions: &Permissions,
    asked: &Asked,
    approvals: Approvals<'_>,
) -> (PolicyChain, ApprovalMode) {
    let mut policies = PolicyChain::new();
    let commands = CommandPolicy::new().deny_also(permissions.denied_commands());
    policies.push(COMMAND_POLICY, Arc::new(commands));
    let auto_approve = permissions.auto_approval();
    if let Some(rules) = rules_policy(permissions, asked, auto_approve.clone()) {
        policies.push(AGENT_PERMISSIONS, Arc::new(rules));
    }
    for (name, policy) in &app.policies {
        policies.push(name.as_str(), Arc::clone(policy));
    }
    let reason = match approvals {
        Approvals::Nobody => return (policies, ApprovalMode::Deny),
        Approvals::Person(reason) => reason,
    };
    if let Asked::Tools { .. } = asked {
        let bash = RulePolicy::new(vec![
            Rule {
                matcher: RuleMatcher::Tool(BASH.into()),
                decision: PolicyDecision::Ask(reason.into()),
            },
            Rule {
                matcher: RuleMatcher::Any,
                decision: PolicyDecision::Allow,
            },
        ])
        .auto_approve(auto_approve);
        policies.push(BASH_APPROVAL, Arc::new(bash));
    }
    (policies, ApprovalMode::Wait(app.settings.config.approval_timeout()))
}

/// agent 的所有会话共用的钩子：对最多 `max_continuations` 个被截断的回复续写、对 `credentials`、
/// 其变量的值与密钥文件脱敏、追踪导出，以及宿主自己的钩子。
///
/// 每个钩子声明自己的层级，所以不论后来注册了什么，脱敏都在会话输出保存之前运行。
/// 内置钩子的名字（显示在 `hook_failed` 事件与 `[hook]` 行中）不会与其他钩子重名：
/// 宿主的钩子用这样的名字时由 [`check_names`] 拒绝。
fn hooks(app: &Application, max_continuations: u32, credentials: &Credentials) -> HookChain {
    let mut hooks = HookChain::new();
    hooks.push(CONTINUE_ON_LENGTH, Arc::new(ContinueOnLength::new(max_continuations)));
    // 未设置或为空的变量里没有要脱敏的内容。钩子每次使用前都会重新读取密钥文件。
    let named = credentials.variables.iter().map(String::as_str).filter_map(env_value);
    let values = named.chain(credentials.values.iter().cloned());
    let redaction = RedactSecrets::new(values).with_secret_files(app.secret_files.clone());
    hooks.push(REDACT_SECRETS, Arc::new(redaction));
    // 观察每个会话的每次运行，不论谁读取它的事件。
    if let Some(traces) = &app.traces {
        hooks.push(TRACE_EXPORT, Arc::new(traces.clone()));
    }
    for (name, hook) in &app.hooks {
        hooks.push(name.as_str(), Arc::clone(hook));
    }
    hooks
}

/// 每个会话的凭据，命令不能继承它们的变量，它们的值要脱敏：API key 的凭据（`key_credentials`）、
/// config.toml 与宿主的凭据，以及向追踪收集器认证的请求头所在的变量。否则运行 `env`
/// 就会把它们带进会话文件与上下文。
fn credentials(app: &Application, key_credentials: Credentials) -> Credentials {
    let mut credentials = key_credentials;
    credentials.extend(app.settings.config.credentials.clone());
    credentials.extend(app.credentials.clone());
    credentials.extend(Credentials {
        variables: otel::HEADER_ENVS.iter().map(ToString::to_string).collect(),
        values: Vec::new(),
    });
    credentials
}

/// 把 agent 的 `permissions` 中被拒绝的工具与要询问的工具 `asked`（包括其列表中的与 MCP 服务器的）
/// 合成一个策略，允许其余调用；两者都没有时不生成策略。要询问的工具从 `asked` 读取，
/// 与提示词段落的读法相同。
fn rules_policy(permissions: &Permissions, asked: &Asked, auto_approve: AutoApprove) -> Option<RulePolicy> {
    let (agent_ask, mcp_ask): (&[String], &[String]) = match asked {
        Asked::Nothing => (&[], &[]),
        // 有人回答时 bash 命令如何处理，由策略 `BASH_APPROVAL` 决定。
        Asked::Tools { agent, mcp, bash: _ } => (agent, mcp),
    };
    let denied = permissions.denied_tools().into_iter().map(|tool| Rule {
        matcher: RuleMatcher::Tool(tool),
        decision: PolicyDecision::Deny("tool denied by the agent".into()),
    });
    let asked = agent_ask.iter().map(|tool| Rule {
        matcher: RuleMatcher::Tool(tool.clone()),
        decision: PolicyDecision::Ask("the agent requires tool approval".into()),
    });
    // MCP 服务器的工具要询问，除非 permissions.allow 列出它们：注解只是提示，
    // 配置所信任的服务器给出的只读注解除外。
    let mcp = mcp_ask.iter().map(|tool| Rule {
        matcher: RuleMatcher::Tool(tool.clone()),
        decision: PolicyDecision::Ask("this tool requires approval (not in permissions.allow)".into()),
    });
    let mut rules: Vec<Rule> = denied.chain(asked).chain(mcp).collect();
    if rules.is_empty() {
        return None;
    }
    rules.push(Rule {
        matcher: RuleMatcher::Any,
        decision: PolicyDecision::Allow,
    });
    Some(RulePolicy::new(rules).auto_approve(auto_approve))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use zx_ai::ToolCall;

    use super::super::execution::built_in;
    use super::*;
    use crate::config::{CONTAINER, ContainerSettings, LOCAL};

    #[test]
    fn the_policy_asks_about_the_tools_the_approvals_section_names_and_no_others() {
        let mut permissions = Permissions::default();
        permissions.ask = vec!["edit_file".into(), "send_file".into(), "write_file".into()];
        // write_file 不在任何会话中：既没有启用，宿主也没有给每个会话。
        let enabled = ["edit_file".to_string(), "read_file".to_string()];
        let session = ["send_file".to_string()];
        let offered = Offered {
            enabled: &enabled,
            session: &session,
            mcp: &[],
        };
        let asked = Asked::new(Asking::AsConfigured, &permissions, &offered);

        let policy = rules_policy(&permissions, &asked, permissions.auto_approval()).unwrap();

        assert_eq!(
            asked.section(Approvals::Nobody, &[]),
            "No one answers approvals in this run, so calls of these tools are denied: edit_file, send_file. Other tools run without asking."
        );
        for (tool, asks) in [
            ("edit_file", true),
            ("send_file", true),
            ("write_file", false),
            ("read_file", false),
        ] {
            let call = ToolCall {
                id: "call".into(),
                name: tool.into(),
                arguments: json!({}),
                arguments_error: None,
            };
            let decision = policy.decision(&call, Path::new("/"));
            assert_eq!(matches!(decision, PolicyDecision::Ask(_)), asks, "{tool}: {decision:?}");
        }
    }

    #[test]
    fn approvals_are_skipped_as_root_only_where_the_executor_isolates_commands() {
        let executors = built_in(&ContainerSettings::default());
        let local = executors.get(LOCAL).unwrap();
        let container = executors.get(CONTAINER).unwrap();
        for (asking, factory, user, allowed) in [
            (Asking::Never, local, User::Root, false),
            (Asking::Never, container, User::Root, true),
            (Asking::Never, local, User::Other, true),
            (Asking::AsConfigured, local, User::Root, true),
        ] {
            let checked = unasked_as_root(asking, factory.as_ref(), user);
            assert_eq!(
                checked.is_ok(),
                allowed,
                "{asking:?}, isolating: {}",
                factory.isolates()
            );
        }
        let refused = unasked_as_root(Asking::Never, local.as_ref(), User::Root).unwrap_err();
        assert!(
            refused.to_string().contains("set execution = \"container\""),
            "{refused}"
        );
    }
}
