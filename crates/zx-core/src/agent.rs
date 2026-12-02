//! The agent: the role every session plays, and the sessions that are open.
//!
//! An [`Agent`] is the one object a host makes. It keeps what every session shares
//! ([`AgentConfig`]), asks the host's [`SessionSetup`] for what belongs to one session, and
//! creates, opens, finds and closes the sessions.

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
use crate::transcript::{MemoryStorage, SessionHeader, SessionList, SessionQuery, SessionStorage, Transcript};

/// The role an agent plays in every session: the model, the tools and what surrounds them,
/// the bounds of a run, and where sessions are kept.
///
/// [`AgentConfig::new`] takes the provider and the model and leaves the rest at its default;
/// set other fields with struct update syntax (`AgentConfig { tools,
/// ..AgentConfig::new(provider, model) }`) or afterwards.
pub struct AgentConfig {
    pub provider: Arc<dyn Provider>,
    pub model: String,
    /// Changes are recorded as system messages before the next request. Empty by default.
    pub system_prompt: SystemPrompt,
    /// The tools every session offers. No tool by default.
    pub tools: Vec<Arc<dyn Tool>>,
    pub max_tokens: Option<u32>,
    /// Sent with every task request; `None` leaves the server's default. Summary requests
    /// send none.
    pub reasoning: Option<Reasoning>,
    /// The hooks of every session; the sessions share them.
    pub hooks: HookChain,
    /// The policies that decide whether a tool call may run; none by default, which allows
    /// every call.
    pub policies: PolicyChain,
    /// Who answers when a policy asks about a call; nobody by default, which denies it.
    pub approval_mode: ApprovalMode,
    /// What is known about models, by ID: the prices give each response a cost, and the
    /// context window of the model a session asks is what a
    /// [`TokenTrigger::BelowWindow`](compaction::TokenTrigger::BelowWindow) trigger of
    /// automatic compaction lies below. Empty by default: costs and windows stay unknown.
    pub models: HashMap<String, ModelMeta>,
    /// The bounds of each run; none by default.
    pub limits: RunLimits,
    /// How often and how patiently a failed response is tried again.
    pub retry: RetryPolicy,
    /// When and how the old part of a conversation is summarized.
    pub compaction: compaction::Config,
    /// Makes the summaries. None by default: the kernel asks the model, and the request can
    /// be rebuilt from the session.
    pub summarizer: Option<Arc<dyn Summarizer>>,
    /// Where sessions are kept; in memory by default, which forgets them with the process.
    pub storage: Arc<dyn SessionStorage>,
    /// Makes what belongs to one session. None by default: every session then has what the
    /// fields above give it, and nothing of its own.
    pub session_setup: Option<Arc<dyn SessionSetup>>,
}

impl AgentConfig {
    /// An agent that asks `model` of `provider`, with no system prompt, no tool, no hook and
    /// no human to approve calls, whose sessions are kept in memory.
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
            storage: Arc::new(MemoryStorage::default()),
            session_setup: None,
        }
    }
}

/// Makes what belongs to one session rather than to the agent: tools bound to the session's
/// working directory or to something started for it, such as a container, the hooks that go
/// with them, and the prompt sections that describe them.
///
/// The agent asks once for each session it creates or opens, and the session keeps what it
/// gets until it is closed or dropped. A host whose sessions differ in nothing needs no setup:
/// it puts its tools into [`AgentConfig::tools`].
#[async_trait]
pub trait SessionSetup: Send + Sync {
    /// The parts of the session with `header`: its ID, its labels, and `cwd`, the directory
    /// it works in. An error refuses the session, and a new one is then not created in the
    /// storage. The agent waits as long as this takes; dropping the call that creates or
    /// opens the session drops this one.
    async fn setup(&self, header: &SessionHeader) -> Result<SessionParts>;
}

/// What belongs to one session, added to what the agent gives every session.
#[derive(Default)]
pub struct SessionParts {
    /// Offered after the agent's tools. Their names must differ from every other tool's.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Run after the agent's hooks of the same stage, and dropped with the session: a hook
    /// that keeps state for one session belongs here.
    pub hooks: HookChain,
    /// `(name, content)` sections placed after the agent's. One named like a section the
    /// agent's prompt has replaces it in place; blank content is left out.
    pub prompt_sections: Vec<(String, String)>,
}

/// The entry to the kernel: the role every session plays, and the sessions that are open.
/// A handle: its clones are the same agent.
///
/// A session works in the directory it was created in, which its header records, also when
/// it is opened again later. It stays open, with its place in the storage and everything set
/// up for it, until [`close_session`](Self::close_session) or until the agent and every
/// handle of the session are dropped.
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
///     // Show the event; answer an `approval_requested` with `session.resolve_approval`.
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
    /// The sessions that are open, by ID. A cell is empty while its session is being opened,
    /// so that calls that open the same session at the same time get the same one.
    sessions: Mutex<HashMap<String, Opening>>,
}

/// The place of a session in the table: empty until the session is open.
type Opening = Arc<OnceCell<Session>>;

/// Take the place of the session `id` out of the table when that session is closed, as one
/// is that closed itself because its record could no longer be written. What comes back is
/// dropped by the caller without the table's lock: it holds host objects.
fn forget_closed(sessions: &mut HashMap<String, Opening>, id: &str) -> Option<Opening> {
    let closed = sessions.get(id)?.get().is_some_and(Session::is_closed);
    if closed { sessions.remove(id) } else { None }
}

/// Takes a session's place out of the table again when the call that asked for it ends
/// while the place is empty and no other call waits for it. A call that still waits tries to
/// open the session itself, and takes the place out when it is the last.
struct ForgetUnopened<'a> {
    sessions: &'a Mutex<HashMap<String, Opening>>,
    id: &'a str,
    opening: &'a Opening,
}

impl Drop for ForgetUnopened<'_> {
    fn drop(&mut self) {
        let mut sessions = lock(self.sessions);
        // The table's share and this call's: a call gets a place only under the table's lock,
        // so nobody else has this one, and nobody can fill it now. Calls that fail at the same
        // time may each find the other's share still there and both leave the empty place,
        // which the next call for the session then takes.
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
    /// An agent that plays the role `config` describes. Fails for what no session could run
    /// with: a blank model ID, a provider whose name is blank, an output limit of zero, a
    /// wait for approvals of zero, a cost budget that is negative or not finite, a model
    /// whose context window is zero or whose prices are not amounts
    /// ([`ModelCost::is_valid`](crate::ai::ModelCost::is_valid)), compaction budgets that
    /// cannot work, a summarizer without a name, and tools that share a name, declare another
    /// name or an invalid parameter schema.
    pub fn new(config: AgentConfig) -> Result<Self> {
        anyhow::ensure!(!config.model.trim().is_empty(), SessionError::InvalidModel);
        anyhow::ensure!(!config.provider.name().trim().is_empty(), SessionError::InvalidProvider);
        anyhow::ensure!(config.max_tokens != Some(0), "max_tokens must be greater than zero");
        if let ApprovalMode::Wait(wait) = config.approval_mode {
            // Every request would time out before a host could answer it.
            anyhow::ensure!(!wait.is_zero(), "the wait for an approval must be longer than zero");
        }
        if let Some(budget) = config.limits.cost_budget {
            // A budget that is not finite would never be reached.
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
            // A total that is not a number is never above a cost budget.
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
        // What every session shares is assembled once and dropped, so that it is refused
        // here rather than with the first session.
        let probe = SessionHeader::new(Path::new("."));
        agent.assemble(&probe, SessionParts::default())?;
        Ok(agent)
    }

    /// Create a session and open it. The setup comes first, so a session whose setup fails
    /// leaves nothing in the storage. Fails when the working directory is empty, or relative
    /// and the process's current directory cannot be read.
    pub async fn create_session(&self, options: SessionOptions) -> Result<Session> {
        let config = &self.shared.config;
        // Recorded absolute: the session works there whenever it is opened again, from
        // whatever directory.
        let cwd = std::path::absolute(&options.cwd)
            .with_context(|| format!("cannot make the working directory {} absolute", options.cwd.display()))?;
        let header = SessionHeader {
            labels: options.labels,
            ..SessionHeader::new(&cwd)
        };
        let parts = self.set_up(&header).await?;
        let assembled = self.assemble(&header, parts)?;
        let log = config
            .storage
            .create(&header)
            .await
            .context("cannot create the session")?;
        self.register(Session::new(assembled, Transcript::with_log(header, log)))
    }

    /// The session `id`: the open one when it is open, else the one in the storage, opened
    /// and set up again; a session that closed itself counts as not open. Fails when the
    /// storage has no such session or another writer holds it, and when its setup fails.
    pub async fn open_session(&self, id: &str) -> Result<Session> {
        let (opening, closed) = {
            let mut sessions = lock(&self.shared.sessions);
            let closed = forget_closed(&mut sessions, id);
            (sessions.entry(id.to_string()).or_default().clone(), closed)
        };
        drop(closed);
        // Whether opening fails or this call is dropped while it waits.
        let _forget = ForgetUnopened {
            sessions: &self.shared.sessions,
            id,
            opening: &opening,
        };
        opening.get_or_try_init(|| self.open(id)).await.cloned()
    }

    /// The session `id` when it is open. Reads nothing: a session that is only in the
    /// storage is not found.
    pub fn session(&self, id: &str) -> Option<Session> {
        let session = lock(&self.shared.sessions).get(id)?.get().cloned()?;
        // One that closed itself is in the table until it is asked for again.
        (!session.is_closed()).then_some(session)
    }

    /// Close the session `id`: cancel its run, if it has one, and let go of its place in the
    /// storage and of everything set up for it, at once when idle, else when the cancelled
    /// run has ended. Handles of the session then return [`SessionError::Closed`]; the
    /// session stays in the storage, to be opened again. Returns false when no such session
    /// is open.
    pub fn close_session(&self, id: &str) -> bool {
        let closed = {
            let mut sessions = lock(&self.shared.sessions);
            // A cell that is still empty belongs to the call that is opening the session.
            if !sessions.get(id).is_some_and(|opening| opening.initialized()) {
                return false;
            }
            sessions.remove(id)
        };
        // Without the table's lock: closing lets go of host objects.
        closed.as_deref().and_then(OnceCell::get).is_some_and(Session::close)
    }

    /// The headers of the sessions in the storage that `query` asks for, the most recently
    /// started first, read without their records: what a host that keeps an index of its
    /// sessions starts from. Opening one checks its records.
    pub async fn session_headers(&self, query: &SessionQuery) -> Result<Vec<SessionHeader>> {
        self.shared.config.storage.headers(query).await
    }

    /// The sessions in the storage that `query` asks for, most recently active first.
    pub async fn list_sessions(&self, query: &SessionQuery) -> Result<SessionList> {
        self.shared.config.storage.list(query).await
    }

    /// Open the session `id` from the storage and set it up.
    async fn open(&self, id: &str) -> Result<Session> {
        let (loaded, log) = self.shared.config.storage.open(id).await?;
        let transcript = tokio::task::spawn_blocking(move || Transcript::load(loaded, log))
            .await
            .context("session replay stopped")?
            .with_context(|| format!("cannot load session {id}"))?;
        let parts = self.set_up(transcript.header()).await?;
        let assembled = self.assemble(transcript.header(), parts)?;
        Ok(Session::new(assembled, transcript))
    }

    /// What the host's setup makes for the session with `header`.
    async fn set_up(&self, header: &SessionHeader) -> Result<SessionParts> {
        match &self.shared.config.session_setup {
            Some(setup) => setup.setup(header).await.context("cannot set up the session"),
            None => Ok(SessionParts::default()),
        }
    }

    /// What the runs of the session with `header` run with, in the directory the header
    /// names: the agent's role, then the session's own `parts`.
    ///
    /// Every field of the role is named, so that a field added to it has to be placed here.
    fn assemble(&self, header: &SessionHeader, parts: SessionParts) -> Result<LoopConfig> {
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
            // Where the agent keeps its sessions and what sets each up: the agent's, not the
            // runs'.
            storage: _,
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
            // The tool set's own check covers names, declarations and panics.
            tools: Toolbox::new(tools).map_err(anyhow::Error::msg)?,
            cwd: PathBuf::from(&header.cwd),
            max_tokens: *max_tokens,
            reasoning: *reasoning,
            hooks,
            policies: policies.clone(),
            approval_mode: *approval_mode,
            // The session's own, which its handles and its hooks share.
            queues: Arc::default(),
            active_tools: Arc::default(),
            models: models.clone(),
            summarizer: summarizer.clone(),
            retry: retry.clone(),
            limits: limits.clone(),
            compaction: compaction.clone(),
        })
    }

    /// Put `session`, which this call made, into the table of open sessions. Fails when the
    /// table has a session with its ID, open or being opened; `session` is then dropped.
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
