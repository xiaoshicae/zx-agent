//! 循环外的运行级控制（pi 的 coding-agent AgentSession 的一个小子集）。
//!
//! 循环在第一个 provider 错误处停止；这一层决定是否重试，以会话作为模型上下文的来源，并执行请求数、
//! 时间与 token 的上限。[`Session`](crate::session::Session) 持有运行器，每次借给一个运行。
//!
//! - `config`：一个会话的运行所用的内容（`RunnerConfig`），由 agent 为每个会话装配
//! - `step_loop`：运行每次尝试运行一次的循环
//! - `accounting`：一次运行跨各次尝试的花费与预算；每次尝试的循环向它计入
//! - `trace`：一次运行的身份与事件编号，以及它的事件去往哪里：先到运行的读取方，再到观察它们的钩子
//! - `run_scope`：一次运行跨各次尝试所用的内容（循环与 `compactor` 经由它工作），以及运行怎样开启
//! - `compactor`：执行一次摘要，以及付费的自动摘要失败之后的暂停
//! - `failure`：provider 失败之后怎么做：重试，或从模型以过长为由拒绝的上下文中恢复一次
//! - `interrupted`：为中断的运行留下的未完成工具调用补上结果
//! - `final_answer`：回答，由续写被截断回答的各部分拼接而成
//! - `tests`，只在测试时编译：无法写入的会话怎样在运行行动之前停止它

mod accounting;
mod compactor;
mod config;
mod failure;
mod final_answer;
mod interrupted;
mod run_scope;
mod step_loop;
mod trace;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(crate) use self::accounting::RunAccounting;
use self::compactor::{CompactionPause, Initiative};
pub use self::config::MODEL_SECTION;
pub(crate) use self::config::RunnerConfig;
use self::final_answer::final_answer;
use self::run_scope::{FirstInput, PERSIST_FAILED, RunScope};
use self::step_loop::{Halt, StepLoop};
pub(crate) use self::trace::RunTrace;
use crate::ai::{Message, Provider, Reasoning, StopReason};
use crate::compaction;
use crate::events::{Budget, Event, EventKind, RunOutcome, RunReport};
use crate::input::PendingInput;
use crate::policy::ApprovalGate;
use crate::sync::AbortOnDrop;
use crate::transcript::Transcript;

/// 一次运行的界限。默认没有请求数上限、时间上限或预算。
#[derive(Clone, Debug, Default)]
pub struct RunLimits {
    /// 每次运行的模型请求数，包括失败的尝试。`None` 关闭这个上限；`Some(0)` 禁止任何模型请求。
    pub max_model_requests: Option<u32>,
    /// 整次运行的墙钟时间上限；`None` 关闭它。
    pub timeout: Option<Duration>,
    /// 运行可以使用的 token：按 provider 的报告，它所有模型请求的输入加输出，
    /// 包括摘要请求与失败的尝试。每次请求之前检查，所以最后一次可能超出。`None` 关闭这个预算。
    pub token_budget: Option<u64>,
    /// 运行可以花费的金额，单位与配置的价格相同（任何币种都行，只要所有价格都用它）：
    /// 按这些价格（[`AgentConfig::models`](crate::AgentConfig::models)）计算的所有模型请求的费用，
    /// 包括摘要请求与失败的尝试。每次请求之前检查，所以最后一次可能超出。设置了预算时，
    /// 每个请求最终使用的模型都必须有价格；缺少价格时，运行在发送之前失败。工具的用量不计入。
    /// `None` 关闭这个预算。
    pub cost_budget: Option<f64>,
}

/// 把运行与它的读取方连起来的东西：运行的 ID、取消它的令牌，以及读取方所取事件的发送端。
pub(crate) struct RunLink {
    pub(crate) id: String,
    pub(crate) cancel: CancellationToken,
    pub(crate) sender: mpsc::Sender<Event>,
}

/// 在一个会话上运行提示，为循环加上重试、上限与持久化。一个运行器持有一段对话，
/// `&mut self` 让它的运行不会重叠。
pub(crate) struct Runner {
    config: RunnerConfig,
    transcript: Transcript,
    /// 与会话的句柄共享，句柄回答在这里等待的请求。
    approvals: Arc<ApprovalGate>,
    pause: CompactionPause,
}

impl Runner {
    /// 创建运行器。运行的每一步在生效之前都记录到 `transcript` 中；它的事件随后发出。
    pub(crate) fn new(config: RunnerConfig, transcript: Transcript) -> Self {
        Self {
            config,
            transcript,
            approvals: Arc::default(),
            pause: CompactionPause::default(),
        }
    }

    /// 不执行任务或工具，只摘要旧的前缀，作为 `link` 指定的运行。取消与丢弃 future 只取消这个操作。
    pub(crate) async fn compact(&mut self, link: &RunLink) -> compaction::Report {
        self.scope(link, None).compact(Initiative::Manual).await.into()
    }

    /// `link` 指定的运行的范围；给出 `limit` 时，经过这段时间就取消它。
    fn scope<'a>(&'a mut self, link: &'a RunLink, limit: Option<Duration>) -> RunScope<'a> {
        let Self {
            config,
            transcript,
            approvals,
            pause,
        } = self;
        RunScope {
            // 运行的回答是它在会话现有条目之后添加的内容。按条目计数：即使钩子省略了更早运行的消息，
            // 条目的 ID 也保持稳定。
            run_start: transcript.entries().len(),
            trace: config.trace(transcript, link),
            accounting: RunAccounting::new(&config.limits),
            timer: limit.map(|limit| RunTimer::start(limit, &link.cancel)),
            overflow_recovered: false,
            transcript,
            config,
            approvals,
            pause,
        }
    }

    /// 运行所用的配置。
    pub(crate) fn config(&self) -> &RunnerConfig {
        &self.config
    }

    /// 这段对话的调用在哪里等待审批。
    pub(crate) fn approvals(&self) -> &Arc<ApprovalGate> {
        &self.approvals
    }

    pub(crate) fn replace_model(&mut self, provider: Arc<dyn Provider>, model: String) -> (Arc<dyn Provider>, String) {
        // 换一个模型，可能在上一个失败的地方做出有效的摘要。
        self.pause.clear();
        (
            std::mem::replace(&mut self.config.provider, provider),
            std::mem::replace(&mut self.config.model, model),
        )
    }

    /// 让之后的任务请求使用 `reasoning`；`None` 时沿用服务器的默认值。
    pub(crate) fn set_reasoning(&mut self, reasoning: Option<Reasoning>) {
        self.config.reasoning = reasoning;
    }

    /// 运行器记录所用的会话。
    pub(crate) fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// 见 [`Session::finished_answer`](crate::session::Session::finished_answer)。
    pub(crate) fn finished_answer(&self) -> Option<String> {
        let messages = self.transcript.messages();
        let last = messages
            .iter()
            .rfind(|message| !matches!(message, Message::System(_)))?;
        let Message::Assistant(answer) = last else {
            return None;
        };
        let failed = matches!(answer.stop_reason, StopReason::Error | StopReason::Aborted);
        // 没有结果的调用在续跑时先补上结果，再由模型回答。
        let finished = !failed && self.transcript.interrupted_tool_calls().is_empty();
        finished.then(|| final_answer(&messages))
    }

    /// 会话，供宿主在运行之间对它操作：切换分支，或写入它自己的记录（例如扩展的状态）。
    pub(crate) fn transcript_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }

    /// 从 `start` 运行到结束，作为 `link` 指定的运行：一条提示，或会话现在的样子（此时回答什么，
    /// 见 [`Session::continue_run`](crate::session::Session::continue_run)）。
    /// provider 或工具失败时从不 panic；报告说明运行怎样结束。
    pub(crate) async fn run(&mut self, start: Start, link: &RunLink) -> RunReport {
        self.scope(link, self.config.limits.timeout).run(start).await
    }
}

impl RunScope<'_> {
    /// 从 `start` 开启运行，运行它的各次尝试，并报告它怎样结束。
    async fn run(mut self, start: Start) -> RunReport {
        let ending = match self.open(start).await {
            Ok(first) => self.attempts(first).await,
            Err(error) => Ending::Failed(error),
        };
        self.close(ending).await
    }

    /// 进行一次以 `first` 开始的尝试，然后只要预算与重试策略允许，就重试或从上下文溢出中恢复，
    /// 直到某次尝试结束运行。第一次之后的尝试以对话现在的样子开始。
    async fn attempts(&mut self, mut first: FirstInput) -> Ending {
        loop {
            let steps_before = self.accounting.task_steps;
            self.accounting.attempts = self.accounting.attempts.saturating_add(1);
            let input = std::mem::replace(&mut first, FirstInput::Conversation);
            let (failed, failed_id) = match StepLoop::new(self).run(input).await {
                Halt::Ended(ending) => break ending,
                Halt::Unrecorded(error) => break Ending::Failed(format!("{error:#}")),
                Halt::ProviderFailed { message, entry_id } => (message, entry_id),
            };
            let attempt_steps = self.accounting.task_steps - steps_before;
            if let Err(ending) = self.after_failure(&failed, &failed_id, attempt_steps).await {
                break ending;
            }
        }
    }

    /// 关闭运行：保存钩子要求记录的状态，然后报告运行怎样结束以及它添加的回答。
    async fn close(mut self, ending: Ending) -> RunReport {
        // 钩子在最后几个事件期间要求记录的状态，在报告运行之前保存，
        // 这样之后读取会话的宿主能找到它。记录失败会让运行失败，排在它已有的任何失败之后。
        let ending = match (self.record_pending_entries().await, ending) {
            (Ok(()), ending) => ending,
            (Err(error), Ending::Failed(reason)) => Ending::Failed(format!("{reason}; then {error:#}")),
            (
                Err(error),
                Ending::Completed | Ending::Truncated | Ending::BudgetExhausted { .. } | Ending::Cancelled,
            ) => Ending::Failed(format!("{error:#}")),
        };
        let (outcome, error) = self.conclude(ending);
        let accounting = &self.accounting;
        let report = RunReport {
            outcome,
            final_text: final_answer(&self.transcript.messages_since(self.run_start)),
            model_requests: accounting.model_requests,
            retries: accounting.retries,
            usage: accounting.usage.clone(),
            tool_usage: accounting.tool_usage.clone(),
            denied_calls: accounting.denied_calls,
            error,
            session_id: self.transcript.header().id.clone(),
        };
        self.trace
            .emit(EventKind::RunEnd {
                report: Box::new(report.clone()),
            })
            .await;
        report
    }

    /// 运行怎样结束，与报告所述一致。
    fn conclude(&self, ending: Ending) -> (RunOutcome, Option<String>) {
        const TRUNCATED: &str = "the answer was cut off at the output token limit";
        let outcome = ending.outcome();
        let error = match ending {
            Ending::Completed => None,
            Ending::Truncated => Some(TRUNCATED.to_string()),
            Ending::BudgetExhausted {
                reason,
                truncated: true,
                budget: _,
            } => Some(format!("{reason}; {TRUNCATED}")),
            Ending::BudgetExhausted { reason, .. } | Ending::Failed(reason) => Some(reason),
            Ending::Cancelled => match &self.timer {
                Some(timer) if timer.stopped_the_run() => {
                    let error = format!("run exceeded the {:?} time limit", timer.limit);
                    return (RunOutcome::TimedOut, Some(error));
                }
                Some(_) | None => Some("run was cancelled".to_string()),
            },
        };
        (outcome, error)
    }
}

/// 一次尝试（以及随之的运行）怎样结束。时间上限不在其中：它取消运行，报告时再与调用方的取消区分开
/// （[`RunTimer`]）。
pub(crate) enum Ending {
    Completed,
    /// 回答在输出 token 上限处被截断。
    Truncated,
    /// `budget` 不再给下一个请求留出余量，`reason` 说明花了多少；`truncated` 说明运行的最后一个回答
    /// 是否在输出 token 上限处被截断。
    BudgetExhausted {
        budget: Budget,
        reason: String,
        truncated: bool,
    },
    Cancelled,
    /// 因为这个原因失败。
    Failed(String),
}

impl Ending {
    /// 事件与报告中的结果名称。
    pub(crate) fn outcome(&self) -> RunOutcome {
        match *self {
            Self::Completed => RunOutcome::Completed,
            Self::Truncated => RunOutcome::Truncated,
            Self::BudgetExhausted { budget, truncated, .. } => RunOutcome::BudgetExhausted { budget, truncated },
            Self::Cancelled => RunOutcome::Cancelled,
            Self::Failed(_) => RunOutcome::Failed,
        }
    }
}

/// 一次运行从什么开始。
pub(crate) enum Start {
    /// 人的文本，或来自扩展的消息，带着宿主的占位。
    Message(PendingInput),
    /// 会话现在的样子。
    Continue,
}

/// 运行的时间上限：从创建时起经过 `limit` 就取消运行。丢弃它就不再取消。
struct RunTimer {
    limit: Duration,
    /// 上限到时运行还没有被取消：停止它的是上限，不是调用方。
    first: Arc<AtomicBool>,
    _task: AbortOnDrop<()>,
}

impl RunTimer {
    fn start(limit: Duration, cancel: &CancellationToken) -> Self {
        let first = Arc::new(AtomicBool::new(false));
        let (flag, cancel) = (Arc::clone(&first), cancel.clone());
        let task = AbortOnDrop(tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            flag.store(!cancel.is_cancelled(), Ordering::SeqCst);
            cancel.cancel();
        }));
        Self {
            limit,
            first,
            _task: task,
        }
    }

    /// 停止运行的是否是这个上限：调用方先取消了运行时不是。
    fn stopped_the_run(&self) -> bool {
        self.first.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests;
