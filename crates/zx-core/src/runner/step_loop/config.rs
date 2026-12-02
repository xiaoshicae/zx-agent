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

/// What the runs of one session run with: the model and tools, the host's hooks and policies
/// around them, and the bounds, retries and compaction of each run, as the agent assembled
/// them for the session. Queues and the active
/// tool set have shared ownership because frontends and hooks change them while a run borrows
/// this configuration.
pub(crate) struct LoopConfig {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) model: String,
    /// Changes are recorded as system messages before the next request.
    pub(crate) system_prompt: SystemPrompt,
    pub(crate) tools: Toolbox,
    /// The working directory of tools and hooks.
    pub(crate) cwd: PathBuf,
    pub(crate) max_tokens: Option<u32>,
    /// Sent with every task request; `None` leaves the server's default. Summary requests
    /// send none.
    pub(crate) reasoning: Option<Reasoning>,
    pub(crate) hooks: HookChain,
    /// The policies that decide whether a tool call may run; none allows every call.
    pub(crate) policies: PolicyChain,
    /// Who answers when a policy asks about a call.
    pub(crate) approval_mode: ApprovalMode,
    pub(crate) queues: Arc<InputQueues>,
    /// Which of `tools` the requests offer; every one by default.
    pub(crate) active_tools: Arc<ActiveTools>,
    /// What is known about models, by ID: the prices give each response a cost, and the
    /// window of `model` is what a token trigger that follows the window lies below.
    pub(crate) models: HashMap<String, ModelMeta>,
    /// Makes the summaries of compactions; without one the kernel asks the model.
    pub(crate) summarizer: Option<Arc<dyn Summarizer>>,
    /// How often and how patiently a failed response is tried again.
    pub(crate) retry: RetryPolicy,
    /// The bounds of each run.
    pub(crate) limits: RunLimits,
    /// When and how the old part of the conversation is summarized, as the agent checked it
    /// when it was made ([`compaction::Config::validate`]).
    pub(crate) compaction: compaction::Config,
}

impl LoopConfig {
    /// A loop that asks `model` of `provider`, with no system prompt, no tool, no hook, no
    /// human to approve calls, no retry and no limit, in the current directory.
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
