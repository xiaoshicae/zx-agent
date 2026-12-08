//! agent：每个会话扮演的角色，以及打开着的会话。
//!
//! [`Agent`] 是宿主创建的唯一对象。它保存所有会话共用的内容（[`AgentConfig`]），
//! 向宿主的 [`SessionSetup`] 要属于单个会话的内容，并负责创建、打开、查找与关闭会话。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::OnceCell;

use crate::ai::retry::RetryPolicy;
use crate::ai::{ModelMeta, Provider, Reasoning, SystemPrompt};
use crate::compaction::{self, Summarizer};
use crate::hooks::HookChain;
use crate::policy::{ApprovalMode, PolicyChain};
use crate::runner::LoopConfig;
pub use crate::runner::RunLimits;
use crate::session::{Session, SessionError, SessionOptions};
use crate::sync::lock;
use crate::tools::{Tool, Toolbox};
use crate::transcript::{MemoryStore, Transcript, TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore};

/// agent 在每个会话中扮演的角色：模型、工具及其周边、一次运行的界限，以及会话存在哪里。
///
/// [`AgentConfig::new`] 接受 provider 与模型，其余取默认值；
/// 其他字段用结构体更新语法设置（`AgentConfig { tools, ..AgentConfig::new(provider, model) }`），
/// 或之后再设。
pub struct AgentConfig {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// 变化在下一次请求之前记录为 system 消息。默认为空。
    pub system_prompt: SystemPrompt,
    /// 每个会话提供的工具。默认没有工具。
    pub tools: Vec<Arc<dyn Tool>>,
    pub max_tokens: Option<u32>,
    /// 随每次任务请求发送；`None` 时沿用服务器的默认值。摘要请求不发送。
    pub reasoning: Option<Reasoning>,
    /// 每个会话的钩子；各会话共用它们。
    pub hooks: HookChain,
    /// 决定工具调用能否运行的策略；默认没有，即允许所有调用。
    pub policies: PolicyChain,
    /// 策略询问一个调用时由谁回答；默认没有人，即拒绝。
    pub approval_mode: ApprovalMode,
    /// 已知的模型信息，按 ID：价格让每个响应有费用；会话请求的模型的上下文窗口，
    /// 是自动摘要的触发条件 [`TokenTrigger::BelowWindow`](compaction::TokenTrigger::BelowWindow)
    /// 据以计算的窗口。默认为空：费用与窗口都未知。
    pub models: HashMap<String, ModelMeta>,
    /// 每次运行的界限；默认没有。
    pub limits: RunLimits,
    /// 失败的响应重试多少次、等多久。
    pub retry: RetryPolicy,
    /// 什么时候、怎样摘要对话中较早的部分。
    pub compaction: compaction::Config,
    /// 负责做摘要。默认没有：内核请求模型，这个请求可以从会话中重建。
    pub summarizer: Option<Arc<dyn Summarizer>>,
    /// 会话存在哪里；默认在内存中，随进程一起消失。
    pub store: Arc<dyn TranscriptStore>,
    /// 负责做出属于单个会话的内容。默认没有：此时每个会话只有上面各字段给的内容，没有自己的。
    pub session_setup: Option<Arc<dyn SessionSetup>>,
}

impl AgentConfig {
    /// 向 `provider` 请求 `model` 的 agent：没有系统提示词、没有工具、没有钩子、没有人审批调用，
    /// 会话保存在内存中。
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            system_prompt: SystemPrompt::default(),
            tools: Vec::new(),
            max_tokens: None,
            reasoning: None,
            hooks: HookChain::new(),
            policies: PolicyChain::new(),
            approval_mode: ApprovalMode::Deny,
            models: HashMap::new(),
            limits: RunLimits::default(),
            retry: RetryPolicy::default(),
            compaction: compaction::Config::default(),
            summarizer: None,
            store: Arc::new(MemoryStore::default()),
            session_setup: None,
        }
    }
}

/// 做出属于单个会话而不属于 agent 的内容：绑定到会话的工作目录或为它启动的东西（例如容器）的工具、
/// 与之配套的钩子，以及描述它们的提示词段落。
///
/// agent 为它创建或打开的每个会话各要一次，会话保留拿到的内容，直到关闭或被丢弃。
/// 各会话之间没有差别的宿主不需要设置：把工具放进 [`AgentConfig::tools`] 即可。
#[async_trait]
pub trait SessionSetup: Send + Sync {
    /// 带 `header` 的会话的部件：它的 ID、标签，以及它工作的目录 `cwd`。返回错误即拒绝这个会话，
    /// 此时新会话不会在存储中创建。agent 一直等到它完成；丢弃创建或打开会话的调用，
    /// 也就丢弃了这个调用。
    async fn setup(&self, header: &TranscriptHeader) -> Result<SessionParts>;
}

/// 属于单个会话的内容，加在 agent 给每个会话的内容之上。
#[derive(Default)]
pub struct SessionParts {
    /// 排在 agent 的工具之后提供。名字必须与其他所有工具都不同。
    pub tools: Vec<Arc<dyn Tool>>,
    /// 在 agent 同一层级的钩子之后运行，随会话一起丢弃：为单个会话保存状态的钩子放在这里。
    pub hooks: HookChain,
    /// 放在 agent 的段落之后的 `(name, content)` 段落。与 agent 提示词中某个段落同名的，
    /// 在原位替换它；内容为空白的略去。
    pub prompt_sections: Vec<(String, String)>,
}

/// 内核的入口：每个会话扮演的角色，以及打开着的会话。它是句柄：克隆出来的是同一个 agent。
///
/// 会话在创建时所在的目录中工作，这个目录记在它的头部，之后再次打开时也一样。会话保持打开，
/// 连同它在存储中的位置和为它设置的一切，直到调用 [`close_session`](Self::close_session)，
/// 或 agent 与这个会话的所有句柄都被丢弃。
///
/// ```no_run
/// use std::sync::Arc;
///
/// use zx_ai::Provider;
/// use zx_core::{Agent, AgentConfig, SessionOptions};
///
/// # async fn example(provider: Arc<dyn Provider>) -> anyhow::Result<()> {
/// let agent = Agent::new(AgentConfig::new(provider, "model-id"))?;
/// let session = agent.create_session(SessionOptions::new(".")).await?;
/// let mut run = session.send("Inspect the logs.")?;
/// while let Some(event) = run.next().await {
///     // 显示事件；用 `session.resolve_approval` 回答 `approval_requested`。
/// }
/// let report = run.wait().await;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Agent {
    shared: Arc<Shared>,
}

struct Shared {
    config: AgentConfig,
    /// 打开着的会话，按 ID。会话正在打开时它的格子是空的，
    /// 这样同时打开同一个会话的调用拿到的是同一个。
    sessions: Mutex<HashMap<String, Opening>>,
}

/// 会话在表中的位置：会话打开之前为空。
type Opening = Arc<OnceCell<Session>>;

/// 会话 `id` 关闭时，把它的位置从表中取出，例如因记录无法再写入而自行关闭的会话。
/// 取回的东西由调用方在不持有表锁时丢弃：它持有宿主的对象。
fn forget_closed(sessions: &mut HashMap<String, Opening>, id: &str) -> Option<Opening> {
    let closed = sessions.get(id)?.get().is_some_and(Session::is_closed);
    if closed { sessions.remove(id) } else { None }
}

/// 请求位置的调用结束时，如果位置仍为空、且没有其他调用在等它，就把会话的位置再从表中取出。
/// 仍在等待的调用会自己去打开会话，并在它是最后一个时取出位置。
struct ForgetUnopened<'a> {
    sessions: &'a Mutex<HashMap<String, Opening>>,
    id: &'a str,
    opening: &'a Opening,
}

impl Drop for ForgetUnopened<'_> {
    fn drop(&mut self) {
        let mut sessions = lock(self.sessions);
        // 表持有的一份和这个调用持有的一份：调用只在持有表锁时拿到位置，所以别人都没有这一个，
        // 现在也没人能填入它。同时失败的几个调用可能各自发现对方的那份还在，于是都留下这个空位置，
        // 由这个会话的下一个调用取走。
        let unused = !self.opening.initialized() && Arc::strong_count(self.opening) == 2;
        if unused
            && sessions
                .get(self.id)
                .is_some_and(|place| Arc::ptr_eq(place, self.opening))
        {
            sessions.remove(self.id);
        }
    }
}

impl Agent {
    /// 扮演 `config` 所描述角色的 agent。没有会话能以之运行时失败：模型 ID 为空白、
    /// provider 的名字为空白、输出上限为零、审批等待时间为零、费用预算为负或不是有限值、
    /// 模型的上下文窗口为零或价格不是金额
    /// （[`ModelCost::is_valid`](crate::ai::ModelCost::is_valid)）、摘要预算无法生效、
    /// 摘要器没有名字，以及工具重名、声明了另一个名字或参数 schema 无效。
    pub fn new(config: AgentConfig) -> Result<Self> {
        anyhow::ensure!(!config.model.trim().is_empty(), SessionError::InvalidModel);
        anyhow::ensure!(!config.provider.name().trim().is_empty(), SessionError::InvalidProvider);
        anyhow::ensure!(config.max_tokens != Some(0), "max_tokens must be greater than zero");
        if let ApprovalMode::Wait(wait) = config.approval_mode {
            // 每个请求都会在宿主能回答之前超时。
            anyhow::ensure!(!wait.is_zero(), "the wait for an approval must be longer than zero");
        }
        if let Some(budget) = config.limits.cost_budget {
            // 不是有限值的预算永远达不到。
            anyhow::ensure!(
                budget.is_finite() && budget >= 0.0,
                "the cost budget must be zero or a positive amount, not {budget}"
            );
        }
        for (id, meta) in &config.models {
            anyhow::ensure!(
                meta.context_window != Some(0),
                "model {id:?}: the context window must be greater than zero"
            );
            // 不是数的总额永远不会超过费用预算。
            anyhow::ensure!(
                meta.cost.is_none_or(|cost| cost.is_valid()),
                "model {id:?}: prices must be numbers, zero or more"
            );
        }
        config.compaction.validate()?;
        if let Some(summarizer) = &config.summarizer {
            anyhow::ensure!(!summarizer.name().trim().is_empty(), "the summarizer has no name");
        }
        let agent = Self {
            shared: Arc::new(Shared {
                config,
                sessions: Mutex::default(),
            }),
        };
        // 所有会话共用的内容在这里装配一次再丢弃，这样在这里就拒绝，而不是等到第一个会话。
        let probe = TranscriptHeader::new(Path::new("."));
        agent.assemble(&probe, SessionParts::default())?;
        Ok(agent)
    }

    /// 创建一个会话并打开它。先做设置，所以设置失败的会话不会在存储中留下任何东西。工作目录为空，
    /// 或是相对路径而读不到进程的当前目录时失败。
    pub async fn create_session(&self, options: SessionOptions) -> Result<Session> {
        let config = &self.shared.config;
        // 记为绝对路径：会话无论何时、从哪个目录再次打开，都在那里工作。
        let cwd = std::path::absolute(&options.cwd)
            .with_context(|| format!("cannot make the working directory {} absolute", options.cwd.display()))?;
        let header = TranscriptHeader {
            labels: options.labels,
            ..TranscriptHeader::new(&cwd)
        };
        let parts = self.set_up(&header).await?;
        let assembled = self.assemble(&header, parts)?;
        let transcript = Transcript::create(config.store.clone(), header)
            .await
            .context("cannot create the session")?;
        self.register(Session::new(assembled, transcript))
    }

    /// 会话 `id`：打开着时就是那个打开的会话，否则从存储中再次打开并设置；
    /// 自行关闭的会话算作没有打开。存储里没有这个会话或拒绝打开它（例如第二个写入者），
    /// 以及它的设置失败时，返回错误。
    pub async fn open_session(&self, id: &str) -> Result<Session> {
        let (opening, closed) = {
            let mut sessions = lock(&self.shared.sessions);
            let closed = forget_closed(&mut sessions, id);
            (sessions.entry(id.to_string()).or_default().clone(), closed)
        };
        drop(closed);
        // 打开失败，或这个调用在等待时被丢弃。
        let _forget = ForgetUnopened {
            sessions: &self.shared.sessions,
            id,
            opening: &opening,
        };
        opening.get_or_try_init(|| self.open(id)).await.cloned()
    }

    /// 会话 `id` 打开着时返回它。不读取任何东西：只在存储里的会话找不到。
    pub fn session(&self, id: &str) -> Option<Session> {
        let session = lock(&self.shared.sessions).get(id)?.get().cloned()?;
        // 自行关闭的会话留在表中，直到再次被请求。
        (!session.is_closed()).then_some(session)
    }

    /// 关闭会话 `id`：取消它正在进行的运行（如果有），放开它在存储中的位置和为它设置的一切；
    /// 空闲时立即放开，否则在被取消的运行结束时放开。
    /// 之后这个会话的句柄返回 [`SessionError::Closed`]；会话留在存储中，可以再次打开。
    /// 没有这个打开着的会话时返回 false。
    pub fn close_session(&self, id: &str) -> bool {
        let closed = {
            let mut sessions = lock(&self.shared.sessions);
            // 仍为空的格子属于正在打开会话的调用。
            if !sessions.get(id).is_some_and(|opening| opening.initialized()) {
                return false;
            }
            sessions.remove(id)
        };
        // 不持有表锁：关闭会放开宿主的对象。
        closed.as_deref().and_then(OnceCell::get).is_some_and(Session::close)
    }

    /// 存储中 `query` 要的会话的头部，最近开始的在前，读取时不含记录：
    /// 为会话建了索引的宿主从这里开始。打开其中一个时才检查它的记录。
    pub async fn session_headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        self.shared.config.store.headers(query).await
    }

    /// 存储中 `query` 要的会话，最近活跃的在前。
    pub async fn list_sessions(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        self.shared.config.store.list(query).await
    }

    /// 从存储中打开会话 `id` 并设置它。
    async fn open(&self, id: &str) -> Result<Session> {
        let transcript = Transcript::open(self.shared.config.store.clone(), id)
            .await
            .with_context(|| format!("cannot open session {id}"))?;
        let parts = self.set_up(transcript.header()).await?;
        let assembled = self.assemble(transcript.header(), parts)?;
        Ok(Session::new(assembled, transcript))
    }

    /// 宿主的设置为带 `header` 的会话做出的内容。
    async fn set_up(&self, header: &TranscriptHeader) -> Result<SessionParts> {
        match &self.shared.config.session_setup {
            Some(setup) => setup.setup(header).await.context("cannot set up the session"),
            None => Ok(SessionParts::default()),
        }
    }

    /// 带 `header` 的会话的运行所用的内容，在头部指定的目录中：先是 agent 的角色，
    /// 再是会话自己的 `parts`。
    ///
    /// 角色的每个字段都写出了名字，这样给它新增的字段必须在这里安排。
    fn assemble(&self, header: &TranscriptHeader, parts: SessionParts) -> Result<LoopConfig> {
        let AgentConfig {
            provider,
            model,
            system_prompt,
            tools,
            max_tokens,
            reasoning,
            hooks,
            policies,
            approval_mode,
            models,
            limits,
            retry,
            compaction,
            summarizer,
            // agent 把会话存在哪里、由什么设置每个会话：属于 agent，不属于运行。
            store: _,
            session_setup: _,
        } = &self.shared.config;
        let tools: Vec<Arc<dyn Tool>> = tools.iter().cloned().chain(parts.tools).collect();
        let mut hooks = hooks.clone();
        hooks.extend(parts.hooks);
        let system_prompt = parts
            .prompt_sections
            .iter()
            .fold(system_prompt.clone(), |prompt, (name, content)| {
                prompt.with_section(name, content)
            });
        Ok(LoopConfig {
            provider: Arc::clone(provider),
            model: model.clone(),
            system_prompt,
            // 工具集自己的检查涵盖名字、声明与 panic。
            tools: Toolbox::new(tools).map_err(anyhow::Error::msg)?,
            cwd: PathBuf::from(&header.cwd),
            max_tokens: *max_tokens,
            reasoning: *reasoning,
            hooks,
            policies: policies.clone(),
            approval_mode: *approval_mode,
            // 会话自己的，由它的句柄与钩子共用。
            queues: Arc::default(),
            active_tools: Arc::default(),
            models: models.clone(),
            summarizer: summarizer.clone(),
            retry: retry.clone(),
            limits: limits.clone(),
            compaction: compaction.clone(),
        })
    }

    /// 把这个调用创建的 `session` 放进打开着的会话表。表中已有同一 ID 的会话（打开着或正在打开）
    /// 时失败；此时丢弃 `session`。
    fn register(&self, session: Session) -> Result<Session> {
        let closed;
        {
            let mut sessions = lock(&self.shared.sessions);
            closed = forget_closed(&mut sessions, session.id());
            anyhow::ensure!(
                !sessions.contains_key(session.id()),
                "session {} is already open",
                session.id()
            );
            let opening = Arc::new(OnceCell::new_with(Some(session.clone())));
            sessions.insert(session.id().to_string(), opening);
        }
        drop(closed);
        Ok(session)
    }
}

#[cfg(test)]
mod tests;
