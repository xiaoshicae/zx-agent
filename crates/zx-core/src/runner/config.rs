//! 一个会话的运行所用的内容：模型、工具、宿主的钩子与策略，以及每次运行的界限、重试与摘要。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::ai::retry::RetryPolicy;
use crate::ai::{ModelMeta, Provider, Reasoning, SystemPrompt};
use crate::compaction::{self, Summarizer};
use crate::guard::{CancelSignal, RunContext};
use crate::hooks::{HookChain, HookContext};
use crate::input::InputQueues;
use crate::policy::{ApprovalMode, PolicyChain};
use crate::runner::{RunLimits, RunLink, RunTrace};
use crate::tools::{ActiveTools, Toolbox};
use crate::transcript::Transcript;

/// [`AgentConfig::name_model`](crate::AgentConfig::name_model) 写进系统提示词的段落的名字（pi: `model`）。
pub const MODEL_SECTION: &str = "model";

/// 一个会话的运行所用的内容，由 agent 为该会话装配。除 `cwd`、
/// `queues` 与 `active_tools` 之外的每个字段，都是 [`AgentConfig`](crate::AgentConfig)
/// 中同名的字段，加上会话自己的工具、
/// 钩子与提示词段落（[`SessionParts`](crate::agent::SessionParts)）；
/// `model` 与 `reasoning` 随 [`Session::set_model`](crate::Session::set_model) 与
/// [`Session::set_reasoning`](crate::Session::set_reasoning) 变化。
pub(crate) struct RunnerConfig {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) model: String,
    pub(crate) system_prompt: SystemPrompt,
    pub(crate) name_model: bool,
    pub(crate) tools: Toolbox,
    /// 工具与钩子的工作目录：会话的工作目录。
    pub(crate) cwd: PathBuf,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) reasoning: Option<Reasoning>,
    pub(crate) hooks: HookChain,
    pub(crate) policies: PolicyChain,
    pub(crate) approval_mode: ApprovalMode,
    /// 会话的队列。共享，因为运行借用这份配置期间，前端与钩子会修改它们。
    pub(crate) queues: Arc<InputQueues>,
    /// 请求提供 `tools` 中的哪些；默认全部。与 `queues` 一样共享。
    pub(crate) active_tools: Arc<ActiveTools>,
    pub(crate) models: HashMap<String, ModelMeta>,
    pub(crate) summarizer: Option<Arc<dyn Summarizer>>,
    pub(crate) retry: RetryPolicy,
    pub(crate) limits: RunLimits,
    pub(crate) compaction: compaction::Config,
}

impl RunnerConfig {
    /// 向 `provider` 请求 `model` 的运行：没有系统提示词、没有工具、没有钩子、没有人审批调用、
    /// 没有上限，在当前目录中，按默认的重试策略重试。
    #[cfg(test)]
    pub(crate) fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            system_prompt: SystemPrompt::default(),
            name_model: false,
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

    /// 现在的系统提示词：`system_prompt`，`name_model` 时末尾写明现在的模型。
    pub(crate) fn current_prompt(&self) -> SystemPrompt {
        let prompt = self.system_prompt.clone();
        if !self.name_model {
            return prompt;
        }
        prompt.with_section(MODEL_SECTION, &format!("You are powered by the model {}.", self.model))
    }

    /// 拒绝对 `model` 的、费用预算无法计费的请求：设置了预算时，运行请求的每个模型，无论用于任务还是摘要，
    /// 在 `models` 中都要有价格。
    pub(crate) fn check_priced(&self, model: &str) -> Result<(), String> {
        let priced = self.models.get(model).is_some_and(|meta| meta.cost.is_some());
        if self.limits.cost_budget.is_some() && !priced {
            return Err(format!(
                "a cost budget needs prices for model {model:?}; configure its model metadata before making requests"
            ));
        }
        Ok(())
    }

    /// 自动摘要的触发点，按现在的模型（[`compaction::Config::trigger_tokens_for`]）。
    pub(crate) fn compaction_trigger(&self) -> Option<u64> {
        self.compaction.trigger_tokens_for(&self.models, &self.model)
    }

    /// 上下文现在有 `now` 个估算 token 时，失败的自动摘要再试的触发点，按现在的模型
    /// （[`compaction::Config::retry_tokens_for`]）。
    pub(crate) fn compaction_retry_trigger(&self, now: u64) -> Option<u64> {
        self.compaction.retry_tokens_for(&self.models, &self.model, now)
    }

    /// `transcript` 的运行 `link` 的追踪：
    /// 它的钩子与策略得知会话的标签与最近输入的发送者，它的钩子能访问这份配置的队列与工具集。
    pub(crate) fn trace<'a>(&'a self, transcript: &Transcript, link: &'a RunLink) -> RunTrace<'a> {
        let header = transcript.header();
        let context = HookContext {
            run: RunContext {
                session_id: header.id.clone(),
                run_id: link.id.clone(),
                cwd: self.cwd.clone(),
                labels: header.labels.clone(),
                actor: transcript.latest_actor().map(String::from),
                cancel: CancelSignal::new(link.cancel.clone()),
            },
            queues: Arc::clone(&self.queues),
            active_tools: Arc::clone(&self.active_tools),
        };
        RunTrace::new(link, &self.hooks, context)
    }
}
