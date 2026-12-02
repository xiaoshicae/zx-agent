//! What a session's runs run with: the model, the tools, the host's hooks and policies, and
//! the bounds, retries and compaction of each run.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::ai::retry::RetryPolicy;
use crate::ai::{ModelMeta, Provider, Reasoning, SystemPrompt};
use crate::compaction::{self, Summarizer};
use crate::guard::CancelSignal;
use crate::hooks::{HookChain, HookContext};
use crate::input::InputQueues;
use crate::policy::{ApprovalMode, PolicyChain};
use crate::runner::{RunLimits, RunTrace};
use crate::tools::{ActiveTools, Toolbox};
use crate::transcript::Transcript;

/// What the runs of one session run with, as the agent assembled it for the session. Every
/// field but `cwd`, `queues` and `active_tools` is the [`AgentConfig`](crate::AgentConfig)
/// field of that name, with the session's own tools, hooks and prompt sections added
/// ([`SessionParts`](crate::agent::SessionParts)); `model` and `reasoning` follow
/// [`Session::set_model`](crate::Session::set_model) and
/// [`Session::set_reasoning`](crate::Session::set_reasoning).
pub(crate) struct LoopConfig {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) model: String,
    pub(crate) system_prompt: SystemPrompt,
    pub(crate) tools: Toolbox,
    /// The working directory of tools and hooks: the session's.
    pub(crate) cwd: PathBuf,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) reasoning: Option<Reasoning>,
    pub(crate) hooks: HookChain,
    pub(crate) policies: PolicyChain,
    pub(crate) approval_mode: ApprovalMode,
    /// The session's queues. Shared, because frontends and hooks change them while a run
    /// borrows this configuration.
    pub(crate) queues: Arc<InputQueues>,
    /// Which of `tools` the requests offer; every one by default. Shared, as `queues` is.
    pub(crate) active_tools: Arc<ActiveTools>,
    pub(crate) models: HashMap<String, ModelMeta>,
    pub(crate) summarizer: Option<Arc<dyn Summarizer>>,
    pub(crate) retry: RetryPolicy,
    pub(crate) limits: RunLimits,
    pub(crate) compaction: compaction::Config,
}

impl LoopConfig {
    /// A loop that asks `model` of `provider`, with no system prompt, no tool, no hook, no
    /// human to approve calls and no limit, in the current directory, retrying as the
    /// default retries.
    #[cfg(test)]
    pub(crate) fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            system_prompt: SystemPrompt::default(),
            tools: Toolbox::default(),
            cwd: PathBuf::from("."),
            max_tokens: None,
            reasoning: None,
            hooks: HookChain::new(),
            policies: PolicyChain::new(),
            approval_mode: ApprovalMode::Deny,
            queues: Arc::new(InputQueues::default()),
            active_tools: Arc::new(ActiveTools::default()),
            models: HashMap::new(),
            summarizer: None,
            retry: RetryPolicy::default(),
            limits: RunLimits::default(),
            compaction: compaction::Config::default(),
        }
    }

    /// The trace of the run `run_id` of `transcript`, cancelled by `cancel`: its hooks and
    /// policies are told the session's labels and who sent its latest input, and its hooks
    /// reach this configuration's queues and tool set.
    pub(crate) fn trace(&self, transcript: &Transcript, run_id: String, cancel: CancellationToken) -> RunTrace {
        let header = transcript.header();
        RunTrace::new(HookContext {
            session_id: header.id.clone(),
            run_id,
            cwd: self.cwd.clone(),
            labels: header.labels.clone(),
            actor: transcript.latest_actor().map(String::from),
            cancel: CancelSignal::new(cancel),
            queues: Arc::clone(&self.queues),
            active_tools: Arc::clone(&self.active_tools),
        })
    }
}
